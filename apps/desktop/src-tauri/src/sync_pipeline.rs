use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{Duration, Utc};
use walkdir::WalkDir;

use crate::cloudsc_ops::hydrate_cloudsc_placeholder_internal;
use crate::dropbox_transfer::{
    delete_local_file_internal, delete_remote_file_internal, download_remote_file_internal,
    upload_local_file_internal,
};
use crate::error::{AppError, AppResult};
use crate::models::SyncTickResult;
use crate::overlay_state;
use crate::path_util::{
    backoff_seconds, create_conflicted_copy, fold, hash_file, is_builtin_ignored_local_path,
    is_editor_temp_path, is_ignored_local_path, key_from_disk, normalize_dropbox_path, safe_join,
    to_canonical_form, PathScope, PrefixFilter,
};
use crate::remote_index::refresh_remote_index_and_enqueue_downloads_internal;
use crate::state::AppState;
use crate::storage::db::FileIndexRow;

/// Max jobs drained from the queue in a single `run_sync_tick_internal` call, so
/// one tick makes real progress on large backlogs instead of processing exactly
/// one job every 60s (see DBSYNC-10).
const SYNC_BATCH_CAP: usize = 50;

pub(crate) fn refresh_queue_depth_internal(state: &AppState) -> AppResult<()> {
    let queue_depth = state.db.count_active_jobs()?;

    let failed_error = state.db.latest_failed_error()?;
    // DBSYNC-64: the mass-deletion pause is a DURABLE app_config flag, not a failed
    // job — so surface it here (with precedence over a transient job error) instead
    // of a bare `engine.set_last_error`, which this very function would then clear on
    // the next tick (the block enqueues no failed rows).
    //
    // Per-direction keys (CTO fix): the local scan and the remote sweep each have
    // their OWN durable pause flag so a benign pass in one direction can't clobber
    // the other's still-active pause message within the same tick (the remote sweep
    // runs right after the local scan in `scan_local_changes_internal`). Surface
    // whichever is set; the scan's message takes precedence if somehow both are.
    let scan_paused = state
        .db
        .get_app_config(MASS_DELETE_BLOCKED_SCAN_KEY)?
        .filter(|s| !s.is_empty());
    let remote_paused = state
        .db
        .get_app_config(MASS_DELETE_BLOCKED_REMOTE_KEY)?
        .filter(|s| !s.is_empty());
    let finder_paused = state
        .db
        .get_app_config(MASS_DELETE_BLOCKED_FINDER_KEY)?
        .filter(|s| !s.is_empty());
    let paused = scan_paused.or(remote_paused).or(finder_paused);

    // DBSYNC-99: a source deletion owed by an upload that will never run again.
    //
    // **It never recommends deleting anything, and that is the whole point of this shape.**
    // The first version said "Both names exist there; delete '{source}' by hand". Of the
    // states that reach here, most have nothing at the destination at all — an upload that
    // exhausted its attempts, one that no-oped because the source vanished, a gate that
    // returned false for want of a remote row — so the sentence was false and the source was
    // the user's ONLY copy. `destination_holds_the_bytes` withholds that same deletion saying
    // "a duplicate is recoverable and a wrong deletion is not", and this handed it to the user
    // without the gate. A message that prescribes a destructive action has to rest on the same
    // evidence the automatic path required; this one states facts and stops.
    //
    // Ranked BELOW `failed_error`. A job failure is actionable and clears itself; this is an
    // advisory that can persist, so it must never be the thing hiding an actionable error.
    //
    // Deliberately not a conflict row either. `resolve_conflict_internal` has no arm that
    // removes a stray remote path: a row with no conflicted copy and `remote_deleted = false`
    // lands in `(UseRemote, None, false)` / `(KeepBoth, None, false)`, both literal empty arms
    // that then mark it resolved. Telling someone they have fixed something they have not is
    // worse than saying plainly what happened.
    let stranded = state
        .db
        .unsettled_source_deletion()?
        .map(|(source, dest)| {
            // Only "both names exist" if the destination is actually observed on Dropbox. A
            // remote row can hold different content (the `to/conflict` case), and that is
            // still two names on Dropbox — but it is emphatically not a spare copy, so the
            // wording claims presence and never equivalence.
            //
            // An earlier version also branched on the job's `status`, and that disjunct was
            // dead: `latest_failed_error` returns `Some` whenever ANY job row is `failed`, and
            // it now outranks this, so a `failed` row's advisory is discarded before it is
            // read. Worse, it only changed the outcome when the destination WAS on Dropbox,
            // where it produced a false sentence. Inert where right, wrong where decisive.
            let destination_on_dropbox = match state.db.get_remote_file(&dest) {
                Ok(row) => row.is_some(),
                Err(e) => {
                    // Not knowing is not absence. Take the branch that asserts least about the
                    // user's Dropbox, and say why it was taken.
                    tracing::warn!(rel = %dest, error = %e, "could not read the destination's remote row while describing a stranded rename");
                    false
                }
            };
            if destination_on_dropbox {
                format!(
                    "'{source}' was renamed to '{dest}'. Dropbox holds both names; the old one could not be removed automatically."
                )
            } else {
                // No remote row is absence of KNOWLEDGE, not absence of the file: the bytes
                // can be on Dropbox with the row still missing — `record_upload_result` says
                // so itself when it fails to parse a commit response. So this claims only what
                // is certain, that Dropbox still holds the old name.
                format!(
                    "'{source}' was renamed to '{dest}', and the old name '{source}' could not be removed from Dropbox. Dropbox still holds it under the old name."
                )
            }
        });

    let mut engine = state
        .sync_engine
        .lock()
        .map_err(|_| AppError::Sync("sync engine lock poisoned".to_string()))?;
    engine.set_queue_depth(queue_depth);
    match paused.or(failed_error).or(stranded) {
        Some(msg) => engine.set_last_error(msg),
        None => engine.clear_last_error(),
    }
    drop(engine);
    overlay_state::refresh_overlay_state_internal(state);
    Ok(())
}

/// True when a `<rel>.cloudsc` placeholder exists on disk for `rel`, i.e. the
/// path was DEHYDRATED (real file/folder replaced by its cloud placeholder)
/// rather than deleted by the user. Used to suppress spurious remote deletions.
pub(crate) fn placeholder_exists(tracked_root: &std::path::Path, rel: &str) -> bool {
    tracked_root.join(format!("{rel}.cloudsc")).exists()
}

/// Execution-time guard for a queued remote `delete`: suppress it when the local
/// path is now represented as CLOUD-ONLY — a `.cloudsc` sidecar OR a native CfAPI
/// dehydrated placeholder at the path itself. That means the path was DEHYDRATED to
/// free space, not deleted by the user, so deleting it on Dropbox would be data loss
/// (DBSYNC-33/45/59). Re-checking at drain time (not only at enqueue) closes the
/// brief `remove_file`→`CfCreatePlaceholders` window in the CfAPI dehydrate path,
/// where the enqueue-time `placeholder_exists` guard can miss the not-yet-created
/// placeholder. Best-effort: if the sync folder can't be read we do NOT suppress, so
/// a genuine user deletion still propagates.
fn delete_suppressed_by_dehydration(state: &AppState, rel: &str) -> bool {
    // DBSYNC-62 backstop at execution time: never run a remote delete while within the
    // sync-root registration grace window (placeholder eviction, not a user delete).
    #[cfg(windows)]
    if crate::cloud_filter::in_post_registration_grace() {
        return true;
    }
    // DBSYNC-66 Slice 1: drain-time backstop mirroring the `on_notify_delete` event-
    // time check — a delete under an actively-materializing subtree (restore churn)
    // must not run even if it slipped past the event-time suppression.
    #[cfg(windows)]
    if crate::cloud_filter::in_materialization_grace(rel) {
        return true;
    }
    let Ok(Some(folder)) = state.db.get_sync_folder() else {
        return false;
    };
    let root = std::path::Path::new(&folder);
    placeholder_exists(root, rel) || crate::path_util::is_dehydrated_placeholder(&root.join(rel))
}

/// True when `path` is exactly `prefix`, or is a descendant of it (i.e. `prefix`
/// followed by a `/` is a literal prefix of `path`). Compares the separator byte
/// rather than building `format!("{prefix}/")`, because this runs once per
/// candidate per active job on every scan of a large index.
///
/// The arithmetic alone — no decision about what "covered" MEANS for a caller.
/// `covered_by_active_job` and `pending_delete_covering` each reimplemented this
/// exact-or-separator-prefix check independently; this is the one shared helper
/// both now call, so a future change to the boundary rule cannot drift between
/// them by editing one copy and forgetting the other.
pub(crate) fn path_covered_by(path: &str, prefix: &str) -> bool {
    path == prefix
        || (path.len() > prefix.len()
            && path.as_bytes()[prefix.len()] == b'/'
            && path.starts_with(prefix))
}

/// Is `path` at, or underneath, any path an active job names?
///
/// **The hazard this answers is prefix-shaped, and for four review rounds the guards were
/// not.** Since DBSYNC-99 inverted the order, a queued folder move leaves the index
/// describing the old world while the disk describes the new one — so `d`, `e` AND everything
/// under either of them is in flight. `active_job_paths` returns only the two folder paths,
/// and every consumer used to ask `.contains()`, which is true for `d` and false for
/// `d/one.txt`. That gap deleted folders recursively, uploaded a renamed folder's contents as
/// strangers, and cost every descendant its identity.
///
/// One predicate, every call site. Anything that asks "is this path busy?" asks it here.
///
/// The exact-or-separator-prefix arithmetic itself lives in `path_covered_by`, shared with
/// `pending_delete_covering`; this function keeps its own decision — "any active job at all
/// covers this path" — around that shared check.
pub(crate) fn covered_by_active_job(path: &str, active: &HashSet<String>) -> bool {
    // DBSYNC-103 defence in depth: both sides in the canonical form. The startup migration
    // means no legacy NFD key should reach here, but a mismatch in this predicate turns
    // "a move is relocating this folder" into "this folder was deleted", and `delete_v2` is
    // recursive. `Cow` keeps the common (already canonical) case allocation-free.
    let path = canonical_cow(path);
    active
        .iter()
        .any(|prefix| path_covered_by(&path, &canonical_cow(prefix)))
}

/// Is the folder `rel` busy: covered by an active job, OR named beneath it by one? A pending
/// upload of `rel/new.txt` or a queued move into `rel` must stop a cleanup of `rel` (DBSYNC-111).
/// Same prefix rule as [`covered_by_active_job`], asked in both directions.
pub(crate) fn folder_busy_with_active_job(rel: &str, active: &HashSet<String>) -> bool {
    let rel_c = canonical_cow(rel);
    covered_by_active_job(rel, active)
        || active
            .iter()
            .any(|a| path_covered_by(&canonical_cow(a), &rel_c))
}

fn canonical_cow(s: &str) -> std::borrow::Cow<'_, str> {
    if crate::path_util::is_canonical_form(s) {
        std::borrow::Cow::Borrowed(s)
    } else {
        std::borrow::Cow::Owned(to_canonical_form(s))
    }
}

/// **DBSYNC-102 #175 — diagnostic only, not a fix.** `covered_by_active_job` above
/// answers one question — "does an active job already own this path, so don't
/// double-enqueue" — but on the delta's UPSERT arm (`remote_index.rs`'s
/// `apply_delta_entries`) that same answer is unintentionally also read as "ignore
/// new remote truth about this path". Usually harmless: the covering job is a
/// `download` or an `upload` that will itself reconcile the path shortly.
///
/// **What this predicate actually catches is narrower than "a re-add dropped
/// because the earlier `local_delete` is still pending" might suggest.** In the
/// normal case, `remote_longpoll.rs`'s `apply_and_drain` calls
/// `sync_pipeline::drain_sync_queue` right after `apply_remote_delta` returns,
/// inside the SAME `sync_running` gate — so the `local_delete` this invocation just
/// enqueued for a deleted-and-not-re-added path has usually already RUN by the time
/// the next `apply_remote_delta` invocation starts. A re-add arriving in that next
/// invocation then takes the UNCOVERED path: `covered_by_active_job` sees nothing
/// (the job is done, the row is gone), `reconcile_remote_present` finds no previous
/// remote row to compare against, and the re-add is recorded with no download
/// enqueued at all — the local copy stays gone, and this predicate never fires,
/// because the drop it detects never happened.
///
/// This predicate only fires in the LEFTOVER cases, where the `local_delete` is
/// still active when the re-add's invocation reads `pending_targets`: the delete
/// backed off into `retry_wait`, the drain stopped after draining only its
/// `SYNC_BATCH_CAP` jobs this tick and the delete was not among them, a drain call
/// errored before reaching it, or a previously `failed` delete job was revived.
/// DBSYNC-102's batch collapse (`collapse_delta_entries`) cannot reach any of these
/// — it only resolves a delete/re-add contradiction within ONE invocation's batch,
/// and every case above is split across two.
///
/// This predicate is PURE and answers only: given a path `covered_by_active_job`
/// already dropped, is the covering job a pending `local_delete`? It does not call
/// `covered_by_active_job`, does not run before it, and does not change what it
/// decides — the drop has already happened by the time this is consulted. It exists
/// purely so the caller can log the one case that is this residual and stay silent
/// for the ordinary double-enqueue guard (a covering `download` or `upload`).
///
/// `pending` pairs each active job's covering path with its `job_type` —
/// `covered_by_active_job`'s own `HashSet<String>` carries no type, so this is the
/// smallest additional shape the diagnostic needs; see `Db::active_jobs_with_type`'s
/// doc for why it is a sibling read, not a change to the set that filter consults.
///
/// Prefix semantics are intentionally identical to `covered_by_active_job`'s (both
/// now share `path_covered_by`): a `local_delete` queued for a FOLDER still counts
/// as covering a descendant file's path, for the same reason a pending folder move
/// does there (DBSYNC-99 round 5).
///
/// The fix for the conflation itself — tracked as **DBSYNC-109** — is deliberately
/// not here: that same filter also protects a descendant of a pending folder move, so
/// changing its meaning on the upsert arm carries its own blast radius and belongs in
/// its own ticket, and DBSYNC-109 also owns fixing the wider no-warning case described
/// above, which this predicate structurally cannot detect. This predicate is one
/// detector for one slice of the problem, not the fix.
///
/// Returns the covering `local_delete` job's target path when a warning is owed,
/// `None` when the path is not covered by one at all (including: not covered by any
/// pending job, or covered only by a `download`/`upload`).
pub(crate) fn pending_delete_covering<'a>(
    dropped_path: &str,
    pending: &'a [(String, String)],
) -> Option<&'a str> {
    pending.iter().find_map(|(target, job_type)| {
        if job_type != "local_delete" {
            return None;
        }
        path_covered_by(dropped_path, target).then_some(target.as_str())
    })
}

/// Evaluate a single local file against the index and enqueue an upload if it is
/// new or changed (routing a change that races a still-pending upload to a
/// conflicted copy). Returns the number of jobs enqueued (0 or 1). Shared by the
/// full walk (`scan_local_changes_internal`) and the targeted watcher path
/// (`process_changed_paths`) so both behave identically (DBSYNC-29).
fn process_local_file_change(
    state: &AppState,
    tracked_root: &Path,
    relative: &str,
    absolute: &Path,
    known: Option<&FileIndexRow>,
    pending_targets: &mut HashSet<String>,
    pending_moves: &HashSet<String>,
) -> AppResult<usize> {
    // DBSYNC-59: a Windows CfAPI dehydrated placeholder is cloud-only content that
    // just happens to be a real file on disk. Hashing it would open it and trigger
    // an on-demand download (hydration) — turning every scan tick into a full
    // re-download of every online-only file, and re-uploading unchanged bytes.
    // Treat it as present + in-sync: never hash, never enqueue, never delete. It
    // still reaches `seen_paths` in the caller, so genuine-delete detection is safe.
    if crate::path_util::is_dehydrated_placeholder(absolute) {
        return Ok(0);
    }
    let (hash, size_bytes, modified_ts) = hash_file(absolute)?;

    match known {
        None => {
            // DBSYNC-99: the destination of a queued move looks exactly like a stranger — on
            // disk, absent from the index — because the index is not rewritten until Dropbox
            // confirms the move. Uploading it here would put the bytes at the destination
            // before the move ran, so the move would then fail `to/conflict` and be dropped,
            // leaving the source behind on the server under its old name.
            if covered_by_active_job(relative, pending_moves) {
                return Ok(0);
            }
            state
                .db
                .enqueue_job("upload", Some(relative), Some(relative))?;
            state
                .db
                .upsert_local_file(relative, &hash, size_bytes, modified_ts)?;
            // DBSYNC-114: the row just written would make the drain believe this path is
            // known to us. It is not: Dropbox may hold a version this client has never seen
            // (a file kept on disk through an exclusion, or created inside the excluded zone).
            // Keep the upload's clobber guard armed until the upload lands (the drain resolves
            // a collision into a conflicted copy; see `upload_local_file_with`). The marker is
            // short-lived: it is the "upload not landed yet" fact and nothing more.
            state.db.mark_upload_unconfirmed(relative)?;
            pending_targets.insert(relative.to_string());
            Ok(1)
        }
        Some(prev) if prev.hash != hash => {
            // A marked row (DBSYNC-56) lands in this arm by design, and it MUST still take
            // the conflicted-copy path when a job is pending. An earlier version of this
            // change excluded it, on the reasoning that a marker is bookkeeping rather than
            // a new edit and so should not manufacture a copy. That reasoning was wrong in
            // a way worth recording, because it re-created the very loss this ticket fixes:
            //
            // The only job that can be active on a MARKED path is one the remote side
            // queued — a download or a delete. It cannot be an upload: the upload that sets
            // the marker is completed the moment it returns, and the only other producer is
            // this function, which clears the marker in the same call. So a pending job here
            // means "remote content is about to land on top of local bytes Dropbox has never
            // received" — exactly the bytes the marker exists to protect.
            //
            // Taking the plain arm instead writes the real hash back, clearing the marker
            // BEFORE that download drains. `download_would_conflict` then sees a baseline
            // equal to the on-disk hash, returns false, and the download overwrites the
            // unuploaded edit with nothing logged. The C1 guard is disarmed by the very act
            // of skipping this branch.
            if covered_by_active_job(relative, pending_targets) {
                let conflicted_path = create_conflicted_copy(absolute)?;
                let conflicted_rel = key_from_disk(tracked_root, &conflicted_path)?;
                state.db.add_conflict(
                    relative,
                    relative,
                    "concurrent local update while job pending",
                    Some(&conflicted_rel),
                    false,
                )?;
                state
                    .db
                    .enqueue_job("upload", Some(&conflicted_rel), Some(&conflicted_rel))?;
                state
                    .db
                    .upsert_local_file(relative, &hash, size_bytes, modified_ts)?;
                if let Ok(mut engine) = state.sync_engine.lock() {
                    engine.record_conflict();
                }
                crate::sharing::notify_conflict(relative);
                Ok(1)
            } else {
                state
                    .db
                    .enqueue_job("upload", Some(relative), Some(relative))?;
                state
                    .db
                    .upsert_local_file(relative, &hash, size_bytes, modified_ts)?;
                pending_targets.insert(relative.to_string());
                Ok(1)
            }
        }
        _ => Ok(0),
    }
}

#[derive(Clone, Copy)]
enum DeletionKind {
    File,
    Folder,
}

/// Last line of defence for DBSYNC-114 H2, at the only two functions that turn a deletion
/// candidate into a remote `delete` job: a path outside the synced zone (Excluded, or an
/// Ancestor of an include) is never deleted on Dropbox, whoever asks.
///
/// Every caller filters its own candidate set first (that is where the breaker counts and
/// the per-set tests live), so reaching this with an out-of-scope path is a programming
/// error: it panics in debug builds, which is what makes a missing set-level filter fail its
/// own test instead of being silently masked here, and refuses with an error log in release.
fn refuse_out_of_scope_deletion(filter: &PrefixFilter, rel: &str, kind: DeletionKind) -> bool {
    let out_of_scope = match kind {
        DeletionKind::File => !filter.file_synced(rel),
        DeletionKind::Folder => filter.not_deletable(rel),
    };
    if out_of_scope {
        tracing::error!(
            rel,
            "refused a remote delete for a path outside the selective-sync scope (a caller \
             did not filter its deletion candidates)"
        );
        debug_assert!(
            false,
            "deletion candidate {rel:?} is outside the selective-sync scope; the caller must filter it"
        );
    }
    out_of_scope
}

/// Untracks a path that vanished from disk WITHOUT sending a remote delete for it, unless its
/// first upload is still pending, in which case it does nothing and says so (`false`).
///
/// "Pending" is `unconfirmed_uploads` marker plus an upload job that is not `done` (queued,
/// waiting to retry, running, or `failed` awaiting "Retry failed jobs"). Such a path never had
/// OUR bytes on Dropbox as far as the index knows, and the upload job is the one place that
/// can find out what is there (`upload_local_file_with`): it either lands (then the next
/// deletion pass deletes it against our rev, I5) or meets the vanished file and settles the
/// row itself. Untracking here would clear the marker, and everything that reads the marker
/// afterwards (a recursive folder delete that follows in the same pass, in either order) would
/// then be blind to a file that may sit beside someone else's content on Dropbox (I2).
///
/// A marker with no unfinished upload job is a stale leftover and is released with the row.
fn untrack_vanished_without_delete(state: &AppState, rel: &str) -> AppResult<bool> {
    if state.db.is_upload_unconfirmed(rel)? && state.db.has_unsettled_upload_job(rel)? {
        tracing::debug!(
            rel,
            "vanished path with a pending first upload: left for the upload job to settle"
        );
        return Ok(false);
    }
    state.db.remove_local_file(rel)?;
    Ok(true)
}

/// Propagate a single local FILE deletion to the remote, honoring the DBSYNC-45
/// dehydration guard (a `<rel>.cloudsc`-backed path was dehydrated, not deleted,
/// so it is only untracked, never remote-deleted). Returns jobs enqueued (0/1).
fn process_local_file_deletion(
    state: &AppState,
    filter: &PrefixFilter,
    tracked_root: &Path,
    prev_rel: &str,
) -> AppResult<usize> {
    if refuse_out_of_scope_deletion(filter, prev_rel, DeletionKind::File) {
        return Ok(0);
    }
    // DBSYNC-114 (CRIT-1): the row is re-read HERE, not trusted from the caller's snapshot. A
    // path can be visited twice in one pass (a watcher batch lists children before their
    // parent, a fallback untracks, then the folder walk re-lists the stale `known` snapshot);
    // a visit after the path was untracked has nothing left to decide, and above all must not
    // turn a deliberate "untrack without a remote delete" into a delete.
    if state.db.get_local_file(prev_rel)?.is_none() {
        return Ok(0);
    }
    // DBSYNC-114 (I2, I5): a path whose first upload has not landed never had OUR bytes on
    // Dropbox as far as the index knows. Whatever Dropbox holds under that name may be someone
    // else's file, and the remote row (written by a sweep) may carry THEIR rev, so no delete is
    // built from it here. While the upload is still pending the decision belongs to that upload
    // (see `untrack_vanished_without_delete`): if it lands, the next pass deletes against our
    // rev; if the file is gone when it runs, it settles the row.
    if state.db.is_upload_unconfirmed(prev_rel)? {
        if !untrack_vanished_without_delete(state, prev_rel)? {
            return Ok(0);
        }
        tracing::warn!(
            rel = %prev_rel,
            "a local file whose first upload never reached Dropbox was deleted or renamed: \
             NOT sending a remote delete (the Dropbox version at this name is not ours)"
        );
        return Ok(0);
    }
    // DBSYNC-62: within the sync-root (re)registration grace window, a locally-vanished
    // tracked file is almost certainly a placeholder the shell EVICTED (Unregister), not
    // a user delete — never propagate it. Keep the index row; the indexer re-materializes
    // the placeholder. (Zero effect in normal operation, which never re-registers.)
    #[cfg(windows)]
    if crate::cloud_filter::in_post_registration_grace() {
        tracing::warn!(rel = %prev_rel, "remote delete suppressed: sync-root registration grace (placeholder eviction, not a user delete)");
        return Ok(0);
    }
    if placeholder_exists(tracked_root, prev_rel) {
        state.db.remove_local_file(prev_rel)?;
        return Ok(0);
    }
    // DBSYNC-65 (Slice 1): capture the remote rev at enqueue time so a later drain
    // (Slice 2) can detect whether the remote copy changed since this delete was
    // observed. Not yet read/enforced — plumbing only.
    let parent_rev = state.db.get_remote_file(prev_rel)?.map(|r| r.rev);
    state
        .db
        .enqueue_delete_job(prev_rel, parent_rev.as_deref())?;
    state.db.remove_local_file(prev_rel)?;
    Ok(1)
}

/// Propagate a single known-FOLDER deletion (recursive remote `delete_v2`),
/// honoring the DBSYNC-45 dehydration guard. Returns jobs enqueued (0/1).
fn process_known_folder_deletion(
    state: &AppState,
    filter: &PrefixFilter,
    tracked_root: &Path,
    rel: &str,
) -> AppResult<usize> {
    if refuse_out_of_scope_deletion(filter, rel, DeletionKind::Folder) {
        return Ok(0);
    }
    // DBSYNC-114 (I2): a recursive `delete_v2` takes everything Dropbox holds beneath the
    // folder. A file beneath it whose first upload has not landed may sit next to a Dropbox
    // version that is not ours (the collision the upload guard resolves at drain time), so
    // no recursive delete is sent for the folder; its synced files are deleted one by one by
    // the file-deletion pass, and the folder stays on Dropbox. Two reads, either protects:
    // the snapshot the pass took BEFORE it released anything (`PrefixFilter::load_for_deletion_pass`), and the
    // live table. The deletion pass DOES release a stale marker (`untrack_vanished_without_
    // delete`: a path whose upload job was completed as "source missing" by the startup
    // cleanup), and a file pass that ran first would otherwise hide that marker from a folder
    // pass later in the same pass. The snapshot is what makes the order irrelevant; the live
    // read catches a marker written during the pass.
    if filter.unconfirmed_beneath(rel) || state.db.has_unconfirmed_upload_under(rel)? {
        tracing::warn!(
            rel,
            "a folder deleted locally has a file beneath it whose first upload has not landed: \
             not sending a recursive remote delete; its synced files are deleted one by one, \
             the folder stays on Dropbox"
        );
        state.db.remove_known_folder(rel)?;
        return Ok(0);
    }
    // DBSYNC-114 (maintainer decision on #213): a synced folder with an EXCLUDED path beneath
    // it must not be removed with a recursive `delete_v2`, which would take the excluded
    // content on Dropbox with it. The synced FILES beneath it are deleted one by one by the
    // file-deletion sets of the same pass (scan `file_deletions`, watcher descendants), and
    // the folder and its excluded subtree stay on Dropbox. This is the single sink every
    // folder-delete source goes through, so no source can forget the rule. Empty synced
    // subfolders are not removed: a folder delete is always recursive, and `delete_v2` has no
    // "only if empty" form, so leaving them is the only safe choice.
    if filter.excluded_beneath(rel) {
        tracing::warn!(
            rel,
            "a folder deleted locally has an excluded path beneath it: not sending a recursive \
             remote delete; only its synced files are deleted, the folder stays on Dropbox"
        );
        state.db.remove_known_folder(rel)?;
        return Ok(0);
    }
    // DBSYNC-62: suppress folder deletes during the registration grace window too — a
    // sync-root Unregister can strip a whole placeholder subtree at once.
    #[cfg(windows)]
    if crate::cloud_filter::in_post_registration_grace() {
        tracing::warn!(rel, "remote folder delete suppressed: sync-root registration grace (eviction, not a user delete)");
        return Ok(0);
    }
    if placeholder_exists(tracked_root, rel) {
        state.db.remove_known_folder(rel)?;
        return Ok(0);
    }
    // DBSYNC-111: a recursive `delete_v2` of a folder that a local sidecar still names takes
    // the only copy of what that placeholder stands for (a renamed copy of the folder, or a
    // mixed folder renamed twice before its move landed). The folder is untracked and Dropbox
    // is left alone; its tracked files that really are gone are deleted one by one by the
    // file-deletion pass. Single sink, so no folder-delete source can forget the rule.
    if filter.sidecar_points_into(rel) {
        tracing::warn!(
            rel,
            "a folder deleted locally is still named by a placeholder elsewhere: not sending a \
             recursive remote delete; the folder stays on Dropbox"
        );
        state.db.remove_known_folder(rel)?;
        return Ok(0);
    }
    // Folders are never keyed in `remote_file_index`, so there is no rev to capture.
    state.db.enqueue_delete_job(rel, None)?;
    state.db.remove_known_folder(rel)?;
    Ok(1)
}

/// How a watched path currently resolves on disk. Distinguishes a genuine
/// absence (`NotFound`) from a transient stat failure (permission, Windows
/// sharing-violation, AV/network lock) — the latter must NEVER be treated as a
/// deletion, or a racy stat on a just-written file would enqueue a spurious
/// remote delete (DBSYNC-29 review; the full scan guards this via `walk_had_error`).
enum PathKind {
    File,
    Dir,
    Absent,
    Other,
}

/// Classify a path. `Err` means a non-`NotFound` IO error — the caller must skip
/// it (not delete). Uses `symlink_metadata` so a symlink is not followed.
fn classify_path(path: &Path) -> std::io::Result<PathKind> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(PathKind::File),
        Ok(m) if m.is_dir() => Ok(PathKind::Dir),
        Ok(_) => Ok(PathKind::Other),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PathKind::Absent),
        Err(e) => Err(e),
    }
}

/// Grace period before a targeted deletion is committed: re-stat once so a
/// delete-then-recreate save (some editors briefly unlink the target) is seen as
/// a modification, not a momentary remote delete + re-add (DBSYNC-29 review).
const DELETE_CONFIRM_MS: u64 = 150;

/// Targeted, network-free change detection for a specific set of `/`-relative
/// paths (from the filesystem watcher, DBSYNC-29). Re-evaluates each path against
/// the index and enqueues the same jobs the full scan would — without walking the
/// whole tree. The caller drains the queue. Deletions are only inferred from a
/// path being explicitly absent on disk (never from an incomplete walk), and the
/// whole-root-missing case is still gated by `is_dir()`, so this can't mass-delete.
pub(crate) fn process_changed_paths(state: &AppState, paths: &[String]) -> AppResult<usize> {
    // DBSYNC-98: the sync-folder pipeline does not run on macOS (`platform`).
    if !crate::platform::sidecar_pipeline() {
        return Ok(0);
    }
    let folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;
    let tracked_root = PathBuf::from(&folder);
    // Same catastrophic-mass-deletion guard as the full scan: if the whole root
    // is missing/unmounted, treat nothing as deleted.
    if !tracked_root.is_dir() {
        return Ok(0);
    }

    // DBSYNC-99: a refusal only needs remembering while its source folder is still tracked —
    // that is the only state in which the correlator could propose the pair again. Once the
    // delete-plus-upload fallback has converged the entry would just make a genuine future
    // rename of that same pair fall back for nothing.
    if let Err(e) = state.db.prune_stale_refused_moves() {
        tracing::warn!(error = %e, "could not prune stale refused moves");
    }

    // DBSYNC-114: folded once for the whole batch.
    let filter = PrefixFilter::load_for_deletion_pass(&state.db)?;

    let known = state.db.list_local_files()?;
    let known_map: HashMap<String, FileIndexRow> = known
        .iter()
        .map(|f| (to_canonical_form(&f.relative_path), f.clone()))
        .collect();
    // DBSYNC-31: indexed active-job query instead of scanning list_recent_jobs(200)
    // (which silently missed pending jobs once the table grew past the limit).
    let mut pending_targets: HashSet<String> = state.db.active_job_paths()?;
    // Deletions ask a narrower question than correlation does — see `active_move_paths`.
    let pending_moves: HashSet<String> = state.db.active_move_paths()?;

    // Normalize + dedupe the incoming paths, dropping placeholders/ignored ones.
    let mut rels: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for p in paths {
        // Separator fold is Windows-only (DBSYNC-104): on macOS `\\` is a filename byte,
        // and folding it here aliased two distinct files onto one key.
        #[cfg(windows)]
        let rel = p.replace('\\', "/");
        #[cfg(not(windows))]
        let rel = p.to_string();
        // NFC on macOS (DBSYNC-103): this string becomes an index key, and a caller-supplied
        // path can arrive in either form while the index is byte-exact.
        let rel = to_canonical_form(rel.trim_start_matches('/'));
        if rel.is_empty() || rel.ends_with(".cloudsc") || is_ignored_local_path(&rel) {
            continue;
        }
        if seen.insert(rel.clone()) {
            rels.push(rel);
        }
    }

    let mut enqueued = 0usize;

    // DBSYNC-99, pass one: classify every path in the batch before acting on any of it.
    //
    // This used to act inside the loop, which made a rename impossible to see by
    // construction: the vanished path's deletion was enqueued before the loop had reached
    // the path that appeared. Correlation can only happen across a whole batch, and a
    // whole batch is exactly what the debouncer delivers.
    let mut present_files: Vec<(String, PathBuf)> = Vec::new();
    let mut present_dirs: Vec<(String, PathBuf)> = Vec::new();
    let mut vanished: Vec<String> = Vec::new();

    for rel in rels {
        let absolute = tracked_root.join(&rel);
        let kind = match classify_path(&absolute) {
            Ok(k) => k,
            Err(e) => {
                // Transient stat failure — NOT a deletion. Skip; the next event or
                // the 5-min fallback scan reconciles it (DBSYNC-29 review blocker).
                tracing::warn!(path = %rel, error = %e, "stat failed; not treating as a deletion");
                continue;
            }
        };

        match kind {
            PathKind::File => present_files.push((rel, absolute)),
            PathKind::Dir => present_dirs.push((rel, absolute)),
            // Symlink or other special file — not something we sync; skip.
            PathKind::Other => continue,
            PathKind::Absent => {
                // DBSYNC-114 H2: an excluded path is no longer seen, so its absence is not a
                // deletion, and it is not a rename SOURCE either (correlation sees excluded
                // destinations, never excluded sources). Dropped before the confirm sleep.
                // An Ancestor of an include stays: it may be a rename source (see below), and
                // the deletion pass drops it from the deletion candidates.
                if filter.scope(&rel) == PathScope::Excluded {
                    continue;
                }
                // Confirm the absence is stable before propagating any remote
                // delete, so a delete-then-recreate atomic save is treated as a
                // modification (its recreate event/re-stat wins) rather than a
                // momentary remote delete + re-add.
                std::thread::sleep(std::time::Duration::from_millis(DELETE_CONFIRM_MS));
                if !matches!(classify_path(&absolute), Ok(PathKind::Absent)) {
                    continue;
                }
                vanished.push(rel);
            }
        }
    }

    // Pass two: pair what vanished with what appeared. Everything left unpaired falls
    // through to the behaviour that existed before this ticket.
    //
    // Directories are correlated FIRST, and by path arithmetic rather than by content, so a
    // renamed folder is recognised before any of its contents is hashed. Hashing a thousand
    // children to discover they moved would cost what the re-upload being avoided costs.
    let correlation =
        correlate_directory_renames(state, &known, &vanished, &present_dirs, &pending_targets)?;
    let dir_moves = correlation.moves;
    // DBSYNC-111: a vanished folder holding only placeholders (or nothing: once gone the two
    // look alike) is never deleted by the watcher. Whether it was renamed is decided by the
    // sidecars of the folder that appeared, which the scan can see in full; if nothing
    // reappears the scan deletes it on Dropbox one pass later, as before. Computed BEFORE the
    // `kept` folders are untracked below.
    let held_for_scan: HashSet<String> = {
        let known_folders = state.db.list_known_folders()?;
        vanished
            .iter()
            .filter(|rel| known_folders.iter().any(|f| f == *rel))
            .filter(|rel| is_placeholder_only_folder(&known, rel))
            .cloned()
            .collect()
    };
    // A sidecar points into these but they cannot be moved: untrack, never delete.
    for old in &correlation.kept {
        crate::cloudsc_ops::untrack_folders_subtree(state, old)?;
    }
    for (old, new) in &dir_moves {
        if filter.scope(old) == PathScope::Ancestor {
            // Renaming a folder above an include moves its excluded siblings on Dropbox too.
            // Allowed (the user did rename it), but never silent.
            tracing::warn!(
                from = %old,
                to = %new,
                "renamed a folder above a selective-sync include: the remote move also moves \
                 the excluded siblings inside it"
            );
        }
    }
    let dir_moved_from: Vec<String> = dir_moves.iter().map(|(old, _)| old.clone()).collect();
    let dir_moved_to: Vec<String> = dir_moves.iter().map(|(_, new)| new.clone()).collect();
    // A path is spoken for if it IS a moved directory or sits underneath one.
    let under_moved_dir = |path: &str, dirs: &[String]| -> bool {
        dirs.iter()
            .any(|d| path == d || path.starts_with(&format!("{d}/")))
    };

    let mut moves = correlate_renames(
        state,
        &known_map,
        &vanished,
        &present_files,
        &pending_targets,
    )?;
    // A child of a folder that is itself moving travels with it. Enqueueing both is not
    // merely redundant: job order is `ORDER BY id ASC`, so if the folder move takes one
    // transient failure and backs off into `retry_wait`, the child move becomes due first
    // and creates the destination — after which the folder move retries into `to/conflict`
    // and is dropped, leaving the old folder on Dropbox with no index row pointing at it.
    // The upload and delete passes were already filtered this way; the move pass was not.
    moves.retain(|(old, new)| {
        !under_moved_dir(old, &dir_moved_from) && !under_moved_dir(new, &dir_moved_to)
    });
    let moved_from: HashSet<&str> = moves.iter().map(|(old, _)| old.as_str()).collect();
    let moved_to: HashSet<&str> = moves.iter().map(|(_, new)| new.as_str()).collect();

    // Pass three: act.
    //
    // **Nothing but the job is written here.** The index is rewritten by the move job itself,
    // and only after Dropbox confirms — see `move_remote_file_internal`. Writing it down at
    // enqueue time meant every failure path had to undo it, and three rounds of review were
    // spent on repairs that each turned out worse than the defect they fixed.
    //
    // Both paths of a correlated pair are already in `pending_targets` by virtue of the job
    // naming them as source and target, which is what keeps the next scan from undoing the
    // intent while the job waits.
    for (old, new) in dir_moves.iter().chain(moves.iter()) {
        state.db.enqueue_job("move", Some(old), Some(new))?;
        pending_targets.insert(old.clone());
        pending_targets.insert(new.clone());
        enqueued += 1;
        tracing::info!(from = %old, to = %new, "rename detected: enqueued a move instead of a delete plus a full upload");
    }

    for (rel, absolute) in &present_files {
        if moved_to.contains(rel.as_str()) {
            continue; // already accounted for as the destination of a move
        }
        if under_moved_dir(rel, &dir_moved_to) {
            continue; // it travelled with its directory
        }
        // DBSYNC-114 E: an excluded destination took part in correlation above, but a new
        // or changed file outside the synced zone is never uploaded.
        if !filter.file_synced(rel) {
            continue;
        }
        enqueued += process_local_file_change(
            state,
            &tracked_root,
            rel,
            absolute,
            known_map.get(rel),
            &mut pending_targets,
            &pending_moves,
        )?;
    }

    for (rel, absolute) in &present_dirs {
        if under_moved_dir(rel, &dir_moved_to) {
            continue; // the subtree rewrite already put it where it belongs
        }
        // DBSYNC-114: an excluded dir is not recorded, not walked, and its stale file row (if
        // any) is not turned into a delete. An ancestor of an include is walked for the
        // included files below it, but is not recorded in `known_folders` either.
        let dir_scope = filter.scope(rel);
        if dir_scope == PathScope::Excluded {
            continue;
        }
        // A moved-in / newly-created directory: record it and enqueue any
        // pre-existing children (a bounded walk of just this subtree, not
        // the whole root). Recursive watching also emits child events.
        // A path that is now a directory cannot also be a tracked file. Without this, a file
        // replaced on disk by a directory of the same name kept its `local_file_index` row
        // until the next full scan — up to five minutes, and suppressible by the mass-deletion
        // breaker — and anything asking "is this a file?" got the stale answer yes. That is
        // what let a real folder move take the file branch in `rederive_refused_move`.
        //
        // **The row is converted into the deletion it implies, not merely dropped.** Dropping
        // it was worse than leaving it: the full scan used to turn that stale row into a
        // remote `delete` of the old file, which is what FREES the path — and Dropbox cannot
        // hold a file and a folder at the same name, so without it every child upload into
        // the new folder is rejected, five times, then permanently. Removing the row removed
        // the only pass that unblocked the subtree.
        //
        // `process_local_file_deletion` is the right vehicle: it honours the dehydration and
        // registration-grace guards and captures `delete_parent_rev`, none of which a bare
        // `remove_local_file` does.
        // Gated on the row actually existing: this loop runs for EVERY present directory, and
        // `process_local_file_deletion` does not require a local row — calling it unguarded
        // enqueued a remote `delete` for every directory in the batch, including ones that had
        // never been tracked files. Caught by `a_refused_folder_move_falls_back_instead_of_
        // looping`, which saw a spurious delete of the rename destination.
        if dir_scope == PathScope::Synced {
            if state.db.get_local_file(rel)?.is_some() {
                enqueued += process_local_file_deletion(state, &filter, &tracked_root, rel)?;
            }
            // A destination whose pair is postponed behind queued work stays unregistered, so
            // the scan still sees it as new and can pair it once the work has drained.
            // The same goes for a folder that holds nothing but placeholders (or nothing): it
            // may be one half of a rename whose other half arrives in another batch, and a
            // registered destination is one the scan can no longer tell from an old folder.
            // The scan registers it.
            if !correlation.postponed_destinations.contains(rel)
                && !dir_holds_only_placeholders(absolute)
            {
                state.db.upsert_known_folder(rel)?;
            }
        }
        let mut walker = WalkDir::new(absolute).into_iter();
        while let Some(entry) = walker.next() {
            let Ok(entry) = entry else { continue };
            if entry.file_type().is_dir() {
                if let Ok(child_dir) = key_from_disk(&tracked_root, entry.path()) {
                    if filter.scope(&child_dir) == PathScope::Excluded {
                        walker.skip_current_dir();
                    }
                }
                continue;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            // Skip-on-failure, not `?`: one unreadable entry must not abort the walk.
            let child_rel = match key_from_disk(&tracked_root, entry.path()) {
                Ok(r) => r,
                Err(_) => continue,
            };
            if child_rel.ends_with(".cloudsc") || is_ignored_local_path(&child_rel) {
                continue;
            }
            if !filter.file_synced(&child_rel) {
                continue;
            }
            if moved_to.contains(child_rel.as_str()) || under_moved_dir(&child_rel, &dir_moved_to) {
                continue;
            }
            enqueued += process_local_file_change(
                state,
                &tracked_root,
                &child_rel,
                entry.path(),
                known_map.get(&child_rel),
                &mut pending_targets,
                &pending_moves,
            )?;
        }
    }

    // The deletion pass runs last, and against a view of the index with the moved paths
    // removed. `known` was snapshotted before pass three rewrote rows, so a file moved OUT
    // of a directory that vanished in the same batch would otherwise still match that
    // directory's prefix here — and be deleted remotely moments after being moved there.
    let known_after_moves: Vec<FileIndexRow> = if moved_from.is_empty() && dir_moved_from.is_empty()
    {
        known
    } else {
        known
            .into_iter()
            .filter(|row| !moved_from.contains(row.relative_path.as_str()))
            .filter(|row| !under_moved_dir(&row.relative_path, &dir_moved_from))
            .collect()
    };
    // DBSYNC-114 C2: what is about to become a remote delete may instead have been moved into
    // the excluded zone by a move the correlator could not pair (queued work, or bytes Dropbox
    // does not hold). Never a delete then: a move where it pairs exactly, otherwise untracked
    // and left to come back as a placeholder. Same rule, same function as the scan.
    let mut known_after_moves = known_after_moves;
    let mut postponed_batch = false;
    if !filter.is_inactive() && !vanished.is_empty() {
        let mut cand_files: Vec<String> = Vec::new();
        let mut cand_folders: Vec<String> = Vec::new();
        let all_folders = state.db.list_known_folders()?;
        for rel in &vanished {
            if moved_from.contains(rel.as_str())
                || under_moved_dir(rel, &dir_moved_from)
                || covered_by_active_job(rel, &pending_moves)
                || held_for_scan.contains(rel)
            {
                continue;
            }
            let prefix = format!("{rel}/");
            for k in &known_after_moves {
                let kp = &k.relative_path;
                if (kp == rel || kp.starts_with(&prefix))
                    && !kp.ends_with(".cloudsc")
                    && !is_ignored_local_path(kp)
                    && !covered_by_active_job(kp, &pending_moves)
                    && filter.file_synced(kp)
                    && !cand_files.contains(kp)
                {
                    cand_files.push(kp.clone());
                }
            }
            for f in &all_folders {
                if (f == rel || f.starts_with(&prefix))
                    && !filter.not_deletable(f)
                    && !covered_by_active_job(f, &pending_moves)
                    && !cand_folders.contains(f)
                {
                    cand_folders.push(f.clone());
                }
            }
        }
        let all_candidates = cand_files.clone();
        let fallback = excluded_zone_move_fallback(
            state,
            &filter,
            &tracked_root,
            &known_map,
            &cand_files,
            &cand_folders,
            &pending_targets,
        )?;
        enqueued += apply_excluded_zone_outcome(
            state,
            &fallback,
            &known_after_moves,
            &mut pending_targets,
            &mut cand_files,
            &mut cand_folders,
        )?;
        postponed_batch = fallback.postpone_all;
        // Whatever the rule took out of the candidates must not reach the deletion pass below.
        let dropped: HashSet<String> = all_candidates
            .into_iter()
            .filter(|c| !cand_files.contains(c))
            .collect();
        known_after_moves.retain(|row| !dropped.contains(&row.relative_path));
    }
    for rel in &vanished {
        if postponed_batch {
            break; // the next full scan re-derives these from the index rows that remain
        }
        if moved_from.contains(rel.as_str()) || under_moved_dir(rel, &dir_moved_from) {
            continue; // it did not vanish, it moved
        }
        if held_for_scan.contains(rel) {
            continue; // DBSYNC-111: left in `known_folders` for the scan to pair or delete
        }
        enqueued += enqueue_targeted_deletions(
            state,
            &tracked_root,
            rel,
            &known_after_moves,
            &pending_moves,
            &filter,
        )?;
    }

    Ok(enqueued)
}

/// Pair a vanished directory with an appeared directory when it is the same directory under
/// a new name (DBSYNC-99 slice 4).
///
/// **Detected by path arithmetic, not by hashing.** Every tracked descendant of the old
/// directory must turn up at the corresponding path under the new one — a `stat` per
/// descendant. That is what makes renaming a thousand-file folder cheap: hashing the
/// contents to discover they moved would cost as much as the re-upload being avoided.
///
/// The match must be **complete**. A directory whose contents only partly turn up is not a
/// rename that can be collapsed: falling back to per-file handling costs bandwidth, whereas
/// guessing costs data. An empty tracked directory is likewise not collapsed — there would
/// be nothing to distinguish a rename from an unrelated folder appearing in the same batch,
/// and a move buys nothing when there are no contents to carry.
fn correlate_directory_renames(
    state: &AppState,
    known: &[FileIndexRow],
    vanished: &[String],
    present_dirs: &[(String, PathBuf)],
    pending_targets: &HashSet<String>,
) -> AppResult<DirCorrelation> {
    if vanished.is_empty() || present_dirs.is_empty() {
        return Ok(DirCorrelation::default());
    }
    // DBSYNC-106: record which folders have ever held an indexed descendant, BEFORE the
    // correlator reads them and before pass three indexes this batch's files. A rename
    // destination's files are still filed under the SOURCE prefix at this point, so it is
    // correctly left unflagged; a folder in its own right was flagged on an earlier pass and
    // the flag is never cleared.
    state.db.mark_known_folders_owning_content()?;
    let known_folders = state.db.list_known_folders()?;
    let folders_owning_content = state.db.list_known_folders_owning_content()?;
    // DBSYNC-99: pairs Dropbox has already permanently refused. Proposing one again is not
    // merely wasteful — the pair suppresses the delete-plus-upload fallback below it, so a
    // refused folder rename that keeps being re-proposed never reaches Dropbox at all.
    let refused = state.db.list_refused_moves()?;

    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut claimed_new: HashSet<&str> = HashSet::new();

    for old in vanished {
        if !known_folders.iter().any(|f| f == old) {
            // `trace!`, not `debug!`: `vanished` is mostly files, so this fires on the
            // ordinary path and would drown the refusals that matter (DBSYNC-106).
            tracing::trace!(rel = %old, "not correlating a directory rename: not a tracked folder");
            continue;
        }
        let prefix = format!("{old}/");
        let descendants: Vec<(&str, i64, &str)> = known
            .iter()
            .filter(|row| row.relative_path.starts_with(&prefix))
            .filter(|row| {
                !row.relative_path.ends_with(".cloudsc")
                    && !is_ignored_local_path(&row.relative_path)
            })
            .map(|row| {
                (
                    row.relative_path.as_str(),
                    row.size_bytes,
                    row.hash.as_str(),
                )
            })
            .collect();
        if descendants.is_empty() {
            tracing::debug!(rel = %old, "not correlating a directory rename: no tracked descendants");
            continue;
        }

        // ---- Everything the FILE correlator refuses, refused here too. ----
        //
        // Four rounds of review found the same defect four times: a condition added to
        // `correlate_renames` and not to this function. The two are now deliberately
        // symmetrical, and anything added to one belongs in the other.

        // A row marked for rescan carries no content to compare against.
        if let Some((child, _, _)) = descendants
            .iter()
            .find(|(_, _, hash)| *hash == crate::storage::db::Db::HASH_NEEDS_RESCAN)
        {
            tracing::debug!(
                rel = %old, child = %child,
                "not correlating a directory rename: a descendant is marked for rescan"
            );
            continue;
        }
        // Queued work already names these paths, and a move reorders the world underneath
        // it. Without this, an upload of a child queued before the rename gets retargeted to
        // the new path, drains FIRST (jobs go by id), creates the destination on Dropbox, and
        // the folder move then fails `to/conflict` — which used to destroy the source.
        // Only the descendants are checked, and that is not an oversight. Testing `old`
        // itself as well was dead code: the correlator refuses a directory with no tracked
        // descendants, so a covered `old` always has at least one covered descendant and the
        // second clause fires first. It survived mutation for that reason — removed rather
        // than given a test it cannot fail.
        if descendants
            .iter()
            .any(|(child, _, _)| covered_by_active_job(child, pending_targets))
        {
            tracing::debug!(rel = %old, "not correlating a directory rename: queued work names it");
            continue;
        }

        for (new, new_absolute) in present_dirs {
            if claimed_new.contains(new.as_str()) || new == old {
                continue;
            }
            // A rename destination cannot be a folder that is A FOLDER IN ITS OWN RIGHT — a
            // different folder that happens to contain files with matching names. Measured:
            // without this, `d` and `e`, two real folders each with its own `README.md`, pair
            // as a rename; `d`'s deletion is suppressed by `under_moved_dir` so `d` is never
            // deleted on Dropbox, a bogus `move_v2` is enqueued, and `d`'s rows are orphaned.
            // Single-child folders are the common case. Guard 8 does not cover it: that guard
            // refuses when the destination already has a REMOTE row, and a folder created
            // locally and never uploaded has none.
            //
            // **Two questions, and both are needed** (DBSYNC-106):
            //
            // 1. `owns_content` — has this folder EVER held an indexed descendant? A stored
            //    fact, set by `mark_known_folders_owning_content` and never cleared.
            // 2. does it own index rows right now? Belt-and-braces, and the upgrade path:
            //    databases predating the column carry `owns_content = 0` for folders that do
            //    own content, until the first scan flags them.
            //
            // Asking only (2) was a defect this ticket introduced and review caught. A real
            // folder whose only child is deleted and later recreated has no rows for the
            // window before re-indexing, and in that window it was permitted as a rename
            // destination — reopening the bogus pairing above. Asking only `known_folders`
            // membership was the ORIGINAL defect, in the other direction: every directory
            // seen on disk gets a row, including a rename destination, so the pair could
            // never correlate again on any later tick.
            let new_prefix = format!("{new}/");
            let destination_owns_rows = known.iter().any(|row| {
                row.relative_path.starts_with(&new_prefix)
                    && !row.relative_path.ends_with(".cloudsc")
                    && !is_ignored_local_path(&row.relative_path)
            });
            let destination_is_its_own_folder =
                folders_owning_content.iter().any(|f| f == new) || destination_owns_rows;
            if destination_is_its_own_folder {
                tracing::debug!(
                    from = %old, to = %new,
                    "not correlating a directory rename: the destination is a folder in its own right"
                );
                continue;
            }
            // Dropbox has already refused exactly this pair, permanently. Proposing it again
            // costs a live `move_v2` per scan tick AND suppresses the ordinary
            // delete-plus-upload that would actually carry the rename across, because
            // `under_moved_dir` skips everything beneath a paired destination. Stepping
            // aside here is what lets the fallback run.
            if refused.contains(&(old.clone(), new.clone())) {
                tracing::debug!(from = %old, to = %new, "not correlating a directory rename: Dropbox already refused this move");
                continue;
            }
            // Every tracked descendant must turn up under the new name AND be the same
            // size. Matching on names alone paired unrelated folders. Size is already in
            // `FileIndexRow` and each child is being stat-ed here anyway, so this is the
            // same I/O — it just stops throwing away half of what the stat returned.
            // Hashing would be stronger and is still deliberately avoided: it would cost
            // what the re-upload being avoided costs.
            // `find` rather than `all`, so the refusal can name the offending child: one
            // child out of N refuses the whole rename, and which one is the whole question
            // when reading this back from a log (DBSYNC-106).
            let missing = descendants.iter().find(|(child, size_bytes, _)| {
                let tail = &child[prefix.len()..];
                match std::fs::symlink_metadata(new_absolute.join(tail)) {
                    Ok(m) => !(m.is_file() && m.len() == *size_bytes as u64),
                    Err(_) => true,
                }
            });
            if let Some((child, size_bytes, _)) = missing {
                tracing::debug!(
                    from = %old, to = %new, child = %child, expected_size = size_bytes,
                    "not correlating a directory rename: a descendant is missing under the destination or changed size"
                );
                continue;
            }
            // Dropbox must hold THESE BYTES for every descendant — content agreement, not
            // mere existence. Checking existence here while the file correlator checked
            // content was the same data-loss defect (C3) left half-fixed: Dropbox would
            // relocate the OLD contents of an edited file and nothing would ever notice,
            // because no code path compares `local_file_index.hash` against
            // `remote_file_index.content_hash`. The size guard above does not save it — an
            // in-place edit of the same length is exactly the shape that slips through.
            //
            // The destination must also be free in the remote index, for the same reason the
            // file correlator checks it: a path Dropbox holds but that was never downloaded
            // has a remote row and no local row, and the rewrite would collide with it.
            let mut unusable: Option<(&str, &str)> = None;
            for (child, _, hash) in &descendants {
                let tail = &child[prefix.len()..];
                let destination = format!("{new}/{tail}");
                let holds_our_bytes = matches!(
                    state.db.get_remote_file(child)?,
                    Some(remote) if remote.content_hash == *hash
                );
                if !holds_our_bytes {
                    unusable = Some((child, "Dropbox does not hold this child's current bytes"));
                    break;
                }
                if state.db.get_remote_file(&destination)?.is_some() {
                    unusable = Some((child, "the destination path already has a remote row"));
                    break;
                }
            }
            if let Some((child, why)) = unusable {
                tracing::debug!(
                    from = %old, to = %new, child = %child, reason = why,
                    "not correlating a directory rename: a descendant is not relocatable"
                );
                continue;
            }
            claimed_new.insert(new.as_str());
            pairs.push((old.clone(), new.clone()));
            break;
        }
    }

    // DBSYNC-111: folders that hold only `.cloudsc` placeholders have no tracked descendants
    // and were stepped over above. Their evidence is the sidecars inside the folder that
    // appeared. Outermost first, so `Old` is judged before `Old/Sub` and the inner folder
    // travels with it instead of being paired on its own.
    let mut placeholder_olds: Vec<&String> = vanished
        .iter()
        .filter(|old| known_folders.iter().any(|f| f == *old))
        .filter(|old| is_placeholder_only_folder(known, old))
        .collect();
    placeholder_olds.sort_by_key(|old| old.matches('/').count());
    let ctx = PairingContext {
        state,
        pending_targets,
        refused: &refused,
        folders_owning_content: &folders_owning_content,
        rows: known,
    };
    let mut held: Vec<&str> = Vec::new();
    let mut kept: Vec<String> = Vec::new();
    let mut postponed_destinations: HashSet<String> = HashSet::new();
    for old in placeholder_olds {
        if held.iter().any(|h| path_covered_by(old, h)) {
            continue;
        }
        match pair_placeholder_only_folder(
            &ctx,
            old,
            present_dirs,
            &claimed_new,
            &crate::cloudsc::sidecar_evidence,
        )? {
            PlaceholderPairing::Pair(new) => {
                if let Some((claimed, _)) = present_dirs.iter().find(|(n, _)| *n == new) {
                    claimed_new.insert(claimed.as_str());
                }
                tracing::info!(from = %old, to = %new, "placeholder-only folder renamed: its sidecars all point into the old folder");
                pairs.push((old.clone(), new));
            }
            PlaceholderPairing::Keep => kept.push(old.clone()),
            PlaceholderPairing::Postpone(destination) => {
                postponed_destinations.extend(destination);
            }
            // Nothing says it was renamed. The watcher still does not delete it: it cannot tell
            // this from an empty folder, and the scan (which sees the whole disk) decides.
            // An inner folder may still pair on its own, so it is not held.
            PlaceholderPairing::NoEvidence => continue,
        }
        held.push(old.as_str());
    }
    Ok(DirCorrelation {
        moves: pairs,
        kept,
        postponed_destinations,
    })
}

/// What [`correlate_directory_renames`] decided.
#[derive(Default)]
struct DirCorrelation {
    /// `(old, new)` folder pairs: one remote `move` each.
    moves: Vec<(String, String)>,
    /// Vanished placeholder-only folders a sidecar points into but that cannot be moved (the
    /// sidecars disagree, the destination is refused or occupied, Dropbox refused the pair):
    /// untracked, and NEVER deleted on Dropbox.
    kept: Vec<String>,
    /// Destinations of a pair postponed behind queued work: not registered in `known_folders`
    /// yet, so the scan still sees them as new and can pair them once the work has drained.
    postponed_destinations: HashSet<String>,
}

/// A known folder with no tracked file at or beneath it, other than `.cloudsc` placeholders
/// (DBSYNC-111). After it has vanished from disk an empty folder looks the same, so callers
/// treat both alike. Always false on Windows, which has no `.cloudsc` sidecars: there the
/// existing behaviour is unchanged.
fn is_placeholder_only_folder(known: &[FileIndexRow], folder: &str) -> bool {
    if cfg!(windows) {
        return false;
    }
    let prefix = format!("{folder}/");
    !known.iter().any(|row| {
        row.relative_path == folder
            || (row.relative_path.starts_with(&prefix)
                && !row.relative_path.ends_with(".cloudsc")
                && !is_ignored_local_path(&row.relative_path))
    })
}

/// A directory holding no real file, at any depth: only `.cloudsc` sidecars, ignored names and
/// subfolders. Always false on Windows (no sidecars there; registration is unchanged).
fn dir_holds_only_placeholders(dir: &Path) -> bool {
    if cfg!(windows) {
        return false;
    }
    !WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .any(|e| {
            e.file_type().is_file()
                && !e.file_name().to_string_lossy().ends_with(".cloudsc")
                && !is_ignored_local_path(&e.file_name().to_string_lossy())
        })
}

/// What the sidecars say about one vanished placeholder-only folder.
enum PlaceholderPairing {
    /// Every sidecar of this appeared folder points at the old one: move old to it.
    Pair(String),
    /// A sidecar points into the old folder but it cannot be moved: untrack, never delete.
    Keep,
    /// Queued work names either folder: neither move nor delete this pass. Carries the
    /// destination, if one was found.
    Postpone(Option<String>),
    /// No sidecar points into the old folder.
    NoEvidence,
}

/// Inputs shared by every pairing decision of one pass.
struct PairingContext<'a> {
    state: &'a AppState,
    /// Every active job's paths (all job types, both ends).
    pending_targets: &'a HashSet<String>,
    refused: &'a HashSet<(String, String)>,
    folders_owning_content: &'a [String],
    /// Local index rows, for "does the destination own tracked files".
    rows: &'a [FileIndexRow],
}

/// Decide what became of the vanished placeholder-only folder `old`, given the folders that
/// appeared (`candidates`). One function for the watcher and the scan, so the refusals cannot
/// drift apart (four review rounds found exactly that between the file and folder correlators).
///
/// **Once any sidecar points into `old`, `old` is never deleted on Dropbox.** Every outcome
/// other than a move is `Keep` (untrack, leave Dropbox alone: the sidecars still hydrate from
/// the old remote path) or a postponement.
fn pair_placeholder_only_folder(
    ctx: &PairingContext<'_>,
    old: &str,
    candidates: &[(String, PathBuf)],
    claimed_new: &HashSet<&str>,
    evidence: &dyn Fn(&Path, &str) -> crate::cloudsc::SidecarEvidence,
) -> AppResult<PlaceholderPairing> {
    // Dropbox already refused a move out of this folder. The pair is recorded, not the
    // sidecars, so this is decided without looking at the destination. (A folder move Dropbox
    // refuses is normally followed by delete-plus-upload; for placeholders the upload carries
    // nothing, so that delete would be the loss.)
    if ctx.refused.iter().any(|(from, _)| from == old) {
        tracing::debug!(from = %old, "placeholder-only folder: Dropbox already refused its move; untracking, not deleting");
        return Ok(PlaceholderPairing::Keep);
    }
    let old_remote = format!("/{old}");
    let mut mismatch = false;
    for (new, new_abs) in candidates {
        if new == old
            || path_covered_by(new, old)
            || claimed_new.iter().any(|c| path_covered_by(new, c))
        {
            continue;
        }
        match evidence(new_abs, &old_remote) {
            crate::cloudsc::SidecarEvidence::None => continue,
            crate::cloudsc::SidecarEvidence::Mismatch => {
                mismatch = true;
                continue;
            }
            crate::cloudsc::SidecarEvidence::AllPointInto(_) => {}
        }
        // Queued work names either end: a move reorders the world underneath it.
        if folder_busy_with_active_job(old, ctx.pending_targets)
            || folder_busy_with_active_job(new, ctx.pending_targets)
        {
            tracing::debug!(from = %old, to = %new, "placeholder-only folder: queued work names it; postponed");
            return Ok(PlaceholderPairing::Postpone(Some(new.clone())));
        }
        // The destination is a folder in its own right, or Dropbox already holds something
        // there: moving would collide with it.
        let new_prefix = format!("{new}/");
        let owns_rows = ctx.rows.iter().any(|row| {
            row.relative_path.starts_with(&new_prefix)
                && !row.relative_path.ends_with(".cloudsc")
                && !is_ignored_local_path(&row.relative_path)
        });
        if owns_rows || ctx.folders_owning_content.iter().any(|f| f == new) {
            tracing::debug!(from = %old, to = %new, "placeholder-only folder: the destination is a folder in its own right; untracking, not deleting");
            return Ok(PlaceholderPairing::Keep);
        }
        if !ctx.state.db.list_remote_files_under(new)?.is_empty() {
            tracing::debug!(from = %old, to = %new, "placeholder-only folder: the destination already has remote rows; untracking, not deleting");
            return Ok(PlaceholderPairing::Keep);
        }
        return Ok(PlaceholderPairing::Pair(new.clone()));
    }
    if mismatch {
        tracing::debug!(from = %old, "placeholder-only folder: the sidecars of an appeared folder disagree; untracking, not deleting");
        return Ok(PlaceholderPairing::Keep);
    }
    Ok(PlaceholderPairing::NoEvidence)
}

/// Pair paths that vanished with paths that appeared, when they are the same item under a
/// new name (DBSYNC-99).
///
/// **Correlation is by content hash, not by Dropbox's identifier.** The path that appeared
/// is a local file that has never been uploaded under that name, so it has no Dropbox id
/// to match on. What *is* available is the hash the index already recorded for the
/// vanished path and the hash of the file now on disk — and equality of those two is what
/// a rename means. The identifier is what makes the remote operation a move.
///
/// Ambiguity is not a hazard. If several vanished paths share a hash with several appeared
/// paths then the files are byte-identical, so every pairing produces the same final remote
/// state; pairs are simply taken in order.
///
/// Directories are out of scope here, deliberately. A renamed directory's *children* are
/// not in the batch — the watcher reports the directory, not its contents — so a directory
/// rename still falls through to the old delete-and-re-upload path. Collapsing that into a
/// single move is DBSYNC-99 slice 4.
fn correlate_renames(
    state: &AppState,
    known_map: &HashMap<String, FileIndexRow>,
    vanished: &[String],
    present_files: &[(String, PathBuf)],
    pending_targets: &HashSet<String>,
) -> AppResult<Vec<(String, String)>> {
    // A batch with nothing gone, or nothing new, cannot contain a rename — and this is the
    // overwhelmingly common case, so it costs nothing to leave it untouched. In particular
    // no file is hashed here that was not going to be hashed anyway.
    if vanished.is_empty() || present_files.is_empty() {
        return Ok(Vec::new());
    }
    // Pairs Dropbox has already permanently refused — read here for the same reason
    // `correlate_directory_renames` reads it: a re-proposed pair suppresses the fallback that
    // would actually carry the rename across.
    let refused = state.db.list_refused_moves()?;

    let mut by_hash: HashMap<&str, Vec<&str>> = HashMap::new();
    for rel in vanished {
        let Some(row) = known_map.get(rel) else {
            continue; // never tracked: nothing to move
        };
        // A row marked for rescan (DBSYNC-56 stores an empty hash) carries no content to
        // match on. Matching every such row against each other would pair unrelated files.
        if row.hash == crate::storage::db::Db::HASH_NEEDS_RESCAN {
            continue;
        }
        // Dropbox must hold THESE BYTES, not merely a file at this path.
        //
        // Asking only whether a `remote_file_index` row exists was a data-loss defect, and
        // a regression against the behaviour this ticket replaced. `process_local_file_change`
        // writes the local row at enqueue time, so between an edit and a successful upload
        // the local hash runs ahead of the remote one; if that upload reaches `failed` it
        // leaves `active_job_paths` and the `pending_targets` guard below stops firing.
        // Dropbox would then move the OLD content to the new path, after which the local
        // scan sees disk == index and the remote sweep sees server == remote-index, so
        // nothing ever notices the edit was lost. The delete-plus-upload this replaced was
        // wasteful, but it preserved those bytes.
        match state.db.get_remote_file(rel)? {
            Some(remote) if remote.content_hash == row.hash => {}
            _ => continue,
        }
        // Queued work already names this path, and a move reorders the world underneath
        // it: `move_index_row` retargets that job to the new name, and if it drains before
        // the move does, Dropbox rejects the move for a destination that is now occupied
        // and the copy under the OLD name is left behind. Renaming is an optimisation;
        // correctness is not, so give up the optimisation whenever the two could race.
        if covered_by_active_job(rel, pending_targets) {
            tracing::debug!(
                rel,
                "not correlating a rename: the old path still has queued work"
            );
            continue;
        }
        by_hash.entry(row.hash.as_str()).or_default().push(rel);
    }
    if by_hash.is_empty() {
        return Ok(Vec::new());
    }

    let mut pairs: Vec<(String, String)> = Vec::new();
    for (rel, absolute) in present_files {
        if known_map.contains_key(rel) {
            continue; // already tracked under this very name, so it did not move here
        }
        // The destination must be free in BOTH indexes. Checking only the local one let a
        // path that Dropbox holds but which has not been downloaded yet — a remote row with
        // no local row — through to `move_index_row`, whose bare UPDATE then hit a UNIQUE
        // violation on `remote_file_index`. The transaction rolled back correctly, but the
        // error propagated out of `process_changed_paths` and discarded EVERY other path in
        // the batch: deletes, uploads, folder discovery. Refusing the pair here keeps the
        // bare UPDATE free to fail loudly on a genuine surprise.
        if state.db.get_remote_file(rel)?.is_some() {
            continue;
        }
        // Never hash a Windows dehydrated placeholder — opening it triggers a download
        // (DBSYNC-59). It is cloud-only content, not a rename destination.
        if crate::path_util::is_dehydrated_placeholder(absolute) {
            continue;
        }
        let Ok((hash, _, _)) = hash_file(absolute) else {
            continue; // unreadable right now; the next event or scan reconciles it
        };
        let Some(candidates) = by_hash.get_mut(hash.as_str()) else {
            continue;
        };
        // Pick the last candidate Dropbox has NOT already refused for this destination.
        //
        // Re-proposing a refused pair costs a live `move_v2` per scan tick and — worse — the
        // pair suppresses the ordinary delete-plus-upload that would carry the rename across,
        // because `moved_from` and `moved_to` skip both halves in the passes below.
        //
        // Searching rather than inspecting only the last one. An earlier version peeked at
        // `candidates.last()` and gave up on the whole destination if that one was refused,
        // so with two sources sharing a content hash and only one pair ever refused, the
        // OTHER — a perfectly good pair nobody has refused — was abandoned and both sources
        // were deleted and the destination re-uploaded in full. `correlate_directory_renames`
        // keeps looking, and the two correlators are deliberately symmetrical.
        //
        // `remove(idx)` rather than `pop`: the candidate is consumed only when it pairs, so a
        // source refused for THIS destination stays available for a different one.
        let Some(idx) = candidates
            .iter()
            .rposition(|old| !refused.contains(&((*old).to_string(), rel.clone())))
        else {
            tracing::debug!(to = %rel, "not correlating a rename: every candidate source has been refused for this destination");
            continue;
        };
        let old = candidates.remove(idx);
        pairs.push((old.to_string(), rel.clone()));
    }
    Ok(pairs)
}

/// Enqueue remote deletions for an explicitly-absent path: the file itself (if
/// tracked), every tracked descendant under a removed directory prefix, and any
/// matching `known_folders` rows. Every delete goes through the DBSYNC-45
/// dehydration guard in the per-item helpers.
fn enqueue_targeted_deletions(
    state: &AppState,
    tracked_root: &Path,
    rel: &str,
    known: &[FileIndexRow],
    pending_moves: &HashSet<String>,
    filter: &PrefixFilter,
) -> AppResult<usize> {
    let mut enqueued = 0usize;

    // A path a queued MOVE names is not a deletion, however absent it looks.
    //
    // Only a move. An earlier version held a deletion back for any job in flight, and the
    // excess did not defer deletions — it lost them. The materialization sweep plants a
    // `.cloudsc` sidecar for any remote child whose local counterpart is absent, consulting
    // no index; `process_local_file_deletion` then drops a delete whose path has a
    // placeholder, and removes the index row that remembers it. The file stayed on Dropbox
    // forever and no scan ever asked again. Reproduced from an ordinary sequence: edit a
    // file, rename it before the upload drains.
    //
    // This function was the one place with NO protection at all. The deletion pass filters
    // against the moves correlated in THIS batch, so a move queued by an earlier batch was
    // invisible here — and the watcher will happily report the old path absent in a later
    // batch. The result was a recursive `delete_v2` of the folder the user had just renamed,
    // propagated to every other device, plus the loss of every descendant's identity.
    if covered_by_active_job(rel, pending_moves) {
        tracing::debug!(
            rel,
            "not a deletion: a queued move is about to relocate this path"
        );
        return Ok(0);
    }

    let prefix = format!("{rel}/");

    // The path itself, if it was a tracked file.
    // DBSYNC-114 H2: each of the three sets below drops what is outside the synced zone, so
    // an excluded subtree under (or an ancestor above) a vanished folder is never deleted.
    if filter.file_synced(rel) && known.iter().any(|k| k.relative_path == rel) {
        enqueued += process_local_file_deletion(state, filter, tracked_root, rel)?;
    }

    // Tracked descendants of a removed directory prefix.
    for prev in known {
        if prev.relative_path == rel {
            continue; // already handled above
        }
        if prev.relative_path.starts_with(&prefix)
            && !prev.relative_path.ends_with(".cloudsc")
            && !is_ignored_local_path(&prev.relative_path)
            && !covered_by_active_job(&prev.relative_path, pending_moves)
            && filter.file_synced(&prev.relative_path)
        {
            enqueued +=
                process_local_file_deletion(state, filter, tracked_root, &prev.relative_path)?;
        }
    }

    // Matching known-folder rows (the removed dir itself + any sub-folders).
    for folder_rel in state.db.list_known_folders()? {
        if covered_by_active_job(&folder_rel, pending_moves) {
            continue;
        }
        if (folder_rel == rel || folder_rel.starts_with(&prefix))
            && !filter.not_deletable(&folder_rel)
        {
            enqueued += process_known_folder_deletion(state, filter, tracked_root, &folder_rel)?;
        }
    }

    Ok(enqueued)
}

/// Mass-deletion circuit breaker thresholds (DBSYNC-64). A single scan pass that
/// would propagate at least `MASS_DELETE_ABSOLUTE` deletions, OR at least
/// `MASS_DELETE_FRACTION_PERCENT`% of the tracked set (guarded by a small floor so a
/// tiny repo isn't over-eager), is treated as a likely bug / CfAPI eviction / drive
/// hiccup rather than an intentional bulk delete — and is BLOCKED pending an explicit
/// user override. No sync client should ever nuke hundreds of files (local OR remote)
/// from a single reconcile without a sanity check.
const MASS_DELETE_ABSOLUTE: usize = 200;
const MASS_DELETE_FRACTION_FLOOR: usize = 25;
const MASS_DELETE_FRACTION_PERCENT: usize = 10;

/// One-shot app_config flag the user sets (via `confirm_pending_deletions`) to let
/// the next mass deletion through. Intentionally SHARED across both directions
/// (known trade-off: confirming one also authorizes the other's next pass) rather
/// than split per-direction — the local scan and remote sweep run back-to-back in
/// the same tick, and splitting this one would just mean confirming twice.
const MASS_DELETE_OVERRIDE_KEY: &str = "mass_delete_override_once";

/// Durable app_config flag holding the "sync paused: mass deletion blocked" message
/// for a LOCAL-SCAN-tripped breaker (DBSYNC-64: `scan_local_changes_internal`).
/// Persisted (not a transient engine field) so `refresh_queue_depth_internal` keeps
/// surfacing it every tick until the block clears. Empty string = not paused.
///
/// Split from the remote-sweep key (CTO fix) because the local scan and the remote
/// sweep both run within one `scan_local_changes_internal` call — a single shared
/// key meant a benign remote sweep's `clear_mass_delete_blocked` would silently
/// erase the local scan's still-active pause message from moments earlier.
const MASS_DELETE_BLOCKED_SCAN_KEY: &str = "mass_delete_blocked_scan";

/// Same as `MASS_DELETE_BLOCKED_SCAN_KEY`, but for the REMOTE-SWEEP direction:
/// `remote_index.rs`'s full sweep (`refresh_remote_index_and_enqueue_downloads_internal`)
/// and `seed_remote_delta_cursor` (reached via the cursor-reset path with a full
/// local index still intact).
const MASS_DELETE_BLOCKED_REMOTE_KEY: &str = "mass_delete_blocked_remote";

/// Same again for deletions made in Finder through the File Provider domain (DBSYNC-95), which can be
/// confirmed or refused: refused, the system restores the files.
const MASS_DELETE_BLOCKED_FINDER_KEY: &str = "mass_delete_blocked_finder";

/// The user's answer to the Finder deletions held by the breaker (DBSYNC-95): `confirm` or `restore`.
/// One key, so the last click wins. Separate from the sync folder's override so a confirmation meant for
/// one cannot release the other.
const MASS_DELETE_ANSWER_FINDER_KEY: &str = "mass_delete_answer_finder";

/// The user's answer to the question the banner showed them: `finder` says which. The banner shows one
/// question, the sync folder's before Finder's (`refresh_queue_depth_internal`), and an answer counts only
/// if that question is still the one on screen, so a click cannot answer a question that appeared while
/// the confirmation dialog was open, nor a burst not yet asked about. Measured live: a refusal left over
/// from an earlier question restored a new 50-file selection the moment it was held, and a stray
/// confirmation set the sync folder's override with nothing held there.
pub(crate) fn answer_mass_deletion(state: &AppState, confirm: bool, finder: bool) -> AppResult<()> {
    if finder {
        if finder_question_on_screen(state)? {
            let answer = if confirm { "confirm" } else { "restore" };
            state
                .db
                .set_app_config(MASS_DELETE_ANSWER_FINDER_KEY, answer)?;
        }
    } else if confirm && sync_folder_deletions_held(state)? {
        state.db.set_app_config(MASS_DELETE_OVERRIDE_KEY, "1")?;
    }
    Ok(())
}

/// The user's answer to the Finder question, consumed: `Some(true)` to delete, `Some(false)` to restore.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn take_finder_answer(state: &AppState) -> AppResult<Option<bool>> {
    let answer = match state
        .db
        .get_app_config(MASS_DELETE_ANSWER_FINDER_KEY)?
        .as_deref()
    {
        Some("confirm") => Some(true),
        Some("restore") => Some(false),
        _ => None,
    };
    if answer.is_some() {
        state.db.delete_app_config(MASS_DELETE_ANSWER_FINDER_KEY)?;
    }
    Ok(answer)
}

/// Drops any Finder answer recorded before the question about to be asked.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn forget_finder_answers(state: &AppState) -> AppResult<()> {
    state.db.delete_app_config(MASS_DELETE_ANSWER_FINDER_KEY)
}

/// At startup: the breaker's Finder burst lives in memory, so a question left on screen by the last run
/// has nobody waiting for its answer. The system sends those deletes again, and they are asked about
/// afresh.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn reset_finder_question(state: &AppState) -> AppResult<()> {
    forget_finder_answers(state)?;
    // The two flags of an earlier build.
    state.db.delete_app_config("mass_delete_reject_once")?;
    state
        .db
        .delete_app_config("mass_delete_confirm_finder_once")?;
    clear_mass_delete_blocked(state, MassDeleteSource::Finder);
    Ok(())
}

/// Which direction tripped the mass-deletion circuit breaker (DBSYNC-64), so
/// `block_mass_deletion`/`clear_mass_delete_blocked` write/clear the right durable
/// flag instead of a single shared one both directions could clobber.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MassDeleteSource {
    /// `scan_local_changes_internal`'s local→remote deletion detection.
    LocalScan,
    /// `remote_index.rs`'s remote→local sweep (full snapshot + cursor reseed).
    RemoteSweep,
    /// Deletions made in Finder through the File Provider domain (DBSYNC-95).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Finder,
}

impl MassDeleteSource {
    fn blocked_key(self) -> &'static str {
        match self {
            MassDeleteSource::LocalScan => MASS_DELETE_BLOCKED_SCAN_KEY,
            MassDeleteSource::RemoteSweep => MASS_DELETE_BLOCKED_REMOTE_KEY,
            MassDeleteSource::Finder => MASS_DELETE_BLOCKED_FINDER_KEY,
        }
    }

    fn label(self) -> &'static str {
        match self {
            MassDeleteSource::LocalScan => "local scan",
            MassDeleteSource::RemoteSweep => "remote sweep",
            MassDeleteSource::Finder => "Finder",
        }
    }
}

/// True if this many deletion candidates out of `tracked` tracked entries looks like
/// a catastrophe rather than an intentional bulk delete.
pub(crate) fn is_mass_deletion(candidates: usize, tracked: usize) -> bool {
    if candidates >= MASS_DELETE_ABSOLUTE {
        return true;
    }
    candidates >= MASS_DELETE_FRACTION_FLOOR
        && candidates.saturating_mul(100) >= tracked.saturating_mul(MASS_DELETE_FRACTION_PERCENT)
}

/// Returns true (and CONSUMES the one-shot flag) if the user has explicitly
/// authorized the next mass deletion to proceed.
///
/// `pub(crate)`: shared with the remote sweep (`remote_index.rs`, DBSYNC-64
/// remote→local extension) so both directions consume the same one-shot flag
/// instead of each keeping their own.
pub(crate) fn consume_mass_delete_override(state: &AppState) -> AppResult<bool> {
    if state
        .db
        .get_app_config(MASS_DELETE_OVERRIDE_KEY)?
        .as_deref()
        == Some("1")
    {
        state.db.set_app_config(MASS_DELETE_OVERRIDE_KEY, "0")?;
        tracing::warn!("mass-deletion override consumed: allowing this deletion batch");
        return Ok(true);
    }
    Ok(false)
}

/// Block a suspicious mass deletion: propagate NONE of it, log loudly, notify, and
/// persist a DURABLE "sync paused" flag so the UI keeps showing it every tick until
/// the block clears (DBSYNC-64).
///
/// `pub(crate)`: shared with the remote sweep (`remote_index.rs`) — `source`
/// selects which direction's durable pause flag gets written so the two
/// directions can't clobber each other's message.
pub(crate) fn block_mass_deletion(
    state: &AppState,
    candidates: usize,
    tracked: usize,
    source: MassDeleteSource,
) {
    let msg = mass_deletion_message(candidates, tracked, source);
    tracing::error!(
        candidates,
        tracked,
        source = source.label(),
        "MASS-DELETION BLOCKED by circuit breaker; no deletions propagated (DBSYNC-64)"
    );
    // Durable so `refresh_queue_depth_internal` re-surfaces it instead of clearing it.
    if let Err(e) = state.db.set_app_config(source.blocked_key(), &msg) {
        tracing::error!(error = %e, "failed to persist mass-deletion pause flag");
    }
    if let Ok(mut engine) = state.sync_engine.lock() {
        engine.set_last_error(msg.clone());
    }
    crate::sharing::notify("DropboxSync - sync paused", &msg);
}

/// What the banner says. A Finder deletion is the user's own act, so it is described as one, not as a
/// suspected bug.
fn mass_deletion_message(candidates: usize, tracked: usize, source: MassDeleteSource) -> String {
    match source {
        MassDeleteSource::Finder => format!(
            "You are deleting files in Finder: {candidates} of {tracked} so far, and the rest of the \
             selection waits with them. Confirm to delete them from Dropbox, or restore them."
        ),
        _ => format!(
            "Sync paused: {candidates} deletions in one pass ({tracked} tracked, {}) look like a \
             bug or missing files, not an intentional delete — nothing was deleted. Review, then \
             confirm to proceed.",
            source.label()
        ),
    }
}

/// Rewrites the banner of a held Finder deletion as more of the selection arrives. No notification:
/// the user was told once.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn recount_finder_deletion(state: &AppState, candidates: usize, tracked: usize) {
    if !finder_deletions_held(state).unwrap_or(false) {
        return;
    }
    let msg = mass_deletion_message(candidates, tracked, MassDeleteSource::Finder);
    if let Err(e) = state
        .db
        .set_app_config(MASS_DELETE_BLOCKED_FINDER_KEY, &msg)
    {
        tracing::warn!(error = %e, "failed to update the mass-deletion banner");
    }
    if let Ok(mut engine) = state.sync_engine.lock() {
        engine.set_last_error(msg);
    }
}

/// Clear the durable mass-deletion pause flag for `source` — that direction's
/// situation resolved (no mass deletion this pass, or the user overrode it), so
/// sync is no longer paused ON THAT ACCOUNT. The other direction's flag (if set)
/// is left untouched — it's the other direction's job to clear its own.
///
/// `pub(crate)`: shared with the remote sweep (`remote_index.rs`).
pub(crate) fn clear_mass_delete_blocked(state: &AppState, source: MassDeleteSource) {
    let key = source.blocked_key();
    if state
        .db
        .get_app_config(key)
        .ok()
        .flatten()
        .is_some_and(|s| !s.is_empty())
    {
        let _ = state.db.set_app_config(key, "");
    }
}

/// True while EITHER direction's durable mass-deletion pause flag is set
/// (DBSYNC-64), i.e. sync is currently paused pending `confirm_pending_deletions`.
/// Shared by `refresh_queue_depth_internal`'s message surfacing and by
/// `get_sync_dashboard`'s `massDeletePaused` flag, so the frontend can show a
/// "review & confirm deletions" button without re-deriving the two key names.
pub(crate) fn mass_delete_pause_active(state: &AppState) -> AppResult<bool> {
    Ok(sync_folder_deletions_held(state)? || finder_deletions_held(state)?)
}

/// Whether the question on the banner has been answered, and the answer waits to be taken: by the next
/// delete Finder sends, or the next scan or sweep (DBSYNC-127). A question asked more than `patience` ago
/// has nobody waiting for it, so the banner would ask again and again until then.
pub(crate) fn mass_delete_answer_pending(state: &AppState) -> AppResult<bool> {
    if sync_folder_deletions_held(state)? {
        return Ok(state
            .db
            .get_app_config(MASS_DELETE_OVERRIDE_KEY)?
            .as_deref()
            == Some("1"));
    }
    Ok(finder_deletions_held(state)?
        && state
            .db
            .get_app_config(MASS_DELETE_ANSWER_FINDER_KEY)?
            .is_some_and(|a| !a.is_empty()))
}

/// Whether the banner shows the Finder question, which is the one that can also be refused: the sync
/// folder's question comes first when both are held.
pub(crate) fn finder_question_on_screen(state: &AppState) -> AppResult<bool> {
    Ok(finder_deletions_held(state)? && !sync_folder_deletions_held(state)?)
}

/// Drops what the sync folder's breaker held, for a build without that pipeline (DBSYNC-98). Nothing
/// else clears it there, since the scan and the sweep that would are off, and a question left held would
/// keep the Finder one off screen for good (CTO review of #240).
/// Every key is tried even when one fails; the first error is returned.
pub(crate) fn forget_sync_folder_breaker(db: &crate::storage::db::Db) -> AppResult<()> {
    let mut first = Ok(());
    for key in [
        MASS_DELETE_BLOCKED_SCAN_KEY,
        MASS_DELETE_BLOCKED_REMOTE_KEY,
        MASS_DELETE_OVERRIDE_KEY,
    ] {
        if let Err(e) = db.delete_app_config(key) {
            if first.is_ok() {
                first = Err(e);
            }
        }
    }
    first
}

/// Whether the sync folder's scan or the remote sweep holds deletions.
fn sync_folder_deletions_held(state: &AppState) -> AppResult<bool> {
    let scan_paused = state
        .db
        .get_app_config(MASS_DELETE_BLOCKED_SCAN_KEY)?
        .is_some_and(|s| !s.is_empty());
    let remote_paused = state
        .db
        .get_app_config(MASS_DELETE_BLOCKED_REMOTE_KEY)?
        .is_some_and(|s| !s.is_empty());
    Ok(scan_paused || remote_paused)
}

/// Whether Finder deletions are held by the breaker: those, and only those, can also be refused.
pub(crate) fn finder_deletions_held(state: &AppState) -> AppResult<bool> {
    Ok(state
        .db
        .get_app_config(MASS_DELETE_BLOCKED_FINDER_KEY)?
        .is_some_and(|s| !s.is_empty()))
}

/// The LOCAL half of a scan: walk the sync folder, decide what changed, and enqueue
/// uploads and deletions. Returns how many jobs it enqueued.
///
/// Split out of [`scan_local_changes_internal`] because that function does two jobs and
/// only the second needs credentials (DBSYNC-81). Keeping them apart lets the local
/// decisions be exercised without an access token — which is what a test of the
/// mass-deletion guard actually wants.
pub(crate) fn scan_local_changes_only(state: &AppState) -> AppResult<usize> {
    // DBSYNC-98: the sync-folder pipeline does not run on macOS (`platform`).
    if !crate::platform::sidecar_pipeline() {
        return Ok(0);
    }
    let folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;
    // Same housekeeping as the watcher's pass: a refusal only matters while its source folder
    // is still tracked (DBSYNC-99), and a scan with no watcher batch would never forget one.
    if let Err(e) = state.db.prune_stale_refused_moves() {
        tracing::warn!(error = %e, "could not prune stale refused moves");
    }
    let known = state.db.list_local_files()?;
    // DBSYNC-31: indexed active-job query instead of scanning list_recent_jobs(200).
    let pending_targets: HashSet<String> = state.db.active_job_paths()?;
    let pending_moves: HashSet<String> = state.db.active_move_paths()?;

    let tracked_root = PathBuf::from(&folder);

    // Safety guard against catastrophic mass-deletion: if the sync folder is
    // missing or inaccessible (unmounted drive, transient FS error, wrong path),
    // WalkDir yields nothing and every known file/folder would look "deleted",
    // enqueuing recursive remote deletes. Bail out instead of propagating that.
    if !tracked_root.is_dir() {
        return Ok(0);
    }

    let known_map: HashMap<String, FileIndexRow> = known
        .iter()
        .map(|f| (to_canonical_form(&f.relative_path), f.clone()))
        .collect();

    let mut pending_targets = pending_targets;
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut enqueued_jobs = 0usize;
    // If any directory can't be read mid-walk (permission denied, AV/network
    // hiccup, root momentarily unlistable), its entries never enter
    // `seen_paths`/`seen_dirs` and would be mistaken for deletions — triggering
    // recursive remote `delete_v2`. Track that and skip deletion detection when
    // the walk was incomplete; uploads/downloads still proceed safely.
    let mut walk_had_error = false;
    // DBSYNC-114: folded once for the whole pass (both walks and the deletion sets).
    let filter = PrefixFilter::load_for_deletion_pass(&state.db)?;

    let mut walker = WalkDir::new(&tracked_root).into_iter();
    while let Some(entry) = walker.next() {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                walk_had_error = true;
                continue;
            }
        };
        if entry.file_type().is_dir() {
            // An excluded subtree is not walked at all. An ancestor of an include is
            // traversed, since the included folder lives below it.
            if entry.depth() > 0
                && filter.scope(&key_from_disk(&tracked_root, entry.path())?) == PathScope::Excluded
            {
                walker.skip_current_dir();
            }
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let absolute = entry.path().to_path_buf();
        let relative = key_from_disk(&tracked_root, &absolute)?;

        if relative.ends_with(".cloudsc") {
            continue;
        }
        if is_ignored_local_path(&relative) {
            continue;
        }
        // DBSYNC-114 E: a file outside the synced zone is neither uploaded nor, being absent
        // from `seen_paths`, kept alive by this walk; the deletion sets below drop it too.
        // A file directly inside an Ancestor folder reports Excluded by the predicate.
        if !filter.file_synced(&relative) {
            continue;
        }

        seen_paths.insert(relative.clone());

        enqueued_jobs += process_local_file_change(
            state,
            &tracked_root,
            &relative,
            &absolute,
            known_map.get(&relative),
            &mut pending_targets,
            &pending_moves,
        )?;
    }

    // Track real (materialized) directories so a folder deletion — which has no
    // file content to diff — can still be detected: any previously-known folder
    // that is no longer present on disk must have been deleted locally, so its
    // remote counterpart needs to be deleted too (delete_v2 is recursive).
    let mut seen_dirs: HashSet<String> = HashSet::new();
    // DBSYNC-111: read BEFORE the walk below. The walk registers every folder it sees, the
    // rename destination included, so read afterwards this list could never say which
    // folders just appeared and no vanished placeholder-only folder could be paired.
    let known_folders_before: HashSet<String> = state
        .db
        .list_known_folders()?
        .into_iter()
        .map(|f| to_canonical_form(&f))
        .collect();
    let mut new_dirs: Vec<(String, PathBuf)> = Vec::new();
    let mut walker = WalkDir::new(&tracked_root).into_iter();
    while let Some(entry) = walker.next() {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                walk_had_error = true;
                continue;
            }
        };
        if !entry.file_type().is_dir() {
            continue;
        }
        let absolute = entry.path().to_path_buf();
        let relative = key_from_disk(&tracked_root, &absolute)?;

        if relative.is_empty() {
            continue; // skip the sync root itself
        }
        if is_ignored_local_path(&relative) {
            continue;
        }
        // DBSYNC-114: an excluded dir is never recorded in `known_folders` (and its subtree
        // is not walked); an ancestor of an include is traversed but not recorded either,
        // so no later pass can mistake its absence for a folder deletion.
        match filter.scope(&relative) {
            PathScope::Synced => {}
            PathScope::Ancestor => continue,
            PathScope::Excluded => {
                walker.skip_current_dir();
                continue;
            }
        }

        seen_dirs.insert(relative.clone());
        if !known_folders_before.contains(&to_canonical_form(&relative)) {
            new_dirs.push((relative.clone(), absolute.clone()));
        }
        state.db.upsert_known_folder(&relative)?;
    }

    // ── Deletion propagation + mass-deletion circuit breaker (DBSYNC-64) ────────
    // Only propagate deletions when BOTH walks were fully readable — a partial walk
    // must never be treated as a batch of deletions. Collect the FILE and FOLDER
    // deletion candidates FIRST (don't enqueue yet); if a single pass would delete a
    // suspicious number of them, a bug / CfAPI eviction / drive hiccup likely made
    // real files look absent — block the whole batch (nothing enqueued), alert, and
    // require an explicit user override, instead of nuking the user's Dropbox.
    //
    // Ignored/temp-named folders are excluded: they're skipped by the walk (never in
    // `seen_dirs`), and a stale row from an older build would otherwise trigger a
    // RECURSIVE remote delete of a folder that still exists (DBSYNC-55).
    if !walk_had_error {
        // DBSYNC-99: a path a queued move names is NOT a deletion, however absent it looks.
        //
        // The index is not rewritten until Dropbox confirms the move, so between enqueue and
        // drain the old path is legitimately missing from disk. Without this filter a scan
        // landing in that window would propagate a remote delete of the very file the move is
        // about to relocate — and `delete_v2` on a folder is recursive.
        let pending = state.db.active_move_paths()?;
        let mut file_deletions: Vec<String> = known
            .iter()
            .map(|f| f.relative_path.clone())
            .filter(|rel| {
                !rel.ends_with(".cloudsc")
                    && !is_ignored_local_path(rel)
                    && !seen_paths.contains(&to_canonical_form(rel))
                    && !covered_by_active_job(rel, &pending)
                    // DBSYNC-114 H2: the walk stopped seeing everything outside the synced
                    // zone, so none of it may be read back as "deleted" (a tracked excluded
                    // file would become a remote delete).
                    && filter.file_synced(rel)
            })
            .collect();
        let mut folder_deletions: Vec<String> = state
            .db
            .list_known_folders()?
            .into_iter()
            .filter(|rel| {
                !is_ignored_local_path(rel)
                    && !seen_dirs.contains(&to_canonical_form(rel))
                    // DBSYNC-114 H2: an excluded or ancestor folder is not recorded by the
                    // walk; a stale `known_folders` row would otherwise become a RECURSIVE
                    // remote `delete_v2`.
                    && !filter.not_deletable(rel)
                    && !covered_by_active_job(rel, &pending)
            })
            .collect();

        // DBSYNC-111: a vanished folder holding only placeholders is a rename when a folder
        // that just appeared holds sidecars pointing at it. Paired, postponed and kept folders
        // leave the deletions, and so are not counted by the breaker below.
        enqueued_jobs += pair_vanished_placeholder_folders(
            state,
            &tracked_root,
            &filter,
            &known,
            WalkedDirs {
                seen: &seen_dirs,
                new: &new_dirs,
            },
            &mut pending_targets,
            &mut folder_deletions,
        )?;

        // DBSYNC-111: the same for a vanished MIXED folder (tracked files plus placeholders)
        // that a placeholder elsewhere still names.
        enqueued_jobs += pair_vanished_mixed_folders(
            state,
            &tracked_root,
            &filter,
            &known,
            WalkedDirs {
                seen: &seen_dirs,
                new: &new_dirs,
            },
            &mut pending_targets,
            ScanDeletions {
                files: &mut file_deletions,
                folders: &mut folder_deletions,
            },
        )?;

        // DBSYNC-114 F / H10 / C2: a vanished synced path whose content plausibly went into the
        // excluded zone is a `move` when it pairs exactly, and otherwise is NOT a deletion
        // either (the listing sweep writes a placeholder for it; see `excluded_zone_move_fallback`). Done
        // BEFORE the breaker so these are not counted as deletion candidates.
        let fallback = excluded_zone_move_fallback(
            state,
            &filter,
            &tracked_root,
            &known_map,
            &file_deletions,
            &folder_deletions,
            &pending_targets,
        )?;
        enqueued_jobs += apply_excluded_zone_outcome(
            state,
            &fallback,
            &known,
            &mut pending_targets,
            &mut file_deletions,
            &mut folder_deletions,
        )?;

        let candidate_count = file_deletions.len() + folder_deletions.len();
        // DBSYNC-114: the breaker's denominator is the synced zone, like its numerator.
        let tracked_count = known
            .iter()
            .filter(|f| filter.file_synced(&f.relative_path))
            .count()
            + seen_dirs.len();

        // Consume the one-shot override whenever THIS pass actually has deletions, so
        // a stale confirmation can't linger and silently authorize an unrelated future
        // mass deletion (only read it when there's something to authorize).
        let overridden = candidate_count > 0 && consume_mass_delete_override(state)?;

        if is_mass_deletion(candidate_count, tracked_count) && !overridden {
            block_mass_deletion(
                state,
                candidate_count,
                tracked_count,
                MassDeleteSource::LocalScan,
            );
        } else {
            // Not a mass deletion (or the user confirmed) → sync is not paused.
            clear_mass_delete_blocked(state, MassDeleteSource::LocalScan);
            for rel in &file_deletions {
                enqueued_jobs += process_local_file_deletion(state, &filter, &tracked_root, rel)?;
            }
            for rel in &folder_deletions {
                enqueued_jobs += process_known_folder_deletion(state, &filter, &tracked_root, rel)?;
            }
        }
    }

    Ok(enqueued_jobs)
}

/// The folders a scan walk saw: all of them, and the ones not registered before the walk.
#[derive(Clone, Copy)]
struct WalkedDirs<'a> {
    seen: &'a HashSet<String>,
    new: &'a [(String, PathBuf)],
}

/// The scan's half of DBSYNC-111: decide what became of each vanished folder that held only
/// placeholders, before the breaker and before any `folder_deletions` entry is acted on.
///
/// `walked.seen` are all the folders the walk saw; `walked.new` the ones that were not in
/// `known_folders` BEFORE it. A new folder is preferred as the destination, but a registered
/// one is a candidate too: a rename done again before the first move landed leaves its final
/// name registered by an earlier scan, and refusing it would lose the rename. Paired folders
/// get a remote `move`; postponed, refused, disagreeing and still-pointed-at folders are
/// removed from `folder_deletions` (with everything beneath them) so none of them reaches the
/// recursive `delete_v2`. A folder nothing points into stays a deletion, as before.
fn pair_vanished_placeholder_folders(
    state: &AppState,
    tracked_root: &Path,
    filter: &PrefixFilter,
    known: &[FileIndexRow],
    walked: WalkedDirs<'_>,
    pending_targets: &mut HashSet<String>,
    folder_deletions: &mut Vec<String>,
) -> AppResult<usize> {
    let mut candidates: Vec<String> = folder_deletions
        .iter()
        .filter(|rel| is_placeholder_only_folder(known, rel))
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Ok(0);
    }
    candidates.sort_by_key(|rel| rel.matches('/').count());
    let refused = state.db.list_refused_moves()?;
    let owning = state.db.list_known_folders_owning_content()?;
    // Fresh, not the scan's snapshot: the file walk has just indexed whatever the destination
    // holds, and a destination with tracked files is a folder in its own right.
    let rows = state.db.list_local_files()?;
    let active = pending_targets.clone();
    let ctx = PairingContext {
        state,
        pending_targets: &active,
        refused: &refused,
        folders_owning_content: &owning,
        rows: &rows,
    };
    // Every sidecar in the sync root, read once for all the candidates.
    let WalkedDirs {
        seen: seen_dirs,
        new: new_dirs,
    } = walked;
    let Some(index) = filter.sidecar_index() else {
        return Ok(0);
    };
    let mut enqueued = 0usize;
    let mut claimed: HashSet<String> = HashSet::new();
    let mut held: Vec<String> = Vec::new();
    for old in &candidates {
        if held.iter().any(|h| path_covered_by(old, h)) {
            continue;
        }
        let claimed_refs: HashSet<&str> = claimed.iter().map(String::as_str).collect();
        // Where a copy of this folder could be: the folders holding a sidecar that points into
        // it, new ones first, outermost first.
        let old_remote = format!("/{old}");
        let mut places: Vec<(String, PathBuf)> = index
            .dirs_holding_sidecars_into(&old_remote, tracked_root)
            .into_iter()
            .filter_map(|abs| key_from_disk(tracked_root, &abs).ok().map(|rel| (rel, abs)))
            .filter(|(rel, _)| seen_dirs.contains(rel))
            .collect();
        places.sort_by_key(|(rel, _)| {
            (
                !new_dirs.iter().any(|(n, _)| n == rel),
                rel.matches('/').count(),
            )
        });
        let mut verdict =
            pair_placeholder_only_folder(&ctx, old, &places, &claimed_refs, &|dir, remote| {
                index.evidence(dir, remote)
            })?;
        if matches!(verdict, PlaceholderPairing::NoEvidence) && index.any_points_into(&old_remote) {
            // No folder that just appeared claims it, but a sidecar somewhere still names it
            // (a move that failed, a destination registered by an earlier pass): the bytes
            // are Dropbox's only copy, so it is not deleted.
            verdict = PlaceholderPairing::Keep;
        }
        match verdict {
            PlaceholderPairing::Pair(new) => {
                state.db.enqueue_job("move", Some(old), Some(&new))?;
                pending_targets.insert(old.clone());
                pending_targets.insert(new.clone());
                enqueued += 1;
                tracing::info!(from = %old, to = %new, "placeholder-only folder renamed: enqueued a move instead of a delete");
                claimed.insert(new);
            }
            PlaceholderPairing::Keep => {
                crate::cloudsc_ops::untrack_folders_subtree(state, old)?;
                if state
                    .db
                    .first_time(&format!("placeholder-folder-kept:{old}"))
                {
                    tracing::warn!(rel = %old, "a placeholder-only folder vanished but a sidecar still points into it: untracked, NOT deleted on Dropbox");
                }
            }
            PlaceholderPairing::Postpone(destination) => {
                // Unregister the destination the walk just recorded, so the next scan still
                // sees it as new.
                // Only a destination that is new in this scan: a long-lived registered one
                // (and its subtree) was not registered by this walk and stays as it is.
                if let Some(destination) = destination {
                    if new_dirs.iter().any(|(n, _)| *n == destination) {
                        crate::cloudsc_ops::untrack_folders_subtree(state, &destination)?;
                    }
                }
            }
            PlaceholderPairing::NoEvidence => continue,
        }
        held.push(old.clone());
    }
    folder_deletions.retain(|rel| !held.iter().any(|h| path_covered_by(rel, h)));
    Ok(enqueued)
}

/// The deletion candidates a scan has collected, for the passes that may take some back out.
struct ScanDeletions<'a> {
    files: &'a mut Vec<String>,
    folders: &'a mut Vec<String>,
}

/// Active (queued, waiting or running) upload jobs, by path, for DBSYNC-111's mixed pairing.
fn active_uploads(state: &AppState) -> AppResult<Vec<(i64, String, String)>> {
    Ok(state
        .db
        .list_recent_jobs(2000)?
        .into_iter()
        .filter(|j| j.job_type == "upload")
        .filter(|j| matches!(j.status.as_str(), "queued" | "retry_wait" | "running"))
        .filter_map(|j| Some((j.id, j.status, j.target_path.or(j.source_path)?)))
        .collect())
}

/// DBSYNC-111, the scan's half for a vanished MIXED folder: tracked files plus placeholders,
/// renamed (twice, or by a scan that no watcher batch preceded). Pairs it with a folder that
/// holds sidecars all pointing into it, in which EVERY tracked file reappears, and enqueues one
/// folder `move`; the per-file deletes of its files are taken back out. Evidence that is only
/// partly there is never guessed at: the folder is untracked and not deleted (its tracked files
/// that really are gone still are, one by one) — the same net as the folder-delete sink.
///
/// The destination's own queued uploads and rows for those files are dropped first: they would
/// otherwise reach Dropbox before the move and make the destination exist, and the move would
/// be refused. After the move lands the moved rows decide: identical bytes need nothing, an
/// edited file is an ordinary modified-file upload, never a conflicted copy.
fn pair_vanished_mixed_folders(
    state: &AppState,
    tracked_root: &Path,
    filter: &PrefixFilter,
    known: &[FileIndexRow],
    walked: WalkedDirs<'_>,
    pending_targets: &mut HashSet<String>,
    deletions: ScanDeletions<'_>,
) -> AppResult<usize> {
    if cfg!(windows) {
        return Ok(0);
    }
    let Some(index) = filter.sidecar_index() else {
        return Ok(0);
    };
    let mut candidates: Vec<String> = deletions
        .folders
        .iter()
        .filter(|f| !is_placeholder_only_folder(known, f))
        .filter(|f| index.any_points_into(&format!("/{f}")))
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Ok(0);
    }
    candidates.sort_by_key(|rel| rel.matches('/').count());
    let refused = state.db.list_refused_moves()?;
    let rows = state.db.list_local_files()?;
    let uploads = active_uploads(state)?;
    let mut enqueued = 0usize;
    let mut claimed: Vec<String> = Vec::new();
    let mut held: Vec<String> = Vec::new();

    for old in &candidates {
        if held.iter().any(|h| path_covered_by(old, h)) {
            continue;
        }
        let prefix = format!("{old}/");
        let descendants: Vec<&FileIndexRow> = known
            .iter()
            .filter(|r| r.relative_path.starts_with(&prefix))
            .filter(|r| {
                !r.relative_path.ends_with(".cloudsc") && !is_ignored_local_path(&r.relative_path)
            })
            .collect();
        if refused.iter().any(|(from, _)| from == old) {
            crate::cloudsc_ops::untrack_folders_subtree(state, old)?;
            held.push(old.clone());
            continue;
        }
        if descendants.is_empty()
            || descendants
                .iter()
                .any(|r| r.hash == crate::storage::db::Db::HASH_NEEDS_RESCAN)
        {
            continue; // the sink keeps the folder from a recursive delete
        }
        // DBSYNC-114 I2: a file beneath whose first upload has not landed may sit next to a
        // Dropbox version that is not ours. A move would carry that version to the new name
        // and drop the marker, so our bytes would never be sent (and a later retry would
        // overwrite theirs unguarded). Not paired: the ordinary path uploads the destination's
        // file as a new file with the guard armed, and the sink keeps the folder delete away.
        if filter.unconfirmed_beneath(old) || state.db.has_unconfirmed_upload_under(old)? {
            continue;
        }
        // Dropbox must hold exactly the bytes the rows describe (as the watcher's correlator
        // requires), or the move would relocate somebody else's, or older, content.
        let mut bytes_held = true;
        for r in &descendants {
            match state.db.get_remote_file(&r.relative_path)? {
                Some(remote) if remote.content_hash == r.hash => {}
                _ => {
                    bytes_held = false;
                    break;
                }
            }
        }
        if !bytes_held {
            continue;
        }
        let old_remote = format!("/{old}");
        let mut places: Vec<(String, PathBuf)> = index
            .dirs_holding_sidecars_into(&old_remote, tracked_root)
            .into_iter()
            .filter_map(|abs| key_from_disk(tracked_root, &abs).ok().map(|rel| (rel, abs)))
            .filter(|(rel, _)| walked.seen.contains(rel))
            .collect();
        places.sort_by_key(|(rel, _)| {
            (
                !walked.new.iter().any(|(n, _)| n == rel),
                rel.matches('/').count(),
            )
        });
        let mut ambiguous = false;
        let mut verdict: Option<Result<(String, Vec<String>), ()>> = None; // Ok(pair) / Err = keep
        let mut postponed = false;
        for (new, new_abs) in &places {
            if new == old
                || path_covered_by(new, old)
                || claimed.iter().any(|c| path_covered_by(new, c))
            {
                continue;
            }
            match index.evidence(new_abs, &old_remote) {
                crate::cloudsc::SidecarEvidence::None => continue,
                crate::cloudsc::SidecarEvidence::Mismatch => {
                    ambiguous = true;
                    continue;
                }
                crate::cloudsc::SidecarEvidence::AllPointInto(_) => {}
            }
            // Every tracked file must be there too, or this is not obviously the same folder.
            let tails: Vec<&str> = descendants
                .iter()
                .map(|r| &r.relative_path[prefix.len()..])
                .collect();
            if tails
                .iter()
                .any(|t| !std::fs::symlink_metadata(new_abs.join(t)).is_ok_and(|m| m.is_file()))
            {
                ambiguous = true;
                continue;
            }
            let new_prefix = format!("{new}/");
            let dest_paths: Vec<String> =
                tails.iter().map(|t| format!("{new_prefix}{t}")).collect();
            // The destination may hold nothing else: no other tracked file, nothing on Dropbox.
            let foreign_rows = rows.iter().any(|r| {
                r.relative_path.starts_with(&new_prefix)
                    && !r.relative_path.ends_with(".cloudsc")
                    && !is_ignored_local_path(&r.relative_path)
                    && !dest_paths.contains(&r.relative_path)
            });
            if foreign_rows || !state.db.list_remote_files_under(new)?.is_empty() {
                verdict = Some(Err(()));
                break;
            }
            // Queued uploads of the matched destination files are dropped when the pair goes
            // ahead; one already running cannot be, so wait.
            let running = uploads
                .iter()
                .any(|(_, status, path)| status == "running" && dest_paths.contains(path));
            let busy_set: HashSet<String> = pending_targets
                .iter()
                .filter(|p| {
                    !uploads
                        .iter()
                        .any(|(_, _, up)| up == *p && dest_paths.contains(up))
                })
                .cloned()
                .collect();
            if running
                || folder_busy_with_active_job(old, &busy_set)
                || folder_busy_with_active_job(new, &busy_set)
            {
                postponed = true;
                break;
            }
            verdict = Some(Ok((new.clone(), dest_paths)));
            break;
        }
        if postponed {
            deletions.files.retain(|f| !path_covered_by(f, old));
            held.push(old.clone());
            continue;
        }
        match verdict {
            Some(Ok((new, dest_paths))) => {
                for (id, status, path) in &uploads {
                    if status != "running" && dest_paths.contains(path) {
                        state
                            .db
                            .mark_job_settled(*id, "superseded by a folder move")?;
                    }
                }
                for dest in &dest_paths {
                    state.db.remove_local_file(dest)?;
                    state.db.clear_upload_unconfirmed(dest)?;
                }
                state.db.enqueue_job("move", Some(old), Some(&new))?;
                pending_targets.insert(old.clone());
                pending_targets.insert(new.clone());
                enqueued += 1;
                tracing::info!(from = %old, to = %new, "mixed folder renamed: enqueued a move instead of a delete");
                claimed.push(new);
                deletions.files.retain(|f| !path_covered_by(f, old));
            }
            Some(Err(())) => {
                crate::cloudsc_ops::untrack_folders_subtree(state, old)?;
            }
            None if ambiguous => {
                crate::cloudsc_ops::untrack_folders_subtree(state, old)?;
            }
            None => continue,
        }
        held.push(old.clone());
    }
    deletions
        .folders
        .retain(|rel| !held.iter().any(|h| path_covered_by(rel, h)));
    Ok(enqueued)
}

/// What [`excluded_zone_move_fallback`] decided (DBSYNC-114 F / H10 / C2).
#[derive(Default, Debug)]
struct ExcludedZoneFallback {
    /// `(old, new)`: a vanished tracked file and the untracked excluded file with its bytes.
    file_moves: Vec<(String, String)>,
    /// Vanished tracked files whose content plausibly sits in the excluded zone but which
    /// could not be paired into a `move` (edited since Dropbox saw it, queued work, ...).
    /// NEVER a remote delete: the caller untracks them and leaves the remote copy alone; the
    /// Dropbox listing sweep then writes a placeholder for the name under a folder it sweeps.
    suppressed_files: HashSet<String>,
    /// Vanished known folders that must NOT be deleted: their name reappeared in the excluded
    /// zone. The caller untracks the folder and everything beneath it.
    kept_folders: HashSet<String>,
    /// The excluded zone could not be read in a way that is expected to pass (an entry
    /// vanished mid-walk, an interrupted read), so "nothing matched" proves nothing about ANY
    /// candidate: every deletion is postponed to the next scan.
    postpone_all: bool,
    /// Candidates a failed hash could have matched (same size as the file that could not be
    /// hashed this time): postponed individually.
    postponed_files: HashSet<String>,
}

impl ExcludedZoneFallback {
    fn covers_folder(&self, rel: &str) -> bool {
        self.kept_folders.iter().any(|f| {
            rel == f
                || rel
                    .strip_prefix(f.as_str())
                    .is_some_and(|r| r.starts_with('/'))
        })
    }
}

/// Whether an I/O failure while reading the excluded zone is one that a later scan is
/// expected to get past (the entry vanished, the read was interrupted) rather than a standing
/// condition (permissions) that would otherwise block every deletion forever.
pub(crate) fn walk_error_is_transient(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind as K;
    matches!(
        kind,
        K::NotFound | K::Interrupted | K::WouldBlock | K::TimedOut
    )
}

/// Records an unreadable entry of the excluded zone. Transient: postpone every deletion this
/// scan. Persistent: the entry is simply not a move destination (its NAME was already
/// considered by the caller), reported once per process.
fn note_unreadable_excluded_entry(
    state: &AppState,
    out: &mut ExcludedZoneFallback,
    what: &str,
    kind: Option<std::io::ErrorKind>,
) {
    if kind.is_some_and(|k| !walk_error_is_transient(k)) {
        if state.db.first_time(&format!("unreadable:{what}")) {
            tracing::warn!(
                path = what,
                "an entry in the excluded zone cannot be read; it is not treated as the \
                 destination of a moved file (deletions are NOT held back for it)"
            );
        }
    } else {
        out.postpone_all = true;
    }
}

/// Scan/watcher-side handling of a synced path that vanished while a copy of it may have
/// gone into the excluded zone, which the main walk never enters.
///
/// `candidates` is the vanished tracked files (about to become remote deletes) and
/// `vanished_folders` the vanished known folders (about to become recursive remote deletes).
///
/// **Maintainer decision (2026-10-19): this never produces a remote delete for a path whose
/// content may have moved into the excluded zone.** A wrongly kept path costs a placeholder
/// that reappears at the old name; a wrongly sent delete costs the file. So the rule errs
/// towards keeping, and it is the same for the scan and the watcher, files and folders:
///
/// - **File, exact:** an untracked excluded file with the same size AND content hash as a
///   vanished tracked one, where Dropbox holds those very bytes under the old path (the
///   conditions `correlate_renames` demands), pairs into a `move`.
/// - **File, otherwise:** an untracked excluded file with the same content hash as the
///   vanished file's index row, OR simply the same folded NAME (the last path component only,
///   whatever its folder, size or content), makes the vanished file `suppressed`: no move
///   (queued work, or bytes Dropbox does not hold, make a move unsafe) and no delete either.
///   Precisely: the name test compares only the LAST path component, folded (case and Unicode
///   form), ignoring the excluded file's folder, size and content; the folder rule below does
///   the same with the folder's name. So an unrelated untracked excluded file that merely
///   shares a file name with a file the user really deleted makes that delete be skipped, and
///   the match needs no stronger evidence than that. Maintainer decision: err toward no
///   delete. The cost is bounded and visible once: the file stays on Dropbox, its local rows
///   are dropped, and the listing sweep later writes a placeholder for it; deleting that
///   placeholder is then an ordinary delete.
/// - **Folder:** a vanished known folder whose name reappears as an untracked excluded
///   folder is `kept`, with everything beneath it.
///
/// Suppressed files and kept folders are untracked by the caller, so the decision is made once
/// and not re-made (re-walked, re-logged) every tick; their remote rows are untouched.
///
/// Does nothing (and walks nothing) when the filter is inactive or nothing vanished.
fn excluded_zone_move_fallback(
    state: &AppState,
    filter: &PrefixFilter,
    tracked_root: &Path,
    known_map: &HashMap<String, FileIndexRow>,
    candidates: &[String],
    vanished_folders: &[String],
    active: &HashSet<String>,
) -> AppResult<ExcludedZoneFallback> {
    let mut out = ExcludedZoneFallback::default();
    if filter.is_inactive() || (candidates.is_empty() && vanished_folders.is_empty()) {
        return Ok(out);
    }

    // size -> [(old path, hash)] for tracked vanished files whose remote copy holds the same
    // bytes and that no queued work names: the only ones a `move` may carry.
    let mut by_size: HashMap<i64, Vec<(String, String)>> = HashMap::new();
    // size -> [(old path, hash)] for every vanished file with a real row hash: what the
    // suppression-by-content rule compares against (no remote condition).
    let mut hash_cands: HashMap<i64, Vec<(String, String)>> = HashMap::new();
    let mut files_by_name: HashMap<String, Vec<&String>> = HashMap::new();
    for rel in candidates {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        files_by_name.entry(fold(name)).or_default().push(rel);
        let Some(row) = known_map.get(&to_canonical_form(rel)) else {
            continue;
        };
        if row.hash == crate::storage::db::Db::HASH_NEEDS_RESCAN {
            continue;
        }
        hash_cands
            .entry(row.size_bytes)
            .or_default()
            .push((rel.clone(), row.hash.clone()));
        if covered_by_active_job(rel, active) {
            continue;
        }
        match state.db.get_remote_file(rel)? {
            Some(remote) if remote.content_hash == row.hash => {}
            _ => continue,
        }
        by_size
            .entry(row.size_bytes)
            .or_default()
            .push((rel.clone(), row.hash.clone()));
    }
    let mut folders_by_name: HashMap<String, Vec<&String>> = HashMap::new();
    for rel in vanished_folders {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        folders_by_name.entry(fold(name)).or_default().push(rel);
    }

    let known_folders: HashSet<String> = state.db.list_known_folders()?.into_iter().collect();
    let refused = state.db.list_refused_moves()?;
    let mut walker = WalkDir::new(tracked_root).min_depth(1).into_iter();
    while let Some(entry) = walker.next() {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                let what = e
                    .path()
                    .and_then(|p| key_from_disk(tracked_root, p).ok())
                    .unwrap_or_else(|| "?".to_string());
                note_unreadable_excluded_entry(
                    state,
                    &mut out,
                    &what,
                    e.io_error().map(std::io::Error::kind),
                );
                continue;
            }
        };
        let Ok(rel) = key_from_disk(tracked_root, entry.path()) else {
            continue;
        };
        if is_ignored_local_path(&rel) {
            if entry.file_type().is_dir() {
                walker.skip_current_dir();
            }
            continue;
        }
        if entry.file_type().is_dir() {
            match filter.scope(&rel) {
                PathScope::Excluded => {
                    // Only an untracked folder can be "the moved one"; a tracked excluded
                    // folder is stale state the apply pass is about to clean.
                    if known_folders.contains(&rel) {
                        continue;
                    }
                    let name = rel.rsplit('/').next().unwrap_or(&rel);
                    if let Some(sources) = folders_by_name.get(&fold(name)) {
                        for source in sources {
                            if out.kept_folders.insert((*source).clone()) {
                                tracing::warn!(
                                    folder = %source,
                                    appeared_at = %rel,
                                    "a tracked folder vanished and a folder with the same name \
                                     appeared in an excluded path: treated as a move out of sync, \
                                     NOT sending a remote delete for it (the listing sweep \
                                     writes a placeholder for it under a swept parent)"
                                );
                            }
                        }
                    }
                }
                PathScope::Ancestor => {}
                PathScope::Synced => {
                    if !filter.excluded_beneath(&rel) {
                        walker.skip_current_dir();
                    }
                }
            }
            continue;
        }
        if !entry.file_type().is_file()
            || rel.ends_with(".cloudsc")
            || candidates.is_empty()
            || filter.file_scope(&rel) != PathScope::Excluded
            || known_map.contains_key(&rel)
            || covered_by_active_job(&rel, active)
            || crate::path_util::is_dehydrated_placeholder(entry.path())
        {
            continue;
        }
        let name = rel.rsplit('/').next().unwrap_or(&rel);
        let named: Vec<String> = files_by_name
            .get(&fold(name))
            .map(|v| v.iter().map(|s| (*s).clone()).collect())
            .unwrap_or_default();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                note_unreadable_excluded_entry(
                    state,
                    &mut out,
                    &rel,
                    Some(
                        e.io_error()
                            .map_or(std::io::ErrorKind::Other, std::io::Error::kind),
                    ),
                );
                out.suppressed_files.extend(named);
                continue;
            }
        };
        let len = meta.len() as i64;
        let same_size = by_size.contains_key(&len) || hash_cands.contains_key(&len);
        let mut hash: Option<String> = None;
        if same_size {
            match hash_file(entry.path()) {
                Ok((h, size, _)) if size == len => hash = Some(h),
                Ok(_) => {}
                Err(_) => {
                    // Vanished since the walk reached it: it might have been the destination,
                    // so the candidates of this size wait for the next scan. Anything else
                    // (permissions): not a destination, and not a reason to hold back.
                    let gone = std::fs::symlink_metadata(entry.path())
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
                    if gone {
                        out.postponed_files.extend(
                            hash_cands
                                .get(&len)
                                .into_iter()
                                .flatten()
                                .map(|(old, _)| old.clone()),
                        );
                    } else {
                        note_unreadable_excluded_entry(
                            state,
                            &mut out,
                            &rel,
                            Some(std::io::ErrorKind::PermissionDenied),
                        );
                    }
                }
            }
        }
        // Exact pairing first: a destination consumed by a `move` is not also evidence for
        // suppressing a namesake.
        if let (Some(hash), Some(sources)) = (hash.as_ref(), by_size.get_mut(&len)) {
            if state.db.get_remote_file(&rel)?.is_none() {
                if let Some(idx) = sources.iter().rposition(|(old, old_hash)| {
                    old_hash == hash && !refused.contains(&(old.clone(), rel.clone()))
                }) {
                    let (old, _) = sources.remove(idx);
                    out.file_moves.push((old, rel));
                    continue;
                }
            }
        }
        out.suppressed_files.extend(named);
        if let (Some(hash), Some(cands)) = (hash.as_ref(), hash_cands.get(&len)) {
            out.suppressed_files.extend(
                cands
                    .iter()
                    .filter(|(_, h)| h == hash)
                    .map(|(old, _)| old.clone()),
            );
        }
    }
    // A candidate that was paired into a move is not "suppressed" as well.
    let moved: HashSet<&String> = out.file_moves.iter().map(|(old, _)| old).collect();
    out.suppressed_files.retain(|rel| !moved.contains(rel));
    Ok(out)
}

/// Acts on an [`ExcludedZoneFallback`] and narrows the deletion sets accordingly. Returns the
/// jobs enqueued (the moves).
///
/// - `file_moves` become `move` jobs.
/// - A suppressed file is UNTRACKED (its row removed) and dropped from the deletions; the
///   remote row stays. Nothing here re-creates anything: it is the Dropbox listing sweep
///   (`materialize_listing_entries`, run per folder it lists) that, finding the name on Dropbox
///   with no local representation, writes a placeholder (native on Windows, a `.cloudsc`
///   sidecar elsewhere). Until that sweep reaches the parent folder the name is simply absent.
/// - A kept folder is untracked together with every `known_folders` row and file row beneath
///   it, and neither it nor anything beneath it stays a deletion candidate.
/// - Postponed candidates are dropped from the deletions for this scan only.
///
/// The decision is therefore made once: nothing is left behind to be re-walked next tick.
fn apply_excluded_zone_outcome(
    state: &AppState,
    fallback: &ExcludedZoneFallback,
    known: &[FileIndexRow],
    pending_targets: &mut HashSet<String>,
    file_deletions: &mut Vec<String>,
    folder_deletions: &mut Vec<String>,
) -> AppResult<usize> {
    let mut enqueued = 0usize;
    for (old, new) in &fallback.file_moves {
        state.db.enqueue_job("move", Some(old), Some(new))?;
        pending_targets.insert(old.clone());
        pending_targets.insert(new.clone());
        enqueued += 1;
        tracing::info!(
            from = %old,
            to = %new,
            "a tracked file vanished and the same bytes appeared in an excluded folder: \
             enqueued a move instead of a delete"
        );
    }
    if fallback.postpone_all {
        tracing::warn!(
            "the excluded zone could not be read completely (an entry vanished or a read was \
             interrupted); deletions are postponed to the next scan so a move into it is not \
             mistaken for a delete"
        );
        file_deletions.clear();
        folder_deletions.clear();
        return Ok(enqueued);
    }
    let moved_from: HashSet<&str> = fallback
        .file_moves
        .iter()
        .map(|(old, _)| old.as_str())
        .collect();
    for rel in file_deletions
        .iter()
        .filter(|r| fallback.suppressed_files.contains(*r) || fallback.covers_folder(r))
    {
        if moved_from.contains(rel.as_str()) {
            continue;
        }
        // DBSYNC-114 (CRIT-2): a never-landed file is not untracked here (its marker is what
        // keeps a recursive delete of its folder from reaching Dropbox's version); its own
        // upload job settles it.
        if !untrack_vanished_without_delete(state, rel)? {
            continue;
        }
        if state.db.first_time(&format!("suppressed:{rel}")) {
            tracing::warn!(
                rel = %rel,
                "a tracked file vanished and its name or content appeared in an excluded path: \
                 NOT sending a remote delete (the listing sweep writes a placeholder for it under a swept parent)"
            );
        }
    }
    for folder in &fallback.kept_folders {
        let below = format!("{folder}/");
        for kf in state.db.list_known_folders()? {
            if kf == *folder || kf.starts_with(&below) {
                state.db.remove_known_folder(&kf)?;
            }
        }
        for row in known {
            // A file of the folder that pairs into a `move` keeps its row: the move rewrites it
            // once Dropbox confirms.
            if row.relative_path.starts_with(&below)
                && !moved_from.contains(row.relative_path.as_str())
            {
                untrack_vanished_without_delete(state, &row.relative_path)?;
            }
        }
    }
    file_deletions.retain(|rel| {
        !moved_from.contains(rel.as_str())
            && !fallback.suppressed_files.contains(rel)
            && !fallback.postponed_files.contains(rel)
            && !fallback.covers_folder(rel)
    });
    folder_deletions.retain(|rel| !fallback.covers_folder(rel));
    Ok(enqueued)
}

/// Feed the watcher's deferred paths through the correlating path, before the full scan.
///
/// **This is what makes deferral real rather than a promise** (DBSYNC-106). Re-delivering on
/// "the next batch" only helps if another filesystem event ever arrives; when someone renames
/// a folder and then walks away, none does. `scan_local_changes_only` cannot correlate — it
/// uploads the new prefix and propagates the old one as deletions, which is the defect — so
/// the deferred paths must go through `process_changed_paths` first, while the pairing is
/// still visible.
///
/// Extracted so it can be asserted against a real `Db`. `scan_local_changes_internal` needs an
/// access token for its remote half, so a test cannot reach this through it; leaving the drain
/// inline would have left the behaviour untestable, which is how DBSYNC-104 shipped a feature
/// that could be deleted from production with the suite still green.
///
/// Never fails the scan. A failure here loses the rename pairing, not the content: the full
/// scan still runs and still converges. The log says which happened.
fn drain_deferred_watcher_paths(state: &AppState) -> usize {
    let deferred = crate::fs_watcher::take_pending();
    if deferred.is_empty() {
        return 0;
    }
    tracing::info!(
        count = deferred.len(),
        "draining deferred watcher paths before the full scan"
    );
    match process_changed_paths(state, &deferred) {
        Ok(n) => n,
        Err(e) => {
            // Put them back (review of PR #167, M6). `take_pending` DRAINED the set, so
            // without this a transient error loses the paths permanently and reverts to
            // exactly the behaviour this function exists to prevent. Idempotent — the set
            // deduplicates — and bounded by the same cap as any other deferral.
            crate::fs_watcher::remember_dropped(&deferred);
            tracing::error!(
                error = %e,
                count = deferred.len(),
                "draining deferred watcher paths failed; deferred again for the next tick"
            );
            0
        }
    }
}

/// The local half of a periodic scan: drain what the watcher deferred, THEN walk the disk.
///
/// **The order is the whole point, and it is why this is a function rather than two lines
/// inline** (DBSYNC-106). `scan_local_changes_only` cannot correlate a rename — it uploads
/// what is not indexed and propagates the old prefix as deletions, which is the defect this
/// ticket is about. So deferred paths must go through `process_changed_paths` first, while
/// the pairing is still visible. Re-delivery on "the next watcher batch" only helps if
/// another filesystem event ever arrives, and when someone renames a folder and walks away,
/// none does.
///
/// Extracted from `scan_local_changes_internal` so that both the drain AND its ordering can
/// be asserted **without reaching the remote half**. That matters for more than speed: the
/// remote half calls `get_access_token`, which reads the real keychain, so a test that runs
/// it makes live Dropbox API calls against whatever account the developer is signed into.
/// A unit test must not do that.
///
/// What remains unasserted is the single call to this function in
/// `scan_local_changes_internal`. That is a deliberate, named trade: one thin line, versus a
/// test that hits a real account.
fn scan_local_half(state: &AppState) -> AppResult<usize> {
    let drained = drain_deferred_watcher_paths(state);
    // DBSYNC-114: the apply pass runs AFTER the drain: a move into an excluded folder is
    // correlated by the drain, and thereby covered by its job, before the pass looks at the
    // excluded copy. Run the other way round, the pass meets that copy as an untracked file and
    // reports (and WARNs, once per process) a "kept" file that is about to be moved
    // (`scan_local_half_drains_before_it_applies_exclusions` pins this).
    //
    // Its position relative to the scan below is NOT load-bearing, and an earlier version of
    // this comment claimed it was ("so the scan sees an index that already forgot the excluded
    // files"). It is not: the scan walks, and builds every deletion set from, the synced zone
    // only, so it never reads an excluded row either way. (Swapping the two was tried: nothing
    // observable changed except a contrived case where a kept file's bytes equal a vanished
    // synced file's, which is decided the same defensible way.) Never fails the scan: an
    // unremoved excluded file is harmless, the engine ignores it either way.
    match crate::cloudsc_ops::apply_exclusions(state) {
        Ok(report) => {
            if !report.is_empty() {
                tracing::info!(
                    removed = report.removed.len(),
                    kept = report.kept.len(),
                    busy = report.busy.len(),
                    errors = report.errors.len(),
                    "applied selective-sync exclusions to the local copy"
                );
            }
        }
        Err(e) => tracing::error!(error = %e, "applying selective-sync exclusions failed"),
    }
    Ok(drained + scan_local_changes_only(state)?)
}

/// A full scan: the local half, then the remote refresh, then the bookkeeping.
///
/// The remote half needs an access token, so this is the entry point for production and
/// NOT the one to reach for from a test that only cares about local decisions.
pub(crate) fn scan_local_changes_internal(state: &AppState) -> AppResult<usize> {
    // DBSYNC-98: the sync-folder pipeline does not run on macOS (`platform`).
    if !crate::platform::sidecar_pipeline() {
        return Ok(0);
    }
    let enqueued_jobs = scan_local_half(state)?;
    let remote_enqueued = refresh_remote_index_and_enqueue_downloads_internal(state)?;

    {
        let mut engine = state
            .sync_engine
            .lock()
            .map_err(|_| AppError::Sync("sync engine lock poisoned".to_string()))?;
        engine.set_last_scan_at(Utc::now().to_rfc3339());
    }

    refresh_queue_depth_internal(state)?;
    Ok(enqueued_jobs + remote_enqueued)
}

/// Drains the sync queue until it is empty (or an infra error stops it), in
/// batches. Shared by the `.cloudsc`-open drain and the filesystem watcher
/// (DBSYNC-29). The `sync_running` single-flight gate is the caller's
/// responsibility. The 1000-iteration cap is a runaway guard.
pub(crate) fn drain_sync_queue(state: &AppState) {
    let mut safety = 0usize;
    while safety < 1000 {
        safety += 1;
        match process_sync_queue_internal(state) {
            Ok(true) => continue,
            Ok(false) => break,
            Err(e) => {
                tracing::error!(error = %e, "process_sync_queue failed (drain)");
                break;
            }
        }
    }
}

/// DBSYNC-102 (#180): the routing decision for `process_sync_queue_internal`'s
/// `"local_delete"` arm, pulled out as a pure function so the choice itself — and
/// ONLY the choice — is directly testable with two fakes, with no `AppState`, no
/// filesystem and no network. `verify` and `direct` are both `FnOnce() -> AppResult<()>`
/// in production, but this is generic over the return type so a test can inject a
/// simple marker instead.
///
/// `delta_deferred == true` runs `verify` (execution-time verification against
/// Dropbox before deleting anything); `delta_deferred == false` — every ordinary
/// `local_delete`, exactly as before this slice — runs `direct` and never touches
/// `verify` at all. A test proves that "never" with a `verify` fake that panics if
/// it is ever called for a `false` job, and symmetrically for `direct` on a `true`
/// job.
pub(crate) fn dispatch_local_delete<T>(
    delta_deferred: bool,
    verify: impl FnOnce() -> T,
    direct: impl FnOnce() -> T,
) -> T {
    if delta_deferred {
        verify()
    } else {
        direct()
    }
}

/// `last_error` of a job the drain settled `done` without running because selective sync
/// excludes its path (DBSYNC-114 H7). Same "settled, not performed" marker as DBSYNC-113.
pub(crate) const SKIPPED_EXCLUDED_REASON: &str = "skipped: excluded by selective sync (DBSYNC-114)";

/// Pure drain-time rule: should this job be settled instead of run because selective sync
/// excludes the path it acts on? `None` means run it.
///
/// A job can outlive the setting that excluded its path (queued before Save, or brought
/// back by "Retry failed jobs"), and running it would upload, delete or download inside the
/// excluded zone. Anything that is not [`PathScope::Synced`] (Excluded, and Ancestor of an
/// include, which is a folder that is never itself synced) is skipped.
///
/// A `move` is the one two-path job, and it follows a different rule (DBSYNC-114 M1): it is
/// skipped only when BOTH sides are [`PathScope::Excluded`]. A move between the zones is the
/// propagated rename of decision F, and an Ancestor counts as in scope here, because renaming
/// a folder above an include is queued as a move on purpose (with a WARN, see
/// `process_changed_paths`): settling it as "excluded" would leave Dropbox with the old name
/// while the local folder has the new one.
///
/// Each job reads the same field the dispatch arms read: `upload` and `hydrate_cloudsc` the
/// source only, `delete`, `local_delete` and `download` the target, falling back to the source.
/// An unknown job type, or one with no path, is left to fail where it always did.
pub(crate) fn drain_skip_reason(
    job: &crate::storage::db::SyncJobRow,
    filter: &PrefixFilter,
) -> Option<&'static str> {
    let synced = |rel: &str| {
        let rel = rel.strip_suffix(".cloudsc").unwrap_or(rel);
        filter.scope(rel) == PathScope::Synced
    };
    let source = job.source_path.as_deref();
    let target = job.target_path.as_deref();
    let excluded = match job.job_type.as_str() {
        "move" => match (source, target) {
            (Some(from), Some(to)) => {
                let out = |rel: &str| filter.scope(rel) == PathScope::Excluded;
                out(from) && out(to)
            }
            _ => false,
        },
        // The dispatch reads the source only.
        "upload" | "hydrate_cloudsc" => source.is_some_and(|p| !synced(p)),
        "delete" | "local_delete" | "download" => target.or(source).is_some_and(|p| !synced(p)),
        _ => false,
    };
    excluded.then_some(SKIPPED_EXCLUDED_REASON)
}

/// `last_error` of a folder `delete` the drain replaced by per-file deletes because an
/// excluded path lies beneath the folder (DBSYNC-114).
pub(crate) const SPLIT_PROTECTED_DELETE_REASON: &str =
    "split: excluded content lies beneath this folder; its synced files are deleted one by one (DBSYNC-114)";

/// Pure drain-time rule: is this a `delete` whose target is a synced folder with an excluded
/// path beneath it, i.e. one whose recursive `delete_v2` would take excluded content with it?
/// (A file target has nothing beneath it, so this is false for every file delete.)
pub(crate) fn delete_job_endangers_excluded(
    job: &crate::storage::db::SyncJobRow,
    filter: &PrefixFilter,
) -> bool {
    job.job_type == "delete"
        && job
            .target_path
            .as_deref()
            .or(job.source_path.as_deref())
            .is_some_and(|rel| filter.excluded_beneath(rel))
}

/// Decomposes a [`delete_job_endangers_excluded`] job and settles it. Returns whether it did.
///
/// Decomposed rather than settled, and from `remote_file_index` rather than the local index:
/// the local rows were removed when the delete was enqueued, whereas the remote rows still
/// describe exactly what Dropbox holds under the folder. Each synced file becomes its own
/// `delete` job (carrying its rev, so a file changed remotely since is kept by the existing
/// rev check); excluded rows are skipped. Empty subfolders are left, as at enqueue time. The
/// per-file jobs are queued BEFORE the folder job is settled, so a crash in between re-runs
/// this idempotently (the enqueue collapses onto an active job for the same path).
fn split_protected_folder_delete(
    state: &AppState,
    filter: &PrefixFilter,
    job: &crate::storage::db::SyncJobRow,
) -> AppResult<bool> {
    if !delete_job_endangers_excluded(job, filter) {
        return Ok(false);
    }
    let rel = job
        .target_path
        .as_deref()
        .or(job.source_path.as_deref())
        .unwrap_or_default();
    let mut queued = 0usize;
    for row in state.db.list_remote_files_under(rel)? {
        if row.relative_path == rel
            || row.relative_path.ends_with(".cloudsc")
            || is_ignored_local_path(&row.relative_path)
            || !filter.file_synced(&row.relative_path)
            // DBSYNC-114 (I2): a path whose first upload has not landed is not ours to delete;
            // its row may be a version someone else put there.
            || state.db.is_upload_unconfirmed(&row.relative_path)?
        {
            continue;
        }
        state
            .db
            .enqueue_delete_job(&row.relative_path, Some(&row.rev))?;
        queued += 1;
    }
    state
        .db
        .mark_job_settled(job.id, SPLIT_PROTECTED_DELETE_REASON)?;
    tracing::warn!(
        job_id = job.id,
        rel,
        queued,
        "folder delete not sent as a recursive remote delete: an excluded path lies beneath it; \
         replaced by {queued} per-file delete(s)"
    );
    Ok(true)
}

/// Production entry point: picks and runs exactly one due job, wiring the real,
/// live `fetch_remote_file_metadata` in as the `"local_delete"` arm's
/// execution-time verification lookup. **Never call this from a test** — the
/// lookup it wires in reads the real OS keychain and makes a live request against
/// the maintainer's real Dropbox account; drive `process_sync_queue_core` directly
/// instead, with a fake lookup.
pub(crate) fn process_sync_queue_internal(state: &AppState) -> AppResult<bool> {
    // DBSYNC-98: the sync-folder pipeline does not run on macOS (`platform`).
    if !crate::platform::sidecar_pipeline() {
        return Ok(false);
    }
    process_sync_queue_core(state, |rel| {
        crate::remote_index::fetch_remote_file_metadata(state, rel)
    })
}

/// DBSYNC-102 (review F4): the real body of `process_sync_queue_internal` — pick,
/// dispatch, and settle exactly one due job — with the `"local_delete"` arm's
/// execution-time verification lookup taken as a parameter instead of hard-wired
/// to the live `fetch_remote_file_metadata`. This is the ONLY thing #180's own
/// seam (`dispatch_local_delete`, tested in isolation above) could not prove: that
/// the real call site actually passes `job.delta_deferred` through to the real
/// runner, rather than e.g. a hardcoded `false` that would silently revert every
/// deferred delete to an unverified one. A test drives this function directly,
/// with a fake `lookup`, through the exact call site production uses — pick,
/// dispatch, `verify_and_delete_local_file_core`, and completion — and fails if
/// that call site stops passing `job.delta_deferred` through.
fn process_sync_queue_core(
    state: &AppState,
    local_delete_lookup: impl FnOnce(&str) -> AppResult<Option<crate::remote_index::RemoteFileMeta>>,
) -> AppResult<bool> {
    process_sync_queue_with(
        state,
        local_delete_lookup,
        |from, to| crate::dropbox_transfer::move_remote_file_internal(state, from, to),
        |rel, job_id| upload_local_file_internal(state, rel, job_id),
    )
}

/// DBSYNC-111: a queued FOLDER move whose destination is no longer a directory on disk (the
/// user renamed it again, or deleted it, before the move reached Dropbox) is settled here
/// without a request. Landing it would move `from` to a name that no longer exists locally,
/// after which the next scan reads the vanished destination as a deletion and sends a
/// recursive `delete_v2` of the folder that now holds the user's content.
///
/// Resolved into ordinary state rather than failed or retried: the source stays tracked, so the
/// next pass pairs it with wherever it went, or deletes it if it is truly gone. Only the
/// destination row the scan registered while the move was queued is dropped. Returns whether the
/// job was settled.
fn settle_stale_folder_move(state: &AppState, from: &str, to: &str) -> bool {
    let is_folder_move = state
        .db
        .list_known_folders()
        .is_ok_and(|folders| folders.iter().any(|f| f == from));
    if !is_folder_move {
        return false;
    }
    let Ok(Some(root)) = state.db.get_sync_folder() else {
        return false;
    };
    let Ok(destination) = crate::path_util::safe_join(Path::new(&root), to) else {
        return false;
    };
    if destination.is_dir() {
        return false;
    }
    if let Err(e) = crate::cloudsc_ops::untrack_folders_subtree(state, to) {
        tracing::warn!(error = %e, "could not untrack the destination of a stale folder move");
    }
    tracing::info!(
        from,
        to,
        "folder move settled without running: its destination no longer exists on disk; the source stays tracked for the next pass"
    );
    true
}

/// [`process_sync_queue_core`] with the `move` and `upload` arms' network calls taken as
/// parameters too (DBSYNC-114 M1), so a test can drain a real `move` or `upload` job through
/// the real dispatch and settlement without a token or a request. Production passes
/// `move_remote_file_internal` and `upload_local_file_internal`.
fn process_sync_queue_with(
    state: &AppState,
    local_delete_lookup: impl FnOnce(&str) -> AppResult<Option<crate::remote_index::RemoteFileMeta>>,
    move_remote: impl FnOnce(&str, &str) -> AppResult<()>,
    upload: impl FnOnce(&str, i64) -> AppResult<()>,
) -> AppResult<bool> {
    let next = state.db.pick_next_due_job()?;
    let Some(job) = next else {
        refresh_queue_depth_internal(state)?;
        return Ok(false);
    };

    // DBSYNC-114 H7: defence in depth for a job that was queued before a path was excluded
    // (or that a retry brought back). The filter is read per job rather than cached across
    // the drain, so a Save made mid-drain takes effect on the very next job.
    let filter = PrefixFilter::load(&state.db)?;
    if let Some(reason) = drain_skip_reason(&job, &filter) {
        state.db.mark_job_settled(job.id, reason)?;
        tracing::info!(
            job_id = job.id,
            job_type = %job.job_type,
            source = ?job.source_path,
            target = ?job.target_path,
            "sync job settled without running: {reason}"
        );
        refresh_queue_depth_internal(state)?;
        return Ok(true);
    }

    // DBSYNC-114: a recursive `delete` queued BEFORE the exclusion (or by an older build) of a
    // folder with an excluded path beneath it must not run: `delete_v2` would remove the
    // excluded content. It is decomposed, not merely dropped: dropping it would leave the
    // user's deleted files on Dropbox, and the remote sweep would download them back.
    if split_protected_folder_delete(state, &filter, &job)? {
        refresh_queue_depth_internal(state)?;
        return Ok(true);
    }

    let max_attempts = 5;
    let attempt = job.attempt_count + 1;

    // Relative path this job acts on (never a secret); used for INFO logging so a
    // user watching the log sees real sync activity (DBSYNC-47).
    let job_path = job
        .source_path
        .as_deref()
        .or(job.target_path.as_deref())
        .unwrap_or("")
        .to_string();
    tracing::info!(
        job_id = job.id,
        job_type = %job.job_type,
        path = %job_path,
        attempt,
        "sync job started"
    );

    // DBSYNC-102 (review F5): captured only by the `"local_delete"` deferred
    // branch below, so the completion handler can tell a genuine delete from a
    // verification that found the path still there (or diverged) and kept it —
    // the latter must be logged and counted differently, not as "sync job
    // completed" / `record_job_processed()`.
    let mut local_delete_outcome: Option<crate::dropbox_transfer::DeferredDeleteOutcome> = None;

    let op_result: AppResult<()> = match job.job_type.as_str() {
        "upload" => job
            .source_path
            .as_deref()
            .ok_or_else(|| AppError::Sync("upload job missing source_path".to_string()))
            .and_then(|rel| upload(rel, job.id)),
        "delete" => job
            .target_path
            .as_deref()
            .or(job.source_path.as_deref())
            .ok_or_else(|| AppError::Sync("delete job missing target_path/source_path".to_string()))
            .and_then(|rel| {
                // Dehydration is never a Dropbox delete: if the path is now a cloud-only
                // placeholder, drop this job instead of deleting the remote file.
                if delete_suppressed_by_dehydration(state, rel) {
                    tracing::info!(rel, "remote delete suppressed: path is a cloud-only placeholder (dehydration, not a deletion)");
                    return Ok(());
                }
                delete_remote_file_internal(state, rel, job.delete_parent_rev.as_deref())?;
                // DBSYNC-66 folder-delete completeness: the delete settled
                // (Dropbox deleted the path; does not have it: `not_found` or,
                // since DBSYNC-116, a name it rejects as `malformed_path`; or kept
                // it on a rev-conflict, where the probe sees content and stops) —
                // so an emptied ancestor Dropbox never had is pruned locally too.
                // Walk up rel's ancestor chain pruning any empty
                // ancestor folder it just emptied out (locally + Dropbox +
                // known_folders). Best-effort: a prune failure must never fail
                // the delete job that already succeeded.
                if let Err(e) = crate::cloudsc_ops::prune_empty_deleted_ancestors(state, rel) {
                    tracing::warn!(rel, error = %e, "folder-delete completeness: ancestor prune failed (delete itself still succeeded)");
                }
                Ok(())
            }),
        "local_delete" => job
            .target_path
            .as_deref()
            .or(job.source_path.as_deref())
            .ok_or_else(|| {
                AppError::Sync("local_delete job missing target_path/source_path".to_string())
            })
            .and_then(|rel| {
                dispatch_local_delete(
                    job.delta_deferred,
                    || {
                        let outcome = crate::dropbox_transfer::verify_and_delete_local_file_core(
                            state,
                            job.id,
                            rel,
                            local_delete_lookup,
                        )?;
                        local_delete_outcome = Some(outcome);
                        Ok(())
                    },
                    || delete_local_file_internal(state, rel),
                )
            }),
        "download" => job
            .target_path
            .as_deref()
            .or(job.source_path.as_deref())
            .ok_or_else(|| AppError::Sync("download job missing target_path/source_path".to_string()))
            .and_then(|rel| {
                download_remote_file_internal(state, &normalize_dropbox_path(rel)?)
            }),
        // DBSYNC-99. The first job type that needs BOTH paths: every other arm reads one or
        // the other and falls back between them, which a move cannot do — `source_path` is
        // where the item was and `target_path` is where it is, and neither can stand in for
        // the other. Missing either is a programming error, not a transient failure.
        "move" => match (job.source_path.as_deref(), job.target_path.as_deref()) {
            (Some(from), Some(to)) if settle_stale_folder_move(state, from, to) => Ok(()),
            (Some(from), Some(to)) => move_remote(from, to).map(|()| {
                // `move_remote_file_internal` rewrites the index itself, and only once
                // Dropbox has confirmed — so there is nothing to do here on success, and
                // nothing to undo on failure. That order is the whole design; see its doc
                // comment for the six data-loss defects the opposite order produced.
            }),
            _ => Err(AppError::Sync(
                "move job missing source_path or target_path".to_string(),
            )),
        },
        "hydrate_cloudsc" => job
            .source_path
            .as_deref()
            .ok_or_else(|| AppError::Sync("hydrate_cloudsc job missing source_path".to_string()))
            .and_then(|rel| hydrate_cloudsc_placeholder_internal(state, rel).map(|_| ())),
        other => Err(AppError::Sync(format!("unknown job_type: {other}"))),
    };

    match op_result {
        // DBSYNC-102 (review F5): a deferred `local_delete` whose verification
        // KEPT the path (still exists on Dropbox, or diverged locally during the
        // grace window — see `verify_and_delete_local_file_core`'s F1 doc) is not
        // a completed delete. Its job row was already dropped by the core itself
        // (`cancel_verified_local_delete`), so `mark_job_completed` would be a
        // harmless no-op here anyway — but logging it as "sync job completed" and
        // counting it via `record_job_processed()` would tell an operator reading
        // the log (or the HITL tester grepping for exactly that line) that a
        // deletion happened when nothing was deleted.
        Ok(())
            if job.job_type == "local_delete"
                && local_delete_outcome
                    == Some(crate::dropbox_transfer::DeferredDeleteOutcome::Cancelled) =>
        {
            tracing::info!(
                job_id = job.id,
                job_type = %job.job_type,
                path = %job_path,
                "sync job kept (local_delete verification found the path still exists \
                 on Dropbox, or the on-disk file diverged during the grace window; \
                 nothing was deleted)"
            );
        }
        Ok(()) => {
            // DBSYNC-99: the source deletion a refused move owes is enqueued HERE and nowhere
            // else. It exists because this upload put the bytes at the destination — not
            // because it was given a higher id at enqueue time, which `pick_next_due_job`
            // honours only among DUE jobs and therefore does not guarantee at all.
            //
            // `Ok(())` from an upload is NOT proof the bytes landed — see
            // `settle_owed_source_deletion`, which checks rather than assumes, and which
            // never fails the job.
            if job.job_type == "upload" {
                if let Some(destination) = job.source_path.as_deref() {
                    crate::dropbox_transfer::settle_owed_source_deletion(
                        state,
                        job.id,
                        destination,
                    );
                }
            }
            state.db.mark_job_completed(job.id)?;
            if let Ok(mut engine) = state.sync_engine.lock() {
                engine.record_job_processed();
            }
            tracing::info!(
                job_id = job.id,
                job_type = %job.job_type,
                path = %job_path,
                "sync job completed"
            );
        }
        Err(err) => {
            apply_job_failure(state, &job, attempt, max_attempts, &err)?;
        }
    }

    // `refresh_queue_depth_internal` reconciles the engine's global error/health
    // from the DB, so per-job success no longer masks still-failed jobs.
    refresh_queue_depth_internal(state)?;
    Ok(true)
}

/// Record a failed job: decide retry-or-give-up, write the row, log it.
///
/// **Extracted so the behaviour can be asserted against a real `Db`** (DBSYNC-104, review
/// round 2). An earlier attempt extracted only the *decision* into `classify_job_failure`
/// and tested that; the review then replaced the drain's call site with the old logic and
/// the whole suite stayed green — the user-visible behaviour could be deleted from
/// production without a single test noticing. Moving the DB write in here shrinks the
/// untested surface to one line in `process_sync_queue_internal`: `apply_job_failure(...)`.
fn apply_job_failure(
    state: &AppState,
    job: &crate::storage::db::SyncJobRow,
    attempt: i64,
    max_attempts: i64,
    err: &AppError,
) -> AppResult<()> {
    let job_path = job
        .source_path
        .as_deref()
        .or(job.target_path.as_deref())
        .unwrap_or("");

    // The path the message should name is the one Dropbox rejected. For a move that is the
    // DESTINATION — `job_path` prefers `source_path`, so renaming `x.txt` to `a\b.txt` would
    // otherwise tell the user that `x.txt` contains a backslash, which it does not.
    //
    // Currently reachable only as a log field: `move_v2` reports destination problems under
    // `to/…` and `from_lookup/…`, never `path/…`, and the permanent marker is anchored to
    // `path/malformed_path` — so a move cannot take the `UnrepresentablePath` arm until a
    // real `move_v2` rejection body is recorded and the marker widened (review round 2).
    let offending_path = job
        .target_path
        .as_deref()
        .filter(|_| job.job_type == "move")
        .unwrap_or(job_path);

    match classify_job_failure(err, attempt, max_attempts) {
        // DBSYNC-102 (review F2): a delta-deferred `local_delete` that exhausts its
        // retries (almost always a lookup failure while offline) is DROPPED, not
        // marked `failed`. A `failed` row here would pin the tray to a permanent
        // Error, render a false "deletion failed" row in the activity flyout for a
        // file that was never actually deleted, and — being the LOWEST-id
        // `local_delete` for its path — drain ahead of any job the user created
        // since (e.g. an edit's `upload`) the next time "Retry failed jobs" is
        // pressed, unlinking that edit before the upload ever ran. Dropping it loses
        // nothing: a genuine remote deletion is re-derived by the periodic 300s
        // snapshot sweep, which enqueues a fresh, verified (DBSYNC-103 #189) `local_delete` through
        // the DBSYNC-64 breaker.
        JobFailure::Permanent(PermanentReason::AttemptsExhausted)
            if job.job_type == "local_delete" && job.delta_deferred =>
        {
            tracing::warn!(
                job_id = job.id,
                path = %job_path,
                attempt,
                error = %err,
                "DBSYNC-102: deferred local_delete exhausted its retries — dropping the \
                 job instead of leaving it `failed`; a genuine delete is re-derived by \
                 the periodic snapshot sweep"
            );
            state.db.drop_exhausted_deferred_local_delete(job.id)?;
        }
        JobFailure::Permanent(reason) => {
            let msg = match reason {
                PermanentReason::UnrepresentablePath => {
                    unrepresentable_path_message(offending_path)
                }
                PermanentReason::AttemptsExhausted => format!("job {} failed: {err}", job.id),
            };
            tracing::error!(
                job_id = job.id,
                job_type = %job.job_type,
                path = %offending_path,
                attempt,
                error = %err,
                reason = reason.as_log_str(),
                "sync job failed permanently"
            );
            state.db.mark_job_failed(job.id, attempt, Some(&msg))?;
            // DBSYNC-111: a folder move that ended `failed` (quota, persistent 5xx, ...) is
            // recorded like a refusal, so the correlators stop proposing the same pair on
            // every scan (each proposal settled the destination's fresh uploads, and a
            // local-only edit there never synced). "Retry failed jobs" re-queues the move
            // itself; if it then lands, `apply_confirmed_move` rewrites the sidecars.
            if job.job_type == "move" {
                if let (Some(from), Some(to)) =
                    (job.source_path.as_deref(), job.target_path.as_deref())
                {
                    let is_folder = state
                        .db
                        .list_known_folders()
                        .is_ok_and(|folders| folders.iter().any(|f| f == from));
                    if is_folder {
                        if let Err(e) = state.db.record_refused_move(from, to) {
                            tracing::warn!(error = %e, "could not record a failed folder move");
                        }
                    }
                }
            }
        }
        JobFailure::Retry => {
            let wait_secs = backoff_seconds(attempt);
            let retry_at = (Utc::now() + Duration::seconds(wait_secs)).to_rfc3339();
            let msg = format!(
                "job {} retry scheduled in {}s (attempt {}): {err}",
                job.id, wait_secs, attempt
            );
            tracing::warn!(
                job_id = job.id,
                job_type = %job.job_type,
                path = %job_path,
                attempt,
                wait_secs,
                error = %err,
                "sync job failed; retry scheduled"
            );
            state
                .db
                .mark_job_retry_wait(job.id, attempt, &retry_at, Some(&msg))?;
        }
    }
    Ok(())
}

/// Why a job is being failed rather than retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermanentReason {
    /// Dropbox will never accept this path, so waiting cannot help (DBSYNC-104).
    UnrepresentablePath,
    /// An otherwise-retryable error that has used up its attempts.
    AttemptsExhausted,
}

impl PermanentReason {
    pub(crate) fn as_log_str(self) -> &'static str {
        match self {
            PermanentReason::UnrepresentablePath => "unrepresentable_path",
            PermanentReason::AttemptsExhausted => "attempts_exhausted",
        }
    }
}

/// What to do with a failed job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobFailure {
    Permanent(PermanentReason),
    Retry,
}

/// The whole retry-or-give-up decision, as a pure function of the error and the attempt
/// count (DBSYNC-104).
///
/// Extracted from the drain deliberately. The behaviour it encodes — "a path Dropbox will
/// never accept is not worth five attempts" — shipped once with no test that reached it:
/// disabling the branch left the suite entirely green, because the only coverage was on
/// the classifier in isolation. A pure function can be asserted directly, so the decision
/// is constrained rather than merely commented.
pub(crate) fn classify_job_failure(err: &AppError, attempt: i64, max_attempts: i64) -> JobFailure {
    if err.is_unrepresentable_path() {
        // No backoff will make Dropbox accept this name. Retrying costs five attempts
        // and then reports a generic permanent error instead of a fixable one.
        return JobFailure::Permanent(PermanentReason::UnrepresentablePath);
    }
    if attempt >= max_attempts {
        return JobFailure::Permanent(PermanentReason::AttemptsExhausted);
    }
    JobFailure::Retry
}

/// The user-facing text for a path Dropbox refuses to store.
///
/// Worded from the `malformed_path` tag rather than from the one cause that was probed.
/// The tag also covers `< > : " | ? *`, a trailing space or period, and over-long
/// components — naming only the backslash would tell someone with a file called
/// `report?.txt` to remove a character that is not there.
pub(crate) fn unrepresentable_path_message(path: &str) -> String {
    format!(
        "\"{path}\" cannot sync: Dropbox will not accept this file name. \
         Rename it — names cannot contain \\ / : ? * \" < > |, or end with a space or a period."
    )
}

/// Whether `p` is **confirmed** absent, as opposed to merely unreadable (DBSYNC-56).
///
/// `Path::exists()` collapses every error into `false`, so a permission denial, a Windows
/// sharing violation, or an editor's atomic save caught mid-rename all read as "gone". This
/// is the same distinction `classify_path` and the upload path already make for exactly that
/// reason (DBSYNC-55): only a confirmed `NotFound` means gone.
///
/// The consequence here is milder than in the sync paths — the worst case is resolving a
/// failed job that should have stayed failed, at startup only — but there is no reason for
/// two answers to the same question to live in one codebase.
fn is_confirmed_absent(p: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(p),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

/// Startup cleanup (DBSYNC-55): forget editor-temp files a previous build tracked,
/// and resolve failed `upload` jobs whose source is a temp file or no longer
/// exists, so a phantom "Error" clears without a manual reset. Returns the number
/// of rows/jobs cleaned.
pub(crate) fn cleanup_stale_upload_state(state: &AppState) -> AppResult<usize> {
    let mut cleaned = 0usize;

    // 1) Drop tracked editor-temp index rows + known-folder rows — they should
    //    never have been tracked (and a stale temp-named folder row could trigger a
    //    recursive remote delete). Use the BUILT-IN ignore predicate (OS junk +
    //    editor temps), NOT the combined one: a user-defined ignore glob (DBSYNC-36)
    //    can match a real, already-synced file, and this cleanup must never strip
    //    such a file's index row (that would make it look "new" and re-download/
    //    churn). This also decouples the cleanup from user-glob load ordering.
    for row in state.db.list_local_files()? {
        if is_builtin_ignored_local_path(&row.relative_path) {
            state.db.remove_local_file(&row.relative_path)?;
            cleaned += 1;
        }
    }
    for folder_rel in state.db.list_known_folders()? {
        if is_builtin_ignored_local_path(&folder_rel) {
            state.db.remove_known_folder(&folder_rel)?;
            cleaned += 1;
        }
    }

    // 2) Resolve failed upload jobs whose source is a temp file or is gone on disk
    //    (a genuine failure with an existing, non-temp source is left alone to retry).
    //    Only trust "missing" when the sync root is actually mounted — otherwise an
    //    unmounted removable/network drive would look like "everything deleted" and
    //    we'd wrongly resolve real failures (whose optimistic index rows would then
    //    never re-detect the un-uploaded edit).
    let folder = state.db.get_sync_folder()?;
    let root_mounted = folder
        .as_deref()
        .map(|f| Path::new(f).is_dir())
        .unwrap_or(false);
    for job in state.db.list_recent_jobs(10_000)? {
        if job.job_type != "upload" || job.status != "failed" {
            continue;
        }
        let Some(src) = job.source_path.as_deref() else {
            continue;
        };
        let missing = root_mounted
            && folder
                .as_deref()
                .and_then(|f| safe_join(Path::new(f), src).ok())
                .map(|p| is_confirmed_absent(&p))
                .unwrap_or(false);
        if is_editor_temp_path(src) || missing {
            state.db.mark_job_completed(job.id)?;
            cleaned += 1;
        }
    }

    // 3) Resolve failed `hydrate_cloudsc` jobs whose `.cloudsc` placeholder (in
    //    `source_path`) no longer exists — the file was already hydrated, or (after
    //    the DBSYNC-59 transition) converted to a native CfAPI placeholder, so the
    //    old `.cloudsc` is gone and this job can only ever re-fail. Left un-resolved
    //    it keeps `latest_failed_error` set and pins the tray to Error (DBSYNC-32).
    //    Same `root_mounted` guard: never treat a placeholder as "gone" on an
    //    unmounted drive. No filesystem/remote mutation — only the job row changes.
    for job in state.db.list_recent_jobs(10_000)? {
        if job.job_type != "hydrate_cloudsc" || job.status != "failed" {
            continue;
        }
        let Some(src) = job.source_path.as_deref() else {
            continue;
        };
        let missing = root_mounted
            && folder
                .as_deref()
                .and_then(|f| safe_join(Path::new(f), src).ok())
                .map(|p| is_confirmed_absent(&p))
                .unwrap_or(false);
        if missing {
            state.db.mark_job_completed(job.id)?;
            cleaned += 1;
        }
    }
    Ok(cleaned)
}

/// User's choice for resolving a conflict (DBSYNC-35). Parsed from the IPC string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConflictAction {
    KeepLocal,
    UseRemote,
    KeepBoth,
}

impl ConflictAction {
    pub(crate) fn parse(s: &str) -> AppResult<Self> {
        match s {
            "keep_local" => Ok(Self::KeepLocal),
            "use_remote" => Ok(Self::UseRemote),
            "keep_both" => Ok(Self::KeepBoth),
            other => Err(AppError::Sync(format!("unknown conflict action: {other}"))),
        }
    }
}

/// Resolve one conflict per the user's choice (DBSYNC-35). Acts on the copies the
/// auto-resolver already produced, so no version is ever the only casualty — except
/// `UseRemote` in the remote-deleted scenario, which the UI double-confirms.
///
/// Data-safety: local deletions untrack the index row BEFORE removing the file
/// (mirrors dehydrate) so a racing scan never reads the removal as a tracked-file
/// deletion and propagates a spurious Dropbox delete. Remote mutations go through
/// the job queue (retries + the dehydration-suppression guard). A double click is a
/// no-op — `get_unresolved_conflict` returns `None` once the row is resolved.
pub(crate) fn resolve_conflict_internal(
    state: &AppState,
    id: i64,
    action: ConflictAction,
) -> AppResult<()> {
    let Some(conflict) = state.db.get_unresolved_conflict(id)? else {
        return Ok(());
    };
    // DBSYNC-98: without the folder pipeline a conflict is a Finder edit kept beside Dropbox's version,
    // both already ordinary files in Finder. Keeping both is the only answer, and it leaves nothing to
    // do but close the conflict; the other two are for the user to make in Finder (CTO review of #240).
    if !crate::platform::sidecar_pipeline() {
        return match action {
            ConflictAction::KeepBoth => state.db.mark_conflict_resolved(id),
            _ => Err(AppError::Sync(crate::platform::NO_SIDECARS.to_string())),
        };
    }
    let folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;
    let root = Path::new(&folder);
    let primary_rel = conflict.local_path.as_str();
    let copy_rel = conflict.conflicted_copy_path.as_deref();

    match (action, copy_rel, conflict.remote_deleted) {
        // ── Keep Local ──────────────────────────────────────────────────────────
        // Promote the preserved local edit (the conflicted copy) over the primary and
        // push it to Dropbox, then drop the now-redundant copy from the remote.
        (ConflictAction::KeepLocal, Some(copy_rel), _) => {
            let copy_abs = safe_join(root, copy_rel)?;
            let primary_abs = safe_join(root, primary_rel)?;
            // DBSYNC-114: on an upload-collision conflict the primary has no local row (it was
            // untracked to make room for Dropbox's version) and a sweep may have planted
            // `<primary>.cloudsc` for that version. The user has seen both and chose theirs,
            // so the promoted file must be allowed to REPLACE Dropbox's version on purpose:
            // the clobber guard (no row, or a first-upload marker) would otherwise meet the
            // foreign file again, make another conflicted copy, and the delete queued below
            // would then remove the first copy from Dropbox.
            let promoted = copy_abs.exists();
            if promoted {
                let sidecar = {
                    let mut s = primary_abs.clone().into_os_string();
                    s.push(".cloudsc");
                    std::path::PathBuf::from(s)
                };
                match std::fs::remove_file(&sidecar) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(AppError::Io(format!(
                            "failed removing the placeholder of the replaced version: {e}"
                        )));
                    }
                }
                std::fs::rename(&copy_abs, &primary_abs)
                    .map_err(|e| AppError::Io(format!("failed promoting conflicted copy: {e}")))?;
                state.db.remove_local_file(copy_rel)?;
            }
            // Only when a copy was actually promoted: with no copy (the user deleted or moved
            // it and made a new file at the primary path) the bytes were never reviewed, so the
            // row and marker stay as they are and the upload below keeps its collision guard.
            if promoted && primary_abs.is_file() {
                // Track the promoted bytes as the primary's own: no guard (the marker is
                // cleared), and the upload below compares Dropbox's hash with THESE bytes, not
                // with a row that still describes Dropbox's version (that would skip the send
                // as "identical"), so it sends.
                let (hash, size, modified) = hash_file(&primary_abs)?;
                state
                    .db
                    .upsert_local_file(primary_rel, &hash, size, modified)?;
                state.db.clear_upload_unconfirmed(primary_rel)?;
            }
            state
                .db
                .enqueue_job("upload", Some(primary_rel), Some(primary_rel))?;
            if state.db.get_remote_file(copy_rel)?.is_some() {
                state
                    .db
                    .enqueue_job("delete", Some(copy_rel), Some(copy_rel))?;
            }
        }
        // No copy (remote-deleted scenario): the local primary IS the version to keep
        // — re-upload it to restore the remote.
        (ConflictAction::KeepLocal, None, _) => {
            state
                .db
                .enqueue_job("upload", Some(primary_rel), Some(primary_rel))?;
        }

        // ── Use Remote ──────────────────────────────────────────────────────────
        // Copy exists → the primary already holds the remote content; discard the
        // preserved local edit (delete the copy locally, and remotely if uploaded).
        (ConflictAction::UseRemote, Some(copy_rel), _) => {
            let copy_abs = safe_join(root, copy_rel)?;
            state.db.remove_local_file(copy_rel)?; // untrack before delete
            if copy_abs.exists() {
                std::fs::remove_file(&copy_abs)
                    .map_err(|e| AppError::Io(format!("failed removing conflicted copy: {e}")))?;
            }
            if state.db.get_remote_file(copy_rel)?.is_some() {
                state
                    .db
                    .enqueue_job("delete", Some(copy_rel), Some(copy_rel))?;
            }
        }
        // Remote was deleted and there is no copy: "follow remote" means discarding the
        // diverged local file. The UI double-confirms this destructive choice.
        (ConflictAction::UseRemote, None, true) => {
            let primary_abs = safe_join(root, primary_rel)?;
            state.db.remove_local_file(primary_rel)?; // untrack before delete
            state.db.remove_remote_file(primary_rel)?;
            if primary_abs.exists() {
                std::fs::remove_file(&primary_abs)
                    .map_err(|e| AppError::Io(format!("failed removing local file: {e}")))?;
            }
        }
        // Remote present, no copy: the primary already equals the remote — nothing to
        // discard.
        (ConflictAction::UseRemote, None, false) => {}

        // ── Keep Both ───────────────────────────────────────────────────────────
        // Copy exists: both versions live on disk; upload the copy so both reach
        // Dropbox promptly (the scan would eventually do this anyway).
        (ConflictAction::KeepBoth, Some(copy_rel), _) => {
            if safe_join(root, copy_rel)?.exists() {
                state
                    .db
                    .enqueue_job("upload", Some(copy_rel), Some(copy_rel))?;
            }
        }
        // Remote deleted, no copy: there is no second version to keep — restore the
        // remote from the local primary (degenerates to Keep Local).
        (ConflictAction::KeepBoth, None, true) => {
            state
                .db
                .enqueue_job("upload", Some(primary_rel), Some(primary_rel))?;
        }
        (ConflictAction::KeepBoth, None, false) => {}
    }

    state.db.mark_conflict_resolved(id)?;
    // Recompute error/overlay state so the resolved path stops being flagged.
    refresh_queue_depth_internal(state)?;
    Ok(())
}

pub(crate) fn run_sync_tick_internal(state: &AppState) -> AppResult<SyncTickResult> {
    let enqueued_jobs = scan_local_changes_internal(state)?;
    if enqueued_jobs > 0 {
        tracing::info!(count = enqueued_jobs, "enqueued local changes for sync");
    }

    // Drain up to `SYNC_BATCH_CAP` due jobs in this tick instead of exactly one,
    // so large backlogs make real progress every 60s. Mirrors the drain loop in
    // `open_handlers::spawn_drain_sync_queue_if_idle`: `Ok(true)` keeps draining,
    // `Ok(false)` means the queue is empty (or nothing is due yet). Per-job
    // failures are handled inside `process_sync_queue_internal` (marked
    // retry_wait/failed, still `Ok(true)`); an `Err(_)` here is an infra/DB
    // error, so we stop this tick's drain and let the next tick retry, without
    // aborting the tick itself.
    let mut processed_job = false;
    for _ in 0..SYNC_BATCH_CAP {
        match process_sync_queue_internal(state) {
            Ok(true) => processed_job = true,
            Ok(false) => break,
            Err(e) => {
                tracing::error!(error = %e, "process_sync_queue failed (sync tick)");
                break;
            }
        }
    }

    let scanned_files = state.db.list_local_files()?.len();
    // Only summarise a tick that actually did something, so the idle 60s poll
    // doesn't spam the log (DBSYNC-47).
    if enqueued_jobs > 0 || processed_job {
        tracing::info!(
            scanned_files,
            enqueued_jobs,
            processed_job,
            "sync tick complete"
        );
    }
    Ok(SyncTickResult {
        scanned_files,
        enqueued_jobs,
        processed_job,
    })
}

/// Run the full sync cycle: local scan + queue drain, THEN the remote
/// materialization sweep. Ordering is load-bearing — the tick must run
/// first so a local folder deletion's `delete` job drains (deleting the
/// folder remotely) BEFORE discovery runs; otherwise discovery would see
/// the still-orphaned remote folder and re-create its `.cloudsc`
/// placeholder (DBSYNC-66). Callers own the `sync_running` gate; this
/// helper does not touch it.
pub(crate) fn full_sync_cycle(state: &AppState) {
    let _ = run_sync_tick_internal(state);
    match crate::cloudsc_ops::index_materialized_folders_as_cloudsc_placeholders_internal(state) {
        Ok(n) if n > 0 => tracing::info!(count = n, "indexed new remote placeholder(s)"),
        Ok(_) => {}
        Err(e) => tracing::error!(error = %e, "remote placeholder indexing failed"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use chrono::{Duration, Utc};
    use tempfile::tempdir;

    use super::{
        block_mass_deletion, cleanup_stale_upload_state, clear_mass_delete_blocked,
        covered_by_active_job, is_mass_deletion, mass_delete_pause_active, pending_delete_covering,
        process_changed_paths, resolve_conflict_internal, run_sync_tick_internal,
        scan_local_changes_only, ConflictAction, MassDeleteSource, SYNC_BATCH_CAP,
    };
    use crate::error::AppResult;
    use crate::path_util::PrefixFilter;
    use crate::state::AppState;
    use crate::storage::db::Db;
    use crate::storage::secure_store::SecureStore;
    use crate::sync::engine::SyncEngine;

    /// Builds an `AppState` backed by an isolated temp DB, with `sync_folder`
    /// pointed at a separate, empty temp directory (kept apart from the DB file
    /// itself, so `scan_local_changes_internal`'s directory walk never picks up
    /// the SQLite file as a "local change"). Using only "local_delete" jobs
    /// targeting non-existent relative paths keeps these tests free of any
    /// Dropbox network I/O: `delete_local_file_internal` no-ops when the local
    /// file is absent, and `refresh_remote_index_and_enqueue_downloads_internal`
    /// short-circuits (no network call) whenever `local_file_index` is empty,
    /// which it stays here since we enqueue jobs directly instead of going
    /// through the local file scan.
    fn build_state(root: &std::path::Path) -> AppState {
        let sync_folder = root.join("synced");
        std::fs::create_dir_all(&sync_folder).expect("create sync folder");
        let db_path = root.join("db").join("app.db");
        std::fs::create_dir_all(db_path.parent().unwrap()).expect("create db dir");
        let db = Db::new_at(&db_path).expect("db init");
        db.set_sync_folder(&sync_folder.to_string_lossy())
            .expect("set sync folder");
        AppState {
            secure_store: SecureStore::new(),
            db: Arc::new(db),
            sync_engine: Arc::new(Mutex::new(SyncEngine::new())),
            token_cache: Arc::new(Mutex::new(None)),
            scheduler_started: Arc::new(Mutex::new(false)),
            oauth_listener: Arc::new(Mutex::new(None)),
            sync_running: Arc::new(AtomicBool::new(false)),
            token_refresh_lock: Arc::new(Mutex::new(())),
            http_client: crate::state::build_http_client(),
        }
    }

    // ── answers to the breaker's Finder question (DBSYNC-95) ───────────────────────────────

    fn hold_finder(state: &AppState) {
        state
            .db
            .set_app_config(super::MASS_DELETE_BLOCKED_FINDER_KEY, "held")
            .unwrap();
    }

    fn override_set(state: &AppState) -> bool {
        state
            .db
            .get_app_config(super::MASS_DELETE_OVERRIDE_KEY)
            .unwrap()
            .as_deref()
            == Some("1")
    }

    /// Measured live: a Restore click left over from an earlier question refused a new selection the
    /// moment it was held.
    ///
    /// Proof this test can fail: recording the answer without checking for a held question.
    #[test]
    fn an_answer_with_no_question_open_answers_nothing() {
        let dir = tempdir().unwrap();
        let state = build_state(dir.path());

        super::answer_mass_deletion(&state, false, true).unwrap();
        super::answer_mass_deletion(&state, true, true).unwrap();
        super::answer_mass_deletion(&state, true, false).unwrap();
        hold_finder(&state);

        assert_eq!(super::take_finder_answer(&state).unwrap(), None);
        assert!(
            !override_set(&state),
            "nor does it authorise the sync folder's next one"
        );
    }

    /// One key: the last click wins, and the answer is consumed once.
    ///
    /// Proof this test can fail: two flags read confirm-first delete what the user asked to restore.
    #[test]
    fn the_last_finder_answer_wins_and_is_consumed_once() {
        let dir = tempdir().unwrap();
        let state = build_state(dir.path());
        hold_finder(&state);

        super::answer_mass_deletion(&state, true, true).unwrap();
        super::answer_mass_deletion(&state, false, true).unwrap();

        assert!(
            !override_set(&state),
            "a Finder answer must not release the sync folder"
        );
        assert_eq!(super::take_finder_answer(&state).unwrap(), Some(false));
        assert_eq!(super::take_finder_answer(&state).unwrap(), None);
    }

    /// A conflict from a Finder edit can be closed on macOS, where both files are already in Finder, and
    /// nothing else is attempted there.
    ///
    /// Proof this test can fail: without the `sidecar_pipeline` arm every action reaches the folder code.
    #[test]
    fn a_finder_conflict_is_closed_by_keeping_both_and_nothing_else() {
        let dir = tempdir().unwrap();
        let state = build_state(dir.path());
        state
            .db
            .add_conflict(
                "docs/a.txt",
                "docs/a.txt",
                "file_provider_stale_edit",
                Some("docs/a (conflicted copy 1).txt"),
                false,
            )
            .unwrap();
        let id = state.db.list_recent_conflicts(10).unwrap()[0].id;

        crate::platform::without_sidecar_pipeline(|| {
            assert!(
                super::resolve_conflict_internal(&state, id, super::ConflictAction::KeepLocal)
                    .is_err()
            );
            assert!(
                super::resolve_conflict_internal(&state, id, super::ConflictAction::UseRemote)
                    .is_err()
            );
            assert!(state.db.get_unresolved_conflict(id).unwrap().is_some());
            super::resolve_conflict_internal(&state, id, super::ConflictAction::KeepBoth).unwrap();
        });
        assert!(state.db.get_unresolved_conflict(id).unwrap().is_none());
    }

    /// A Mac past the cutover (no folder left) whose breaker still held a sync-folder question: the
    /// startup forget drops it, so the Finder question shows and its answer counts. The case found in the
    /// CTO review of #240; the first launch after the cutover, with the folder still set, goes the same
    /// way.
    ///
    /// Proof this test can fail: without `forget_sync_folder_breaker`, or with it below the "no folder"
    /// return, the keys stay and the answer is ignored.
    #[test]
    fn a_held_sync_folder_question_does_not_outlive_the_cutover() {
        for folder_left in [false, true] {
            let dir = tempdir().unwrap();
            let state = build_state(dir.path());
            if !folder_left {
                state.db.clear_sync_folder().unwrap();
            }
            for key in [
                super::MASS_DELETE_BLOCKED_SCAN_KEY,
                super::MASS_DELETE_BLOCKED_REMOTE_KEY,
                super::MASS_DELETE_OVERRIDE_KEY,
            ] {
                state.db.set_app_config(key, "1").unwrap();
            }
            crate::platform::without_sidecar_pipeline(|| {
                crate::platform::forget_sync_folder(&state.db).unwrap();
            });
            for key in [
                super::MASS_DELETE_BLOCKED_SCAN_KEY,
                super::MASS_DELETE_BLOCKED_REMOTE_KEY,
                super::MASS_DELETE_OVERRIDE_KEY,
            ] {
                assert_eq!(state.db.get_app_config(key).unwrap(), None, "{key}");
            }
            hold_finder(&state);

            assert!(super::finder_question_on_screen(&state).unwrap());
            super::answer_mass_deletion(&state, true, true).unwrap();
            assert_eq!(super::take_finder_answer(&state).unwrap(), Some(true));
        }
    }

    /// DBSYNC-127: an answer nobody has taken yet (every waiting delete gave up) is shown as given, so the
    /// banner does not ask again; it is the question on screen that counts.
    ///
    /// Proof this test can fail: reading the Finder answer while the sync folder's question is on top, or
    /// not reading it at all.
    #[test]
    fn an_answer_waiting_to_be_taken_is_pending_for_its_own_question() {
        let dir = tempdir().unwrap();
        let state = build_state(dir.path());
        hold_finder(&state);
        assert!(!super::mass_delete_answer_pending(&state).unwrap());
        super::answer_mass_deletion(&state, true, true).unwrap();
        assert!(super::mass_delete_answer_pending(&state).unwrap());
        assert_eq!(super::take_finder_answer(&state).unwrap(), Some(true));
        assert!(!super::mass_delete_answer_pending(&state).unwrap(), "taken");

        super::answer_mass_deletion(&state, false, true).unwrap();
        state
            .db
            .set_app_config(super::MASS_DELETE_BLOCKED_SCAN_KEY, "held")
            .unwrap();
        assert!(
            !super::mass_delete_answer_pending(&state).unwrap(),
            "the sync folder's question is on screen, unanswered"
        );
        super::answer_mass_deletion(&state, true, false).unwrap();
        assert!(super::mass_delete_answer_pending(&state).unwrap());
    }

    /// The banner shows the sync folder's question first. A click answers the question the user saw,
    /// and only while it is still the one on screen: found in review, a Finder confirmation could
    /// release a sync-folder question that appeared while the dialog was open.
    ///
    /// Proof this test can fail: answering whichever question is on top when the click lands.
    #[test]
    fn a_click_answers_only_the_question_it_was_given_for() {
        let dir = tempdir().unwrap();
        let state = build_state(dir.path());
        hold_finder(&state);
        state
            .db
            .set_app_config(super::MASS_DELETE_BLOCKED_SCAN_KEY, "held")
            .unwrap();
        assert!(!super::finder_question_on_screen(&state).unwrap());

        super::answer_mass_deletion(&state, true, true).unwrap();
        assert!(
            !override_set(&state),
            "the Finder click does not release the sync folder"
        );
        assert_eq!(
            super::take_finder_answer(&state).unwrap(),
            None,
            "nor Finder, no longer on screen"
        );

        super::answer_mass_deletion(&state, true, false).unwrap();
        assert!(override_set(&state));
    }

    /// An answer recorded before a question is asked does not answer it.
    ///
    /// Proof this test can fail: not clearing the answer when the question opens.
    #[test]
    fn opening_a_question_forgets_earlier_answers() {
        let dir = tempdir().unwrap();
        let state = build_state(dir.path());
        hold_finder(&state);
        super::answer_mass_deletion(&state, false, true).unwrap();

        super::forget_finder_answers(&state).unwrap();

        assert_eq!(super::take_finder_answer(&state).unwrap(), None);
    }

    /// The burst a question was about lives in memory: after a restart nobody waits for its answer, so
    /// the banner and any answer go.
    ///
    /// Proof this test can fail: leaving the flag set keeps a banner nobody can resolve.
    #[test]
    fn a_restart_drops_the_last_runs_question() {
        let dir = tempdir().unwrap();
        let state = build_state(dir.path());
        hold_finder(&state);
        super::answer_mass_deletion(&state, true, true).unwrap();

        super::reset_finder_question(&state).unwrap();

        assert!(!super::finder_deletions_held(&state).unwrap());
        assert_eq!(super::take_finder_answer(&state).unwrap(), None);
    }

    // -------------------------------------------------------------------------------
    // `pending_delete_covering` (DBSYNC-102 #175): pure predicate, no `AppState`, no
    // database, no `AppState`-backed job at all. Exercises the four cases named in
    // #175's acceptance criteria directly.
    // -------------------------------------------------------------------------------

    /// Covering job is exactly `local_delete` on the dropped path itself → warn, and
    /// the returned covering target is that same path.
    #[test]
    fn pending_delete_covering_warns_when_the_covering_job_is_a_local_delete() {
        let pending = vec![("shared/stale.txt".to_string(), "local_delete".to_string())];

        assert_eq!(
            pending_delete_covering("shared/stale.txt", &pending),
            Some("shared/stale.txt"),
            "a pending local_delete covering the exact dropped path must be reported"
        );
    }

    /// Covering job is a `download` or an `upload` on the exact same path → no warn.
    /// This is the ordinary double-enqueue guard `covered_by_active_job` exists for,
    /// and it must stay silent — the whole point of this predicate is to NOT add noise
    /// to that normal path.
    #[test]
    fn pending_delete_covering_does_not_warn_for_a_download_or_an_upload() {
        let downloading = vec![("shared/busy.txt".to_string(), "download".to_string())];
        assert_eq!(
            pending_delete_covering("shared/busy.txt", &downloading),
            None,
            "a covering download must never be reported as this residual"
        );

        let uploading = vec![("shared/busy.txt".to_string(), "upload".to_string())];
        assert_eq!(
            pending_delete_covering("shared/busy.txt", &uploading),
            None,
            "a covering upload must never be reported as this residual"
        );
    }

    /// The cover is prefix-shaped: the pending `local_delete` names an ANCESTOR
    /// folder, not the dropped file's exact path — mirroring
    /// `covered_by_active_job`'s own prefix semantics (DBSYNC-99 round 5) so a
    /// `local_delete` queued for a folder still counts as covering a descendant.
    #[test]
    fn pending_delete_covering_warns_when_the_cover_is_an_ancestor_folder_delete() {
        let pending = vec![("shared/folder".to_string(), "local_delete".to_string())];

        assert_eq!(
            pending_delete_covering("shared/folder/child.txt", &pending),
            Some("shared/folder"),
            "a local_delete queued for an ancestor folder must cover a descendant file, \
             exactly like covered_by_active_job's own prefix rule"
        );
    }

    /// Not covered by anything at all → no warn. Also guards the prefix test against
    /// a false positive on a mere string-prefix (not a true path-separator boundary):
    /// `shared/folder2.txt` shares the literal prefix `shared/folder` with the pending
    /// delete's target but is NOT a descendant of it (no `/` at the boundary), so it
    /// must not be reported.
    #[test]
    fn pending_delete_covering_does_not_warn_when_not_covered_at_all() {
        let pending = vec![("shared/folder".to_string(), "local_delete".to_string())];

        assert_eq!(
            pending_delete_covering("unrelated/path.txt", &pending),
            None,
            "a path with no covering pending job at all must not be reported"
        );
        assert_eq!(
            pending_delete_covering("shared/folder2.txt", &pending),
            None,
            "a literal string-prefix match that is not a true path-separator boundary \
             must not be mistaken for a descendant"
        );
        assert_eq!(
            pending_delete_covering("shared/anything.txt", &[]),
            None,
            "an empty pending list covers nothing"
        );
    }

    /// DBSYNC-102 — `covered_by_active_job` and `pending_delete_covering` both answer
    /// "is this path the prefix itself, or a path-separated descendant of it?". They
    /// once carried two independent copies of that arithmetic, which could silently
    /// disagree; both now call `path_covered_by`, so the boundary rule lives in one
    /// place.
    ///
    /// What this test still pins is the rule itself, through both callers: every row
    /// of the shared table is checked against a fixed `expected` value on each side.
    /// Because the two sides now share the helper, an edit to `path_covered_by` moves
    /// them together, so it is the per-row `expected` assertions that fire, not the
    /// "they agree" one. That one would only fire if a caller stopped delegating to
    /// the helper and grew its own rule again.
    ///
    /// Proof this test can fail: dropping the separator check in `path_covered_by`
    /// (treating ANY shared string prefix as coverage) fails the
    /// `"shared/folder2.txt"` vs `"shared/folder"` row on both sides.
    #[test]
    fn covered_by_active_job_and_pending_delete_covering_agree_on_the_prefix_rule() {
        // (path, the single active/pending target, expect both to report "covered")
        let cases: &[(&str, &str, bool)] = &[
            ("shared/stale.txt", "shared/stale.txt", true), // exact match
            ("shared/folder/child.txt", "shared/folder", true), // true descendant
            ("shared/folder2.txt", "shared/folder", false), // literal prefix, no separator
            ("unrelated/path.txt", "shared/folder", false), // unrelated entirely
            ("shared/folder", "shared/folder/deeper", false), // path shorter than the target
            ("shared", "shared/folder", false),             // ditto, boundary case
            ("", "a", false),                               // empty path
        ];

        for (path, target, expected) in cases {
            let mut active = HashSet::new();
            active.insert(target.to_string());
            let active_says = covered_by_active_job(path, &active);

            let pending = vec![(target.to_string(), "local_delete".to_string())];
            let pending_says = pending_delete_covering(path, &pending).is_some();

            assert_eq!(
                active_says, *expected,
                "covered_by_active_job({path:?}, {{{target:?}}}) expected {expected}"
            );
            assert_eq!(
                pending_says, *expected,
                "pending_delete_covering({path:?}, [({target:?}, local_delete)]) expected {expected}"
            );
            assert_eq!(
                active_says, pending_says,
                "covered_by_active_job and pending_delete_covering disagree for \
                 path={path:?} target={target:?} — their prefix rules have drifted apart"
            );
        }
    }

    /// DBSYNC-56, the half that matters: marking the row must actually cause a re-upload.
    ///
    /// This is the recovery, seen from the scan's side. Without the marker the row would
    /// hold the same hash the file on disk has, `prev.hash != hash` would be false, and the
    /// scan would walk straight past a file whose content Dropbox has never received.
    #[test]
    fn a_row_marked_for_rescan_is_re_detected_and_re_uploaded() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let folder = state.db.get_sync_folder().unwrap().unwrap();
        let target = std::path::Path::new(&folder).join("report.docx");
        std::fs::write(&target, b"the edit that must not be lost").expect("write");

        // The state the cancelled upload leaves behind: the row exists, its hash is
        // unusable, and the file on disk is the content nobody has uploaded.
        state
            .db
            .upsert_local_file("report.docx", "H2", 30, 0)
            .expect("seed row");
        state
            .db
            .mark_local_file_for_rescan("report.docx")
            .expect("mark it");

        let enqueued = scan_local_changes_only(&state).expect("scan");

        assert_eq!(enqueued, 1, "the marked row must be re-detected");
        let uploads: Vec<String> = state
            .db
            .list_recent_jobs(100)
            .expect("jobs")
            .into_iter()
            .filter(|j| j.job_type == "upload")
            .filter_map(|j| j.target_path)
            .collect();
        assert_eq!(uploads, vec!["report.docx".to_string()]);

        // And the marker is gone afterwards: the scan wrote the real hash back, so the
        // next tick does not re-upload the same file forever.
        let row = state.db.get_local_file("report.docx").unwrap().unwrap();
        assert_ne!(row.hash, Db::HASH_NEEDS_RESCAN);
    }

    #[test]
    fn is_confirmed_absent_distinguishes_missing_from_present() {
        let tmp = tempdir().expect("tempdir");
        let present = tmp.path().join("here.txt");
        std::fs::write(&present, b"x").expect("write");
        assert!(!super::is_confirmed_absent(&present));
        assert!(super::is_confirmed_absent(&tmp.path().join("nope.txt")));
    }

    /// **This is the test the NIT actually needed**, and the first version of this change
    /// did not have it. `Path::exists()` already answers present-vs-absent correctly, so a
    /// test covering only those two cases passes just as happily with `!p.exists()` — it
    /// certifies nothing. The distinction that matters is **absent vs unreadable**, and it
    /// takes a path that exists but cannot be stat'd to exercise it.
    #[cfg(unix)]
    #[test]
    fn is_confirmed_absent_is_false_for_a_path_it_cannot_stat() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().expect("tempdir");
        let locked = tmp.path().join("locked");
        std::fs::create_dir(&locked).expect("mkdir");
        let hidden = locked.join("file.txt");
        std::fs::write(&hidden, b"x").expect("write");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod");

        // Both observations happen BEFORE any assertion, and permissions are restored before
        // any of them can panic: an early unwind would leave a 0o000 directory that
        // `TempDir::drop` cannot clean up.
        let unreadable = std::fs::symlink_metadata(&hidden).is_err();
        let verdict = super::is_confirmed_absent(&hidden);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("restore");

        // Root ignores directory permissions, so under root the premise does not hold and
        // the real assertion below would pass vacuously. Fail loudly rather than prove
        // nothing quietly.
        assert!(
            unreadable,
            "premise failed: the path was readable (running as root?)"
        );
        assert!(
            !verdict,
            "a path that cannot be stat'd is NOT confirmed absent"
        );
    }

    /// DBSYNC-56. A marked row with a job pending MUST produce a conflicted copy, and this
    /// test asserts the opposite of what an earlier version of this change shipped.
    ///
    /// That version excluded the marker from the conflicted-copy arm, calling the copy
    /// "litter". It is not litter: the only job that can be active on a marked path is one
    /// the remote side queued, so the copy is the protection. Excluding it cleared the
    /// marker before the download drained, which disarmed `download_would_conflict` and let
    /// remote content overwrite an edit Dropbox had never received — the exact loss this
    /// ticket exists to fix, re-created by a fix for a review finding that was itself wrong.
    #[test]
    fn a_marked_row_makes_a_conflicted_copy_when_a_job_is_pending() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let folder = state.db.get_sync_folder().unwrap().unwrap();
        let target = std::path::Path::new(&folder).join("report.docx");
        std::fs::write(&target, b"the edit that must not be lost").expect("write");

        state
            .db
            .upsert_local_file("report.docx", "H2", 30, 0)
            .expect("seed row");
        state
            .db
            .mark_local_file_for_rescan("report.docx")
            .expect("mark it");
        // Anything active on the path is enough — a download queued by the remote sweep, or
        // an upload sitting in retry_wait after a network blip.
        state
            .db
            .enqueue_job("download", Some("report.docx"), Some("report.docx"))
            .expect("enqueue");

        scan_local_changes_only(&state).expect("scan");

        let copies: Vec<String> = std::fs::read_dir(&folder)
            .expect("readdir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains("conflicted copy"))
            .collect();
        assert_eq!(
            copies.len(),
            1,
            "the unuploaded bytes must be preserved before the queued download lands: {copies:?}"
        );

        // And the copy carries the content that was at risk, not an empty placeholder —
        // preserving the wrong bytes would satisfy the count and lose the edit anyway.
        let copy = std::path::Path::new(&folder).join(&copies[0]);
        assert_eq!(
            std::fs::read(&copy).expect("read copy"),
            b"the edit that must not be lost"
        );

        // The upload must target the COPY, never the original. An upload on the original
        // races the download already queued there, and whichever drains first discards the
        // other side — that was the second half of the loss the previous version of this
        // test asserted as correct. Without this assertion a one-word edit reintroduces it
        // with the whole suite green.
        let upload_targets: Vec<String> = state
            .db
            .list_recent_jobs(100)
            .expect("jobs")
            .into_iter()
            .filter(|j| j.job_type == "upload")
            .filter_map(|j| j.target_path)
            .collect();
        assert_eq!(upload_targets, vec![copies[0].clone()]);
    }

    #[test]
    fn drains_multiple_jobs_up_to_batch_cap_in_one_tick() {
        // Reaches `take_pending` indirectly, through the periodic scan's drain, so it must
        // serialise with the tests that fill PENDING (DBSYNC-106 review, H3).
        let _serial = crate::fs_watcher::pending_test_guard();
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        let total_jobs = SYNC_BATCH_CAP + 15;
        for i in 0..total_jobs {
            state
                .db
                .enqueue_job(
                    "local_delete",
                    Some(&format!("job-{i}.txt")),
                    Some(&format!("job-{i}.txt")),
                )
                .expect("enqueue");
        }

        let result = run_sync_tick_internal(&state).expect("tick");

        assert!(
            result.processed_job,
            "expected at least one job processed this tick"
        );

        let remaining = state.db.count_active_jobs().expect("count active");
        assert_eq!(
            remaining,
            total_jobs - SYNC_BATCH_CAP,
            "tick should drain exactly SYNC_BATCH_CAP jobs, leaving the rest queued"
        );

        let done_jobs = state
            .db
            .list_recent_jobs((total_jobs + 1) as i64)
            .expect("list jobs")
            .into_iter()
            .filter(|j| j.status == "done")
            .count();
        assert_eq!(
            done_jobs, SYNC_BATCH_CAP,
            "batch cap must not be exceeded within a single tick"
        );
    }

    #[test]
    fn empty_queue_tick_processes_nothing() {
        // Reaches `take_pending` indirectly, through the periodic scan's drain, so it must
        // serialise with the tests that fill PENDING (DBSYNC-106 review, H3).
        let _serial = crate::fs_watcher::pending_test_guard();
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        let result = run_sync_tick_internal(&state).expect("tick");

        assert!(!result.processed_job);
        assert_eq!(result.enqueued_jobs, 0);
        assert_eq!(state.db.count_active_jobs().expect("count active"), 0);
    }

    #[test]
    fn retry_wait_job_with_future_retry_time_is_not_processed_this_tick() {
        // Reaches `take_pending` indirectly, through the periodic scan's drain, so it must
        // serialise with the tests that fill PENDING (DBSYNC-106 review, H3).
        let _serial = crate::fs_watcher::pending_test_guard();
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        state
            .db
            .enqueue_job("local_delete", Some("future.txt"), Some("future.txt"))
            .expect("enqueue");

        // Move the job into `retry_wait` with a `next_retry_at` far in the future,
        // simulating a job that failed once and is backing off.
        let job = state
            .db
            .pick_next_due_job()
            .expect("pick job")
            .expect("job present");
        let future_retry_at = (Utc::now() + Duration::seconds(3600)).to_rfc3339();
        state
            .db
            .mark_job_retry_wait(job.id, 1, &future_retry_at, Some("simulated failure"))
            .expect("mark retry_wait");

        let result = run_sync_tick_internal(&state).expect("tick");

        assert!(
            !result.processed_job,
            "a retry_wait job whose next_retry_at is in the future must not run this tick"
        );
        assert_eq!(
            state.db.count_active_jobs().expect("count active"),
            1,
            "the future retry_wait job should remain queued/pending, untouched"
        );
    }

    // ---------------------------------------------------------------------------
    // Targeted per-path processing (DBSYNC-29)
    // ---------------------------------------------------------------------------

    fn sync_root(state: &AppState) -> std::path::PathBuf {
        std::path::PathBuf::from(state.db.get_sync_folder().unwrap().unwrap())
    }

    /// A `Write` implementation over a shared, clonable buffer, so a `tracing`
    /// subscriber installed for the duration of one test's closure can be read back
    /// afterwards. Mirrors `remote_index.rs`'s own test-only copy exactly (not
    /// extracted into shared `#[cfg(test)]` support — each module's test harness
    /// stays self-contained here, same as the rest of this file's test helpers).
    #[derive(Clone)]
    struct SharedBufWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for SharedBufWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Runs `f` with a `tracing` subscriber installed for the CURRENT THREAD only
    /// and returns everything it formatted, as plain text.
    fn captured_tracing_output(f: impl FnOnce()) -> String {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let buf_for_writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || SharedBufWriter(buf_for_writer.clone()))
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::TRACE)
            .finish();
        crate::dropbox_transfer::keep_tracing_dispatch_registry_multi();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = buf.lock().unwrap().clone();
        String::from_utf8(bytes).expect("tracing output must be valid utf-8")
    }

    /// Both paths of every move job, as `(source, target)`.
    ///
    /// `job_targets` reads only `target_path`, and that blind spot let a real defect
    /// through: a move was enqueued with the right target and a `source_path` that had been
    /// rewritten to the same value, asking Dropbox to move a file to where it already was.
    /// Every assertion about a move must therefore look at both halves — a job that exists
    /// and points at the right destination is not the same as a job that is well formed.
    fn move_jobs(state: &AppState) -> Vec<(String, String)> {
        state
            .db
            .list_recent_jobs(500)
            .expect("jobs")
            .into_iter()
            .filter(|j| j.job_type == "move")
            .map(|j| {
                (
                    j.source_path.unwrap_or_default(),
                    j.target_path.unwrap_or_default(),
                )
            })
            .collect()
    }

    // ── DBSYNC-104 H1: the retry-or-give-up decision is asserted, not just commented ──

    /// Review H1: the behaviour change shipped once with NO test that reached it —
    /// disabling the branch left the whole suite green, because the only coverage was on
    /// the classifier in isolation. The decision is now a pure function so it can be
    /// asserted directly. Mutating it reddens these tests.
    #[test]
    fn a_path_dropbox_will_never_accept_fails_on_the_first_attempt() {
        let rejected = crate::error::AppError::Dropbox {
            status: 409,
            message: "upload for /a\\b.txt: {\"error\":{\".tag\":\"path\",\"reason\":\
                      {\".tag\":\"malformed_path\",\"malformed_path\":null}},\
                      \"error_summary\":\"path/malformed_path/\"}"
                .to_string(),
        };

        assert_eq!(
            super::classify_job_failure(&rejected, 1, 5),
            super::JobFailure::Permanent(super::PermanentReason::UnrepresentablePath),
            "attempt 1 of 5 must still be permanent — no backoff makes Dropbox accept it"
        );
        // And at every other attempt count, for the same reason.
        for attempt in [2, 3, 4, 5] {
            assert!(matches!(
                super::classify_job_failure(&rejected, attempt, 5),
                super::JobFailure::Permanent(super::PermanentReason::UnrepresentablePath)
            ));
        }
    }

    #[test]
    fn an_ordinary_error_still_retries_until_its_attempts_run_out() {
        let transient = crate::error::AppError::Network("connection reset".to_string());

        for attempt in [1, 2, 3, 4] {
            assert_eq!(
                super::classify_job_failure(&transient, attempt, 5),
                super::JobFailure::Retry,
                "attempt {attempt} of 5 must still retry"
            );
        }
        assert_eq!(
            super::classify_job_failure(&transient, 5, 5),
            super::JobFailure::Permanent(super::PermanentReason::AttemptsExhausted)
        );
    }

    /// Review round 2 rejected an earlier version of this test: it called `mark_job_failed`
    /// by hand and then `pick_next_due_job`, which re-asserts a `Db` property that holds
    /// with this feature deleted entirely — and it survived a mutation that removed the
    /// feature from production. This one drives `apply_job_failure`, the function the drain
    /// actually calls, so the row, the attempt count and the message are consequences of
    /// the code under test.
    #[test]
    fn an_unacceptable_path_is_failed_at_attempt_one_with_a_message_and_never_re_queued() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        // A key valid on every platform. The classification is driven by Dropbox's
        // `malformed_path` body below, not by the name, and a `\` key cannot exist on
        // Windows, where the storage assert rightly refuses it (DBSYNC-103).
        state
            .db
            .enqueue_job("upload", None, Some("Informes/rejected.txt"))
            .unwrap();
        let job = state.db.pick_next_due_job().unwrap().expect("queued job");

        let rejected = crate::error::AppError::Dropbox {
            status: 409,
            message: "upload for /Informes/rejected.txt: {\"error\":{\".tag\":\"path\",\"reason\":\
                      {\".tag\":\"malformed_path\",\"malformed_path\":null}},\
                      \"error_summary\":\"path/malformed_path/\"}"
                .to_string(),
        };

        // Attempt 1 of 5 — an ordinary error here would be parked in `retry_wait`.
        super::apply_job_failure(&state, &job, 1, 5, &rejected).expect("apply");

        let row = state
            .db
            .list_recent_jobs(10)
            .unwrap()
            .into_iter()
            .find(|j| j.id == job.id)
            .expect("row");
        assert_eq!(row.status, "failed", "must not be parked in retry_wait");
        assert_eq!(
            row.attempt_count, 1,
            "failed at the first attempt, not the fifth"
        );

        let err = row.last_error.expect("a message the user can act on");
        assert!(
            err.contains("Informes/rejected.txt"),
            "must name the file: {err}"
        );
        assert!(err.contains("Rename it"), "must say what to do: {err}");

        assert!(
            state.db.pick_next_due_job().unwrap().is_none(),
            "the job must not re-enter the retry queue"
        );
    }

    /// The other side of the same function: an ordinary failure still gets its full budget.
    /// Without this, failing everything at attempt 1 would also satisfy the test above.
    #[test]
    fn an_ordinary_failure_is_still_parked_for_retry_at_attempt_one() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        state
            .db
            .enqueue_job("upload", None, Some("ordinary.txt"))
            .unwrap();
        let job = state.db.pick_next_due_job().unwrap().expect("queued job");

        let transient = crate::error::AppError::Network("connection reset".to_string());
        super::apply_job_failure(&state, &job, 1, 5, &transient).expect("apply");

        let row = state
            .db
            .list_recent_jobs(10)
            .unwrap()
            .into_iter()
            .find(|j| j.id == job.id)
            .expect("row");
        assert_eq!(
            row.status, "retry_wait",
            "a transient error must keep its attempt budget"
        );
    }

    /// Review H2(b): `malformed_path` is Dropbox's general "name does not satisfy the
    /// format" tag — illegal characters, trailing space or period, over-long components —
    /// not only the backslash that happened to be probed. A message naming just the
    /// backslash tells someone with `report?.txt` to remove a character that is not there.
    #[test]
    fn the_unrepresentable_message_names_the_file_and_describes_the_rule() {
        let msg = super::unrepresentable_path_message("Informes/report?.txt");

        assert!(
            msg.contains("Informes/report?.txt"),
            "must name the file: {msg}"
        );
        assert!(msg.contains("Rename it"), "must say what to do: {msg}");
        assert!(
            msg.contains('?') && msg.contains('*') && msg.contains('|'),
            "must describe the rule, not only the backslash: {msg}"
        );
    }

    /// Review H3: `a\..\c.txt` is ONE legal macOS filename, but `has_traversal` split on
    /// `\` unconditionally and called it a traversal. The pipeline indexed the file and
    /// enqueued an upload anyway, and that upload then failed with `AppError::Sync` —
    /// which is not an `AppError::Dropbox`, so it escaped the permanent-path classifier,
    /// burned five attempts and reported a generic error. The row was also permanently
    /// unnormalizable, so both remote sweeps logged a warning for it on every tick.
    ///
    /// Drives the real scan against real files, because the defect was in the gap between
    /// what the index accepted and what `normalize_dropbox_path` would later reject.
    #[cfg(not(windows))]
    #[test]
    fn a_backslash_name_that_looks_like_a_traversal_is_an_ordinary_file() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let sync = tmp.path().join("synced");

        std::fs::write(sync.join("a\\..\\c.txt"), b"one legal name").expect("write");
        super::scan_local_changes_only(&state).expect("scan");

        let rows: Vec<String> = state
            .db
            .list_local_files()
            .unwrap()
            .into_iter()
            .map(|r| r.relative_path)
            .collect();
        assert_eq!(rows, vec!["a\\..\\c.txt".to_string()]);

        // The gap that caused the defect: indexed, but rejected downstream.
        assert!(
            crate::path_util::normalize_dropbox_path("a\\..\\c.txt").is_ok(),
            "an indexed path must be normalizable, or it fails outside the classifier's reach"
        );
        assert!(crate::path_util::validate_relative("a\\..\\c.txt").is_ok());

        // And the real safety property still holds: it cannot escape the root.
        let joined = crate::path_util::safe_join(&sync, "a\\..\\c.txt").expect("joins");
        assert!(joined.starts_with(&sync));

        // A genuine traversal is still refused, on both platforms.
        assert!(crate::path_util::normalize_dropbox_path("a/../../etc/passwd").is_err());
        assert!(crate::path_util::validate_relative("../escape").is_err());
    }

    // ── DBSYNC-104 M5: the headline fix, driven through the real pipeline ──

    /// Review M5: every other test of the aliasing fix passes a literal key to `Db`, so
    /// ungating `relpath_under` reddened exactly one unit test and none of the storage
    /// ones. This walks a real directory instead: two files on disk that differ only by
    /// `\` versus `/` must become two rows and two independent upload jobs.
    #[cfg(not(windows))]
    #[test]
    fn two_files_differing_only_by_a_backslash_scan_into_two_rows_and_two_jobs() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let sync = tmp.path().join("synced");

        // The genuine nested file, and a root file whose NAME contains a backslash.
        std::fs::create_dir_all(sync.join("a")).expect("mkdir");
        std::fs::write(sync.join("a").join("b.txt"), b"genuine").expect("write");
        std::fs::write(sync.join("a\\b.txt"), b"weird bytes").expect("write");

        super::scan_local_changes_only(&state).expect("scan");

        let mut rows: Vec<String> = state
            .db
            .list_local_files()
            .unwrap()
            .into_iter()
            .map(|r| r.relative_path)
            .collect();
        rows.sort();
        assert_eq!(
            rows,
            vec!["a/b.txt".to_string(), "a\\b.txt".to_string()],
            "two distinct files must produce two distinct index rows"
        );

        let mut targets = job_targets(&state, "upload");
        targets.sort();
        assert_eq!(
            targets,
            vec!["a/b.txt".to_string(), "a\\b.txt".to_string()],
            "each file must get its own upload job, not one overwriting the other"
        );
    }

    fn job_targets(state: &AppState, job_type: &str) -> Vec<String> {
        state
            .db
            .list_recent_jobs(500)
            .expect("jobs")
            .into_iter()
            .filter(|j| j.job_type == job_type)
            .filter_map(|j| j.target_path)
            .collect()
    }

    // ── DBSYNC-106: a rename deferred by a busy gate is still correlated ──────

    /// The defect: `on_debounced_batch` dropped the whole batch when the sync gate was
    /// held, on the promise that "the periodic fallback or the next batch will pick these
    /// paths up". Both halves are false for a rename — `scan_local_changes_only` does not
    /// correlate, and FSEvents does not redeliver — so the rename degraded into uploading
    /// the new prefix and deleting the old, splitting the folder across two names.
    ///
    /// Drives the real drain against a real `Db`, with the folder already on disk under its
    /// new name. The index is seeded directly rather than by scanning, for the same reason
    /// `a_directory_rename_is_billed_as_one_move` does: a scan would leave an upload queued
    /// for the child, and queued work legitimately refuses correlation. The premise here is
    /// a folder that was already in sync when it was renamed.
    #[test]
    fn a_rename_deferred_by_a_busy_gate_still_becomes_a_move() {
        let _serial = crate::fs_watcher::pending_test_guard();
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        // On disk under the NEW name; the index and Dropbox still hold the old one.
        std::fs::create_dir_all(root.join("Papers")).unwrap();
        std::fs::write(root.join("Papers/a.txt"), b"payload").unwrap();
        state.db.upsert_known_folder("Docs").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("Papers/a.txt")).unwrap();
        state
            .db
            .upsert_local_file("Docs/a.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("Docs/a.txt", &hash, "rev1", mtime, None)
            .unwrap();

        // The watcher's batch lost the gate, so the paths were deferred instead of processed.
        let _ = crate::fs_watcher::take_pending();
        crate::fs_watcher::remember_dropped(&[
            "Docs".to_string(),
            "Papers".to_string(),
            "Papers/a.txt".to_string(),
        ]);

        // The gate frees; the deferred paths are drained through the correlating path.
        super::drain_deferred_watcher_paths(&state);

        assert_eq!(
            move_jobs(&state),
            vec![("Docs".to_string(), "Papers".to_string())],
            "the deferred rename must still be correlated as one move"
        );

        // The point of the ticket: no bytes re-uploaded, nothing deleted from the old name.
        assert!(
            job_targets(&state, "upload").is_empty(),
            "a correlated rename must not re-upload anything: {:?}",
            job_targets(&state, "upload")
        );
        assert!(
            job_targets(&state, "delete").is_empty(),
            "a correlated rename must not delete the old prefix: {:?}",
            job_targets(&state, "delete")
        );
    }

    /// Re-delivery replays a *path*, never a remembered state. The plan for this slice said
    /// `process_changed_paths` re-reads the disk "so this should hold by construction;
    /// assert it rather than assume it" — and "holds by construction" is the shape of claim
    /// this ticket family keeps disproving, so here it is asserted.
    ///
    /// The file changes again between the deferral and the drain. What lands in the index
    /// must be what is on disk now, not what was there when the batch was refused.
    #[test]
    fn a_redelivered_path_is_processed_against_current_disk_state() {
        let _serial = crate::fs_watcher::pending_test_guard();
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::write(root.join("a.txt"), b"first").unwrap();
        let (stale_hash, stale_size, _) = crate::path_util::hash_file(&root.join("a.txt")).unwrap();

        let _ = crate::fs_watcher::take_pending();
        crate::fs_watcher::remember_dropped(&["a.txt".to_string()]);

        // ... and the file is edited again before the gate frees.
        std::fs::write(root.join("a.txt"), b"second, and a different length").unwrap();
        let (fresh_hash, fresh_size, _) = crate::path_util::hash_file(&root.join("a.txt")).unwrap();
        assert_ne!(
            stale_hash, fresh_hash,
            "the test needs the content to differ"
        );

        super::drain_deferred_watcher_paths(&state);

        let row = state
            .db
            .get_local_file("a.txt")
            .unwrap()
            .expect("the re-delivered path must be indexed");
        assert_eq!(
            row.hash, fresh_hash,
            "the index must hold the bytes on disk at drain time, not at deferral time"
        );
        assert_eq!(row.size_bytes, fresh_size);
        assert_ne!(row.size_bytes, stale_size);
    }

    /// The other half: a path deferred and then deleted before the drain. Re-delivery must
    /// not resurrect it or invent work for a file that is not there.
    #[test]
    fn a_redelivered_path_that_vanished_before_the_drain_enqueues_nothing() {
        let _serial = crate::fs_watcher::pending_test_guard();
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::write(root.join("gone.txt"), b"briefly").unwrap();
        let _ = crate::fs_watcher::take_pending();
        crate::fs_watcher::remember_dropped(&["gone.txt".to_string()]);
        std::fs::remove_file(root.join("gone.txt")).unwrap();

        super::drain_deferred_watcher_paths(&state);

        assert!(
            state.db.get_local_file("gone.txt").unwrap().is_none(),
            "a file that never reached the index must not be indexed by re-delivery"
        );
        assert!(
            state.db.list_recent_jobs(10).unwrap().is_empty(),
            "no job may be enqueued for a path that is not on disk: {:?}",
            state
                .db
                .list_recent_jobs(10)
                .unwrap()
                .into_iter()
                .map(|j| (j.job_type, j.target_path))
                .collect::<Vec<_>>()
        );
    }

    /// Guard 5's own defect, which had NO test until now: two real folders, `d` and `e`,
    /// each with its own `README.md`, must not pair as a rename. Measured — remove the guard
    /// and this produces `moves=[("d","e")]`: `d` is never deleted on Dropbox and its rows
    /// are orphaned in the index.
    ///
    /// `e` here is local-only, which is exactly the case guard 8 cannot catch: that guard
    /// refuses when the destination already has a REMOTE row, and a folder created locally
    /// and never uploaded has none. So guard 5 is load-bearing, not redundant — which is why
    /// DBSYNC-106 changed the question it asks rather than deleting it.
    #[test]
    fn two_real_folders_are_not_paired_as_a_rename() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        // `e`: a real, separate folder, on disk and in the index, never uploaded.
        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/README.md"), b"eeee").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("e/README.md")).unwrap();
        state.db.upsert_known_folder("e").unwrap();
        state
            .db
            .upsert_local_file("e/README.md", &hash, size, mtime)
            .unwrap();

        // `d`: tracked, synced, same-size content, just deleted on disk.
        state.db.upsert_known_folder("d").unwrap();
        state
            .db
            .upsert_local_file("d/README.md", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("d/README.md", &hash, "rev1", mtime, None)
            .unwrap();

        process_changed_paths(
            &state,
            &["d".to_string(), "e".to_string(), "e/README.md".to_string()],
        )
        .expect("process");

        assert!(
            move_jobs(&state).is_empty(),
            "two separate folders must never be paired as a rename: {:?}",
            move_jobs(&state)
        );
    }

    /// **The state the first fix let through.** Review of PR #167 proved that asking only
    /// "does the destination own index rows right now" is strictly weaker than the guard it
    /// replaced: a folder in its own right can hold a `known_folders` row and, for a window,
    /// no index rows — and in that window it was permitted as a rename destination,
    /// reopening the bogus `("d","e")` pairing.
    ///
    /// Reachable: `e/README.md` is deleted (its index row removed) and later recreated. `e`
    /// itself never vanished, so its folder row survives, and the recreated file is not
    /// indexed until pass three — which runs AFTER correlation.
    ///
    /// The earlier test could not catch this: it planted both the folder row and the index
    /// row, which is the one state where the old and new questions agree. It asserted their
    /// intersection, not their difference.
    #[test]
    fn a_registered_folder_with_no_index_rows_is_still_not_a_rename_destination() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        // `e` is a folder in its own right: it HELD an indexed child once.
        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/README.md"), b"eeee").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("e/README.md")).unwrap();
        state.db.upsert_known_folder("e").unwrap();
        state
            .db
            .upsert_local_file("e/README.md", &hash, size, mtime)
            .unwrap();
        // That fact is recorded now, and survives what follows.
        state.db.mark_known_folders_owning_content().unwrap();

        // The child is deleted and recreated: the folder row survives, the index row does not.
        state.db.remove_local_file("e/README.md").unwrap();
        assert!(
            state.db.get_local_file("e/README.md").unwrap().is_none(),
            "the window this test is about requires the index row to be gone"
        );

        // `d`: tracked, synced, same-size content, just deleted on disk.
        state.db.upsert_known_folder("d").unwrap();
        state
            .db
            .upsert_local_file("d/README.md", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("d/README.md", &hash, "rev1", mtime, None)
            .unwrap();

        process_changed_paths(
            &state,
            &["d".to_string(), "e".to_string(), "e/README.md".to_string()],
        )
        .expect("process");

        assert!(
            move_jobs(&state).is_empty(),
            "a folder that has ever owned content is never a rename destination: {:?}",
            move_jobs(&state)
        );
    }

    /// The flag is a memory, so it must not be cleared by the content going away — that is
    /// the whole difference between it and the derived check beside it.
    #[test]
    fn owning_content_is_remembered_after_the_content_is_gone() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        state.db.upsert_known_folder("f").unwrap();
        state.db.upsert_local_file("f/x.txt", "H", 3, 0).unwrap();
        assert_eq!(state.db.mark_known_folders_owning_content().unwrap(), 1);
        assert_eq!(
            state.db.list_known_folders_owning_content().unwrap(),
            vec!["f".to_string()]
        );

        state.db.remove_local_file("f/x.txt").unwrap();
        state.db.mark_known_folders_owning_content().unwrap();
        assert_eq!(
            state.db.list_known_folders_owning_content().unwrap(),
            vec!["f".to_string()],
            "the flag records that the folder ONCE held content; it is never cleared"
        );
    }

    /// A rename destination must not be flagged. Its files are still indexed under the source
    /// prefix when the marker runs, which is why the marker is called before pass three.
    #[test]
    fn a_rename_destination_is_not_flagged_as_owning_content() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        state.db.upsert_known_folder("Docs").unwrap();
        state.db.upsert_local_file("Docs/a.txt", "H", 3, 0).unwrap();
        state.db.upsert_known_folder("Papers").unwrap();

        state.db.mark_known_folders_owning_content().unwrap();

        assert_eq!(
            state.db.list_known_folders_owning_content().unwrap(),
            vec!["Docs".to_string()],
            "only the source owns rows; the destination must stay unflagged"
        );
    }

    /// The defect DBSYNC-106 is about, at the guard that caused it.
    ///
    /// `upsert_known_folder` registers every directory seen on disk — from the full scan and
    /// from pass three of `process_changed_paths` itself — so a rename destination acquired a
    /// `known_folders` row the moment anything looked at the disk. Guard 5 then refused the
    /// pair **for good**. Measured before the fix: no move, an upload of the destination, a
    /// delete of the source, and a second tick did not heal it.
    #[test]
    fn a_rename_still_correlates_when_the_destination_was_already_registered() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::create_dir_all(root.join("Papers")).unwrap();
        std::fs::write(root.join("Papers/a.txt"), b"payload").unwrap();
        state.db.upsert_known_folder("Docs").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("Papers/a.txt")).unwrap();
        state
            .db
            .upsert_local_file("Docs/a.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("Docs/a.txt", &hash, "rev1", mtime, None)
            .unwrap();

        // What a full scan, or an earlier pass three, would already have done.
        state.db.upsert_known_folder("Papers").unwrap();

        process_changed_paths(
            &state,
            &[
                "Docs".to_string(),
                "Papers".to_string(),
                "Papers/a.txt".to_string(),
            ],
        )
        .expect("process");

        assert_eq!(
            move_jobs(&state),
            vec![("Docs".to_string(), "Papers".to_string())],
            "a registered destination must not permanently disqualify the rename"
        );
        assert!(
            job_targets(&state, "upload").is_empty(),
            "the rename must not re-upload: {:?}",
            job_targets(&state, "upload")
        );
        assert!(
            job_targets(&state, "delete").is_empty(),
            "the rename must not delete the source: {:?}",
            job_targets(&state, "delete")
        );
    }

    /// **The wiring test.** Review of PR #167 found that every other test called
    /// `drain_deferred_watcher_paths` directly, so the line joining it to production was
    /// unasserted: deleting the call site left the suite green, and so did INVERTING the
    /// order so the uncorrelated scan ran first — which is the defect itself, since that
    /// scan uploads the new prefix and deletes the old before the drain ever sees the pair.
    ///
    /// The author had performed exactly this analysis for `remember_dropped`, added a wiring
    /// test for it, and then not repeated it here.
    ///
    /// Goes through `scan_local_half`, which is where the drain and the walk are sequenced.
    /// Both mutations the review found — deleting the drain call, and inverting the order —
    /// live inside it and redden this test.
    #[test]
    fn the_periodic_scan_drains_deferred_paths_before_the_uncorrelated_walk() {
        let _serial = crate::fs_watcher::pending_test_guard();
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        // On disk under the new name; index and Dropbox still hold the old one.
        std::fs::create_dir_all(root.join("Papers")).unwrap();
        std::fs::write(root.join("Papers/a.txt"), b"payload").unwrap();
        state.db.upsert_known_folder("Docs").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("Papers/a.txt")).unwrap();
        state
            .db
            .upsert_local_file("Docs/a.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("Docs/a.txt", &hash, "rev1", mtime, None)
            .unwrap();

        let _ = crate::fs_watcher::take_pending();
        crate::fs_watcher::remember_dropped(&[
            "Docs".to_string(),
            "Papers".to_string(),
            "Papers/a.txt".to_string(),
        ]);

        // The LOCAL half only. Reaching `scan_local_changes_internal` here would call
        // `get_access_token`, which reads the real keychain and makes live API calls against
        // whatever account the developer is signed into — see `scan_local_half`.
        super::scan_local_half(&state).expect("local half");

        assert_eq!(
            move_jobs(&state),
            vec![("Docs".to_string(), "Papers".to_string())],
            "the periodic scan must drain deferred paths through the correlator"
        );
        assert!(
            job_targets(&state, "upload").is_empty(),
            "the uncorrelated walk must not have run first and uploaded the new prefix: {:?}",
            job_targets(&state, "upload")
        );
        assert!(
            job_targets(&state, "delete").is_empty(),
            "the uncorrelated walk must not have run first and deleted the old prefix: {:?}",
            job_targets(&state, "delete")
        );
    }

    /// The deferral must be consumed. If the drain left the paths in place they would be
    /// replayed on every tick, re-proposing a move for a folder that has already moved.
    #[test]
    fn draining_consumes_the_deferred_paths() {
        let _serial = crate::fs_watcher::pending_test_guard();
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        crate::fs_watcher::remember_dropped(&["whatever.txt".to_string()]);
        super::drain_deferred_watcher_paths(&state);

        assert!(
            crate::fs_watcher::take_pending().is_empty(),
            "the drain must leave the pending set empty"
        );
    }

    /// Review of PR #167, M6: `take_pending` DRAINS, so a failing `process_changed_paths`
    /// lost the deferred paths permanently — reverting to exactly the behaviour the deferral
    /// exists to prevent, on any transient error. They must go back.
    ///
    /// The failure is provoked the way production would see one: no sync folder configured,
    /// which makes `process_changed_paths` return `Err` before it does anything.
    #[test]
    fn a_failed_drain_defers_the_paths_again_instead_of_losing_them() {
        let _serial = crate::fs_watcher::pending_test_guard();
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        // "Sync folder not configured" is the one early `Err` in `process_changed_paths`,
        // and it is a real state — every install is in it before onboarding. Reached here by
        // removing the row directly, since there is no production API to unset it and adding
        // one for a test would be the wrong trade.
        {
            let conn =
                rusqlite::Connection::open(tmp.path().join("db").join("app.db")).expect("open db");
            conn.execute("DELETE FROM app_config WHERE key = 'sync_folder'", [])
                .expect("unset sync folder");
        }
        assert!(
            state.db.get_sync_folder().unwrap().is_none(),
            "the test needs the drain to actually fail"
        );

        let _ = crate::fs_watcher::take_pending();
        crate::fs_watcher::remember_dropped(&["Docs".to_string(), "Papers".to_string()]);

        assert_eq!(
            super::drain_deferred_watcher_paths(&state),
            0,
            "a failed drain enqueues nothing"
        );

        let mut still_held = crate::fs_watcher::take_pending();
        still_held.sort();
        assert_eq!(
            still_held,
            vec!["Docs".to_string(), "Papers".to_string()],
            "a transient failure must not consume the deferral"
        );
    }

    /// With nothing deferred the drain is inert — it must not walk anything or enqueue
    /// anything, since it runs on every periodic tick.
    #[test]
    fn draining_nothing_enqueues_nothing() {
        let _serial = crate::fs_watcher::pending_test_guard();
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let _ = crate::fs_watcher::take_pending();

        assert_eq!(super::drain_deferred_watcher_paths(&state), 0);
        assert!(state.db.list_recent_jobs(10).unwrap().is_empty());
    }

    #[test]
    fn targeted_created_file_enqueues_upload_and_indexes() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        std::fs::write(sync_root(&state).join("a.txt"), b"hello").unwrap();

        let n = process_changed_paths(&state, &["a.txt".to_string()]).expect("process");
        assert_eq!(n, 1);
        assert_eq!(job_targets(&state, "upload"), vec!["a.txt".to_string()]);
        assert!(state.db.get_local_file("a.txt").unwrap().is_some());
    }

    #[test]
    fn targeted_modified_file_enqueues_upload() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        std::fs::write(sync_root(&state).join("m.txt"), b"new-content").unwrap();
        // Index an out-of-date hash so the on-disk content is a "modification".
        state
            .db
            .upsert_local_file("m.txt", "stale-hash", 3, 0)
            .unwrap();

        let n = process_changed_paths(&state, &["m.txt".to_string()]).expect("process");
        assert_eq!(n, 1);
        assert_eq!(job_targets(&state, "upload"), vec!["m.txt".to_string()]);
    }

    /// DBSYNC-96 asked what a rename actually costs, and this test answered: a delete plus a
    /// full upload. **DBSYNC-99 inverts it** — the same scenario, the opposite assertions.
    ///
    /// The original claim came from reading three things (`fs_watcher` keeps only `e.path`,
    /// there is no `move` job type, a vanished path reaches `enqueue_targeted_deletions`), and
    /// reading is not evidence of behaviour, which is why it was written as a test. Kept in the
    /// same shape so the two versions can be diffed against each other.
    ///
    /// **Both paths go into ONE call on purpose.** The watcher hands over a single debounced
    /// batch, so the old and new names arrive together. Splitting them across two calls would
    /// be a weaker test: correlation is only possible within a batch, so a split test could not
    /// detect it even when it works.
    #[test]
    fn a_rename_is_billed_as_a_move() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        // On disk the file exists only under its new name...
        std::fs::write(root.join("new.txt"), b"hello").unwrap();
        // ...and the index holds it under the old one, with the content hash it really has.
        // That equality IS the rename: same bytes, different name.
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("new.txt")).unwrap();
        state
            .db
            .upsert_local_file("old.txt", &hash, size, mtime)
            .unwrap();
        // Dropbox already holds it under the old name — otherwise there is nothing to move.
        state
            .db
            .upsert_remote_file("old.txt", &hash, "rev1", mtime, Some("id:OLD"))
            .unwrap();
        let identity = state
            .db
            .get_local_file("old.txt")
            .unwrap()
            .unwrap()
            .item_id
            .expect("identity");

        let n = process_changed_paths(&state, &["old.txt".to_string(), "new.txt".to_string()])
            .expect("process");

        // One move, not two jobs.
        assert_eq!(n, 1);
        // Both halves. A move whose source equals its target is a no-op Dropbox rejects.
        assert_eq!(
            move_jobs(&state),
            vec![("old.txt".to_string(), "new.txt".to_string())]
        );
        assert!(
            job_targets(&state, "delete").is_empty(),
            "nothing is deleted"
        );
        assert!(
            job_targets(&state, "upload").is_empty(),
            "and not one byte goes back up"
        );

        // And the index has NOT moved yet. That is the property that makes a failed move
        // incapable of losing data: there is nothing to undo, because nothing was written.
        // The rewrite happens in `move_remote_file_internal`, after Dropbox confirms.
        let still_there = state.db.get_local_file("old.txt").unwrap().expect("row");
        assert_eq!(still_there.item_id, Some(identity));
        assert_eq!(still_there.hash, hash);
        assert!(
            state.db.get_local_file("new.txt").unwrap().is_none(),
            "the destination row appears only once the server has confirmed the move"
        );

        // Both paths are protected from the scan while the job waits.
        let pending = state.db.active_job_paths().unwrap();
        assert!(
            pending.contains("old.txt"),
            "the source must not look deleted"
        );
        assert!(
            pending.contains("new.txt"),
            "the destination must not look new"
        );
    }

    /// A file Dropbox has never received cannot be moved on Dropbox. Renaming it before its
    /// first upload drains must produce an upload at the new name, not a move that would
    /// fail `from_lookup/not_found` and leave the file never uploaded at all.
    #[test]
    fn a_file_dropbox_has_never_seen_is_uploaded_not_moved() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::write(root.join("new.txt"), b"hello").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("new.txt")).unwrap();
        // Indexed locally, but deliberately NO remote row.
        state
            .db
            .upsert_local_file("old.txt", &hash, size, mtime)
            .unwrap();

        process_changed_paths(&state, &["old.txt".to_string(), "new.txt".to_string()])
            .expect("process");

        assert!(
            job_targets(&state, "move").is_empty(),
            "there is nothing on Dropbox to move"
        );
        assert_eq!(job_targets(&state, "upload"), vec!["new.txt".to_string()]);
    }

    /// A rename that races queued work on the old path must fall back to the old behaviour.
    ///
    /// `move_index_row` retargets an active job to the new name. If that job drains before
    /// the move does, Dropbox rejects the move for a destination that is now occupied, the
    /// move is dropped as not-applicable, and the copy under the OLD name is left behind on
    /// the server. Renaming cheaply is an optimisation; not leaking a remote copy is not.
    #[test]
    fn a_rename_racing_queued_work_falls_back_to_delete_plus_upload() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::write(root.join("new.txt"), b"hello").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("new.txt")).unwrap();
        state
            .db
            .upsert_local_file("old.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("old.txt", &hash, "rev1", mtime, Some("id:OLD"))
            .unwrap();
        // An upload of the old name is already queued and has not drained.
        state
            .db
            .enqueue_job("upload", Some("old.txt"), Some("old.txt"))
            .unwrap();

        process_changed_paths(&state, &["old.txt".to_string(), "new.txt".to_string()])
            .expect("process");

        assert!(
            job_targets(&state, "move").is_empty(),
            "the optimisation must be given up when it could race"
        );
        assert!(
            job_targets(&state, "upload").contains(&"new.txt".to_string()),
            "the bytes still go up under the new name"
        );
        // The delete IS emitted, and this assertion has been round the houses.
        //
        // It said exactly this originally. Round 4 weakened it to assert no delete, to match
        // a deferral that held deletions back for ANY job in flight. Round 5 showed that
        // deferral does not defer — the materialization sweep plants a `.cloudsc` sidecar for
        // the still-remote path, and a delete whose path has a placeholder is dropped along
        // with the index row that remembers it. The file stayed on Dropbox forever.
        //
        // Only a queued MOVE holds a deletion back now, because only a move relocates the
        // path. An upload does not, so this deletion goes out in the same batch and drains
        // before any sweep can run — the window it always had.
        assert_eq!(
            job_targets(&state, "delete"),
            vec!["old.txt".to_string()],
            "an upload in flight must not hold back the deletion"
        );
    }

    // -----------------------------------------------------------------------------------
    // Regressions from the DBSYNC-99 code review. Every one of these reproduced a defect
    // that green CI and a passing manual QA were both blind to.
    // -----------------------------------------------------------------------------------

    /// C3. The correlator used to ask only whether a remote row EXISTED. Between an edit
    /// and a successful upload the local hash runs ahead of the remote one, and once that
    /// upload reaches `failed` it leaves `active_job_paths` so the pending-work guard stops
    /// firing. Moving then tells Dropbox to relocate content it holds — the OLD content —
    /// and the edit is stranded with nothing left to notice it. The delete-plus-upload this
    /// replaced was wasteful, but it preserved those bytes.
    #[test]
    fn a_rename_is_not_a_move_when_dropbox_holds_different_content() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::write(root.join("new.txt"), b"edited content").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("new.txt")).unwrap();
        state
            .db
            .upsert_local_file("old.txt", &hash, size, mtime)
            .unwrap();
        // Dropbox still holds the PRE-EDIT bytes: the upload never landed.
        state
            .db
            .upsert_remote_file(
                "old.txt",
                "STALE_REMOTE_HASH",
                "rev1",
                mtime,
                Some("id:OLD"),
            )
            .unwrap();

        process_changed_paths(&state, &["old.txt".to_string(), "new.txt".to_string()])
            .expect("process");

        assert!(
            job_targets(&state, "move").is_empty(),
            "Dropbox does not hold these bytes, so there is nothing to move"
        );
        assert_eq!(
            job_targets(&state, "upload"),
            vec!["new.txt".to_string()],
            "the edited bytes must go up"
        );
    }

    /// C4. The destination was only checked against the LOCAL index. A path Dropbox holds
    /// but which has not been downloaded has a remote row and no local row; the bare UPDATE
    /// in `move_index_row` then hit a UNIQUE violation whose error propagated out of
    /// `process_changed_paths` and discarded every other path in the batch.
    #[test]
    fn a_destination_already_known_remotely_does_not_abort_the_batch() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::write(root.join("new.txt"), b"hello").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("new.txt")).unwrap();
        state
            .db
            .upsert_local_file("old.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("old.txt", &hash, "rev1", mtime, Some("id:OLD"))
            .unwrap();
        // Dropbox already has something at the destination; we have never downloaded it.
        state
            .db
            .upsert_remote_file("new.txt", "OTHER", "rev9", 0, Some("id:OTHER"))
            .unwrap();
        // An unrelated file in the same batch, whose fate proves the batch survived.
        std::fs::write(root.join("unrelated.txt"), b"xyz").unwrap();

        let result = process_changed_paths(
            &state,
            &[
                "old.txt".to_string(),
                "new.txt".to_string(),
                "unrelated.txt".to_string(),
            ],
        );

        assert!(result.is_ok(), "the batch must not abort: {result:?}");
        assert!(
            job_targets(&state, "upload").contains(&"unrelated.txt".to_string()),
            "the rest of the batch must still be processed"
        );
    }

    /// C2, first guard. The directory correlator compared nothing — not content, not size,
    /// not whether the candidate was already a tracked folder. Two real folders each holding
    /// a `README.md` were paired as a rename, which suppressed the genuine deletion of one,
    /// enqueued a bogus move, and orphaned index rows.
    ///
    /// **The two READMEs are deliberately the same size**, so the size guard cannot fire and
    /// only the already-tracked check can save this. A first version of this test gave them
    /// different sizes and passed with the guard it is named after removed — green for a
    /// reason unrelated to its own name, which is the exact defect class this review found.
    #[test]
    fn a_folder_we_already_track_is_never_a_rename_destination() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/README.md"), b"aaaaa").unwrap();
        state.db.upsert_known_folder("e").unwrap();
        state
            .db
            .upsert_local_file("e/README.md", "hE", 5, 0)
            .unwrap();
        state
            .db
            .upsert_remote_file("e/README.md", "hE", "rev", 0, Some("id:E"))
            .unwrap();

        // `d` is tracked, gone from disk, and its README is the SAME five bytes.
        state.db.upsert_known_folder("d").unwrap();
        state
            .db
            .upsert_local_file("d/README.md", "hD", 5, 0)
            .unwrap();
        state
            .db
            .upsert_remote_file("d/README.md", "hD", "rev", 0, Some("id:D"))
            .unwrap();

        process_changed_paths(&state, &["d".to_string(), "e".to_string()]).expect("process");

        assert!(
            job_targets(&state, "move").is_empty(),
            "a folder we are already tracking is a different folder, not a destination"
        );
        assert!(
            job_targets(&state, "delete").contains(&"d/README.md".to_string()),
            "and the real deletion must still propagate"
        );
    }

    /// C2, second guard. Matching descendant NAMES is not enough — an untracked folder that
    /// happens to contain the same filenames is not the same folder. Size is already in
    /// `FileIndexRow` and each child is stat-ed anyway, so this costs no extra I/O.
    ///
    /// Here `e` is **not** tracked, so the first guard cannot fire and only the size
    /// comparison can block the pairing.
    #[test]
    fn a_folder_whose_children_differ_in_size_is_not_a_rename_destination() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        // Untracked on disk, same child name, different bytes.
        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/README.md"), b"a much longer readme").unwrap();

        state.db.upsert_known_folder("d").unwrap();
        state
            .db
            .upsert_local_file("d/README.md", "hD", 5, 0)
            .unwrap();
        state
            .db
            .upsert_remote_file("d/README.md", "hD", "rev", 0, Some("id:D"))
            .unwrap();

        process_changed_paths(&state, &["d".to_string(), "e".to_string()]).expect("process");

        assert!(
            job_targets(&state, "move").is_empty(),
            "same filename, different contents — not a rename"
        );
        assert!(
            job_targets(&state, "delete").contains(&"d/README.md".to_string()),
            "and the real deletion must still propagate"
        );
    }

    /// W1. A child of a folder that is itself moving travels with it. Enqueueing both is
    /// not merely redundant: jobs drain by id, so one transient failure on the folder move
    /// lets the child move run first and create the destination, after which the folder
    /// move hits `to/conflict` and is dropped — stranding the old folder on Dropbox with no
    /// index row pointing at it.
    #[test]
    fn a_child_of_a_moving_directory_is_not_moved_separately() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/one.txt"), b"aaa").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("e/one.txt")).unwrap();
        state.db.upsert_known_folder("d").unwrap();
        state
            .db
            .upsert_local_file("d/one.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("d/one.txt", &hash, "rev", mtime, Some("id:ONE"))
            .unwrap();

        let n = process_changed_paths(
            &state,
            &[
                "d".to_string(),
                "e".to_string(),
                "e/one.txt".to_string(),
                "d/one.txt".to_string(),
            ],
        )
        .expect("process");

        assert_eq!(
            move_jobs(&state),
            vec![("d".to_string(), "e".to_string())],
            "the folder move carries its children; a second move for a child is a trap"
        );
        assert_eq!(n, 1);
    }

    /// C3-bis. C3 was applied to the file correlator and not to the directory one, which kept
    /// asking whether a remote row EXISTED. The size guard does not cover for it: an in-place
    /// edit of the same length — a fixed-width record, an EXIF rewrite, a sqlite file — is
    /// exactly the shape that slips through. Dropbox would relocate the OLD contents and
    /// nothing would ever notice, because no code path compares the local hash against the
    /// remote one.
    #[test]
    fn a_directory_rename_is_not_a_move_when_dropbox_holds_different_content() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/one.txt"), b"edited!!").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("e/one.txt")).unwrap();

        state.db.upsert_known_folder("d").unwrap();
        state
            .db
            .upsert_local_file("d/one.txt", &hash, size, mtime)
            .unwrap();
        // Same LENGTH, different bytes — the size guard is satisfied and cannot help.
        state
            .db
            .upsert_remote_file(
                "d/one.txt",
                "STALE_REMOTE_HASH",
                "rev1",
                mtime,
                Some("id:ONE"),
            )
            .unwrap();

        process_changed_paths(
            &state,
            &["d".to_string(), "e".to_string(), "e/one.txt".to_string()],
        )
        .expect("process");

        assert!(
            job_targets(&state, "move").is_empty(),
            "Dropbox does not hold these bytes, so there is nothing to move"
        );
        assert_eq!(
            job_targets(&state, "upload"),
            vec!["e/one.txt".to_string()],
            "the edited bytes must go up"
        );
    }

    /// W3-bis. `correlate_renames` refuses to correlate when the old path has queued work;
    /// the directory correlator never even received `pending_targets`. The sequence is
    /// ordinary: a child is edited and its upload queued, the user renames the folder, the
    /// rewrite retargets that upload to the new path, jobs drain by id so the upload runs
    /// first and CREATES the destination on Dropbox — and the folder move then fails
    /// `to/conflict`, which is the outcome that used to destroy the source.
    #[test]
    fn a_directory_rename_racing_queued_work_falls_back() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/one.txt"), b"aaa").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("e/one.txt")).unwrap();

        state.db.upsert_known_folder("d").unwrap();
        state
            .db
            .upsert_local_file("d/one.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("d/one.txt", &hash, "rev1", mtime, Some("id:ONE"))
            .unwrap();
        // An upload of the child is already queued and has not drained.
        state
            .db
            .enqueue_job("upload", Some("d/one.txt"), Some("d/one.txt"))
            .unwrap();

        process_changed_paths(
            &state,
            &["d".to_string(), "e".to_string(), "e/one.txt".to_string()],
        )
        .expect("process");

        assert!(
            job_targets(&state, "move").is_empty(),
            "the optimisation must be given up when it could race"
        );
    }

    /// **The invariant the whole redesign exists for.**
    ///
    /// The index used to be rewritten when a move was enqueued, so every failure path had to
    /// undo it — and three rounds of review were spent on repairs that each turned out worse
    /// than the defect they fixed: a refused move deleting the user's file, then a refused
    /// folder move deleting the folder from Dropbox and every file locally, then an "abandon"
    /// that suppressed the fallback it deferred to. Six data-loss defects, all downstream of
    /// writing an outcome down before it happened.
    ///
    /// Nothing is written until Dropbox confirms. So this test does not check a repair — it
    /// checks that there is nothing to repair.
    #[test]
    fn a_move_that_never_runs_leaves_the_index_exactly_as_it_was() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::write(root.join("new.txt"), b"hello").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("new.txt")).unwrap();
        state
            .db
            .upsert_local_file("old.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("old.txt", &hash, "rev1", mtime, Some("id:OLD"))
            .unwrap();
        let before_local = state.db.get_local_file("old.txt").unwrap().unwrap();
        let before_remote = state.db.get_remote_file("old.txt").unwrap().unwrap();

        process_changed_paths(&state, &["old.txt".to_string(), "new.txt".to_string()])
            .expect("process");

        // The move is queued and has not run. Every index row is byte-for-byte what it was.
        let after_local = state.db.get_local_file("old.txt").unwrap().expect("row");
        let after_remote = state.db.get_remote_file("old.txt").unwrap().expect("row");
        assert_eq!(after_local.hash, before_local.hash);
        assert_eq!(after_local.item_id, before_local.item_id);
        assert_eq!(after_remote.content_hash, before_remote.content_hash);
        assert_eq!(after_remote.dropbox_id, before_remote.dropbox_id);
        assert!(state.db.get_local_file("new.txt").unwrap().is_none());
        assert!(state.db.get_remote_file("new.txt").unwrap().is_none());
    }

    /// A full scan landing between the enqueue and the drain must not undo the intent.
    ///
    /// This is the hazard the redesign trades for: while the move waits, the index describes
    /// the old world and the disk describes the new one, so the source looks deleted and the
    /// destination looks like a stranger. Propagating either would be destructive — the
    /// deletion recursively so, for a folder.
    #[test]
    fn a_scan_while_a_move_is_queued_neither_deletes_the_source_nor_uploads_the_destination() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::write(root.join("new.txt"), b"hello").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("new.txt")).unwrap();
        state
            .db
            .upsert_local_file("old.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("old.txt", &hash, "rev1", mtime, Some("id:OLD"))
            .unwrap();
        process_changed_paths(&state, &["old.txt".to_string(), "new.txt".to_string()])
            .expect("process");

        // The full scan runs before the move job drains.
        scan_local_changes_only(&state).expect("scan");

        assert!(
            job_targets(&state, "delete").is_empty(),
            "the source is not gone, it is waiting to be moved"
        );
        assert!(
            job_targets(&state, "upload").is_empty(),
            "and the destination must not be uploaded out from under the move"
        );
        assert_eq!(move_jobs(&state).len(), 1, "still exactly one move");
    }

    /// The folder twin of `a_scan_while_a_move_is_queued_...`.
    ///
    /// **Three review rounds ran aground on exactly this gap**: the file shape got a test, the
    /// folder shape did not, and the folder shape is where the recursive delete lives. The
    /// hazard is prefix-shaped — a queued `move d → e` puts only `d` and `e` in
    /// `active_job_paths`, while everything under both is equally in flight.
    #[test]
    fn a_scan_while_a_folder_move_is_queued_protects_the_whole_subtree() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/one.txt"), b"aaa").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("e/one.txt")).unwrap();
        state.db.upsert_known_folder("d").unwrap();
        state
            .db
            .upsert_local_file("d/one.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("d/one.txt", &hash, "rev1", mtime, Some("id:ONE"))
            .unwrap();
        let identity = state
            .db
            .get_local_file("d/one.txt")
            .unwrap()
            .unwrap()
            .item_id;

        process_changed_paths(&state, &["d".to_string(), "e".to_string()]).expect("process");
        assert_eq!(move_jobs(&state), vec![("d".to_string(), "e".to_string())]);

        // The full scan runs before the move drains.
        scan_local_changes_only(&state).expect("scan");

        assert!(
            job_targets(&state, "upload").is_empty(),
            "a descendant of the destination is not a stranger — uploading it costs the item \
             its identity and makes the move fail to/conflict"
        );
        assert!(
            job_targets(&state, "delete").is_empty(),
            "and nothing under the source may be deleted; delete_v2 on a folder is recursive"
        );
        // The original identity is still the only one.
        assert_eq!(
            state
                .db
                .get_local_file("d/one.txt")
                .unwrap()
                .unwrap()
                .item_id,
            identity
        );
        assert!(state.db.get_local_file("e/one.txt").unwrap().is_none());
    }

    /// C1's folder case: a move queued by an EARLIER batch, with the old path reported absent
    /// by a later one. The targeted deletion path had no protection at all, so this produced
    /// a recursive remote delete of the folder the user had just renamed — propagated to every
    /// other device — plus the loss of every descendant's identity.
    #[test]
    fn a_later_batch_reporting_the_source_absent_does_not_delete_a_pending_move() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/one.txt"), b"aaa").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("e/one.txt")).unwrap();
        state.db.upsert_known_folder("d").unwrap();
        state
            .db
            .upsert_local_file("d/one.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("d/one.txt", &hash, "rev1", mtime, Some("id:ONE"))
            .unwrap();

        // Batch one correlates the rename.
        process_changed_paths(&state, &["d".to_string(), "e".to_string()]).expect("batch 1");
        // Batch two reports the old path absent — the watcher does this routinely.
        process_changed_paths(&state, &["d".to_string()]).expect("batch 2");

        assert!(
            job_targets(&state, "delete").is_empty(),
            "the source is queued for a move, not gone"
        );
        assert_eq!(
            state.db.list_known_folders().unwrap(),
            vec!["d".to_string()],
            "and its folder row must survive, or the move confirms with the wrong shape"
        );
        assert!(
            state.db.get_local_file("d/one.txt").unwrap().is_some(),
            "and every descendant keeps its row, and therefore its identity"
        );
    }

    /// The file twin of the above.
    #[test]
    fn a_later_batch_reporting_a_renamed_file_absent_does_not_delete_it() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::write(root.join("new.txt"), b"hello").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("new.txt")).unwrap();
        state
            .db
            .upsert_local_file("old.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("old.txt", &hash, "rev1", mtime, Some("id:OLD"))
            .unwrap();

        process_changed_paths(&state, &["old.txt".to_string(), "new.txt".to_string()])
            .expect("batch 1");
        process_changed_paths(&state, &["old.txt".to_string()]).expect("batch 2");

        assert!(job_targets(&state, "delete").is_empty());
        assert!(state.db.get_local_file("old.txt").unwrap().is_some());
    }

    /// C2 — the round-5 finding, and the worst kind: a deletion that is not deferred but
    /// **lost**.
    ///
    /// Holding a deletion back for any job in flight was too broad. The materialization sweep
    /// plants a `.cloudsc` sidecar for any remote child whose local counterpart is absent,
    /// consulting no index at all; `process_local_file_deletion` then drops a delete whose
    /// path has a placeholder and removes the index row that remembers it. The file stayed on
    /// Dropbox forever, a phantom sidecar sat on disk, and nothing ever asked again.
    ///
    /// The sequence is ordinary: edit a file, rename it before the upload drains. Only a
    /// **move** may hold a deletion back now, because only a move relocates the path.
    #[test]
    fn a_deletion_racing_an_upload_is_emitted_not_swallowed() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::write(root.join("new.txt"), b"hello").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("new.txt")).unwrap();
        state
            .db
            .upsert_local_file("old.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("old.txt", &hash, "rev1", mtime, Some("id:OLD"))
            .unwrap();
        // The user edited it, so an upload is already queued and has not drained.
        state
            .db
            .enqueue_job("upload", Some("old.txt"), Some("old.txt"))
            .unwrap();

        process_changed_paths(&state, &["old.txt".to_string(), "new.txt".to_string()])
            .expect("process");

        assert!(
            job_targets(&state, "move").is_empty(),
            "correlation is still refused while a job names the old path"
        );
        assert_eq!(
            job_targets(&state, "delete"),
            vec!["old.txt".to_string()],
            "but the deletion must be EMITTED — an upload does not relocate the path, and \
             holding it back lets the sweep plant a sidecar that swallows it for good"
        );
    }

    /// C1 — the file correlator was left asking the exact-path question while the commit
    /// message said both correlators had been converted. With a folder move queued, a later
    /// batch carrying the child paths correlated the child as its own rename; jobs drain by
    /// id, so the folder move rewrote the child's rows first and the child move then burned
    /// five attempts into `failed` — a permanent sync error on a rename that succeeded.
    #[test]
    fn a_child_of_a_queued_folder_move_is_not_correlated_by_a_later_batch() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/one.txt"), b"aaa").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("e/one.txt")).unwrap();
        state.db.upsert_known_folder("d").unwrap();
        state
            .db
            .upsert_local_file("d/one.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("d/one.txt", &hash, "rev1", mtime, Some("id:ONE"))
            .unwrap();

        process_changed_paths(&state, &["d".to_string(), "e".to_string()]).expect("batch 1");
        // FSEvents reports the child paths separately, routinely.
        process_changed_paths(&state, &["d/one.txt".to_string(), "e/one.txt".to_string()])
            .expect("batch 2");

        assert_eq!(
            move_jobs(&state),
            vec![("d".to_string(), "e".to_string())],
            "the folder move carries its children; a second move for a child fails and stays \
             failed, which the user sees as a permanent sync error"
        );
    }

    /// The `known_folders` filter in `enqueue_targeted_deletions`, which had no test.
    ///
    /// Every other test short-circuits before reaching it: the guard at the top of the
    /// function returns early whenever the reported path is itself covered. This one only
    /// matters when the reported path is **not** covered but a sub-folder is — a parent
    /// reported absent while a move is queued on a folder inside it. It is the last thing
    /// standing between that report and a recursive remote `delete_v2` of a folder whose
    /// contents are mid-relocation.
    #[test]
    fn a_parent_reported_absent_does_not_delete_a_subfolder_with_a_queued_move() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        // `parent/inner` is renamed to `parent/moved`, so a move is queued naming both.
        std::fs::create_dir_all(root.join("parent/moved")).unwrap();
        std::fs::write(root.join("parent/moved/one.txt"), b"aaa").unwrap();
        let (hash, size, mtime) =
            crate::path_util::hash_file(&root.join("parent/moved/one.txt")).unwrap();
        state.db.upsert_known_folder("parent").unwrap();
        state.db.upsert_known_folder("parent/inner").unwrap();
        // A sub-folder UNDER the move's destination. It is not a member of the move set by
        // name, so only the prefix predicate protects it — an exact match lets it through to
        // a recursive remote delete.
        state.db.upsert_known_folder("parent/moved/deep").unwrap();
        state
            .db
            .upsert_local_file("parent/inner/one.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("parent/inner/one.txt", &hash, "rev1", mtime, Some("id:ONE"))
            .unwrap();
        process_changed_paths(
            &state,
            &["parent/inner".to_string(), "parent/moved".to_string()],
        )
        .expect("batch 1");
        assert_eq!(
            move_jobs(&state),
            vec![("parent/inner".to_string(), "parent/moved".to_string())]
        );

        // Now the watcher reports the PARENT absent. `parent` itself has no queued move, so
        // the early return does not fire and the folder loop is reached.
        std::fs::remove_dir_all(root.join("parent")).ok();
        process_changed_paths(&state, &["parent".to_string()]).expect("batch 2");

        assert!(
            !job_targets(&state, "delete").contains(&"parent/inner".to_string()),
            "a folder with a queued move must not be recursively deleted on Dropbox"
        );
        // And its FILES are guarded separately, by the descendant filter rather than the
        // folder one. The test stopped one assertion short of that branch, which is why
        // mutating it left the suite green: every other test short-circuits before reaching
        // it, because the early return fires whenever the reported path is itself covered.
        assert!(
            !job_targets(&state, "delete").contains(&"parent/inner/one.txt".to_string()),
            "nor may its contents be deleted individually"
        );
        assert!(
            !job_targets(&state, "delete").contains(&"parent/moved/deep".to_string()),
            "nor a sub-folder under the destination, which delete_v2 would remove recursively"
        );
    }

    /// The prefix behaviour of the deletion guards, pinned.
    ///
    /// Every deletion test so far reported the **folder** absent, and a folder is an exact
    /// member of `active_move_paths` — so reverting those guards to `.contains()` left the
    /// suite green. The hazard they exist for is the other shape: a queued `move d → e` names
    /// only `d` and `e`, while every descendant is equally mid-relocation, and the watcher
    /// routinely reports descendants on their own.
    ///
    /// This is the test that distinguishes the prefix predicate from the exact match. Without
    /// it, reverting any of those guards — which this ticket has done by accident five times —
    /// says nothing.
    #[test]
    fn a_descendant_reported_absent_during_a_folder_move_is_not_deleted() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/one.txt"), b"aaa").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("e/one.txt")).unwrap();
        state.db.upsert_known_folder("d").unwrap();
        state
            .db
            .upsert_local_file("d/one.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("d/one.txt", &hash, "rev1", mtime, Some("id:ONE"))
            .unwrap();

        process_changed_paths(&state, &["d".to_string(), "e".to_string()]).expect("batch 1");
        assert_eq!(move_jobs(&state), vec![("d".to_string(), "e".to_string())]);

        // A later batch reports only the DESCENDANT absent. It is not in the move set by
        // name — only its folder is — so an exact-match guard lets it through.
        process_changed_paths(&state, &["d/one.txt".to_string()]).expect("batch 2");

        assert!(
            job_targets(&state, "delete").is_empty(),
            "a descendant of a folder being moved is not a deletion"
        );
        assert!(
            state.db.get_local_file("d/one.txt").unwrap().is_some(),
            "and it keeps its row, and therefore its identity"
        );
    }

    /// The same shape for the full scan's deletion filters, which walk the whole tree rather
    /// than a reported batch. `:1170` was pinned; `:1180`, the folder half, was not.
    #[test]
    fn a_full_scan_during_a_folder_move_deletes_nothing_under_it() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/one.txt"), b"aaa").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("e/one.txt")).unwrap();
        state.db.upsert_known_folder("d").unwrap();
        state.db.upsert_known_folder("d/inner").unwrap();
        state
            .db
            .upsert_local_file("d/one.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("d/one.txt", &hash, "rev1", mtime, Some("id:ONE"))
            .unwrap();

        process_changed_paths(&state, &["d".to_string(), "e".to_string()]).expect("correlate");
        scan_local_changes_only(&state).expect("scan");

        assert!(
            job_targets(&state, "delete").is_empty(),
            "neither the descendant file nor the sub-folder may be deleted mid-move"
        );
    }

    /// A vanished path with no counterpart is still a delete. The correlation must not be so
    /// eager that deleting a file looks like moving it somewhere unobserved.
    #[test]
    fn a_deletion_with_no_counterpart_is_still_a_deletion() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state.db.upsert_local_file("gone.txt", "h", 5, 0).unwrap();

        let n = process_changed_paths(&state, &["gone.txt".to_string()]).expect("process");

        assert_eq!(n, 1);
        assert_eq!(job_targets(&state, "delete"), vec!["gone.txt".to_string()]);
        assert!(job_targets(&state, "move").is_empty());
    }

    /// An appeared file whose bytes match nothing that vanished is a new file, not a move.
    #[test]
    fn an_unrelated_new_file_is_not_mistaken_for_a_move() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        // Something did vanish in this batch — but with different content.
        state
            .db
            .upsert_local_file("gone.txt", "DIFFERENT", 5, 0)
            .unwrap();
        std::fs::write(root.join("fresh.txt"), b"hello").unwrap();

        process_changed_paths(&state, &["gone.txt".to_string(), "fresh.txt".to_string()])
            .expect("process");

        assert_eq!(job_targets(&state, "upload"), vec!["fresh.txt".to_string()]);
        assert_eq!(job_targets(&state, "delete"), vec!["gone.txt".to_string()]);
        assert!(job_targets(&state, "move").is_empty());
    }

    /// A rename must not orphan the records that point at the old name. `add_conflict` stores
    /// three paths per row and `enqueue_job` addresses its target by path, so both follow the
    /// item rather than being left behind pointing at nothing.
    #[test]
    fn a_conflict_record_follows_its_subject_through_a_rename() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::write(root.join("new.txt"), b"hello").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("new.txt")).unwrap();
        state
            .db
            .upsert_local_file("old.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("old.txt", &hash, "rev1", mtime, Some("id:OLD"))
            .unwrap();
        state
            .db
            .add_conflict("old.txt", "old.txt", "unresolved", None, false)
            .unwrap();

        process_changed_paths(&state, &["old.txt".to_string(), "new.txt".to_string()])
            .expect("process");
        // The rewrite now happens when the server confirms the move, so drive it directly —
        // the network call around it is manual-QA-only.
        state
            .db
            .move_index_row("old.txt", "new.txt")
            .expect("confirm");

        let conflicts = state.db.list_recent_conflicts(10).expect("conflicts");
        assert_eq!(conflicts.len(), 1, "the record must not be dropped");
        assert_eq!(
            conflicts[0].local_path, "new.txt",
            "nor left pointing at a path that no longer exists"
        );
    }

    /// DBSYNC-96 measured a directory rename as one delete per tracked descendant, plus the
    /// folder row, plus a full upload each — **three** deletes for a two-file folder, not
    /// two, because the folder row goes as well. **DBSYNC-99 slice 4 inverts it.**
    ///
    /// **The assertion that matters is the job count.** A directory move implemented as a
    /// per-child loop reaches the same end state and would satisfy any test that only
    /// checked where the files ended up, while delivering none of the benefit — the whole
    /// point is that renaming a folder costs the same as renaming a file.
    #[test]
    fn a_directory_rename_is_billed_as_one_move() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        // New directory on disk with the two files in it.
        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/one.txt"), b"aaa").unwrap();
        std::fs::write(root.join("e/two.txt"), b"bbb").unwrap();

        // The index holds all of it under the old name, and Dropbox has it.
        state.db.upsert_known_folder("d").unwrap();
        for (child, bytes) in [("one.txt", "aaa"), ("two.txt", "bbb")] {
            let (hash, size, mtime) =
                crate::path_util::hash_file(&root.join(format!("e/{child}"))).unwrap();
            let _ = bytes;
            let old_rel = format!("d/{child}");
            state
                .db
                .upsert_local_file(&old_rel, &hash, size, mtime)
                .unwrap();
            state
                .db
                .upsert_remote_file(&old_rel, &hash, "rev1", mtime, Some("id:CHILD"))
                .unwrap();
        }
        let identity = state
            .db
            .get_local_file("d/one.txt")
            .unwrap()
            .unwrap()
            .item_id
            .expect("identity");

        let n = process_changed_paths(
            &state,
            &[
                "d".to_string(),
                "e".to_string(),
                "e/one.txt".to_string(),
                "e/two.txt".to_string(),
            ],
        )
        .expect("process");

        // ONE job. Not one per child, and not one per child plus the folder.
        assert_eq!(n, 1, "a folder rename must cost what a file rename costs");
        assert_eq!(
            move_jobs(&state),
            vec![("d".to_string(), "e".to_string())],
            "one move, and it must name where the folder came FROM as well as where it went"
        );
        assert!(job_targets(&state, "delete").is_empty());
        assert!(
            job_targets(&state, "upload").is_empty(),
            "not one byte of the contents goes back up"
        );

        // The index has NOT moved yet, and that is the point: a move that Dropbox refuses
        // has nothing to undo, because nothing was written. The subtree rewrite happens in
        // `move_remote_file_internal` once the server confirms, and
        // `move_index_subtree_rewrites_the_subtree_and_leaves_siblings_alone` covers that it
        // travels whole when it does.
        assert_eq!(
            state.db.list_known_folders().unwrap(),
            vec!["d".to_string()]
        );
        assert_eq!(
            state
                .db
                .get_local_file("d/one.txt")
                .unwrap()
                .unwrap()
                .item_id,
            Some(identity)
        );
        assert!(state.db.get_local_file("e/one.txt").unwrap().is_none());
    }

    /// A directory whose tracked contents do NOT all turn up under the new name is not a
    /// rename that can be collapsed. Falling back costs bandwidth; guessing costs data.
    ///
    /// **Every other guard is deliberately satisfied here** so that only the completeness
    /// check can block the pairing: `e` is untracked, `one.txt` is byte-for-byte the size
    /// the index records, and both descendants have remote rows. An earlier version of this
    /// test seeded no remote rows at all, so `get_remote_file` blocked the correlation and
    /// the test passed with the guard it is named after removed — green for the wrong
    /// reason, caught by the DBSYNC-99 review.
    #[test]
    fn a_partial_directory_match_is_not_collapsed_into_a_move() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::create_dir_all(root.join("e")).unwrap();
        std::fs::write(root.join("e/one.txt"), b"aaa").unwrap();

        state.db.upsert_known_folder("d").unwrap();
        state.db.upsert_local_file("d/one.txt", "h1", 3, 0).unwrap();
        // Tracked under the old name, but absent under the new one. This alone must stop it.
        state.db.upsert_local_file("d/two.txt", "h2", 3, 0).unwrap();
        state
            .db
            .upsert_remote_file("d/one.txt", "h1", "rev", 0, Some("id:ONE"))
            .unwrap();
        state
            .db
            .upsert_remote_file("d/two.txt", "h2", "rev", 0, Some("id:TWO"))
            .unwrap();

        process_changed_paths(
            &state,
            &["d".to_string(), "e".to_string(), "e/one.txt".to_string()],
        )
        .expect("process");

        assert!(
            job_targets(&state, "move").is_empty(),
            "an incomplete match must not be guessed at"
        );
        assert!(job_targets(&state, "delete").contains(&"d/two.txt".to_string()));
    }

    #[test]
    fn targeted_removed_file_enqueues_delete() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        // Indexed but absent on disk → deletion.
        state.db.upsert_local_file("gone.txt", "h", 3, 0).unwrap();

        let n = process_changed_paths(&state, &["gone.txt".to_string()]).expect("process");
        assert_eq!(n, 1);
        assert_eq!(job_targets(&state, "delete"), vec!["gone.txt".to_string()]);
        assert!(state.db.get_local_file("gone.txt").unwrap().is_none());
    }

    #[test]
    fn targeted_dehydrated_file_is_not_remote_deleted() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state.db.upsert_local_file("d.txt", "h", 3, 0).unwrap();
        // A `.cloudsc` placeholder means it was DEHYDRATED, not deleted (DBSYNC-45).
        std::fs::write(sync_root(&state).join("d.txt.cloudsc"), b"{}").unwrap();

        let n = process_changed_paths(&state, &["d.txt".to_string()]).expect("process");
        assert_eq!(n, 0);
        assert!(job_targets(&state, "delete").is_empty());
        assert!(state.db.get_local_file("d.txt").unwrap().is_none()); // untracked, not deleted
    }

    #[test]
    fn targeted_ignored_and_cloudsc_paths_are_skipped() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        let n = process_changed_paths(
            &state,
            &[
                ".DS_Store".to_string(),
                "x.cloudsc".to_string(),
                "._resource".to_string(),
            ],
        )
        .expect("process");
        assert_eq!(n, 0);
        assert!(state.db.list_recent_jobs(50).unwrap().is_empty());
    }

    #[test]
    fn targeted_removed_directory_deletes_children_and_folder() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state.db.upsert_local_file("dir/a.txt", "h", 1, 0).unwrap();
        state.db.upsert_local_file("dir/b.txt", "h", 1, 0).unwrap();
        state.db.upsert_known_folder("dir").unwrap();
        // Nothing on disk under `dir` → the whole folder was removed.

        let n = process_changed_paths(&state, &["dir".to_string()]).expect("process");
        assert_eq!(n, 3);
        let deletes = job_targets(&state, "delete");
        assert!(deletes.contains(&"dir/a.txt".to_string()));
        assert!(deletes.contains(&"dir/b.txt".to_string()));
        assert!(deletes.contains(&"dir".to_string()));
        assert!(state.db.get_local_file("dir/a.txt").unwrap().is_none());
        assert!(state.db.list_known_folders().unwrap().is_empty());
    }

    #[test]
    fn targeted_missing_sync_root_bails_out() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state
            .db
            .set_sync_folder(&tmp.path().join("does-not-exist").to_string_lossy())
            .unwrap();
        state.db.upsert_local_file("a.txt", "h", 1, 0).unwrap();

        let n = process_changed_paths(&state, &["a.txt".to_string()]).expect("process");
        assert_eq!(n, 0, "a missing root must never be read as a mass deletion");
        assert!(state.db.list_recent_jobs(50).unwrap().is_empty());
    }

    #[test]
    fn delete_is_suppressed_when_path_is_a_cloud_only_placeholder() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let sync = tmp.path().join("synced");
        // A queued remote delete whose path now has a `.cloudsc` sidecar is a
        // dehydration (free up space), not a user deletion → suppress at drain time.
        // (The native CfAPI placeholder branch needs a real sync root, so it is
        // exercised by manual/integration testing; here we cover the `.cloudsc` case
        // and the genuine-deletion case that must still propagate.)
        std::fs::write(sync.join("foo.txt.cloudsc"), b"{}").unwrap();
        assert!(super::delete_suppressed_by_dehydration(&state, "foo.txt"));
        assert!(
            !super::delete_suppressed_by_dehydration(&state, "gone.txt"),
            "a genuinely deleted file (no placeholder) must still be deleted on remote"
        );
    }

    // ---- DBSYNC-65 (Slice 1): capture delete-time parent rev (plumbing only) ----

    #[test]
    fn file_deletion_captures_remote_rev_on_enqueue() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        // No `.cloudsc`/native placeholder at this path, so the enqueue path in
        // `process_local_file_deletion` is actually exercised (not short-circuited).
        state
            .db
            .upsert_remote_file("foo.txt", "hash", "rev123", 0, None)
            .expect("seed remote row");
        // The deletion handler re-reads the local row (DBSYNC-114): only a tracked file is one.
        state
            .db
            .upsert_local_file("foo.txt", "hash", 1, 0)
            .expect("seed local row");

        let n =
            super::process_local_file_deletion(&state, &PrefixFilter::default(), &root, "foo.txt")
                .expect("process");
        assert_eq!(n, 1);

        let job = state
            .db
            .pick_next_due_job()
            .expect("pick job")
            .expect("job present");
        assert_eq!(job.job_type, "delete");
        assert_eq!(job.delete_parent_rev, Some("rev123".to_string()));
    }

    #[test]
    fn file_deletion_with_no_remote_index_row_enqueues_none_rev() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        // No `remote_file_index` row seeded for this path. A local row is: the deletion
        // handler re-reads it (DBSYNC-114), and only a tracked file can have been deleted.
        state
            .db
            .upsert_local_file("gone.txt", "hash", 1, 0)
            .expect("seed local row");

        let n =
            super::process_local_file_deletion(&state, &PrefixFilter::default(), &root, "gone.txt")
                .expect("process");
        assert_eq!(n, 1);

        let job = state
            .db
            .pick_next_due_job()
            .expect("pick job")
            .expect("job present");
        assert_eq!(job.delete_parent_rev, None);
    }

    #[test]
    fn folder_deletion_always_enqueues_none_rev() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        // Seeded defensively at the folder's path — `process_known_folder_deletion`
        // must never consult `remote_file_index` (folders aren't keyed there).
        state
            .db
            .upsert_remote_file("dir", "hash", "rev999", 0, None)
            .expect("seed remote row");

        let n =
            super::process_known_folder_deletion(&state, &PrefixFilter::default(), &root, "dir")
                .expect("process");
        assert_eq!(n, 1);

        let job = state
            .db
            .pick_next_due_job()
            .expect("pick job")
            .expect("job present");
        assert_eq!(job.job_type, "delete");
        assert_eq!(job.delete_parent_rev, None);
    }

    #[test]
    fn re_enqueuing_delete_refreshes_stale_parent_rev() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        state
            .db
            .enqueue_delete_job("foo.txt", Some("old_rev"))
            .expect("enqueue old");
        state
            .db
            .enqueue_delete_job("foo.txt", Some("new_rev"))
            .expect("enqueue new");

        let active: Vec<_> = state
            .db
            .list_recent_jobs(50)
            .expect("list jobs")
            .into_iter()
            .filter(|j| {
                j.job_type == "delete"
                    && matches!(j.status.as_str(), "queued" | "retry_wait" | "running")
            })
            .collect();
        assert_eq!(
            active.len(),
            1,
            "re-enqueuing the same delete target must collapse into one active job, not duplicate"
        );
        assert_eq!(active[0].delete_parent_rev, Some("new_rev".to_string()));
    }

    // ---- DBSYNC-55: editor-temp / vanished-source handling ----

    fn last_error(state: &AppState) -> Option<String> {
        state
            .sync_engine
            .lock()
            .unwrap()
            .current_status(false)
            .last_error
    }

    /// Marks the next due job `failed`, as the queue does (never `apply_job_failure`).
    fn fail_enqueued(state: &AppState, job_type: &str, p: &str) {
        state.db.enqueue_job(job_type, Some(p), Some(p)).unwrap();
        let job = state.db.pick_next_due_job().unwrap().expect("due job");
        state.db.mark_job_failed(job.id, 3, Some("boom")).unwrap();
    }

    /// Precondition: before Retry the tray does show the failure, so a refresh that does
    /// nothing cannot make the clean-tray assertion pass.
    fn tray_shows_the_failure(state: &AppState) {
        super::refresh_queue_depth_internal(state).unwrap();
        assert!(
            last_error(state).is_some(),
            "fixture: the tray shows the failed row"
        );
    }

    fn tray_is_clean(state: &AppState) {
        super::refresh_queue_depth_internal(state).unwrap();
        assert_eq!(last_error(state), None);
        assert_ne!(
            state
                .sync_engine
                .lock()
                .unwrap()
                .current_status(false)
                .health,
            "error"
        );
    }

    /// DBSYNC-113: after Retry on duplicate `failed` rows, no stale error stays in the tray.
    /// (No upload debts in this fixture: they feed the tray on their own.)
    #[test]
    fn tray_is_clean_after_retry_of_duplicate_failed_rows() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        fail_enqueued(&state, "upload", "a");
        fail_enqueued(&state, "upload", "a");

        tray_shows_the_failure(&state);
        assert_eq!(state.db.requeue_failed_jobs().unwrap(), 1);
        tray_is_clean(&state);
    }

    /// DBSYNC-113: same for a failed row shadowed by an active twin.
    #[test]
    fn tray_is_clean_after_retry_of_a_row_with_an_active_twin() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        fail_enqueued(&state, "upload", "a");
        state
            .db
            .enqueue_job("upload", Some("a"), Some("a"))
            .unwrap();

        tray_shows_the_failure(&state);
        assert_eq!(state.db.requeue_failed_jobs().unwrap(), 0);
        tray_is_clean(&state);
    }

    fn delete_jobs(state: &AppState) -> Vec<String> {
        state
            .db
            .list_recent_jobs(50)
            .unwrap()
            .into_iter()
            .filter(|j| j.job_type == "delete")
            .filter_map(|j| j.target_path)
            .collect()
    }

    /// DBSYNC-112: a folder rename whose move sits in `retry_wait` while a scan runs.
    ///
    /// The scan registers the destination `CV` and `CV/sub` in `known_folders`. When the move
    /// then completes, `move_index_subtree` used to lose the collision and strand `Docs` and
    /// `Docs/sub`, which the next scan read as deleted folders and answered with recursive
    /// `delete` jobs. Every step goes through the pipeline's own seams; nothing here reaches
    /// the network.
    #[test]
    fn a_retried_folder_move_does_not_strand_the_old_folder_rows() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        std::fs::create_dir_all(root.join("Docs").join("sub")).unwrap();
        std::fs::write(root.join("Docs").join("sub").join("a.txt"), b"aaa").unwrap();

        // First scan, then the upload settles (the harness's own step).
        super::scan_local_changes_only(&state).unwrap();
        let upload = state.db.pick_next_due_job().unwrap().expect("upload job");
        let key = upload.target_path.clone().unwrap();
        assert_eq!(key, "Docs/sub/a.txt");
        let hash = state.db.get_local_file(&key).unwrap().unwrap().hash;
        crate::dropbox_transfer::record_upload_result(
            &state,
            &key,
            Some(crate::models::UploadCommitResponse {
                id: Some("id:A".into()),
                content_hash: Some(hash),
                rev: Some("r1".into()),
                server_modified: None,
            }),
        );
        state.db.mark_job_completed(upload.id).unwrap();
        assert_eq!(state.db.list_known_folders().unwrap(), ["Docs", "Docs/sub"]);

        // Rename; the watcher correlates it into a move, which then backs off.
        std::fs::rename(root.join("Docs"), root.join("CV")).unwrap();
        super::process_changed_paths(&state, &["Docs".to_string(), "CV".to_string()]).unwrap();
        let mv = state
            .db
            .list_recent_jobs(200)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "move")
            .expect("the watcher must correlate the rename into a move");
        state
            .db
            .mark_job_retry_wait(mv.id, 1, "2999-01-01T00:00:00Z", Some("transient"))
            .unwrap();

        // The periodic scan lands in the window and registers the destination folders.
        super::scan_local_changes_only(&state).unwrap();
        assert!(
            state
                .db
                .list_known_folders()
                .unwrap()
                .contains(&"CV/sub".to_string()),
            "the in-window scan must have registered the destination, or this test proves nothing"
        );

        // The move completes: `apply_confirmed_move` is the index rewrite of
        // `move_remote_file_internal`, the one part with no network in it.
        let source = mv.source_path.clone().expect("move source");
        assert_eq!(source, "Docs");
        crate::dropbox_transfer::apply_confirmed_move(&state, &source, "CV").unwrap();
        state.db.mark_job_completed(mv.id).unwrap();
        super::scan_local_changes_only(&state).unwrap();

        assert_eq!(
            state.db.list_known_folders().unwrap(),
            ["CV", "CV/sub"],
            "the old folder rows must travel, not be stranded"
        );
        // Nothing stranded in the file tables either (`apply_confirmed_move` only logs the
        // stranded count, so assert the rows themselves).
        assert!(state.db.get_local_file("Docs/sub/a.txt").unwrap().is_none());
        assert!(state
            .db
            .get_remote_file("Docs/sub/a.txt")
            .unwrap()
            .is_none());
        assert!(state.db.get_local_file("CV/sub/a.txt").unwrap().is_some());
        assert!(state.db.get_remote_file("CV/sub/a.txt").unwrap().is_some());
        let destructive: Vec<(String, Option<String>)> = state
            .db
            .list_recent_jobs(500)
            .unwrap()
            .into_iter()
            .filter(|j| j.job_type == "delete" || j.job_type == "local_delete")
            .map(|j| (j.job_type, j.target_path))
            .collect();
        assert!(
            destructive.is_empty(),
            "no delete may be enqueued for a folder that was only renamed: {destructive:?}"
        );
        assert!(delete_jobs(&state).is_empty());
    }

    /// DBSYNC-99. Build a refused file move exactly as production does, then settle it.
    ///
    /// Returns `(upload_job_id, content_hash)`. Nothing here writes a
    /// `local_file_index` row for the destination, **because the pipeline does not**: the
    /// correlator pairs only a destination the local index lacks, and pass three skips
    /// `moved_to` paths. Two earlier tests manufactured that row by hand and so asserted a
    /// world that never occurs — the gate they were defending could not pass in production
    /// and the whole mechanism was inert. Setup goes through `process_changed_paths`.
    fn refused_file_move(root: &std::path::Path, state: &AppState) -> (i64, String) {
        std::fs::write(root.join("new.txt"), b"hello").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("new.txt")).unwrap();
        state
            .db
            .upsert_local_file("old.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("old.txt", &hash, "rev1", mtime, Some("id:OLD"))
            .unwrap();

        process_changed_paths(
            &state.clone(),
            &["old.txt".to_string(), "new.txt".to_string()],
        )
        .expect("process");
        assert_eq!(
            move_jobs(state),
            vec![("old.txt".to_string(), "new.txt".to_string())],
            "precondition: the scan enqueued a move"
        );
        assert!(
            state.db.get_local_file("new.txt").unwrap().is_none(),
            "precondition: the scan does NOT index the destination — this is the fact the \
             hand-written setup used to paper over"
        );

        // Dropbox refuses it permanently.
        crate::dropbox_transfer::rederive_refused_move(state, "old.txt", "new.txt", true).unwrap();
        let upload_id = state
            .db
            .list_recent_jobs(50)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "upload")
            .expect("the destination is queued for upload")
            .id;
        (upload_id, hash)
    }

    /// The falsifier for the defect that made the deferred deletion inert: with the bytes
    /// genuinely at the destination, the source must be deleted.
    #[test]
    fn a_landed_upload_settles_the_refused_moves_source() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        let (upload_id, hash) = refused_file_move(&root, &state);

        // The upload lands. `record_upload_result` writes the remote row and NOTHING else —
        // no local row — so this is the whole of what success leaves behind.
        state
            .db
            .upsert_remote_file("new.txt", &hash, "rev2", 0, Some("id:OLD"))
            .unwrap();

        crate::dropbox_transfer::settle_owed_source_deletion(&state, upload_id, "new.txt");

        assert_eq!(
            delete_jobs(&state),
            vec!["old.txt".to_string()],
            "the bytes ARE at the destination on Dropbox, so the source must be deleted"
        );
        let delete = state
            .db
            .list_recent_jobs(50)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "delete")
            .unwrap();
        assert_eq!(
            delete.delete_parent_rev.as_deref(),
            Some("rev1"),
            "carrying the source's pre-move rev, so `delete_v2` still notices a server-side \
             change in the meantime"
        );

        // Settled means the debt is DISCHARGED, not merely that a job appeared once. Without
        // this, removing the `clear` call entirely left the suite green — coverage of `clear`
        // had migrated to the db method while the mechanism went unpinned.
        assert_eq!(
            state.db.peek_deferred_source_delete(upload_id).unwrap(),
            None,
            "the debt must be cleared once the delete job exists"
        );
        state.db.mark_job_completed(delete.id).unwrap();
        crate::dropbox_transfer::settle_owed_source_deletion(&state, upload_id, "new.txt");
        assert_eq!(
            delete_jobs(&state).len(),
            1,
            "and a second settle cannot enqueue the same deletion again"
        );
    }

    /// And with nothing at the destination, the source is the only copy and must survive.
    #[test]
    fn an_upload_that_did_not_land_leaves_the_refused_moves_source_alone() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        let (upload_id, _) = refused_file_move(&root, &state);

        // No remote row for the destination: the upload no-oped (a vanished source, a
        // `.cloudsc` path) and put nothing on Dropbox.
        crate::dropbox_transfer::settle_owed_source_deletion(&state, upload_id, "new.txt");

        assert!(
            delete_jobs(&state).is_empty(),
            "Dropbox holds nothing at the destination — deleting the source removes the last copy"
        );
        assert_eq!(
            state
                .db
                .peek_deferred_source_delete(upload_id)
                .unwrap()
                .map(|(p, _)| p),
            Some("old.txt".to_string()),
            "and the debt survives the decline: reading it used to destroy it on first sight"
        );
        // The queue marks the job done right after settling, exactly as production does.
        state.db.mark_job_completed(upload_id).unwrap();

        // The notice is available immediately, with no hand-written row: `rederive_refused_
        // move` keeps the source's REMOTE row precisely so this precondition is real.
        //
        // The previous version of this test wrote that row itself, under a comment claiming
        // "the remote sweep re-indexes it". The sweep cannot: it is driven from the local
        // index, which no longer holds the path. So the notice could never fire in production
        // and this test passed only because it manufactured the state — the exact failure this
        // module's own helper exists to stop.
        super::refresh_queue_depth_internal(&state).expect("refresh");

        // Withholding is correct and it does not heal itself, so it cannot be a log line only.
        // It is deliberately NOT a conflict row: `resolve_conflict_internal` has no arm that
        // removes a stray remote path, so the buttons would be no-ops that mark it resolved.
        assert!(
            state
                .db
                .list_unresolved_conflict_local_paths()
                .unwrap()
                .is_empty(),
            "no conflict row: a conflict promises a resolution this shape does not have, and \
             telling the user they fixed it is worse than the log line"
        );
        let err = last_error(&state).expect("the user must be told the rename did not complete");
        assert!(
            err.contains("old.txt") && err.contains("new.txt"),
            "and told WHICH paths, or they cannot act on it: {err}"
        );
        // **The message must never recommend a deletion.** Here the destination was never put
        // on Dropbox, so `old.txt` is the user's only copy; the first version of this notice
        // said "delete 'old.txt' by hand".
        assert!(
            !err.to_lowercase().contains("delete"),
            "this must not instruct a deletion — the app itself refused to perform it: {err}"
        );
        assert!(
            err.contains("still holds it under the old name"),
            "it must say what is actually true of Dropbox right now: {err}"
        );

        // And it is durable: the next tick recomputes `last_error` from scratch and clears
        // anything transient. A bare `set_last_error` — the first thing I reached for — would
        // be gone here.
        super::refresh_queue_depth_internal(&state).expect("second refresh");
        assert!(
            last_error(&state).is_some_and(|e| e.contains("old.txt")),
            "the notice must survive a recompute, or the user sees it for one tick"
        );
    }

    /// The index fast path must compare hashes, not merely find rows.
    ///
    /// This site had a test and this commit's predecessor deleted it: the replacement
    /// deliberately has no local row and so exercises the **disk** branch instead. Two
    /// near-identical names, two different sites — "the `to/conflict` case is covered" was
    /// true of the group and false of this one, and substituting `local.hash == local.hash`
    /// left the whole suite green.
    ///
    /// The local row is production-built: once the move job is gone, an ordinary scan indexes
    /// the destination like any other new file.
    #[test]
    fn an_indexed_destination_with_a_different_remote_hash_withholds() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        let (upload_id, _) = refused_file_move(&root, &state);

        let move_id = state
            .db
            .list_recent_jobs(50)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "move")
            .unwrap()
            .id;
        state.db.mark_job_completed(move_id).unwrap();
        process_changed_paths(&state, &["new.txt".to_string()]).expect("scan indexes it");
        assert!(
            state.db.get_local_file("new.txt").unwrap().is_some(),
            "precondition: the scan gave the destination a local row"
        );

        // Dropbox holds something else entirely at that name — the `to/conflict` shape.
        state
            .db
            .upsert_remote_file("new.txt", "SOMEONE-ELSES-BYTES", "revX", 0, None)
            .unwrap();

        crate::dropbox_transfer::settle_owed_source_deletion(&state, upload_id, "new.txt");

        assert!(
            delete_jobs(&state).is_empty(),
            "rows on both sides is not agreement; deleting the source here loses the user's bytes"
        );
    }

    /// A destination that cannot be read is not a destination that matches.
    ///
    /// The disk fallback's `Err` arm was unpinned: making it return `Ok(true)` left 265 tests
    /// green while an unreadable destination — vanished, locked, permission denied — licensed
    /// deleting the source. That is the data-loss shape the comment above it forbids.
    #[test]
    fn an_unreadable_destination_withholds_the_deletion() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        let (upload_id, hash) = refused_file_move(&root, &state);

        // Dropbox reports the bytes are there...
        state
            .db
            .upsert_remote_file("new.txt", &hash, "rev2", 0, None)
            .unwrap();
        // ...but the destination is gone from disk, so nothing can confirm it.
        std::fs::remove_file(root.join("new.txt")).unwrap();
        assert!(
            state.db.get_local_file("new.txt").unwrap().is_none(),
            "precondition: no local row, so the check must reach the disk"
        );

        crate::dropbox_transfer::settle_owed_source_deletion(&state, upload_id, "new.txt");

        assert!(
            delete_jobs(&state).is_empty(),
            "unreadable is not proof of a match — withhold, because a duplicate is recoverable \
             and a wrong deletion is not"
        );
    }

    /// An upload must never overwrite content this client has never indexed.
    ///
    /// Every upload sends `mode: overwrite`, and the identical-content guard is gated on a
    /// local index row — so a path with no row, which is precisely one we have never seen,
    /// skipped the guard entirely. Reached through the `to/conflict` recovery: a collaborator
    /// creates a file, the user renames onto that name before the delta lands, `move_v2` is
    /// refused, and the recovery uploaded over another person's file with no conflict row and
    /// no log line.
    ///
    /// The destination here is `.cloudsc`, which returns `Ok(())` at the top of
    /// `upload_local_file_internal` before any network call — so this test cannot reach the
    /// guard. It is here to state that gap explicitly rather than leave it implied: the guard
    /// itself is pinned by `an_upload_over_unknown_remote_content_is_refused` below, which
    /// calls the DB-level precondition directly, and by the drain tests of `selective_sync`
    /// (a collision becomes a conflicted copy).
    #[test]
    fn a_path_with_no_local_row_is_the_state_the_overwrite_guard_defends() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        let (_upload_id, _) = refused_file_move(&root, &state);

        // This is the precondition the guard keys on, and `refused_file_move` asserts the
        // pipeline really produces it.
        assert!(
            state.db.get_local_file("new.txt").unwrap().is_none(),
            "a refused move's destination has no local row — which is what made the \
             identical-content guard structurally skippable"
        );
    }

    /// The other message branch: Dropbox is observed to hold BOTH names.
    ///
    /// Only the "could not be removed" wording was pinned; forcing `destination_on_dropbox`
    /// false left the whole suite green, so this branch — the `to/conflict` case, which is the
    /// marker that sends most moves down this path — was never exercised.
    ///
    /// The wording claims presence and never equivalence: a remote row at the destination can
    /// hold somebody else's content, so "both names" is true while "a spare copy" is not.
    #[test]
    fn a_destination_present_on_dropbox_says_both_names_exist() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        let (upload_id, _) = refused_file_move(&root, &state);
        state.db.mark_job_completed(upload_id).unwrap();
        // Dropbox holds the destination too, under different content — the `to/conflict` shape.
        state
            .db
            .upsert_remote_file("new.txt", "OTHER-BYTES", "revX", 0, None)
            .unwrap();

        super::refresh_queue_depth_internal(&state).expect("refresh");

        let err = last_error(&state).expect("the user must be told");
        assert!(
            err.contains("Dropbox holds both names"),
            "the destination IS on Dropbox, so the wording must say so: {err}"
        );
        assert!(
            !err.contains("could not be removed from Dropbox. Dropbox still holds it under"),
            "and must not use the no-knowledge wording: {err}"
        );
        assert!(
            !err.to_lowercase().contains("delete"),
            "and still recommends nothing: {err}"
        );
    }

    /// A dead upload surfaces its OWN error, not the advisory — and that ordering is the fix.
    ///
    /// The stranded notice used to outrank `latest_failed_error`, and since nothing ever
    /// clears the debt on a terminal row (no caller outside settle's success arm, `sync_jobs`
    /// never pruned of `done`/`failed`, `requeue_failed_jobs` touching only `failed`), it
    /// masked every real failure after it — an expired token, a full disk — for the life of
    /// the database. A job failure is actionable and clears itself when acted on; an advisory
    /// is not, so it must never be the thing hiding one.
    #[test]
    fn a_dead_upload_surfaces_its_own_error_not_the_advisory() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        // An upload whose path escapes the sync root fails in `safe_join`, which
        // `upload_local_file_internal` reaches BEFORE `get_access_token` — so this drains to
        // permanent failure deterministically, with no network and no keychain.
        assert!(state
            .db
            .enqueue_upload_then_delete("../escaped.txt", "old.txt", Some("rev1"))
            .unwrap());
        let upload_id = state
            .db
            .list_recent_jobs(10)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "upload")
            .unwrap()
            .id;
        // Last attempt, so the next drain takes the max-attempts branch.
        state
            .db
            .mark_job_retry_wait(upload_id, 4, &Utc::now().to_rfc3339(), Some("previous"))
            .unwrap();

        // Through the core with a lookup that panics if called: this job is an upload,
        // so the `local_delete` verification lookup must never run — and if it ever
        // did, it must not reach the real keychain the production shell wires in.
        assert!(super::process_sync_queue_core(&state, |rel| {
            panic!("verification lookup must not run for this job (rel={rel})")
        })
        .expect("drain"));

        assert_eq!(
            state
                .db
                .list_recent_jobs(10)
                .unwrap()
                .into_iter()
                .find(|j| j.id == upload_id)
                .unwrap()
                .status,
            "failed",
            "precondition: the upload really died rather than backing off again"
        );

        // Dropbox is observed to still hold the source, so the advisory is available...
        state
            .db
            .upsert_remote_file("old.txt", "H", "rev1", 0, Some("id:OLD"))
            .unwrap();
        assert!(
            state.db.unsettled_source_deletion().unwrap().is_some(),
            "precondition: the debt is stranded on a terminal row and would be reportable"
        );

        super::refresh_queue_depth_internal(&state).expect("refresh");
        let err = last_error(&state).expect("something must reach the user");
        // Discriminating, not co-varying: the destination in this test is `../escaped.txt`,
        // so BOTH messages contain "escaped.txt" and asserting that proves nothing. The
        // advisory's distinctive phrase is "was renamed to"; the job error's is the failure
        // reason itself.
        assert!(
            err.contains("rejected unsafe relative path"),
            "...but the actionable job error is what surfaces: {err}"
        );
        assert!(
            !err.contains("was renamed to"),
            "the advisory must NOT be what the user sees while a real failure stands: {err}"
        );
    }

    /// `to/conflict` is the marker that sends most moves here, and it means the destination is
    /// already TAKEN on Dropbox. A remote row can therefore exist without this upload having
    /// done anything, so presence is not the question — content is.
    #[test]
    fn a_destination_holding_other_content_does_not_license_the_deletion() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        let (upload_id, _) = refused_file_move(&root, &state);

        state
            .db
            .upsert_remote_file(
                "new.txt",
                "SOMEONE-ELSES-BYTES",
                "revX",
                0,
                Some("id:OTHER"),
            )
            .unwrap();

        crate::dropbox_transfer::settle_owed_source_deletion(&state, upload_id, "new.txt");

        assert!(
            delete_jobs(&state).is_empty(),
            "a destination that merely EXISTS on Dropbox is not the destination holding the \
             user's bytes"
        );
    }

    /// The queue's success arm must actually call the settle, with the job's own path.
    ///
    /// I claimed this wiring could not be tested without the network. It can:
    /// `upload_local_file_internal` returns `Ok(())` for a `.cloudsc` path at its very first
    /// line, before touching auth, disk or the database, so the success arm is reachable for
    /// free. Asserting the claim instead of spending ten minutes disproving it is what let the
    /// defect above ship.
    #[test]
    fn the_queues_success_arm_settles_the_debt_it_owes() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        let root = sync_root(&state);
        assert!(state
            .db
            .enqueue_upload_then_delete("new.txt.cloudsc", "old.txt", Some("rev1"))
            .unwrap());
        // The destination genuinely holds the bytes, established the way production does it:
        // a real file on disk plus the remote row `record_upload_result` would write. An
        // earlier version wrote a `local_file_index` row for this path instead — which the
        // scan never creates for a move destination, and doubly never for a `.cloudsc` path,
        // since `process_changed_paths` skips those outright. That is the same hand-built
        // state this module's own helper exists to stop using.
        std::fs::write(root.join("new.txt.cloudsc"), b"hello").unwrap();
        let (hash, _, _) = crate::path_util::hash_file(&root.join("new.txt.cloudsc")).unwrap();
        state
            .db
            .upsert_remote_file("new.txt.cloudsc", &hash, "rev2", 0, None)
            .unwrap();
        assert!(
            state
                .db
                .get_local_file("new.txt.cloudsc")
                .unwrap()
                .is_none(),
            "precondition: no manufactured local row — the gate must reach the disk"
        );

        // Through the core with a lookup that panics if called: this job is an upload,
        // so the `local_delete` verification lookup must never run — and if it ever
        // did, it must not reach the real keychain the production shell wires in.
        assert!(super::process_sync_queue_core(&state, |rel| {
            panic!("verification lookup must not run for this job (rel={rel})")
        })
        .expect("drain"));

        // What this pins is that the success arm calls settle at all. It does NOT pin which
        // field the destination is read from: `enqueue_upload_then_delete` inserts
        // `VALUES('upload', ?1, ?1, …)`, so `source_path` and `target_path` are equal by
        // construction for every row this mechanism creates, and an assertion here cannot
        // tell them apart. The earlier version of this test claimed it could.
        assert_eq!(
            delete_jobs(&state),
            vec!["old.txt".to_string()],
            "the upload's success arm must settle the debt it owes"
        );
    }

    /// A refused **folder** move must converge. Refusing to recover it is right; refusing
    /// silently is what left the user's data unsynced.
    ///
    /// Declining writes nothing, so the correlator's inputs were byte-for-byte identical on
    /// the next scan and it proposed the same pair again — a live `move_v2` per tick forever.
    /// And the pair is what suppresses the fallback: `under_moved_dir` skips every path below
    /// a paired destination, so the rename never reached Dropbox and **every later edit under
    /// the renamed folder stopped being uploaded**, with the UI reading `synced`. The doc
    /// comment called this "exactly what `main` does"; `main` has no directory correlation at
    /// all, so there the fallback runs and converges.
    #[test]
    fn a_refused_folder_move_falls_back_instead_of_looping() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::create_dir_all(root.join("Papers")).unwrap();
        std::fs::write(root.join("Papers/one.txt"), b"hello").unwrap();
        let (hash, size, mtime) =
            crate::path_util::hash_file(&root.join("Papers/one.txt")).unwrap();
        state.db.upsert_known_folder("Docs").unwrap();
        state
            .db
            .upsert_local_file("Docs/one.txt", &hash, size, mtime)
            .unwrap();
        state
            .db
            .upsert_remote_file("Docs/one.txt", &hash, "rev1", mtime, Some("id:ONE"))
            .unwrap();

        let paths = ["Docs".to_string(), "Papers".to_string()];
        process_changed_paths(&state, &paths).expect("first pass");
        assert_eq!(
            move_jobs(&state),
            vec![("Docs".to_string(), "Papers".to_string())],
            "precondition: the first scan pairs the folder rename"
        );

        // Dropbox refuses it permanently. `cant_move_shared_folder` is the marker named here,
        // but note it has never been observed live: manual QA renamed an owned shared folder
        // and Dropbox performed the move. The refusal shape is what this test pins; which
        // marker produces it is unverified. The comment this replaced said renaming a shared
        // folder produces every time — and the job completes.
        crate::dropbox_transfer::rederive_refused_move(&state, "Docs", "Papers", true).unwrap();
        let move_id = state
            .db
            .list_recent_jobs(50)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "move")
            .unwrap()
            .id;
        state.db.mark_job_completed(move_id).unwrap();

        process_changed_paths(&state, &paths).expect("second pass");

        assert_eq!(
            move_jobs(&state).len(),
            1,
            "the refused pair must not be proposed a second time: {:?}",
            move_jobs(&state)
        );
        let mut deletes = delete_jobs(&state);
        deletes.sort();
        assert_eq!(
            deletes,
            vec!["Docs".to_string(), "Docs/one.txt".to_string()],
            "the ordinary fallback must run — the child AND the emptied folder, which is what \
             `main` does for a removed directory and what the loop was suppressing"
        );
        assert_eq!(
            job_targets(&state, "upload"),
            vec!["Papers/one.txt".to_string()],
            "and the child must be uploaded under the new name, or the rename never reaches \
             Dropbox and later edits are never backed up"
        );
    }

    /// A second refused move onto one destination must not loop either.
    ///
    /// The early return that keeps the declined source's index rows — correct, or it becomes
    /// an orphan on Dropbox — reproduced the folder loop at file granularity: the correlator's
    /// inputs stay identical, so it re-proposed the same pair on every scan, one live
    /// `move_v2` per tick, and the pair suppressed the fallback through `moved_from`.
    /// `refused_moves` covered only directories, and `correlate_renames` did not read it.
    #[test]
    fn a_declined_second_refusal_is_not_re_proposed() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        std::fs::write(root.join("x.txt"), b"hello").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("x.txt")).unwrap();
        for src in ["a.txt", "b.txt"] {
            state.db.upsert_local_file(src, &hash, size, mtime).unwrap();
            state
                .db
                .upsert_remote_file(src, &hash, "rev1", mtime, Some("id:X"))
                .unwrap();
        }

        // Both refused onto the same destination. The second is declined, keeping its rows.
        crate::dropbox_transfer::rederive_refused_move(&state, "a.txt", "x.txt", true).unwrap();
        crate::dropbox_transfer::rederive_refused_move(&state, "b.txt", "x.txt", true).unwrap();
        assert!(
            state.db.get_local_file("b.txt").unwrap().is_some(),
            "precondition: the declined source keeps its rows"
        );

        let before = move_jobs(&state).len();
        process_changed_paths(&state, &["a.txt".into(), "b.txt".into(), "x.txt".into()])
            .expect("scan");

        assert_eq!(
            move_jobs(&state).len(),
            before,
            "the refused pair must not be proposed again: {:?}",
            move_jobs(&state)
        );
    }

    /// A source refused for ONE destination must still pair with another.
    ///
    /// The check used to inspect only `candidates.last()` and give up on the whole destination
    /// if that one was refused. With two sources sharing a content hash and only one pair ever
    /// refused, the other — a pair nobody has refused — was abandoned, and both sources were
    /// deleted remotely while the destination went back up in full: the exact re-upload this
    /// ticket exists to prevent, caused by the fix for a different defect.
    #[test]
    fn a_refusal_for_one_destination_does_not_block_another_candidate() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);

        // Two tracked sources with identical content, one present destination.
        std::fs::write(root.join("x.txt"), b"hello").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&root.join("x.txt")).unwrap();
        for src in ["a.txt", "b.txt"] {
            state.db.upsert_local_file(src, &hash, size, mtime).unwrap();
            state
                .db
                .upsert_remote_file(src, &hash, "rev1", mtime, Some("id:X"))
                .unwrap();
        }
        // Dropbox has refused exactly one of the two possible pairs.
        state.db.record_refused_move("b.txt", "x.txt").unwrap();

        process_changed_paths(&state, &["a.txt".into(), "b.txt".into(), "x.txt".into()])
            .expect("scan");

        assert_eq!(
            move_jobs(&state),
            vec![("a.txt".to_string(), "x.txt".to_string())],
            "the unrefused pair must still form — abandoning it costs the full re-upload"
        );
        assert!(
            job_targets(&state, "upload").is_empty(),
            "and nothing goes back up"
        );
    }

    /// The advisory must not fire while the upload is still alive and healthy.
    ///
    /// The terminal-status clause is the whole meaning of "an upload that will never run
    /// again". Without it the notice appears the instant a move is refused — while the upload
    /// is `queued` and about to succeed — telling the user their Dropbox holds two copies
    /// when it holds one.
    #[test]
    fn no_advisory_while_the_upload_is_still_queued() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        refused_file_move(&root, &state);
        // Dropbox is observed to still hold the source.
        state
            .db
            .upsert_remote_file("old.txt", "H", "rev1", 0, Some("id:OLD"))
            .unwrap();

        assert!(
            state.db.unsettled_source_deletion().unwrap().is_none(),
            "the upload is queued and owes a deletion it is perfectly likely to settle"
        );
        super::refresh_queue_depth_internal(&state).expect("refresh");
        assert!(last_error(&state).is_none());
    }

    /// A halted sync outranks the advisory: nothing is moving at all, which is the more
    /// urgent thing to say.
    #[test]
    fn the_mass_deletion_pause_outranks_the_advisory() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        let (upload_id, _) = refused_file_move(&root, &state);
        state.db.mark_job_completed(upload_id).unwrap();
        state
            .db
            .upsert_remote_file("old.txt", "H", "rev1", 0, Some("id:OLD"))
            .unwrap();
        state
            .db
            .set_app_config(
                super::MASS_DELETE_BLOCKED_SCAN_KEY,
                "sync paused: mass deletion blocked",
            )
            .unwrap();

        super::refresh_queue_depth_internal(&state).expect("refresh");

        assert!(
            last_error(&state).is_some_and(|e| e.contains("mass deletion")),
            "the pause must win: sync is stopped entirely"
        );
    }

    /// A cloud-only destination is not hashed, and therefore licenses nothing.
    ///
    /// I claimed this could not be pinned on macOS because `is_dehydrated_placeholder` is
    /// `#[cfg(windows)]`. That was wrong twice over: the guard should check the legacy
    /// `.cloudsc` sidecar too — `delete_suppressed_by_dehydration` does, and the guard's own
    /// comment cited it as precedent while being weaker than it — and the sidecar half is
    /// platform-independent, so adding it makes the guard both correct and testable here.
    ///
    /// The remote hash deliberately MATCHES, so only the guard can withhold the deletion.
    #[test]
    fn a_cloud_only_destination_withholds_the_deletion() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        let (upload_id, hash) = refused_file_move(&root, &state);
        state
            .db
            .upsert_remote_file("new.txt", &hash, "rev2", 0, None)
            .unwrap();
        std::fs::write(root.join("new.txt.cloudsc"), b"").unwrap();

        crate::dropbox_transfer::settle_owed_source_deletion(&state, upload_id, "new.txt");

        assert!(
            delete_jobs(&state).is_empty(),
            "the destination is cloud-only; hashing it would trigger a download and its bytes \
             are not local evidence of anything"
        );
    }

    /// A refusal is only worth remembering while its source folder is still tracked — that is
    /// the only state in which the correlator could propose the pair again. Kept forever, it
    /// would make a genuine later rename of that same pair fall back to delete-plus-upload
    /// for nothing, which is the cost this ticket exists to remove.
    #[test]
    fn a_refusal_is_forgotten_once_its_folder_is_gone() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state.db.upsert_known_folder("Docs").unwrap();
        state.db.record_refused_move("Docs", "Papers").unwrap();

        // The fallback converged: `Docs` is no longer a folder the index tracks.
        state.db.remove_known_folder("Docs").unwrap();
        process_changed_paths(&state, &[]).expect("process");

        assert!(
            state.db.list_refused_moves().unwrap().is_empty(),
            "the refusal outlived the folder it was about"
        );
    }

    /// A refusal recorded for a directory found STRUCTURALLY must survive the prune.
    ///
    /// The detector identifies a directory by rows under `from_path + "/"`; the prune used to
    /// identify "still tracked" by exact membership. For a folder with no `known_folders` row
    /// — the case the structural detector exists for — every clause was satisfied and the
    /// entry was deleted on the very next tick. The refusal that `rederive_refused_move` calls
    /// "not bookkeeping, the whole fix" lived for one scan.
    #[test]
    fn a_structurally_detected_directorys_refusal_survives_the_prune() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        // No `known_folders` row — only children.
        state.db.upsert_local_file("Docs/a.txt", "H", 5, 0).unwrap();
        state
            .db
            .upsert_remote_file("Docs/a.txt", "H", "rev1", 0, Some("id:A"))
            .unwrap();

        crate::dropbox_transfer::rederive_refused_move(&state, "Docs", "Papers", true).unwrap();
        assert_eq!(
            state.db.list_refused_moves().unwrap().len(),
            1,
            "precondition: the structural detector took the directory branch and recorded it"
        );

        state.db.prune_stale_refused_moves().unwrap();

        assert_eq!(
            state.db.list_refused_moves().unwrap().len(),
            1,
            "the prune must use the same notion of 'tracked' the detector does, or the record \
             is gone before the next scan can read it"
        );
    }

    /// ...but not while the work it caused is still in flight.
    ///
    /// Being untracked means the fallback has **started**, not finished: at that moment its
    /// deletes and its upload are still queued and can still fail, be dropped by
    /// `delete_suppressed_by_dehydration`, or exhaust their attempts. If anything then puts
    /// the source back — the remote sweep re-seeding a folder Dropbox still holds because the
    /// delete failed — forgetting the refusal re-arms the entire cycle.
    #[test]
    fn a_refusal_outlives_the_fallback_it_caused() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state.db.record_refused_move("Docs", "Papers").unwrap();
        // Untracked in both indexes — the old predicate would prune here...
        state.db.enqueue_delete_job("Docs", None).unwrap();

        state.db.prune_stale_refused_moves().unwrap();

        assert_eq!(
            state.db.list_refused_moves().unwrap().len(),
            1,
            "...but a queued job still names it, so the fallback has not converged yet"
        );
    }

    /// A path that becomes a directory loses its tracked-file row immediately.
    ///
    /// `upsert_known_folder` did not clear it, so a file replaced on disk by a directory of
    /// the same name kept its `local_file_index` row until the next full scan — up to five
    /// minutes, and suppressible by the mass-deletion breaker. Anything asking "is this a
    /// file?" got the stale answer yes, which is what let a real folder move take the file
    /// branch in `rederive_refused_move` and owe a recursive delete.
    #[test]
    fn a_path_that_became_a_directory_loses_its_file_row() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        // Tracked as a file...
        state.db.upsert_local_file("Notes", "H", 5, 0).unwrap();
        // ...and now a directory on disk under the same name.
        std::fs::create_dir_all(root.join("Notes")).unwrap();
        std::fs::write(root.join("Notes/inner.txt"), b"hi").unwrap();

        process_changed_paths(&state, &["Notes".to_string()]).expect("scan");

        assert!(
            state.db.get_local_file("Notes").unwrap().is_none(),
            "the stale file row must go the moment the path is known to be a directory"
        );
        // And it must go as the DELETION it implies, not be silently dropped. Dropbox cannot
        // hold a file and a folder at the same name, so without this the child uploads into
        // the new folder are rejected five times and then fail permanently — and dropping the
        // row removed the full-scan pass that used to free the path.
        assert_eq!(
            delete_jobs(&state),
            vec!["Notes".to_string()],
            "the old remote file must be queued for deletion, or the new subtree can never sync"
        );
        assert!(state
            .db
            .list_known_folders()
            .unwrap()
            .contains(&"Notes".to_string()));
    }

    /// The `known_folders` clause must be prefix-aware too, not only `local_file_index`'s.
    ///
    /// Both halves exist and only one was pinned: narrowing the `local_file_index` clause was
    /// killed, narrowing this one left the whole suite green. A refused parent folder whose
    /// only surviving trace is a tracked SUBfolder would have its refusal pruned, and the
    /// correlator would re-propose the pair it had just been refused.
    #[test]
    fn a_refusal_survives_on_a_tracked_subfolder_alone() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state.db.record_refused_move("Docs", "Papers").unwrap();
        // Nothing at `Docs` itself in either index — only a folder row beneath it.
        state.db.upsert_known_folder("Docs/Sub").unwrap();

        state.db.prune_stale_refused_moves().unwrap();

        assert_eq!(
            state.db.list_refused_moves().unwrap().len(),
            1,
            "a tracked subfolder is still a trace of the refused parent"
        );
    }

    /// The `known_folders` clause's EXACT half, which is the one that fires for an ordinary
    /// refused folder move.
    ///
    /// I added `a_refusal_survives_on_a_tracked_subfolder_alone` last round with the doc
    /// "both halves exist and only one was pinned" — and the same defect was one level down
    /// inside the block it fixed: that clause is itself a two-way `||`, and only its PREFIX
    /// half was pinned. The other test seeds a folder row and then removes it, so it only
    /// exercises the negative direction.
    #[test]
    fn a_refusal_survives_on_the_folder_row_itself() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state.db.record_refused_move("Docs", "Papers").unwrap();
        // The folder row at the exact path, and nothing beneath it in either index.
        state.db.upsert_known_folder("Docs").unwrap();

        state.db.prune_stale_refused_moves().unwrap();

        assert_eq!(
            state.db.list_refused_moves().unwrap().len(),
            1,
            "the folder is still tracked, so the correlator can still propose the pair"
        );
    }

    /// A database read error while describing a stranded rename must take the branch that
    /// asserts least — it must not tell the user Dropbox holds both names.
    #[test]
    fn an_unreadable_destination_row_does_not_assert_presence() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let root = sync_root(&state);
        let (upload_id, _) = refused_file_move(&root, &state);
        state.db.mark_job_completed(upload_id).unwrap();

        // No remote row for the destination: the same state a read error resolves to, since
        // the `Err` arm is specified to behave as "not on Dropbox".
        super::refresh_queue_depth_internal(&state).expect("refresh");

        let err = last_error(&state).expect("the user must be told");
        assert!(
            !err.contains("Dropbox holds both names"),
            "absence of knowledge is not presence: {err}"
        );
    }

    /// Prefix matching is BINARY and needs no escaping — two properties in one test, because
    /// the same choice of operator broke both.
    ///
    /// `LIKE` is ASCII case-insensitive in SQLite while `=` is BINARY, so the exact and prefix
    /// halves disagreed on case and an unrelated `docs/...` retained a refusal for `Docs`.
    /// `COLLATE BINARY` does not fix that — collations are ignored by `LIKE`, measured. And
    /// `LIKE` needed `%`/`_`/`!` escaping that nothing tested. `substr` answers both.
    #[test]
    fn prefix_matching_is_case_sensitive_and_needs_no_escaping() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state.db.record_refused_move("Docs", "Papers").unwrap();
        state.db.record_refused_move("a%b", "c").unwrap();
        state.db.record_refused_move("My_Files", "Other").unwrap();

        // Traces that must NOT retain anything: differing only in case, and paths a wildcard
        // would have matched but a literal prefix does not.
        state
            .db
            .upsert_local_file("docs/unrelated.txt", "H", 1, 0)
            .unwrap();
        state
            .db
            .upsert_local_file("aXb/child.txt", "H", 1, 0)
            .unwrap();
        state
            .db
            .upsert_local_file("MyXFiles/child.txt", "H", 1, 0)
            .unwrap();

        state.db.prune_stale_refused_moves().unwrap();

        assert!(
            state.db.list_refused_moves().unwrap().is_empty(),
            "none of those traces belongs to the refused paths: {:?}",
            state.db.list_refused_moves().unwrap()
        );

        // And a literal prefix still matches when it genuinely should.
        state.db.record_refused_move("a%b", "c").unwrap();
        state
            .db
            .upsert_local_file("a%b/child.txt", "H", 1, 0)
            .unwrap();
        state.db.prune_stale_refused_moves().unwrap();
        assert_eq!(
            state.db.list_refused_moves().unwrap().len(),
            1,
            "a real child under a path containing '%' must still retain it"
        );
    }

    /// ...including when the in-flight work names only the folder's CHILDREN.
    ///
    /// A folder's fallback enqueues a delete per tracked descendant and an upload per child;
    /// a delete of the folder path itself is enqueued by `process_known_folder_deletion`,
    /// which is skipped outright when a `.cloudsc` placeholder exists. So an exact match on
    /// the folder path covers only part of the window, and the rest of it the refusal would
    /// be forgotten while its own fallback was still running.
    #[test]
    fn a_refusal_outlives_a_fallback_that_names_only_children() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state.db.record_refused_move("Docs", "Papers").unwrap();
        // Nothing names `Docs` itself — only what is under it.
        state.db.enqueue_delete_job("Docs/one.txt", None).unwrap();

        state.db.prune_stale_refused_moves().unwrap();

        assert_eq!(
            state.db.list_refused_moves().unwrap().len(),
            1,
            "the fallback for this very refusal is still draining"
        );
    }

    /// A file refusal is forgotten on the same terms as a folder one.
    ///
    /// The first version of the prune tested `known_folders` alone, so a file entry was swept
    /// on the very next tick — one of the two halves that let a refused file move loop.
    #[test]
    fn a_file_refusal_survives_while_its_source_is_still_indexed() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state.db.upsert_local_file("b.txt", "H", 5, 0).unwrap();
        state.db.record_refused_move("b.txt", "x.txt").unwrap();

        state.db.prune_stale_refused_moves().unwrap();
        assert_eq!(
            state.db.list_refused_moves().unwrap().len(),
            1,
            "the source is still indexed, so the correlator can still propose the pair"
        );

        state.db.remove_local_file("b.txt").unwrap();
        state.db.prune_stale_refused_moves().unwrap();
        assert!(
            state.db.list_refused_moves().unwrap().is_empty(),
            "and once it is not, the entry would only punish a genuine future rename"
        );
    }

    #[test]
    fn upload_of_a_vanished_source_is_a_noop_not_a_failure() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        // Tracked but never on remote (e.g. an editor temp) and gone from disk.
        state.db.upsert_local_file("~$doc.docx", "h", 1, 0).unwrap();

        // No token / network needed: the missing-file branch returns before auth.
        crate::dropbox_transfer::upload_local_file_internal(&state, "~$doc.docx", 1)
            .expect("vanished upload must not error");

        assert!(
            state.db.get_local_file("~$doc.docx").unwrap().is_none(),
            "the vanished file is forgotten"
        );
        assert!(
            delete_jobs(&state).is_empty(),
            "nothing on remote → no delete propagated"
        );
    }

    #[test]
    fn upload_of_a_vanished_synced_file_defers_to_the_guarded_deletion_path() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        // A real synced file (present on remote) whose upload source is absent.
        state
            .db
            .upsert_local_file("report.docx", "h2", 1, 0)
            .unwrap();
        state
            .db
            .upsert_remote_file("report.docx", "h1", "rev", 0, None)
            .unwrap();

        crate::dropbox_transfer::upload_local_file_internal(&state, "report.docx", 1)
            .expect("must not error");

        // MUST NOT enqueue a remote delete from this racy check (that could wipe a
        // live file during an atomic save). The index row is left so the guarded
        // deletion-detection path (classify_path NotFound-only + re-stat) decides.
        assert!(
            delete_jobs(&state).is_empty(),
            "no remote delete may be enqueued from the upload path"
        );
        assert!(
            state.db.get_local_file("report.docx").unwrap().is_some(),
            "the index row is kept for the guarded deletion path"
        );
    }

    #[test]
    fn scan_never_recursively_deletes_a_temp_named_folder() {
        // Reaches `take_pending` indirectly, through the periodic scan's drain, so it must
        // serialise with the tests that fill PENDING (DBSYNC-106 review, H3).
        let _serial = crate::fs_watcher::pending_test_guard();
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        // A stale known-folder row from an older build whose leaf matches a temp
        // pattern, no longer present in the (empty) sync dir → must NOT be deleted.
        state.db.upsert_known_folder("backup.tmp").unwrap();

        run_sync_tick_internal(&state).expect("tick");

        let deletes: Vec<String> = state
            .db
            .list_recent_jobs(50)
            .unwrap()
            .into_iter()
            .filter(|j| j.job_type == "delete")
            .filter_map(|j| j.target_path)
            .collect();
        assert!(
            deletes.is_empty(),
            "a temp-named folder must never trigger a recursive remote delete, got {deletes:?}"
        );
    }

    #[test]
    fn cleanup_clears_editor_temp_rows_and_phantom_failed_jobs() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let sync = tmp.path().join("synced");

        // A tracked editor-temp row that should never have existed.
        state.db.upsert_local_file("~$doc.docx", "h", 1, 0).unwrap();
        // Three failed upload jobs: a temp file, a missing regular file, and a real
        // one that still exists on disk (a genuine failure — must be left alone).
        std::fs::write(sync.join("real.txt"), b"x").unwrap();
        for src in ["~$doc.docx", "gone.txt", "real.txt"] {
            state
                .db
                .enqueue_job("upload", Some(src), Some(src))
                .unwrap();
            let id = state
                .db
                .list_recent_jobs(50)
                .unwrap()
                .into_iter()
                .find(|j| j.source_path.as_deref() == Some(src))
                .unwrap()
                .id;
            state.db.mark_job_failed(id, 5, Some("boom")).unwrap();
        }

        let cleaned = cleanup_stale_upload_state(&state).expect("cleanup");
        assert_eq!(cleaned, 3, "temp row + temp job + missing-source job");

        assert!(state.db.get_local_file("~$doc.docx").unwrap().is_none());
        let failed: Vec<String> = state
            .db
            .list_recent_jobs(50)
            .unwrap()
            .into_iter()
            .filter(|j| j.status == "failed")
            .filter_map(|j| j.source_path)
            .collect();
        assert_eq!(
            failed,
            vec!["real.txt".to_string()],
            "a genuine failure with an existing, non-temp source is kept"
        );
    }

    // ── DBSYNC-35: conflict resolution ──────────────────────────────────────

    /// Writes `content` to `<sync_folder>/<rel>` and returns the absolute path.
    fn write_synced(state: &AppState, rel: &str, content: &str) -> std::path::PathBuf {
        let folder = state.db.get_sync_folder().unwrap().unwrap();
        let abs = std::path::Path::new(&folder).join(rel);
        if let Some(p) = abs.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(&abs, content).unwrap();
        abs
    }

    fn first_conflict_id(state: &AppState) -> i64 {
        state.db.list_recent_conflicts(1).unwrap()[0].id
    }

    fn unresolved_count(state: &AppState) -> usize {
        state.db.list_recent_conflicts(100).unwrap().len()
    }

    const COPY_REL: &str = "doc (conflicted copy 20260101000000).txt";

    #[test]
    fn keep_local_promotes_copy_over_primary_and_uploads() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        let primary = write_synced(&state, "doc.txt", "REMOTE");
        let copy = write_synced(&state, COPY_REL, "LOCAL_EDIT");
        state
            .db
            .add_conflict("doc.txt", "doc.txt", "r", Some(COPY_REL), false)
            .unwrap();

        resolve_conflict_internal(&state, first_conflict_id(&state), ConflictAction::KeepLocal)
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(&primary).unwrap(),
            "LOCAL_EDIT",
            "the local edit must win at the primary path"
        );
        assert!(
            !copy.exists(),
            "the conflicted copy is consumed by the promotion"
        );
        assert_eq!(job_targets(&state, "upload"), vec!["doc.txt".to_string()]);
        assert!(
            job_targets(&state, "delete").is_empty(),
            "copy was never on the remote → no remote delete"
        );
        assert_eq!(
            unresolved_count(&state),
            0,
            "conflict must be marked resolved"
        );
    }

    #[test]
    fn keep_local_deletes_remote_copy_when_it_was_uploaded() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        write_synced(&state, "doc.txt", "REMOTE");
        write_synced(&state, COPY_REL, "LOCAL_EDIT");
        state
            .db
            .upsert_remote_file(COPY_REL, "h", "rev1", 1, None)
            .unwrap();
        state
            .db
            .add_conflict("doc.txt", "doc.txt", "r", Some(COPY_REL), false)
            .unwrap();

        resolve_conflict_internal(&state, first_conflict_id(&state), ConflictAction::KeepLocal)
            .unwrap();

        assert_eq!(
            job_targets(&state, "delete"),
            vec![COPY_REL.to_string()],
            "a copy that reached Dropbox must be cleaned up remotely"
        );
    }

    #[test]
    fn use_remote_discards_local_copy_keeps_primary() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let primary = write_synced(&state, "doc.txt", "REMOTE");
        let copy = write_synced(&state, COPY_REL, "LOCAL_EDIT");
        state
            .db
            .add_conflict("doc.txt", "doc.txt", "r", Some(COPY_REL), false)
            .unwrap();

        resolve_conflict_internal(&state, first_conflict_id(&state), ConflictAction::UseRemote)
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(&primary).unwrap(),
            "REMOTE",
            "the remote-content primary is preserved untouched"
        );
        assert!(!copy.exists(), "the discarded local copy is deleted");
        assert_eq!(unresolved_count(&state), 0);
    }

    #[test]
    fn use_remote_when_remote_deleted_discards_local_primary() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let primary = write_synced(&state, "doc.txt", "LOCAL_ONLY");
        // Simulate the file having been tracked locally before the remote delete.
        state.db.upsert_local_file("doc.txt", "h", 10, 1).unwrap();
        state
            .db
            .add_conflict("doc.txt", "doc.txt", "r", None, true)
            .unwrap();

        resolve_conflict_internal(&state, first_conflict_id(&state), ConflictAction::UseRemote)
            .unwrap();

        assert!(
            !primary.exists(),
            "following the deleted remote removes the local file"
        );
        assert!(
            state.db.get_local_file("doc.txt").unwrap().is_none(),
            "the local index row must be untracked so the scan sees no tracked-file deletion"
        );
        assert_eq!(unresolved_count(&state), 0);
    }

    #[test]
    fn keep_both_keeps_files_and_uploads_the_copy() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        let primary = write_synced(&state, "doc.txt", "REMOTE");
        let copy = write_synced(&state, COPY_REL, "LOCAL_EDIT");
        state
            .db
            .add_conflict("doc.txt", "doc.txt", "r", Some(COPY_REL), false)
            .unwrap();

        resolve_conflict_internal(&state, first_conflict_id(&state), ConflictAction::KeepBoth)
            .unwrap();

        assert!(
            primary.exists() && copy.exists(),
            "both versions are kept on disk"
        );
        assert_eq!(
            job_targets(&state, "upload"),
            vec![COPY_REL.to_string()],
            "the preserved copy is pushed to Dropbox so both versions sync"
        );
        assert_eq!(unresolved_count(&state), 0);
    }

    #[test]
    fn resolving_twice_is_a_safe_no_op() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        write_synced(&state, "doc.txt", "LOCAL_ONLY");
        state
            .db
            .add_conflict("doc.txt", "doc.txt", "r", None, false)
            .unwrap();
        let id = first_conflict_id(&state);

        resolve_conflict_internal(&state, id, ConflictAction::KeepLocal).unwrap();
        // Second call finds no unresolved row → returns Ok without touching anything.
        resolve_conflict_internal(&state, id, ConflictAction::UseRemote).unwrap();

        assert_eq!(unresolved_count(&state), 0);
    }

    // ── DBSYNC-64: mass-deletion circuit breaker ─────────────────────────────

    #[test]
    fn is_mass_deletion_thresholds() {
        assert!(
            is_mass_deletion(200, 100_000),
            "absolute limit trips regardless of fraction"
        );
        assert!(is_mass_deletion(30, 100), ">= floor and >= 10% of tracked");
        assert!(!is_mass_deletion(24, 100), "below the absolute floor");
        assert!(!is_mass_deletion(30, 1000), "3% is under the 10% fraction");
        assert!(!is_mass_deletion(0, 0), "nothing to delete");
    }

    #[test]
    fn scan_blocks_mass_deletion_until_overridden() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        // 30 tracked files that no longer exist on disk → 30 deletion candidates.
        for i in 0..30 {
            state
                .db
                .upsert_local_file(&format!("f{i}.txt"), "h", 1, 1)
                .unwrap();
        }

        // First scan: the batch is a mass deletion → BLOCKED. Nothing propagated,
        // index rows kept, and a DURABLE pause flag persisted. Asserting the DURABLE
        // app_config flag, not the transient engine error, is what proves the pause
        // survives a full scan in production — `refresh_queue_depth_internal` reads it.
        //
        // DBSYNC-81: this calls the LOCAL half only. It used to call the full scan and
        // discard the Result, on the assumption that the remote-refresh step "errors
        // here with no token". That holds on a machine with an empty keychain and is
        // FALSE on a developer's: there the step finds a real token, prompts for it and
        // reads production credentials. Calling the local half means the Result can be
        // asserted instead of swallowed.
        scan_local_changes_only(&state).expect("local scan must succeed");
        assert!(
            job_targets(&state, "delete").is_empty(),
            "a mass deletion must be blocked — no remote deletes enqueued"
        );
        assert_eq!(
            state.db.list_local_files().unwrap().len(),
            30,
            "blocked deletion must NOT drop the index rows"
        );
        assert!(
            state
                .db
                .get_app_config("mass_delete_blocked_scan")
                .unwrap()
                .is_some_and(|s| !s.is_empty()),
            "a blocked mass deletion must persist a durable pause flag"
        );

        // User reviews and confirms → the next scan propagates the deletions AND
        // clears the pause flag.
        state
            .db
            .set_app_config("mass_delete_override_once", "1")
            .unwrap();
        scan_local_changes_only(&state).expect("local scan must succeed");
        assert_eq!(
            job_targets(&state, "delete").len(),
            30,
            "an explicit override lets the reviewed batch through"
        );
        assert!(
            state
                .db
                .get_app_config("mass_delete_blocked_scan")
                .unwrap()
                .unwrap_or_default()
                .is_empty(),
            "overriding the batch must clear the pause flag"
        );
    }

    #[test]
    fn per_direction_pause_flags_do_not_clobber_each_other() {
        // CTO fix: the local scan and the remote sweep must each own a SEPARATE
        // durable pause flag — clearing one direction's flag must never erase the
        // other direction's still-active pause message from earlier in the tick.
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        block_mass_deletion(&state, 40, 100, MassDeleteSource::LocalScan);
        assert!(
            state
                .db
                .get_app_config("mass_delete_blocked_scan")
                .unwrap()
                .is_some_and(|s| !s.is_empty()),
            "local scan block must set the scan key"
        );
        assert!(
            state
                .db
                .get_app_config("mass_delete_blocked_remote")
                .unwrap()
                .unwrap_or_default()
                .is_empty(),
            "local scan block must NOT touch the remote key"
        );

        // A benign remote sweep pass clears ONLY its own key.
        clear_mass_delete_blocked(&state, MassDeleteSource::RemoteSweep);
        assert!(
            state
                .db
                .get_app_config("mass_delete_blocked_scan")
                .unwrap()
                .is_some_and(|s| !s.is_empty()),
            "a remote-sweep clear must NOT erase the local scan's pause message"
        );

        // Now the remote sweep also blocks — both flags are set independently.
        block_mass_deletion(&state, 50, 100, MassDeleteSource::RemoteSweep);
        assert!(state
            .db
            .get_app_config("mass_delete_blocked_remote")
            .unwrap()
            .is_some_and(|s| !s.is_empty()));

        // Clearing the scan side leaves the remote pause intact, and vice versa.
        clear_mass_delete_blocked(&state, MassDeleteSource::LocalScan);
        assert!(
            state
                .db
                .get_app_config("mass_delete_blocked_scan")
                .unwrap()
                .unwrap_or_default()
                .is_empty(),
            "scan clear removes the scan flag"
        );
        assert!(
            state
                .db
                .get_app_config("mass_delete_blocked_remote")
                .unwrap()
                .is_some_and(|s| !s.is_empty()),
            "scan clear must leave the remote pause flag untouched"
        );
    }

    #[test]
    fn mass_delete_pause_active_reflects_either_direction_flag() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        assert!(
            !mass_delete_pause_active(&state).unwrap(),
            "neither key set → not paused"
        );

        block_mass_deletion(&state, 40, 100, MassDeleteSource::LocalScan);
        assert!(
            mass_delete_pause_active(&state).unwrap(),
            "scan key set (non-empty) → paused"
        );

        clear_mass_delete_blocked(&state, MassDeleteSource::LocalScan);
        assert!(
            !mass_delete_pause_active(&state).unwrap(),
            "scan key cleared back to empty string → not paused"
        );

        block_mass_deletion(&state, 50, 100, MassDeleteSource::RemoteSweep);
        assert!(
            mass_delete_pause_active(&state).unwrap(),
            "remote key set (non-empty) → paused"
        );
    }

    // ---------------------------------------------------------------------------
    // DBSYNC-102 #180 — `dispatch_local_delete`'s routing, the reschedule half of a
    // failed execution-time verification, and (review F4) `process_sync_queue_core`
    // driven end-to-end with a fake lookup through the EXACT call site production
    // uses. The verify-then-delete core itself
    // (`dropbox_transfer::verify_and_delete_local_file_core`) is also tested
    // directly in `dropbox_transfer.rs` with a fake lookup; nothing here reaches
    // `fetch_remote_file_metadata` or `get_access_token` — both require a live
    // Dropbox account; `process_sync_queue_internal` (the thin production shell
    // that wires the real one in) is never called from a test either.
    // ---------------------------------------------------------------------------

    /// `delta_deferred == false` (every ordinary `local_delete`, unchanged by this
    /// slice) must run `direct` and must NEVER call `verify` — proved with a `verify`
    /// fake that panics if it is ever invoked, not merely by inspecting the result.
    #[test]
    fn dispatch_local_delete_routes_an_ordinary_job_directly_never_touching_verify() {
        let result: AppResult<()> = super::dispatch_local_delete(
            false,
            || -> AppResult<()> { panic!("verify must never run for delta_deferred == false") },
            || Ok(()),
        );
        assert!(result.is_ok());
    }

    /// `delta_deferred == true` must run `verify` and must NEVER call `direct` —
    /// the symmetric proof, with the panic on the other side.
    #[test]
    fn dispatch_local_delete_routes_a_deferred_job_through_verify_never_touching_direct() {
        let result: AppResult<()> = super::dispatch_local_delete(
            true,
            || Ok(()),
            || -> AppResult<()> { panic!("direct must never run for delta_deferred == true") },
        );
        assert!(result.is_ok());
    }

    /// The routing is also value-faithful, not just panic-free: each branch's own
    /// return value is the one that comes back out, so a future refactor that silently
    /// swapped which closure's result is returned (while still "calling the right
    /// one") would still be caught.
    #[test]
    fn dispatch_local_delete_returns_the_chosen_branchs_own_value() {
        assert_eq!(
            super::dispatch_local_delete(false, || "verify", || "direct"),
            "direct"
        );
        assert_eq!(
            super::dispatch_local_delete(true, || "verify", || "direct"),
            "verify"
        );
    }

    /// **A failed execution-time verification reschedules exactly like any other job
    /// failure, and `delta_deferred` survives it.** Drives the real `apply_job_failure`
    /// (the function `process_sync_queue_internal` actually calls on `Err`) with a job
    /// built through the real `enqueue_job` / `defer_delta_local_delete` /
    /// `pick_next_due_job` pipeline, so the deferred marker on the row comes from
    /// production code, not from a hand-written assumption about its shape.
    #[test]
    fn a_failed_deferred_verification_reschedules_with_delta_deferred_intact() {
        let tmp = tempdir().expect("tempdir");
        let state = build_state(tmp.path());

        state
            .db
            .enqueue_job(
                "local_delete",
                Some("shared/flaky.txt"),
                Some("shared/flaky.txt"),
            )
            .unwrap();
        let past = (Utc::now() - Duration::seconds(1)).to_rfc3339();
        assert!(state
            .db
            .defer_delta_local_delete("shared/flaky.txt", &past)
            .unwrap());
        let job = state
            .db
            .pick_next_due_job()
            .unwrap()
            .expect("the deferred job must be due and now running");
        assert!(job.delta_deferred, "precondition");
        assert_eq!(job.attempt_count, 0, "precondition: first attempt");

        let network_err = crate::error::AppError::Network(
            "get_metadata request failed: connection reset".to_string(),
        );
        super::apply_job_failure(&state, &job, 1, 5, &network_err).expect("apply");

        let row = state
            .db
            .list_recent_jobs(10)
            .unwrap()
            .into_iter()
            .find(|j| j.id == job.id)
            .expect("the job row must still exist");
        assert_eq!(
            row.status, "retry_wait",
            "a failed verification must reschedule, not delete and not fail permanently"
        );
        assert_eq!(row.attempt_count, 1, "the attempt must be counted");
        assert!(
            row.next_retry_at.is_some()
                && row.next_retry_at.as_deref().unwrap() > Utc::now().to_rfc3339().as_str(),
            "the next attempt must be scheduled in the future, not immediately due"
        );
        assert!(
            row.delta_deferred,
            "delta_deferred must survive the reschedule — the next pick must re-enter \
             this same verification, never fall through to an unconditional delete"
        );
    }

    // ======================================================================
    // DBSYNC-102 — adversarial review round. Each test below is ported from a
    // throwaway `review_a_*` reproduction left in the reviewer's scratchpad clone,
    // renamed to describe the regression it now pins. Each failed against the
    // branch before its corresponding fix and passes after it (confirmed by
    // mutation below).
    // ======================================================================

    fn delta_entry(
        tag: &str,
        path: &str,
        hash: Option<&str>,
        rev: Option<&str>,
        id: Option<&str>,
    ) -> crate::models::DropboxEntry {
        crate::models::DropboxEntry {
            tag: tag.to_string(),
            path_display: Some(path.to_string()),
            path_lower: Some(path.to_lowercase()),
            content_hash: hash.map(str::to_string),
            rev: rev.map(str::to_string),
            server_modified: None,
            size: None,
            id: id.map(str::to_string),
        }
    }

    fn apply_delta_batch(state: &AppState, entries: Vec<crate::models::DropboxEntry>) -> usize {
        let targets = state.db.active_job_paths().unwrap();
        let types = state.db.active_jobs_with_type().unwrap();
        crate::remote_index::apply_delta_entries(state, &entries, &targets, &types).unwrap()
    }

    /// Seeds a hydrated, in-sync file at `rel` whose index hashes are the REAL
    /// on-disk hash — the shape `reconcile_remote_absent` needs to take its
    /// remote-wins delete branch.
    fn seed_synced_hydrated_file(
        state: &AppState,
        rel: &str,
        id: &str,
    ) -> (std::path::PathBuf, String) {
        let path = sync_root(state).join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"original").unwrap();
        let (hash, size, mtime) = crate::path_util::hash_file(&path).unwrap();
        state.db.upsert_local_file(rel, &hash, size, mtime).unwrap();
        state
            .db
            .upsert_remote_file(rel, &hash, "rev1", 0, Some(id))
            .unwrap();
        (path, hash)
    }

    /// **DBSYNC-102 review F1** (ex
    /// `review_a_unscanned_edit_during_grace_is_destroyed_by_the_deferred_delete`):
    /// a genuine remote delete is deferred; the user saves new work into the file
    /// during the grace window and no scan ever runs before the job comes due (a
    /// watcher batch dropped while `sync_running` is held, or still inside
    /// debounce). Before F1, the verify core's `Ok(None)` arm unlinked the edited
    /// file unconditionally, with no re-check of the on-disk content at all.
    #[test]
    fn verify_before_delete_refuses_to_unlink_an_edit_made_during_the_grace_window() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/doc.txt";
        let (path, _h) = seed_synced_hydrated_file(&state, rel, "id:DOC");

        let n = apply_delta_batch(
            &state,
            vec![delta_entry("deleted", "/shared/doc.txt", None, None, None)],
        );
        assert_eq!(n, 1);
        let job = state
            .db
            .list_recent_jobs(10)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "local_delete")
            .unwrap();
        assert!(job.delta_deferred && job.status == "retry_wait");

        // t = +10s: the user saves new work into the file. No scan runs before the
        // job comes due (lost watcher batch / still-debounced edit).
        std::fs::write(&path, b"USER WORK THAT NEVER REACHED DROPBOX").unwrap();

        // t = +60s: the grace elapses (forced due through a public Db method, same
        // pattern as every other deferred-job test in this file).
        let past = (Utc::now() - Duration::seconds(1)).to_rfc3339();
        state
            .db
            .mark_job_retry_wait(job.id, 0, &past, None)
            .unwrap();
        let picked = state.db.pick_next_due_job().unwrap().expect("due");
        assert!(picked.delta_deferred);

        // What `process_sync_queue_core` does, with the live lookup faked.
        let outcome = crate::dropbox_transfer::verify_and_delete_local_file_core(
            &state,
            picked.id,
            rel,
            |_| Ok(None),
        )
        .unwrap();

        assert_eq!(
            outcome,
            crate::dropbox_transfer::DeferredDeleteOutcome::Cancelled,
            "F1: the disk re-check must refuse to delete a file that changed since \
             the delta-time check"
        );
        assert!(
            path.exists(),
            "F1 DEMONSTRATED-BY-REGRESSION: the user's unsynced edit must survive, \
             not be unlinked"
        );
        assert_eq!(
            state.db.list_recent_conflicts(10).unwrap().len(),
            1,
            "the divergence must be flagged as a conflict instead of silently destroyed"
        );
        assert!(
            state.db.get_local_file(rel).unwrap().is_some(),
            "the local index row (and the edit it points at) must survive"
        );
        assert!(
            state.db.get_remote_file(rel).unwrap().is_none(),
            "the stale remote row is dropped — same as reconcile_remote_absent's own \
             conflict arm — so the next sweep does not re-ask about a path Dropbox \
             already reports gone"
        );
    }

    /// **DBSYNC-102 review P3** (ported from the reviewer's scratchpad throwaway
    /// `review_c_f1_scanned_edit_then_genuine_delete_orphans_rel`): same divergence
    /// as the test above, but the edit is ALREADY SCANNED before the deferred
    /// delete comes due — because `rel` is covered by the pending `local_delete`,
    /// `process_local_file_change`'s covered arm routes the edit to a CONFLICTED
    /// COPY and enqueues the upload for THAT copy, never for `rel` itself (see its
    /// own doc). Before P3, the diverged arm recorded the conflict, dropped the
    /// remote row, and enqueued nothing for `rel` — leaving it local-only forever,
    /// unlike the unscanned case (the test above), where the next scan uploads
    /// `rel` and recreates it on Dropbox. Same user action, two different end
    /// states, depending only on watcher/scan timing.
    #[test]
    fn verify_before_delete_diverged_arm_uploads_rel_when_the_edit_was_already_scanned() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/doc.txt";
        let (path, _h) = seed_synced_hydrated_file(&state, rel, "id:DOC");

        // Invocation 1: a genuine remote delete arrives; local matches the
        // last-synced remote content, so `reconcile_remote_absent` takes the
        // delete arm and the delete is deferred for the grace window.
        assert_eq!(
            apply_delta_batch(
                &state,
                vec![delta_entry("deleted", "/shared/doc.txt", None, None, None)]
            ),
            1
        );

        // Inside the grace window: the user edits the file, and — unlike the test
        // above — a scan runs BEFORE the deferred delete comes due. `rel` is
        // covered by the pending `local_delete`, so the scan creates a conflicted
        // copy instead of enqueuing an upload for `rel`.
        std::fs::write(&path, b"edited during grace, SCANNED").unwrap();
        assert_eq!(
            process_changed_paths(&state, &[rel.to_string()]).unwrap(),
            1,
            "the scan must route the edit to a conflicted copy, not an upload for rel"
        );
        let del = state
            .db
            .list_recent_jobs(20)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "local_delete")
            .unwrap();

        // Execution time: the grace elapses; the lookup confirms the path is
        // genuinely gone on Dropbox, but the on-disk file diverged since the
        // delta-time check (the scan's edit), so the diverged arm runs.
        let outcome =
            crate::dropbox_transfer::verify_and_delete_local_file_core(&state, del.id, rel, |_| {
                Ok(None)
            })
            .unwrap();
        assert_eq!(
            outcome,
            crate::dropbox_transfer::DeferredDeleteOutcome::Cancelled
        );
        assert!(path.exists(), "the edit must survive, never unlinked");
        // Two conflicts, not one: the scan's covered arm already recorded one for
        // the conflicted copy it created, and the diverged arm above records its
        // own remote-deleted conflict for `rel` on top of it.
        assert_eq!(
            state.db.list_recent_conflicts(10).unwrap().len(),
            2,
            "both the scan's conflicted-copy conflict and the diverged arm's \
             remote-deleted conflict must be recorded"
        );

        let upload_for_rel = state
            .db
            .list_recent_jobs(20)
            .unwrap()
            .into_iter()
            .any(|j| j.job_type == "upload" && j.target_path.as_deref() == Some(rel));
        assert!(
            upload_for_rel,
            "P3 DEMONSTRATED-BY-REGRESSION: the diverged arm must enqueue an upload \
             for {rel} when the edit was already scanned during the grace window, \
             or {rel} is orphaned local-only forever — unlike the unscanned case, \
             where the very next scan uploads it unprompted"
        );

        // Nothing further is left for a rescan or the sweep to find: the upload
        // above is now the only thing standing between `rel` and Dropbox.
        let rescan = process_changed_paths(&state, &[rel.to_string()]).unwrap();
        assert_eq!(
            rescan, 0,
            "a rescan must find nothing further once the upload above is enqueued"
        );
        let sweep = crate::remote_index::reconcile_remote_absent(&state, rel).unwrap();
        assert_eq!(
            sweep, 0,
            "the remote row is already gone; there is nothing left for the sweep to \
             re-derive"
        );
    }

    /// **DBSYNC-102 review F3** (ex
    /// `review_a_scanned_edit_then_cancel_leaves_a_silent_divergence`): a scanned
    /// edit during the grace window produces a conflicted copy and writes the
    /// EDIT's hash into `local_file_index[rel]`; a re-add with the ORIGINAL hash
    /// then cancels the deferred delete. Before F3, nothing re-derived the owed
    /// upload for `rel` itself: the cancel only proved the path still exists, not
    /// that its bytes matched, and the divergence was permanent and silent — a
    /// rescan found nothing to do because the index already claimed `rel` was
    /// synced.
    #[test]
    fn apply_delta_entries_cancel_on_readd_enqueues_an_upload_for_the_diverged_edit() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/doc.txt";
        let (path, orig_hash) = seed_synced_hydrated_file(&state, rel, "id:DOC");

        assert_eq!(
            apply_delta_batch(
                &state,
                vec![delta_entry("deleted", "/shared/doc.txt", None, None, None)]
            ),
            1
        );

        std::fs::write(&path, b"edited during grace").unwrap();
        let n = process_changed_paths(&state, &[rel.to_string()]).unwrap();
        assert_eq!(
            n, 1,
            "scan routes the edit to a conflicted copy (path is covered)"
        );

        // Invocation N+1: re-add with the same id and the ORIGINAL (pre-edit) hash.
        apply_delta_batch(
            &state,
            vec![delta_entry(
                "file",
                "/shared/doc.txt",
                Some(&orig_hash),
                Some("rev2"),
                Some("id:DOC"),
            )],
        );

        let (disk_hash, _, _) = crate::path_util::hash_file(&path).unwrap();
        let local = state.db.get_local_file(rel).unwrap().unwrap();
        let remote = state.db.get_remote_file(rel).unwrap().unwrap();
        assert_eq!(
            local.hash, disk_hash,
            "the local index claims the edit is synced (unchanged pre-existing behaviour)"
        );
        assert_ne!(
            remote.content_hash, disk_hash,
            "but Dropbox still holds the pre-edit bytes"
        );

        let upload = state
            .db
            .list_recent_jobs(50)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "upload" && j.target_path.as_deref() == Some(rel));
        assert!(
            upload.is_some(),
            "F3 DEMONSTRATED-BY-REGRESSION: an upload for the diverged edit must be \
             enqueued on the cancel, or nothing will ever reconcile {rel}"
        );
    }

    /// **DBSYNC-102 review P2**: the re-add carries the SAME id but a DIFFERENT
    /// `content_hash` — a collaborator edited the file on Dropbox during the grace
    /// window, not merely a re-add of the original content. F3's original guard
    /// compared local only against the STORED remote hash and would enqueue an
    /// overwriting `upload` against content this client never saw. The upload must
    /// not be enqueued; the collaborator's edit is left for the sweep's download
    /// path to reconcile instead.
    #[test]
    fn apply_delta_entries_cancel_on_readd_does_not_overwrite_a_collaborators_edit() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/doc.txt";
        let (path, orig_hash) = seed_synced_hydrated_file(&state, rel, "id:DOC");

        assert_eq!(
            apply_delta_batch(
                &state,
                vec![delta_entry("deleted", "/shared/doc.txt", None, None, None)]
            ),
            1
        );

        // A local edit during the grace window, scanned and routed to a
        // conflicted copy exactly as in the F3 test above.
        std::fs::write(&path, b"edited during grace").unwrap();
        assert_eq!(
            process_changed_paths(&state, &[rel.to_string()]).unwrap(),
            1
        );

        // Invocation N+1: re-add with the SAME id, but a DIFFERENT content_hash —
        // a collaborator's edit, not a re-add of the pre-delete content.
        assert_ne!(
            "COLLABORATOR_EDIT_HASH", orig_hash,
            "sanity: the fixture hash must actually differ from the collaborator hash"
        );
        apply_delta_batch(
            &state,
            vec![delta_entry(
                "file",
                "/shared/doc.txt",
                Some("COLLABORATOR_EDIT_HASH"),
                Some("rev2"),
                Some("id:DOC"),
            )],
        );

        // The deferred local_delete must still be cancelled (the path exists).
        assert!(
            state
                .db
                .list_recent_jobs(50)
                .unwrap()
                .into_iter()
                .all(|j| j.job_type != "local_delete"),
            "the deferred delete must still be cancelled by the re-add"
        );
        assert!(
            state
                .db
                .list_recent_jobs(50)
                .unwrap()
                .into_iter()
                .all(|j| j.job_type != "upload" || j.target_path.as_deref() != Some(rel)),
            "P2 DEMONSTRATED-BY-REGRESSION: a re-add whose content_hash diverged from \
             the stored one must not enqueue an upload for {rel} — that would \
             overwrite a collaborator's edit this client never downloaded"
        );
    }

    /// **DBSYNC-102 review F2** (ex
    /// `review_a_retry_failed_jobs_runs_a_stale_deferred_delete_over_a_later_edit`):
    /// a deferred `local_delete` that exhausts its retries on lookup errors
    /// (offline) used to become a `failed` row with `delta_deferred=1` — pinning
    /// the tray to Error — while the user kept editing the still-present file
    /// offline. Back online, pressing "Retry failed jobs" requeued BOTH jobs, and
    /// the stale delete (lower id) drained first and unlinked the edited file
    /// before its own upload ever ran. F2 drops the exhausted deferred delete
    /// instead of failing it, so there is nothing left for Retry to race.
    #[test]
    fn deferred_local_delete_exhausting_retries_is_dropped_so_retry_cannot_race_a_later_edit() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/doc.txt";
        let (path, _h) = seed_synced_hydrated_file(&state, rel, "id:DOC");
        assert_eq!(
            apply_delta_batch(
                &state,
                vec![delta_entry("deleted", "/shared/doc.txt", None, None, None)]
            ),
            1
        );
        let del = state
            .db
            .list_recent_jobs(10)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "local_delete")
            .unwrap();
        let past = (Utc::now() - Duration::seconds(1)).to_rfc3339();
        state
            .db
            .mark_job_retry_wait(del.id, 4, &past, None)
            .unwrap();
        let picked = state.db.pick_next_due_job().unwrap().unwrap();
        let err = crate::error::AppError::Network("offline".into());
        super::apply_job_failure(&state, &picked, 5, 5, &err).unwrap();

        assert!(
            state
                .db
                .list_recent_jobs(10)
                .unwrap()
                .into_iter()
                .all(|j| j.id != picked.id),
            "F2 DEMONSTRATED-BY-REGRESSION: the exhausted deferred local_delete must \
             be dropped outright, not left as a `failed` row"
        );

        // Offline edit of the still-present file: not covered (the row is gone, not
        // merely `failed`, so nothing blocks the scan from enqueuing the upload).
        std::fs::write(&path, b"offline work").unwrap();
        assert_eq!(
            process_changed_paths(&state, &[rel.to_string()]).unwrap(),
            1
        );
        let up = state.db.pick_next_due_job().unwrap().unwrap();
        assert_eq!(up.job_type, "upload");
        super::apply_job_failure(&state, &up, 5, 5, &err).unwrap();

        // Back online, user presses Retry: only the upload is left to requeue.
        assert_eq!(
            state.db.requeue_failed_jobs().unwrap(),
            1,
            "only the upload should still be `failed` — the stale delete is gone"
        );
        let first = state.db.pick_next_due_job().unwrap().unwrap();
        assert_eq!(
            first.job_type, "upload",
            "no stale local_delete remains to drain ahead of the edit's upload"
        );
        assert!(
            path.exists(),
            "the offline edit must never have been unlinked"
        );
    }

    /// **DBSYNC-102 review F4**: drives `process_sync_queue_core` — the exact body
    /// `process_sync_queue_internal` calls in production — end to end for a
    /// DEFERRED `local_delete`, with a fake lookup. This is the one thing
    /// `dispatch_local_delete`'s own tests above cannot prove on their own: that
    /// the real call site inside this function still passes `job.delta_deferred`
    /// through to the real runner, rather than e.g. a hardcoded `false` that would
    /// silently revert every deferred delete to an unverified one. Replacing
    /// `job.delta_deferred` with `false` at that call site makes the first
    /// assertion below fail (the file is unlinked despite the lookup saying the
    /// path still exists).
    #[test]
    fn process_sync_queue_core_runs_a_deferred_local_delete_through_the_real_dispatch_seam() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/doc.txt";
        let (path, _hash) = seed_synced_hydrated_file(&state, rel, "id:DOC");
        state
            .db
            .enqueue_job("local_delete", Some(rel), Some(rel))
            .unwrap();
        let past = (Utc::now() - Duration::seconds(1)).to_rfc3339();
        assert!(state.db.defer_delta_local_delete(rel, &past).unwrap());

        // Kept: the fake lookup says the path still exists on Dropbox.
        let ran = super::process_sync_queue_core(&state, |_| {
            Ok(Some(crate::remote_index::RemoteFileMeta {
                content_hash: "original".to_string(),
                rev: "rev2".to_string(),
                modified_ts: 0,
                id: Some("id:DOC".to_string()),
            }))
        })
        .unwrap();
        assert!(ran, "a due job must have been processed");
        assert!(
            path.exists(),
            "F4 DEMONSTRATED-BY-REGRESSION: a deferred delete whose verification \
             KEEPS the path must not unlink it — if this fails, the call site \
             stopped passing job.delta_deferred through to the real dispatch"
        );
        assert!(
            state
                .db
                .list_recent_jobs(10)
                .unwrap()
                .iter()
                .all(|j| j.job_type != "local_delete"),
            "the kept job's row must be gone, never left as a completed delete"
        );
    }

    /// **DBSYNC-102 review F4 (continued)**: the same real seam, but for a
    /// genuinely-gone deferred delete — it must still delete exactly as before.
    #[test]
    fn process_sync_queue_core_still_deletes_a_deferred_local_delete_that_is_genuinely_gone() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/gone.txt";
        let (path, _hash) = seed_synced_hydrated_file(&state, rel, "id:GONE");
        state
            .db
            .enqueue_job("local_delete", Some(rel), Some(rel))
            .unwrap();
        let past = (Utc::now() - Duration::seconds(1)).to_rfc3339();
        assert!(state.db.defer_delta_local_delete(rel, &past).unwrap());

        let ran = super::process_sync_queue_core(&state, |_| Ok(None)).unwrap();
        assert!(ran);
        assert!(!path.exists(), "genuinely-gone must still delete");
        assert!(state.db.get_local_file(rel).unwrap().is_none());
    }

    /// **DBSYNC-102 review F4 (continued)**: a lookup failure reschedules through
    /// the ordinary retry/backoff path, with `delta_deferred` surviving so the next
    /// pick re-enters the same verification.
    #[test]
    fn process_sync_queue_core_reschedules_a_deferred_local_delete_on_lookup_error() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/flaky.txt";
        let (path, _hash) = seed_synced_hydrated_file(&state, rel, "id:FLAKY");
        state
            .db
            .enqueue_job("local_delete", Some(rel), Some(rel))
            .unwrap();
        let past = (Utc::now() - Duration::seconds(1)).to_rfc3339();
        assert!(state.db.defer_delta_local_delete(rel, &past).unwrap());

        let ran = super::process_sync_queue_core(&state, |_| {
            Err(crate::error::AppError::Network("offline".into()))
        })
        .unwrap();
        assert!(ran);
        assert!(
            path.exists(),
            "nothing may be deleted on a failed verification"
        );
        let job = state
            .db
            .list_recent_jobs(10)
            .unwrap()
            .into_iter()
            .find(|j| j.target_path.as_deref() == Some(rel))
            .expect("the job row must survive a failed verification");
        assert_eq!(job.status, "retry_wait");
        assert!(
            job.delta_deferred,
            "must re-enter the same verification next pick"
        );
    }

    /// **DBSYNC-102, CTO review F1, through the real runner.** The direct-core test
    /// above proves a read failure returns `Err`; this one proves what the runner then
    /// does with it: the job goes back to `retry_wait` with `delta_deferred` intact, so
    /// the retry is verified again — and nothing is deleted, uploaded or flagged. It
    /// also pins the `outcome="rescheduled"` log line a tester greps for.
    ///
    /// Proof this test can fail: restoring `Err(_) => Ok(false)` in
    /// `file_unchanged_since_delta_check` sends the job down the diverged arm, which
    /// removes the row — failing the `expect` below.
    #[cfg(unix)]
    #[test]
    fn process_sync_queue_core_reschedules_a_deferred_local_delete_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/locked.txt";
        let (path, _hash) = seed_synced_hydrated_file(&state, rel, "id:LOCK");
        state
            .db
            .enqueue_job("local_delete", Some(rel), Some(rel))
            .unwrap();
        let past = (Utc::now() - Duration::seconds(1)).to_rfc3339();
        assert!(state.db.defer_delta_local_delete(rel, &past).unwrap());

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let log = captured_tracing_output(|| {
            let ran = super::process_sync_queue_core(&state, |_| Ok(None)).unwrap();
            assert!(ran);
        });
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(path.exists(), "nothing may be deleted on a failed re-check");
        let jobs = state.db.list_recent_jobs(10).unwrap();
        let job = jobs
            .iter()
            .find(|j| j.job_type == "local_delete" && j.target_path.as_deref() == Some(rel))
            .expect("the deferred job must survive, to be retried");
        assert_eq!(job.status, "retry_wait");
        assert!(
            job.delta_deferred,
            "the retry must be verified again: delta_deferred must survive apply_job_failure"
        );
        assert_eq!(
            jobs.iter().filter(|j| j.job_type == "upload").count(),
            0,
            "an unreadable file must never be queued for upload"
        );
        assert!(state.db.list_recent_conflicts(10).unwrap().is_empty());
        assert!(
            log.lines()
                .any(|l| l.contains("outcome=\"rescheduled\"") && l.contains(rel)),
            "the re-hash failure must be logged as rescheduled, naming the path; got: {log}"
        );
    }

    /// **DBSYNC-102 review F7**: `recover_running_jobs` must not clear
    /// `delta_deferred` — an app killed mid-verification must come back still
    /// deferred, not as an unverified delete.
    #[test]
    fn recover_running_jobs_preserves_delta_deferred() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/doc.txt";
        state
            .db
            .enqueue_job("local_delete", Some(rel), Some(rel))
            .unwrap();
        let past = (Utc::now() - Duration::seconds(1)).to_rfc3339();
        assert!(state.db.defer_delta_local_delete(rel, &past).unwrap());
        let job = state.db.pick_next_due_job().unwrap().unwrap();
        assert!(job.delta_deferred, "precondition");

        let recovered = state.db.recover_running_jobs().unwrap();
        assert_eq!(recovered, 1);

        let row = state
            .db
            .list_recent_jobs(10)
            .unwrap()
            .into_iter()
            .find(|j| j.id == job.id)
            .unwrap();
        assert_eq!(row.status, "queued");
        assert!(
            row.delta_deferred,
            "an interrupted verification must come back still deferred"
        );
    }

    /// **DBSYNC-102 review F7**: pin the grace actually applied, not merely that
    /// `next_retry_at` is set to *some* future time (a 1s grace would also pass
    /// that weaker check).
    #[test]
    fn deferred_local_delete_grace_is_at_least_fifty_five_seconds() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/doc.txt";
        seed_synced_hydrated_file(&state, rel, "id:DOC");

        apply_delta_batch(
            &state,
            vec![delta_entry("deleted", "/shared/doc.txt", None, None, None)],
        );
        let job = state
            .db
            .list_recent_jobs(10)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "local_delete")
            .unwrap();
        let next_retry_at = chrono::DateTime::parse_from_rfc3339(
            job.next_retry_at
                .as_deref()
                .expect("deferred job must carry next_retry_at"),
        )
        .unwrap()
        .with_timezone(&Utc);
        // (review C3): pin BOTH ends — a lower bound alone also passes for a grace
        // that regressed to, say, 10 minutes, which would be its own (different)
        // bug: a share conversion's re-add would then sit "pending" for far longer
        // than the ~3.45s gap this grace was sized to cover.
        let min_grace = Utc::now() + Duration::seconds(55);
        let max_grace = Utc::now() + Duration::seconds(65);
        assert!(
            next_retry_at >= min_grace,
            "the grace must be at least 55s, not merely \"some future time\"; got {next_retry_at}"
        );
        assert!(
            next_retry_at <= max_grace,
            "C3 DEMONSTRATED-BY-REGRESSION: the grace must also be at most 65s — a \
             much longer grace is its own bug, not a safer one; got {next_retry_at}"
        );
    }

    /// **DBSYNC-102 review F5**: a kept (cancelled-at-execution-time) deferred
    /// `local_delete` must be logged as "kept", never as "sync job completed" —
    /// the latter is exactly the line an operator (or the HITL tester) greps for
    /// to confirm a deletion happened.
    #[test]
    fn process_sync_queue_core_logs_a_kept_deferred_delete_as_kept_not_completed() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/doc.txt";
        seed_synced_hydrated_file(&state, rel, "id:DOC");
        state
            .db
            .enqueue_job("local_delete", Some(rel), Some(rel))
            .unwrap();
        let past = (Utc::now() - Duration::seconds(1)).to_rfc3339();
        assert!(state.db.defer_delta_local_delete(rel, &past).unwrap());

        let log = captured_tracing_output(|| {
            super::process_sync_queue_core(&state, |_| {
                Ok(Some(crate::remote_index::RemoteFileMeta {
                    content_hash: "H".to_string(),
                    rev: "rev2".to_string(),
                    modified_ts: 0,
                    id: Some("id:DOC".to_string()),
                }))
            })
            .unwrap();
        });
        assert!(
            log.contains("sync job kept"),
            "must log the kept outcome; got: {log}"
        );
        assert!(
            !log.contains("sync job completed"),
            "must NOT log a kept delete as completed; got: {log}"
        );
    }

    /// **DBSYNC-102, CTO review F1 — an unchanged file that cannot be read must not be
    /// re-uploaded over a genuine remote delete.** The re-check before a deferred delete
    /// used to treat a read failure as "the file diverged", and the diverged arm always
    /// enqueues an upload — so a file a collaborator deleted on Dropbox, merely locked
    /// at that moment (a Windows sharing violation from an open document, an antivirus
    /// scan, a permission change), was flagged as a conflict and later recreated on
    /// Dropbox with its unchanged bytes. A read failure is now a retry, not a verdict:
    /// the core returns `Err` before any side effect, exactly like a failed lookup.
    ///
    /// Proof this test can fail: restoring `Err(_) => Ok(false)` in
    /// `file_unchanged_since_delta_check` makes the core return `Ok(Cancelled)` with
    /// one upload and one conflict, failing the first assertion.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_unchanged_file_is_retried_not_reuploaded_over_a_genuine_delete() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/locked.txt";
        let (path, _hash) = seed_synced_hydrated_file(&state, rel, "id:LOCK");
        assert_eq!(
            apply_delta_batch(
                &state,
                vec![delta_entry(
                    "deleted",
                    "/shared/locked.txt",
                    None,
                    None,
                    None
                )]
            ),
            1
        );
        let deferred = state
            .db
            .list_recent_jobs(20)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "local_delete")
            .expect("the genuine delete must have been deferred");

        // Content unchanged; the file is merely unreadable for the moment.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = crate::dropbox_transfer::verify_and_delete_local_file_core(
            &state,
            deferred.id,
            rel,
            |_| Ok(None),
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert!(
            result.is_err(),
            "a read failure must be a retry (Err), not a verdict; got {result:?}"
        );
        let jobs = state.db.list_recent_jobs(20).unwrap();
        assert_eq!(
            jobs.iter().filter(|j| j.job_type == "upload").count(),
            0,
            "an unchanged-but-unreadable file must never be queued for re-upload"
        );
        assert!(
            state.db.list_recent_conflicts(20).unwrap().is_empty(),
            "nothing diverged, so no conflict may be recorded"
        );
        assert!(path.exists(), "nothing may be deleted on a failed re-check");
        let still = jobs
            .iter()
            .find(|j| j.id == deferred.id)
            .expect("the deferred job must survive, to be retried by apply_job_failure");
        assert!(
            still.delta_deferred,
            "the retry must still be verified: delta_deferred must survive"
        );
    }

    // -------------------------------------------------------------------------------
    // DBSYNC-103 (#189): a snapshot-originated `local_delete` verifies against Dropbox
    // at execution time. ASCII names only, so none of the Unicode key guards is in play:
    // the snapshot is simply EMPTY, which is the exact shape that made the sweep infer
    // "deleted remotely" for a file that was still there.
    // -------------------------------------------------------------------------------

    /// Runs the REAL sweep body (`reconcile_fetched_snapshot`) against an empty remote
    /// snapshot and returns how many jobs it enqueued.
    fn sweep_with_empty_snapshot(state: &AppState) -> usize {
        let local_files = state.db.list_local_files().unwrap();
        crate::remote_index::reconcile_fetched_snapshot(
            state,
            &local_files,
            &std::collections::HashMap::new(),
        )
        .unwrap()
    }

    fn present_on_dropbox(id: &str) -> AppResult<Option<crate::remote_index::RemoteFileMeta>> {
        Ok(Some(crate::remote_index::RemoteFileMeta {
            content_hash: "original".to_string(),
            rev: "rev2".to_string(),
            modified_ts: 0,
            id: Some(id.to_string()),
        }))
    }

    fn local_delete_rows(state: &AppState, rel: &str) -> Vec<crate::storage::db::SyncJobRow> {
        state
            .db
            .list_recent_jobs(50)
            .unwrap()
            .into_iter()
            .filter(|j| j.job_type == "local_delete" && j.target_path.as_deref() == Some(rel))
            .collect()
    }

    /// The sweep infers "gone" but Dropbox still has the file: the file is kept, the job
    /// row is removed (never left as a completed delete) and both index rows survive.
    ///
    /// Proof this test can fail: making `Db::enqueue_verified_local_delete` insert
    /// `delta_deferred = 0` sends the job down the direct arm, which unlinks the file.
    #[test]
    fn a_sweep_originated_local_delete_is_kept_when_dropbox_still_has_the_file() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/doc.txt";
        let (path, _hash) = seed_synced_hydrated_file(&state, rel, "id:DOC");

        assert_eq!(sweep_with_empty_snapshot(&state), 1);
        let queued = local_delete_rows(&state, rel);
        assert_eq!(
            queued.len(),
            1,
            "precondition: the sweep enqueued the delete"
        );
        assert!(
            queued[0].delta_deferred,
            "precondition: it is a verified delete"
        );

        let mut looked_up = Vec::new();
        let ran = super::process_sync_queue_core(&state, |p| {
            looked_up.push(p.to_string());
            present_on_dropbox("id:DOC")
        })
        .unwrap();

        assert!(
            ran,
            "the sweep's job must be due at once, with no grace window"
        );
        assert_eq!(
            looked_up,
            vec![rel.to_string()],
            "must ask Dropbox, by path"
        );
        assert!(
            path.exists(),
            "a file Dropbox still has must never be unlinked"
        );
        assert!(state.db.get_local_file(rel).unwrap().is_some());
        assert!(state.db.get_remote_file(rel).unwrap().is_some());
        assert!(
            local_delete_rows(&state, rel).is_empty(),
            "the kept job's row must be gone, never left as a completed delete"
        );
    }

    /// The sweep infers "gone" and Dropbox agrees, and the file is unchanged on disk: it
    /// is deleted in ONE pick, with no grace wait.
    ///
    /// Proof this test can fail: giving the sweep's job the delta grace window
    /// (`status='retry_wait'`, future `next_retry_at`) in `enqueue_verified_local_delete`
    /// makes the pick find nothing due, so `ran` is false and the file survives.
    #[test]
    fn a_sweep_originated_local_delete_deletes_a_file_genuinely_gone_from_dropbox() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/gone.txt";
        let (path, _hash) = seed_synced_hydrated_file(&state, rel, "id:GONE");

        assert_eq!(sweep_with_empty_snapshot(&state), 1);

        let ran = super::process_sync_queue_core(&state, |_| Ok(None)).unwrap();

        assert!(ran, "the sweep's job must be due at once");
        assert!(
            !path.exists(),
            "a file gone from Dropbox and unchanged must be deleted"
        );
        assert!(state.db.get_local_file(rel).unwrap().is_none());
        assert!(state.db.get_remote_file(rel).unwrap().is_none());
        let rows = local_delete_rows(&state, rel);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "done");
    }

    /// The lookup fails: nothing is deleted, the job goes to `retry_wait` with the
    /// verification marker intact.
    ///
    /// Proof this test can fail: the same `delta_deferred = 0` mutation as the "kept"
    /// test unlinks the file without ever calling the lookup.
    #[test]
    fn a_sweep_originated_local_delete_is_retried_when_the_lookup_fails() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/flaky.txt";
        let (path, _hash) = seed_synced_hydrated_file(&state, rel, "id:FLAKY");

        assert_eq!(sweep_with_empty_snapshot(&state), 1);

        let ran = super::process_sync_queue_core(&state, |_| {
            Err(crate::error::AppError::Network("offline".into()))
        })
        .unwrap();

        assert!(ran);
        assert!(
            path.exists(),
            "nothing may be deleted on a failed verification"
        );
        let rows = local_delete_rows(&state, rel);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "retry_wait");
        assert_eq!(rows[0].attempt_count, 1);
        assert!(rows[0].delta_deferred, "the retry must be verified again");
        assert!(state.db.get_local_file(rel).unwrap().is_some());
        assert!(state.db.get_remote_file(rel).unwrap().is_some());
    }

    /// After the lookup has failed on every attempt the job is DROPPED (no `failed` row),
    /// and because Dropbox really did lose the file, the next sweep re-derives the delete
    /// and, now that the network is back, it completes.
    ///
    /// Proof this test can fail: removing the exhausted-deferred arm in `apply_job_failure`
    /// leaves a `failed` row (the `all` assertion below); making that arm also call
    /// `remove_remote_file` leaves the next sweep nothing to re-derive (`== 1`).
    #[test]
    fn after_an_exhausted_drop_the_next_sweep_rederives_the_delete() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/lost.txt";
        let (path, _hash) = seed_synced_hydrated_file(&state, rel, "id:LOST");

        assert_eq!(sweep_with_empty_snapshot(&state), 1);

        // Five failed attempts through the real runner. A job in `retry_wait` is not due
        // until its backoff elapses, so the test makes it due the way the clock would.
        for attempt in 1..=5 {
            let ran = super::process_sync_queue_core(&state, |_| {
                Err(crate::error::AppError::Network("offline".into()))
            })
            .unwrap();
            assert!(ran, "attempt {attempt} must have been due");
            if attempt < 5 {
                let row = local_delete_rows(&state, rel).remove(0);
                assert_eq!(row.status, "retry_wait");
                let past = (Utc::now() - Duration::seconds(1)).to_rfc3339();
                state
                    .db
                    .mark_job_retry_wait(row.id, row.attempt_count, &past, None)
                    .unwrap();
            }
        }

        assert!(path.exists(), "an offline client must never delete");
        assert!(
            local_delete_rows(&state, rel).is_empty(),
            "an exhausted verified delete is dropped, not left as a `failed` row"
        );
        assert!(state.db.get_remote_file(rel).unwrap().is_some());

        // Dropbox really lost the file: the next sweep must derive the delete again.
        assert_eq!(
            sweep_with_empty_snapshot(&state),
            1,
            "the drop loses nothing: the next sweep re-derives the delete"
        );
        let rederived = local_delete_rows(&state, rel);
        assert_eq!(rederived.len(), 1);
        assert!(rederived[0].delta_deferred);

        // Back online, Dropbox confirms the file is gone: it is deleted.
        assert!(super::process_sync_queue_core(&state, |_| Ok(None)).unwrap());
        assert!(!path.exists());
    }

    /// A delta re-add of the same id cancels a sweep-originated job exactly as it cancels a
    /// delta-deferred one: both are `delta_deferred = 1` and due, and the cancel is keyed on
    /// the flag alone.
    #[test]
    fn a_delta_readd_cancels_a_sweep_originated_local_delete() {
        let tmp = tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/readded.txt";
        let (path, _hash) = seed_synced_hydrated_file(&state, rel, "id:RE");

        assert_eq!(sweep_with_empty_snapshot(&state), 1);
        assert!(state.db.cancel_deferred_local_delete(rel).unwrap());

        assert!(local_delete_rows(&state, rel).is_empty());
        assert!(path.exists());
    }

    // -------------------------------------------------------------------------------
    // DBSYNC-103: Unicode NFC/NFD path identity on macOS.
    //
    // Assumed probe outcome (measured live 2026-10-13, recorded on #182): Dropbox returns
    // NFC in both `path_display` and `path_lower` for an NFD upload (R-NFC), and treats
    // NFC and NFD as one name (I-fold). APFS is normalization-insensitive but
    // preserving, so these tests create REAL NFD names in a temp dir on the real
    // filesystem; the temp dir lives under the system temp root, which is APFS on macOS.
    // -------------------------------------------------------------------------------
    #[cfg(target_os = "macos")]
    mod dbsync103 {
        use std::path::PathBuf;

        use tempfile::tempdir;

        use super::super::process_sync_queue_core;
        use super::{build_state, scan_local_changes_only};
        use crate::error::AppResult;
        use crate::models::{DropboxEntry, DropboxListFolderResponse, UploadCommitResponse};
        use crate::remote_index::{
            reconcile_fetched_snapshot, remote_meta_from_entry, run_remote_delta,
            DeltaFetchOutcome, DeltaRunOutcome,
        };
        use crate::state::AppState;

        /// `cafe` + U+0301 COMBINING ACUTE ACCENT: what a keyboard-less producer such as
        /// an old tool or a Linux share writes.
        const NFD_NAME: &str = "cafe\u{301}.txt";
        /// `café` with the precomposed U+00E9: what Dropbox returns.
        const NFC_NAME: &str = "caf\u{e9}.txt";

        fn sync_root(state: &AppState) -> PathBuf {
            PathBuf::from(state.db.get_sync_folder().unwrap().unwrap())
        }

        /// The names `read_dir` reports, byte for byte: proves the fixture really is NFD
        /// on disk instead of trusting the literal survived the filesystem.
        fn names_on_disk(dir: &std::path::Path) -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        }

        fn remote_file_entry(path_display: &str, hash: &str, rev: &str) -> DropboxEntry {
            DropboxEntry {
                tag: "file".to_string(),
                path_display: Some(path_display.to_string()),
                // Dropbox sends the lowercased display path, in the same form.
                path_lower: Some(path_display.to_lowercase()),
                content_hash: Some(hash.to_string()),
                rev: Some(rev.to_string()),
                server_modified: None,
                size: None,
                id: Some("id:NFD1".to_string()),
            }
        }

        fn one_page(
            entries: Vec<DropboxEntry>,
        ) -> impl FnMut(&str) -> AppResult<DeltaFetchOutcome> {
            let mut page = Some(DropboxListFolderResponse {
                entries,
                cursor: "cursor-1".to_string(),
                has_more: false,
            });
            move |_| Ok(DeltaFetchOutcome::Page(page.take().expect("one page only")))
        }

        fn queued_jobs(state: &AppState, job_type: &str) -> Vec<String> {
            state
                .db
                .list_recent_jobs(200)
                .unwrap()
                .into_iter()
                .filter(|j| j.job_type == job_type && j.status == "queued")
                .filter_map(|j| j.target_path)
                .collect()
        }

        /// Steps 1 and 2 of the observed failure, through the real pipeline: the scan keys
        /// the file and enqueues the upload; the upload "commits" (the job's own key goes to
        /// the real `record_upload_result`); the job is completed. Returns the key the job
        /// carried and the content hash the scan computed.
        fn scan_and_commit_upload(state: &AppState) -> (String, String) {
            scan_local_changes_only(state).expect("scan");
            let job = state
                .db
                .pick_next_due_job()
                .unwrap()
                .expect("the scan must have enqueued an upload");
            assert_eq!(job.job_type, "upload");
            let key = job.target_path.clone().expect("upload target");
            let hash = state
                .db
                .get_local_file(&key)
                .unwrap()
                .expect("the scan must have indexed the file under the job's own key")
                .hash;
            crate::dropbox_transfer::record_upload_result(
                state,
                &key,
                Some(UploadCommitResponse {
                    id: Some("id:NFD1".to_string()),
                    content_hash: Some(hash.clone()),
                    rev: Some("rev1".to_string()),
                    server_modified: None,
                }),
            );
            state.db.mark_job_completed(job.id).unwrap();
            (key, hash)
        }

        /// **DBSYNC-103, outcome 1, end to end** (reproduced live 2026-10-13).
        ///
        /// 1. An NFD file is created locally; the scan keys it.
        /// 2. The upload commit writes `remote_file_index` under the job's key.
        /// 3. The delta echo arrives NFC.
        /// 4. The next snapshot sweep compares the local rows against the NFC snapshot.
        ///
        /// Before the fix step 4 missed the NFD local row, `reconcile_remote_absent` enqueued
        /// an immediate `local_delete`, and the file the user had just created was unlinked.
        ///
        /// Proof this test can fail: reverting `key_from_disk` to `relpath_under` in
        /// `scan_local_changes_only` fails it (two keys for one file, and a `local_delete`
        /// once the storage assert is out of the way).
        #[test]
        fn an_nfd_file_survives_the_snapshot_sweep_that_follows_its_own_upload() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = sync_root(&state);
            let path = root.join(NFD_NAME);
            std::fs::write(&path, b"hello").unwrap();
            assert_eq!(
                names_on_disk(&root),
                vec![NFD_NAME.to_string()],
                "fixture must be NFD on disk"
            );

            let (key, hash) = scan_and_commit_upload(&state);
            assert_eq!(key, NFC_NAME, "the job must carry the canonical NFC key");

            // 3. The delta echo, NFC as Dropbox sends it, through the real delta runner.
            let echo = remote_file_entry(&format!("/{NFC_NAME}"), &hash, "rev1");
            let outcome = run_remote_delta(
                &state,
                "cursor-0",
                one_page(vec![remote_file_entry(
                    &format!("/{NFC_NAME}"),
                    &hash,
                    "rev1",
                )]),
            )
            .expect("delta");
            assert!(matches!(outcome, DeltaRunOutcome::Applied { .. }));
            assert!(
                state.db.get_remote_file(NFC_NAME).unwrap().is_some(),
                "the remote row lives under the NFC key"
            );
            // The reader asserts canonical keys, so count rows with a read-only connection.
            let conn = rusqlite::Connection::open_with_flags(
                tmp.path().join("db").join("app.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let remote_rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM remote_file_index", [], |r| r.get(0))
                .unwrap();
            assert_eq!(remote_rows, 1, "one file must be exactly one remote row");

            // 4. The snapshot sweep, with the snapshot built by the production mapper.
            let snapshot = [echo]
                .iter()
                .filter_map(remote_meta_from_entry)
                .collect::<std::collections::HashMap<_, _>>();
            let local_files = state.db.list_local_files().unwrap();
            reconcile_fetched_snapshot(&state, &local_files, &snapshot).expect("sweep");

            assert!(
                queued_jobs(&state, "local_delete").is_empty(),
                "the file is present on both sides: no local_delete may be enqueued"
            );
            // Execute whatever the sweep queued, exactly as the same tick would.
            while !queued_jobs(&state, "local_delete").is_empty() {
                process_sync_queue_core(&state, |_| Ok(None)).unwrap();
            }
            assert!(path.exists(), "the user's file must not be unlinked");
        }

        /// **Outcome 2 / folder variant**: a file and a folder whose disk names are NFD are
        /// keyed NFC by the scan, and a second scan does not read either as deleted.
        ///
        /// Proof this test can fail: reverting `key_from_disk` in either scan loop makes the
        /// key NFD (the file row, or `known_folders`), which the storage assert rejects.
        /// With the assert also off, `known_map`/`seen_*` comparisons stop agreeing with the
        /// stored rows and the rescan emits a delete.
        #[test]
        fn an_nfd_file_and_folder_scan_to_nfc_keys_and_a_rescan_deletes_nothing() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = sync_root(&state);
            let nfd_dir = "re\u{301}sume\u{301}";
            let nfc_dir = "r\u{e9}sum\u{e9}";
            std::fs::create_dir(root.join(nfd_dir)).unwrap();
            std::fs::write(root.join(nfd_dir).join(NFD_NAME), b"inside").unwrap();
            assert_eq!(names_on_disk(&root), vec![nfd_dir.to_string()]);

            scan_local_changes_only(&state).expect("scan");
            let keys: Vec<String> = state
                .db
                .list_local_files()
                .unwrap()
                .into_iter()
                .map(|r| r.relative_path)
                .collect();
            assert_eq!(keys, vec![format!("{nfc_dir}/{NFC_NAME}")]);
            assert_eq!(
                state.db.list_known_folders().unwrap(),
                vec![nfc_dir.to_string()]
            );

            // Settle the upload so the rescan has no pending job to hide behind.
            let job = state.db.pick_next_due_job().unwrap().expect("upload job");
            state.db.mark_job_completed(job.id).unwrap();

            scan_local_changes_only(&state).expect("rescan");
            assert!(
                queued_jobs(&state, "delete").is_empty()
                    && queued_jobs(&state, "local_delete").is_empty(),
                "a rescan of an unchanged NFD tree must not report anything deleted"
            );
            assert_eq!(state.db.list_local_files().unwrap().len(), 1);
            assert_eq!(state.db.list_known_folders().unwrap().len(), 1);
        }

        /// The watcher path: `process_changed_paths` takes caller-supplied strings that
        /// become keys. An NFD string for an NFD file must be keyed NFC.
        ///
        /// Proof this test can fail: dropping `to_canonical_form` from the path loop in
        /// `process_changed_paths` keys the upload NFD.
        #[test]
        fn a_watcher_path_string_in_nfd_is_keyed_nfc() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = sync_root(&state);
            std::fs::write(root.join(NFD_NAME), b"watch").unwrap();

            super::super::process_changed_paths(&state, &[NFD_NAME.to_string()]).expect("batch");

            assert_eq!(queued_jobs(&state, "upload"), vec![NFC_NAME.to_string()]);
            assert!(state.db.get_local_file(NFC_NAME).unwrap().is_some());
        }

        /// The watcher path for a moved-in NFD folder: the batch names the folder, and the
        /// children found by the bounded walk are keyed from disk, so they must be NFC too.
        ///
        /// Proof this test can fail: reverting `child_rel` in the `present_dirs` loop of
        /// `process_changed_paths` to `relpath_under` keys the child upload NFD.
        #[test]
        fn a_watcher_batch_naming_an_nfd_folder_keys_the_folder_and_its_children_nfc() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = sync_root(&state);
            let nfd_dir = "re\u{301}sume\u{301}";
            let nfc_dir = "r\u{e9}sum\u{e9}";
            std::fs::create_dir(root.join(nfd_dir)).unwrap();
            std::fs::write(root.join(nfd_dir).join(NFD_NAME), b"inside").unwrap();

            super::super::process_changed_paths(&state, &[nfd_dir.to_string()]).expect("batch");

            assert_eq!(
                queued_jobs(&state, "upload"),
                vec![format!("{nfc_dir}/{NFC_NAME}")]
            );
            assert_eq!(state.db.list_known_folders().unwrap(), vec![nfc_dir]);
        }

        /// **Outcome 3**: a remote edit arrives NFC for a file whose local row came from an
        /// NFD disk name. It must find that row and enqueue the download.
        ///
        /// Proof this test can fail: with the scan keying NFD, the local and remote rows sit
        /// under the NFD key while the edit upserts the NFC key, which has no local row, so
        /// no download is queued for the file the user actually has.
        #[test]
        fn a_remote_edit_arriving_nfc_enqueues_a_download_for_a_file_that_was_nfd_on_disk() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = sync_root(&state);
            std::fs::write(root.join(NFD_NAME), b"v1").unwrap();
            let (_key, hash) = scan_and_commit_upload(&state);
            // The remote edit: new content, so a different hash and revision.
            let edit = remote_file_entry(&format!("/{NFC_NAME}"), "REMOTE-EDIT-HASH", "rev2");
            assert_ne!(edit.content_hash.as_deref(), Some(hash.as_str()));

            let outcome =
                run_remote_delta(&state, "cursor-0", one_page(vec![edit])).expect("delta");
            assert!(matches!(outcome, DeltaRunOutcome::Applied { enqueued: 1 }));
            assert_eq!(
                queued_jobs(&state, "download"),
                vec![NFC_NAME.to_string()],
                "the edit must reach the local row"
            );
        }
    }
    // -------------------------------------------------------------------------------
    // DBSYNC-103 #186: legacy NFD rows written by a pre-103 build, and the startup
    // migration that re-keys them before anything reads a key.
    //
    // Assumed probe outcome: R-NFC + I-fold (recorded on #182): Dropbox folds NFC and NFD
    // into one name, so a `delete_v2` on the legacy NFD spelling deletes the real folder.
    //
    // Legacy rows are planted with raw SQL on purpose: the storage assert refuses NFD, and
    // raw SQL is exactly what a pre-103 build wrote. In production `Db::new_at` runs the
    // migration before a handle exists; these tests build the `AppState` first (an empty
    // database, so that run is a no-op), plant the rows, and then either call the same
    // entry point (`migrate`) or deliberately do not (`bypass`) to isolate one guard.
    // -------------------------------------------------------------------------------
    #[cfg(target_os = "macos")]
    mod dbsync103_migration {
        use std::path::PathBuf;

        use rusqlite::Connection;
        use tempfile::tempdir;

        use super::super::{covered_by_active_job, process_changed_paths};
        use super::{build_state, scan_local_changes_only};
        use crate::models::UploadCommitResponse;
        use crate::state::AppState;
        use std::collections::HashSet;

        const NFD_DIR: &str = "re\u{301}sume\u{301}";
        const NFC_DIR: &str = "r\u{e9}sum\u{e9}";

        fn db_file(tmp: &std::path::Path) -> PathBuf {
            tmp.join("db").join("app.db")
        }

        fn raw(tmp: &std::path::Path) -> Connection {
            Connection::open(db_file(tmp)).unwrap()
        }

        fn root(state: &AppState) -> PathBuf {
            PathBuf::from(state.db.get_sync_folder().unwrap().unwrap())
        }

        /// The startup migration, through the same entry point `Db::new_at` uses.
        fn migrate(state: &AppState, tmp: &std::path::Path) {
            state
                .db
                .rekey_to_canonical_form(&db_file(tmp))
                .expect("migration");
        }

        fn job_types(state: &AppState) -> Vec<(String, String)> {
            state
                .db
                .list_recent_jobs(200)
                .unwrap()
                .into_iter()
                .map(|j| (j.job_type, j.status))
                .collect()
        }

        fn delete_jobs(state: &AppState) -> Vec<(String, String)> {
            job_types(state)
                .into_iter()
                .filter(|(t, _)| t == "delete" || t == "local_delete")
                .collect()
        }

        /// The reviewer's critical scenario, end to end. `migrate_first` is the only knob.
        ///
        /// 1. `known_folders` holds the folder in NFD (legacy) and it exists on disk.
        /// 2. The first scan runs and the upload settles.
        /// 3. The user renames the folder; the watcher keys the move job.
        /// 4. The move goes to `retry_wait`.
        /// 5. The next scan runs its folder-deletion filter.
        ///
        /// Unmigrated, step 5 enqueues `delete` on the NFD path, and Dropbox folds NFC and
        /// NFD into one name, so the real folder is deleted recursively.
        ///
        /// `scan_in_window` runs step 5 (a scan while the move is in `retry_wait`).
        /// `complete_move` runs step 6 (the move completes, then a rescan). The step 5 scan
        /// registers the destination `CV` as a known folder, so `move_index_subtree` meets a
        /// colliding destination row; DBSYNC-112 made it discard that row in favour of the
        /// source row, which is what lets the full combination `(true, true, true)` run.
        /// The narrower cases stay as separate tests so a failure names the step that broke.
        fn critical_scenario(migrate_first: bool, scan_in_window: bool, complete_move: bool) {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = root(&state);
            std::fs::create_dir(root.join(NFD_DIR)).unwrap();
            std::fs::write(root.join(NFD_DIR).join("a.txt"), b"aaa").unwrap();
            raw(tmp.path())
                .execute(
                    "INSERT INTO known_folders(relative_path, updated_at) VALUES(?1, 'x')",
                    [NFD_DIR],
                )
                .unwrap();
            if migrate_first {
                migrate(&state, tmp.path());
            }

            // Step 2: first scan, then the upload settles.
            scan_local_changes_only(&state).unwrap();
            let job = state.db.pick_next_due_job().unwrap().expect("upload job");
            let key = job.target_path.clone().unwrap();
            let hash = state.db.get_local_file(&key).unwrap().unwrap().hash;
            crate::dropbox_transfer::record_upload_result(
                &state,
                &key,
                Some(UploadCommitResponse {
                    id: Some("id:A".into()),
                    content_hash: Some(hash),
                    rev: Some("r1".into()),
                    server_modified: None,
                }),
            );
            state.db.mark_job_completed(job.id).unwrap();

            // Steps 3-4: rename, the watcher correlates it, the move backs off.
            std::fs::rename(root.join(NFD_DIR), root.join("CV")).unwrap();
            process_changed_paths(&state, &[NFD_DIR.to_string(), "CV".to_string()]).unwrap();
            let mv = state
                .db
                .list_recent_jobs(200)
                .unwrap()
                .into_iter()
                .find(|j| j.job_type == "move")
                .expect("the watcher must correlate the rename into a move");
            state
                .db
                .mark_job_retry_wait(mv.id, 1, "2999-01-01T00:00:00Z", Some("transient"))
                .unwrap();

            // Step 5: the periodic scan lands in the window.
            if scan_in_window {
                scan_local_changes_only(&state).unwrap();
                assert!(
                    delete_jobs(&state).is_empty(),
                    "a delete was enqueued for the folder a pending move relocates: {:?}",
                    job_types(&state)
                );
                let next = state.db.pick_next_due_job().unwrap();
                assert!(
                    next.is_none_or(|j| j.job_type != "delete"),
                    "the next due job must not be a delete"
                );
            }

            // Step 6 (DBSYNC-103 round 2, L2): the move COMPLETES, as `move_remote_file_internal`
            // does once Dropbox accepts it (`apply_confirmed_move` is its index rewrite, the
            // one part with no network in it), and the periodic scan runs again. This is the
            // behaviour the row-count assertion below only stands in for. Unmigrated, the
            // folder row is still NFD, so `apply_confirmed_move` takes the file branch and
            // leaves it behind; the scan then sees a "deleted" folder and enqueues a
            // recursive `delete` for a folder that exists on Dropbox under its new name
            // (a debug build stops at the `enqueue_delete_job` assert, which is as good as
            // evidence that a delete was attempted).
            if complete_move {
                let source = mv.source_path.clone().expect("move source");
                crate::dropbox_transfer::apply_confirmed_move(&state, &source, "CV").unwrap();
                state.db.mark_job_completed(mv.id).unwrap();
                scan_local_changes_only(&state).unwrap();
                assert!(
                    delete_jobs(&state).is_empty(),
                    "after the move completed, a rescan enqueued a delete: {:?}",
                    job_types(&state)
                );
                assert_eq!(
                    state.db.list_known_folders().unwrap(),
                    vec!["CV".to_string()],
                    "the renamed folder must be the only known folder"
                );
            }

            // The migration's own outcome, asserted separately from the delete: no legacy
            // spelling survives anywhere, so no later comparison can mis-read one. This is
            // what fails when only the migration is bypassed, because the canonical
            // `covered_by_active_job` independently keeps the delete away (two guards, two
            // assertions).
            let stored: Vec<String> = {
                let conn = raw(tmp.path());
                let mut stmt = conn
                    .prepare("SELECT relative_path FROM known_folders")
                    .unwrap();
                let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
                rows.map(|r| r.unwrap()).collect()
            };
            assert!(
                stored
                    .iter()
                    .all(|k| crate::path_util::is_canonical_form(k)),
                "a legacy NFD key survived in known_folders: {stored:?}"
            );
        }

        /// Proof this test can fail: delete the `migrate(...)` call (run it with
        /// `migrate_first = false`) and it fails. See the mutation notes on the PR.
        #[test]
        fn a_legacy_nfd_folder_survives_a_rename_whose_move_is_in_retry_wait() {
            critical_scenario(true, true, false);
        }

        /// L2: the same legacy folder, but the move COMPLETES and the next scan runs.
        /// Asserts the behaviour (no `delete` / `local_delete`, `known_folders == ["CV"]`),
        /// not a row count. Proof it can fail: `critical_scenario(false, false, true)`, the
        /// migration bypassed, stops at the `enqueue_delete_job` assert in a debug build.
        #[test]
        fn a_legacy_nfd_folder_survives_a_completed_rename_and_the_next_scan() {
            critical_scenario(true, false, true);
        }

        /// DBSYNC-112: the whole sequence, including the scan that lands in the `retry_wait`
        /// window (it registers `CV`) followed by the move completing. Before the fix the
        /// destination row won the collision, `known_folders` kept the old name, and the
        /// rescan enqueued a recursive `delete` for it.
        #[test]
        fn a_legacy_nfd_folder_survives_a_scan_in_the_window_and_the_completed_move() {
            critical_scenario(true, true, true);
        }

        /// The reviewer's probe2: legacy NFD folder AND file rows, an unchanged tree.
        #[test]
        fn legacy_nfd_folder_and_file_rows_survive_an_unchanged_rescan_after_migration() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = root(&state);
            std::fs::create_dir(root.join(NFD_DIR)).unwrap();
            std::fs::write(root.join(NFD_DIR).join("a.txt"), b"aaa").unwrap();
            let (h, sz, mt) =
                crate::path_util::hash_file(&root.join(NFD_DIR).join("a.txt")).unwrap();
            let conn = raw(tmp.path());
            conn.execute(
                "INSERT INTO known_folders(relative_path, updated_at) VALUES(?1, 'x')",
                [NFD_DIR],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO local_file_index(relative_path, hash, size_bytes, modified_ts, updated_at) \
                 VALUES(?1, ?2, ?3, ?4, 'x')",
                rusqlite::params![format!("{NFD_DIR}/a.txt"), h, sz, mt],
            )
            .unwrap();
            migrate(&state, tmp.path());

            scan_local_changes_only(&state).unwrap();
            let jobs = job_types(&state);
            assert!(
                jobs.is_empty(),
                "an unchanged legacy tree produced jobs: {jobs:?}"
            );
            assert_eq!(state.db.list_known_folders().unwrap(), vec![NFC_DIR]);
            assert_eq!(state.db.list_local_files().unwrap().len(), 1);
        }

        /// M1. A `local_delete` the original bug enqueued (a snapshot sweep that judged an NFD
        /// spelling absent, non-deferred) must not unlink on the strength of that verdict
        /// once the migration has re-keyed it. Drives the real call site,
        /// `process_sync_queue_core`, with an injected lookup that says the file still exists
        /// on Dropbox. Proof it can fail: drop the `delta_deferred` promotion in
        /// `key_migration::rekey_sync_jobs` and the job runs unverified and unlinks the file.
        #[test]
        fn a_migrated_legacy_local_delete_is_verified_and_a_file_still_on_dropbox_is_kept() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = root(&state);
            let nfd_rel = format!("{NFD_DIR}/a.txt");
            std::fs::create_dir(root.join(NFD_DIR)).unwrap();
            let file = root.join(NFD_DIR).join("a.txt");
            std::fs::write(&file, b"aaa").unwrap();
            let (h, sz, mt) = crate::path_util::hash_file(&file).unwrap();
            let conn = raw(tmp.path());
            conn.execute(
                "INSERT INTO local_file_index(relative_path, hash, size_bytes, modified_ts, updated_at) \
                 VALUES(?1, ?2, ?3, ?4, 'x')",
                rusqlite::params![nfd_rel, h, sz, mt],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO remote_file_index(relative_path, content_hash, rev, modified_ts, updated_at, dropbox_id) \
                 VALUES(?1, ?2, 'r1', 0, 'x', 'id:A')",
                rusqlite::params![nfd_rel, h],
            )
            .unwrap();
            // As the unfixed sweep enqueued it: NOT deferred, on the NFD key.
            conn.execute(
                "INSERT INTO sync_jobs(job_type, source_path, target_path, status, created_at, updated_at) \
                 VALUES('local_delete', ?1, ?1, 'queued', 'c', 'u')",
                [&nfd_rel],
            )
            .unwrap();
            migrate(&state, tmp.path());

            let looked_up = std::cell::Cell::new(false);
            let ran = super::super::process_sync_queue_core(&state, |rel| {
                looked_up.set(true);
                assert_eq!(rel, format!("{NFC_DIR}/a.txt"));
                Ok(Some(crate::remote_index::RemoteFileMeta {
                    content_hash: h.clone(),
                    rev: "r1".to_string(),
                    modified_ts: 0,
                    id: Some("id:A".to_string()),
                }))
            })
            .unwrap();
            assert!(ran);
            assert!(
                looked_up.get(),
                "the re-keyed job must be verified against Dropbox before it runs"
            );
            assert!(
                file.exists(),
                "a file that still exists on Dropbox was unlinked"
            );
            assert!(state
                .db
                .list_recent_jobs(10)
                .unwrap()
                .iter()
                .all(|j| j.job_type != "local_delete"));
        }

        /// M1(b). The same legacy delete, but already `failed` (retries exhausted before the
        /// upgrade). After migration, Retry revives it; it must still be deferred, verified
        /// against Dropbox, and a file Dropbox still holds must be kept.
        #[test]
        fn a_migrated_failed_legacy_local_delete_is_verified_after_retry_and_the_file_is_kept() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = root(&state);
            let nfd_rel = format!("{NFD_DIR}/a.txt");
            std::fs::create_dir(root.join(NFD_DIR)).unwrap();
            let file = root.join(NFD_DIR).join("a.txt");
            std::fs::write(&file, b"aaa").unwrap();
            let (h, sz, mt) = crate::path_util::hash_file(&file).unwrap();
            let conn = raw(tmp.path());
            conn.execute(
                "INSERT INTO local_file_index(relative_path, hash, size_bytes, modified_ts, updated_at) \
                 VALUES(?1, ?2, ?3, ?4, 'x')",
                rusqlite::params![nfd_rel, h, sz, mt],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO remote_file_index(relative_path, content_hash, rev, modified_ts, updated_at, dropbox_id) \
                 VALUES(?1, ?2, 'r1', 0, 'x', 'id:A')",
                rusqlite::params![nfd_rel, h],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sync_jobs(job_type, source_path, target_path, status, created_at, updated_at, attempt_count, last_error) \
                 VALUES('local_delete', ?1, ?1, 'failed', 'c', 'u', 5, 'network')",
                [&nfd_rel],
            )
            .unwrap();
            migrate(&state, tmp.path());

            assert_eq!(state.db.requeue_failed_jobs().unwrap(), 1);
            let looked_up = std::cell::Cell::new(false);
            let ran = super::super::process_sync_queue_core(&state, |_| {
                looked_up.set(true);
                Ok(Some(crate::remote_index::RemoteFileMeta {
                    content_hash: h.clone(),
                    rev: "r1".to_string(),
                    modified_ts: 0,
                    id: Some("id:A".to_string()),
                }))
            })
            .unwrap();
            assert!(ran);
            assert!(looked_up.get(), "the revived job must be verified first");
            assert!(file.exists(), "a file still on Dropbox was unlinked");
        }

        /// `covered_by_active_job`'s own guard, isolated from the migration: the migration
        /// is bypassed, a legacy NFD folder row meets a queued NFC move for the same folder.
        /// Every other canonicalisation in the scan is untouched, so the only thing standing
        /// between this row and a recursive `delete_v2` is the predicate.
        ///
        /// Proof this test can fail: revert the `canonical_cow` calls in
        /// `covered_by_active_job` and the scan reaches `enqueue_delete_job` with the NFD
        /// path (a debug build stops at the storage assert, a release build enqueues the
        /// delete).
        #[test]
        fn covered_by_active_job_protects_a_legacy_row_without_the_migration() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = root(&state);
            std::fs::create_dir(root.join("CV")).unwrap();
            raw(tmp.path())
                .execute(
                    "INSERT INTO known_folders(relative_path, updated_at) VALUES(?1, 'x')",
                    [NFD_DIR],
                )
                .unwrap();
            // The watcher keyed the move in NFC.
            state
                .db
                .enqueue_job("move", Some(NFC_DIR), Some("CV"))
                .unwrap();

            scan_local_changes_only(&state).unwrap();
            assert!(
                delete_jobs(&state).is_empty(),
                "a legacy NFD row must not be deleted while an NFC move covers it: {:?}",
                job_types(&state)
            );
        }

        /// The predicate on its own: forms are equal, boundaries still hold.
        #[test]
        fn covered_by_active_job_matches_across_unicode_forms() {
            let active: HashSet<String> = [NFC_DIR.to_string()].into();
            assert!(covered_by_active_job(NFD_DIR, &active));
            assert!(covered_by_active_job(
                &format!("{NFD_DIR}/child.txt"),
                &active
            ));
            assert!(!covered_by_active_job(&format!("{NFD_DIR}x"), &active));
            let nfd_active: HashSet<String> = [NFD_DIR.to_string()].into();
            assert!(covered_by_active_job(NFC_DIR, &nfd_active));
        }
    }

    // ===============================================================================
    // DBSYNC-114 slice 2 (#213): the engine respects excluded prefixes in both
    // directions, and an excluded path is never a deletion candidate (H2).
    //
    // State is built through the pipeline: files are written to disk and indexed by
    // `scan_local_changes_only`, jobs are completed through `pick_next_due_job` +
    // `mark_job_completed`, remote rows come from `reconcile_fetched_snapshot` /
    // `apply_delta_entries` with synthetic entries, and the exclusion is applied LAST (what
    // Save does), so the world a test asserts on is one production reaches. The exceptions are
    // named where they occur: the pure-rule tests build `SyncJobRow` values (`job()`), a few
    // tests put a queued job into `failed` / `retry_wait` (`mark_job_failed`,
    // `mark_job_retry_wait`: what a failed attempt writes), `mark_job_settled` is called
    // directly in its own test, and `settle` clears the unconfirmed-upload marker of a completed
    // upload to stand in for a landed one (which needs the network). Nothing here reaches the
    // keychain or the network.
    // ===============================================================================
    mod selective_sync {
        use std::cell::{Cell, RefCell};
        use std::collections::{HashMap, HashSet};
        // Only the unix-gated read-only-root guard of the hydration test names a `PathBuf`.
        #[cfg(unix)]
        use std::path::PathBuf;

        use super::super::{
            drain_skip_reason, enqueue_targeted_deletions, mass_delete_pause_active,
            process_changed_paths, process_sync_queue_core, process_sync_queue_with,
            resolve_conflict_internal, scan_local_changes_only, ConflictAction,
            SKIPPED_EXCLUDED_REASON,
        };
        use super::{build_state, captured_tracing_output, move_jobs, sync_root};
        use crate::models::DropboxEntry;
        use crate::path_util::PrefixFilter;
        use crate::remote_index::{
            apply_delta_entries, reconcile_fetched_snapshot, remote_meta_from_entry, RemoteFileMeta,
        };
        use crate::state::AppState;
        use crate::storage::db::SyncJobRow;

        fn write(state: &AppState, rel: &str, bytes: &[u8]) {
            let path = sync_root(state).join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }

        fn mkdir(state: &AppState, rel: &str) {
            std::fs::create_dir_all(sync_root(state).join(rel)).unwrap();
        }

        /// Completes every queued job the way a successful drain would (no network). A landed
        /// upload also clears the path's unconfirmed-upload marker
        /// (`upload_local_file_internal`, which needs the network): that one line is modelled
        /// here, so a path indexed through `settle` is the confirmed, synced file production
        /// has after a drain. Tests that need the unconfirmed world do not call this.
        fn settle(state: &AppState) {
            while let Some(job) = state.db.pick_next_due_job().unwrap() {
                if job.job_type == "upload" {
                    if let Some(path) = job.target_path.as_deref() {
                        state.db.clear_upload_unconfirmed(path).unwrap();
                    }
                }
                state.db.mark_job_completed(job.id).unwrap();
            }
        }

        /// Indexes whatever is on disk through the real scan, then completes its uploads.
        fn index_disk(state: &AppState) {
            scan_local_changes_only(state).unwrap();
            settle(state);
        }

        fn exclude(state: &AppState, csv: &str) {
            state.db.set_exclude_prefixes_csv(csv).unwrap();
        }

        fn include(state: &AppState, csv: &str) {
            state.db.set_include_prefixes_csv(csv).unwrap();
        }

        fn jobs(state: &AppState) -> Vec<SyncJobRow> {
            state.db.list_recent_jobs(1000).unwrap()
        }

        /// Targets of the jobs of `job_type` that are still to run (not `done`), sorted.
        fn pending(state: &AppState, job_type: &str) -> Vec<String> {
            let mut v: Vec<String> = jobs(state)
                .into_iter()
                .filter(|j| j.job_type == job_type && j.status != "done")
                .filter_map(|j| j.target_path)
                .collect();
            v.sort();
            v
        }

        fn summary(state: &AppState) -> Vec<(String, Option<String>, String)> {
            jobs(state)
                .into_iter()
                .map(|j| (j.job_type, j.target_path, j.status))
                .collect()
        }

        fn known_folders(state: &AppState) -> Vec<String> {
            state.db.list_known_folders().unwrap()
        }

        fn hash_of(state: &AppState, rel: &str) -> String {
            crate::path_util::hash_file(&sync_root(state).join(rel))
                .unwrap()
                .0
        }

        fn file_entry(rel: &str, hash: &str, rev: &str) -> DropboxEntry {
            DropboxEntry {
                tag: "file".to_string(),
                path_display: Some(format!("/{rel}")),
                path_lower: Some(format!("/{rel}").to_lowercase()),
                content_hash: Some(hash.to_string()),
                rev: Some(rev.to_string()),
                server_modified: Some("2024-01-02T03:04:05Z".to_string()),
                size: None,
                id: None,
            }
        }

        fn deleted_entry(rel: &str) -> DropboxEntry {
            DropboxEntry {
                tag: "deleted".to_string(),
                path_display: Some(format!("/{rel}")),
                path_lower: Some(format!("/{rel}").to_lowercase()),
                content_hash: None,
                rev: None,
                server_modified: None,
                size: None,
                id: None,
            }
        }

        fn snapshot(files: &[(String, String)]) -> HashMap<String, RemoteFileMeta> {
            files
                .iter()
                .map(|(rel, hash)| remote_meta_from_entry(&file_entry(rel, hash, "rev1")).unwrap())
                .collect()
        }

        /// Records what Dropbox holds for each file (hash = the local bytes), through the real
        /// snapshot reconcile, before any exclusion exists.
        fn record_remote_state(state: &AppState, rels: &[&str]) {
            let snap = snapshot(
                &rels
                    .iter()
                    .map(|r| (r.to_string(), hash_of(state, r)))
                    .collect::<Vec<_>>(),
            );
            let local = state.db.list_local_files().unwrap();
            reconcile_fetched_snapshot(state, &local, &snap).unwrap();
        }

        fn remote_hash(state: &AppState, rel: &str) -> Option<String> {
            state
                .db
                .get_remote_file(rel)
                .unwrap()
                .map(|r| r.content_hash)
        }

        // ---------------------------- scan: the five deletion sets ---------------------

        /// H2/H3, scan FOLDER deletions. An excluded folder that is in `known_folders` and
        /// missing on disk is not a recursive remote `delete_v2`. (An EMPTY folder, so only the
        /// folder set is in play.) The in-scope folder deleted beside it still is.
        #[test]
        fn scan_excluded_known_folder_missing_on_disk_makes_no_delete() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            mkdir(&state, "Empty");
            write(&state, "Keep/k.txt", b"k");
            index_disk(&state);
            assert!(known_folders(&state).contains(&"Empty".to_string()));

            exclude(&state, "Empty");
            std::fs::remove_dir(sync_root(&state).join("Empty")).unwrap();
            std::fs::remove_dir_all(sync_root(&state).join("Keep")).unwrap();
            scan_local_changes_only(&state).unwrap();

            assert_eq!(
                pending(&state, "delete"),
                vec!["Keep".to_string(), "Keep/k.txt".to_string()],
                "only the in-scope folder and its file are deleted; never `Empty`"
            );
            assert!(
                known_folders(&state).contains(&"Empty".to_string()),
                "the excluded row is left alone, not deleted and not pruned"
            );
        }

        /// H2, scan FILE deletions + breaker numerator. 30 excluded tracked files vanish.
        /// Counted as candidates they would trip the breaker (>= 25 and >= 10%).
        #[test]
        fn scan_excluded_tracked_files_missing_on_disk_make_no_delete_and_do_not_trip_the_breaker()
        {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            for i in 0..30 {
                write(
                    &state,
                    &format!("Priv/f{i}.txt"),
                    format!("p{i}").as_bytes(),
                );
            }
            write(&state, "Keep/k.txt", b"k");
            index_disk(&state);

            exclude(&state, "Priv");
            for i in 0..30 {
                std::fs::remove_file(sync_root(&state).join(format!("Priv/f{i}.txt"))).unwrap();
            }
            scan_local_changes_only(&state).unwrap();

            assert!(
                pending(&state, "delete").is_empty(),
                "{:?}",
                summary(&state)
            );
            assert!(
                !mass_delete_pause_active(&state).unwrap(),
                "excluded paths are not breaker candidates"
            );
            assert_eq!(state.db.list_local_files().unwrap().len(), 31);
        }

        /// The breaker's DENOMINATOR is the synced zone too: 25 in-scope deletions out of 25
        /// synced files is a mass deletion even when 300 excluded files are also tracked.
        #[test]
        fn scan_breaker_denominator_counts_only_the_synced_zone() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            for i in 0..300 {
                write(
                    &state,
                    &format!("Priv/f{i}.txt"),
                    format!("p{i}").as_bytes(),
                );
            }
            for i in 0..25 {
                write(
                    &state,
                    &format!("Keep/k{i}.txt"),
                    format!("k{i}").as_bytes(),
                );
            }
            index_disk(&state);

            exclude(&state, "Priv");
            for i in 0..25 {
                std::fs::remove_file(sync_root(&state).join(format!("Keep/k{i}.txt"))).unwrap();
            }
            scan_local_changes_only(&state).unwrap();

            assert!(
                mass_delete_pause_active(&state).unwrap(),
                "25 of 25 synced files vanishing must trip the breaker"
            );
            assert!(pending(&state, "delete").is_empty());
        }

        /// H9, scan: a missing Ancestor folder is never deleted (nor its excluded siblings);
        /// the included subtree below it is deleted on its own account.
        #[test]
        fn scan_ancestor_folder_missing_is_never_a_deletion_candidate() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Fotos/2024/a.txt", b"a");
            write(&state, "Fotos/Other/b.txt", b"b");
            index_disk(&state);
            assert!(known_folders(&state).contains(&"Fotos".to_string()));

            include(&state, "Fotos/2024");
            std::fs::remove_dir_all(sync_root(&state).join("Fotos")).unwrap();
            scan_local_changes_only(&state).unwrap();

            assert_eq!(
                pending(&state, "delete"),
                vec!["Fotos/2024".to_string(), "Fotos/2024/a.txt".to_string()],
                "never `Fotos` (Ancestor) or anything under `Fotos/Other` (Excluded)"
            );
        }

        /// E, scan file walk: a new local file under an excluded path is never uploaded, and
        /// never indexed; a file directly inside an Ancestor folder counts as excluded.
        #[test]
        fn scan_never_uploads_a_new_file_outside_the_synced_zone() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            exclude(&state, "Priv");
            write(&state, "Priv/new.txt", b"x");
            write(&state, "Keep/new.txt", b"y");
            scan_local_changes_only(&state).unwrap();
            assert_eq!(pending(&state, "upload"), vec!["Keep/new.txt".to_string()]);
            assert!(state.db.get_local_file("Priv/new.txt").unwrap().is_none());

            let tmp2 = tempfile::tempdir().unwrap();
            let state2 = build_state(tmp2.path());
            include(&state2, "Fotos/2024");
            write(&state2, "Fotos/loose.txt", b"l");
            write(&state2, "Fotos/2024/in.txt", b"i");
            write(&state2, "Other/x.txt", b"o");
            scan_local_changes_only(&state2).unwrap();
            assert_eq!(
                pending(&state2, "upload"),
                vec!["Fotos/2024/in.txt".to_string()]
            );
        }

        /// H3, scan dir walk: `known_folders` is never upserted for an excluded dir, nor for an
        /// Ancestor (it is traversed, not recorded).
        #[test]
        fn scan_never_records_an_excluded_or_ancestor_dir_in_known_folders() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            exclude(&state, "Priv");
            mkdir(&state, "Priv/sub");
            mkdir(&state, "Keep/sub");
            scan_local_changes_only(&state).unwrap();
            let kf = known_folders(&state);
            assert!(kf.contains(&"Keep/sub".to_string()), "{kf:?}");
            assert!(!kf.iter().any(|f| f.starts_with("Priv")), "{kf:?}");

            let tmp2 = tempfile::tempdir().unwrap();
            let state2 = build_state(tmp2.path());
            include(&state2, "Fotos/2024");
            mkdir(&state2, "Fotos/2024/sub");
            mkdir(&state2, "Fotos/Other");
            scan_local_changes_only(&state2).unwrap();
            let kf2 = known_folders(&state2);
            assert!(kf2.contains(&"Fotos/2024/sub".to_string()), "{kf2:?}");
            assert!(!kf2.contains(&"Fotos".to_string()), "{kf2:?}");
            assert!(!kf2.contains(&"Fotos/Other".to_string()), "{kf2:?}");
        }

        // ------------------- watcher: vanished set and targeted deletions --------------

        /// Watcher variant of the H2 fixtures: an excluded known folder and an excluded tracked
        /// file, both missing on disk, produce no job from `process_changed_paths`.
        #[test]
        fn watcher_excluded_known_folder_and_file_missing_make_no_delete() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            mkdir(&state, "Empty");
            write(&state, "Priv/a.txt", b"a");
            index_disk(&state);

            exclude(&state, "Empty,Priv");
            std::fs::remove_dir(sync_root(&state).join("Empty")).unwrap();
            std::fs::remove_file(sync_root(&state).join("Priv/a.txt")).unwrap();
            let n = process_changed_paths(&state, &["Empty".to_string(), "Priv/a.txt".to_string()])
                .unwrap();

            assert_eq!(n, 0);
            assert!(
                pending(&state, "delete").is_empty(),
                "{:?}",
                summary(&state)
            );
        }

        /// The VANISHED set: an excluded vanished path is not a rename SOURCE. Its bytes turn up
        /// at an included path; correlating them would enqueue a `move` out of the excluded zone.
        #[test]
        fn watcher_an_excluded_vanished_path_is_not_a_rename_source() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"same bytes");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt"]);

            exclude(&state, "Priv");
            std::fs::remove_file(sync_root(&state).join("Priv/a.txt")).unwrap();
            write(&state, "Moved/a.txt", b"same bytes");
            process_changed_paths(
                &state,
                &["Priv/a.txt".to_string(), "Moved/a.txt".to_string()],
            )
            .unwrap();

            assert!(move_jobs(&state).is_empty(), "{:?}", move_jobs(&state));
            assert!(pending(&state, "delete").is_empty());
            assert_eq!(pending(&state, "upload"), vec!["Moved/a.txt".to_string()]);
        }

        /// Correlation still sees an excluded DESTINATION: an included file moved into an
        /// excluded folder is a remote `move` (decision F), and the excluded copy is not
        /// uploaded as a stranger. (Removing the local copy afterwards is slice 3.)
        #[test]
        fn watcher_a_move_into_an_excluded_folder_is_still_correlated_as_a_move() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/a.txt", b"payload");
            index_disk(&state);
            record_remote_state(&state, &["Src/a.txt"]);

            exclude(&state, "Priv");
            std::fs::create_dir_all(sync_root(&state).join("Priv")).unwrap();
            std::fs::rename(
                sync_root(&state).join("Src/a.txt"),
                sync_root(&state).join("Priv/a.txt"),
            )
            .unwrap();
            process_changed_paths(&state, &["Src/a.txt".to_string(), "Priv/a.txt".to_string()])
                .unwrap();

            assert_eq!(
                move_jobs(&state),
                vec![("Src/a.txt".to_string(), "Priv/a.txt".to_string())]
            );
            assert!(pending(&state, "upload").is_empty());
            assert!(pending(&state, "delete").is_empty());
        }

        /// Watcher file and dir arms of E: a new excluded file and a new excluded directory
        /// (with a child) are neither uploaded nor recorded.
        #[test]
        fn watcher_never_uploads_or_records_anything_new_under_an_excluded_path() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            exclude(&state, "Priv");
            write(&state, "Priv/new.txt", b"x");
            write(&state, "Priv/deep/inner.txt", b"y");
            write(&state, "Keep/new.txt", b"z");
            process_changed_paths(
                &state,
                &[
                    "Priv/new.txt".to_string(),
                    "Priv".to_string(),
                    "Keep".to_string(),
                ],
            )
            .unwrap();

            assert_eq!(pending(&state, "upload"), vec!["Keep/new.txt".to_string()]);
            assert!(!known_folders(&state).iter().any(|f| f.starts_with("Priv")));
        }

        /// Watcher dir arm for an Ancestor: it is walked for the included files below it, but
        /// neither it nor its loose files are recorded or uploaded.
        #[test]
        fn watcher_walks_an_ancestor_dir_without_recording_or_uploading_its_loose_files() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            include(&state, "Fotos/2024");
            write(&state, "Fotos/loose.txt", b"l");
            write(&state, "Fotos/2024/in.txt", b"i");
            process_changed_paths(&state, &["Fotos".to_string()]).unwrap();
            assert_eq!(
                pending(&state, "upload"),
                vec!["Fotos/2024/in.txt".to_string()]
            );
            assert!(!known_folders(&state).contains(&"Fotos".to_string()));
        }

        /// Targeted SELF set: a tracked excluded file named by `rel` is not deleted.
        #[test]
        fn targeted_deletions_skip_an_excluded_tracked_file() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            index_disk(&state);
            exclude(&state, "Priv");

            let known = state.db.list_local_files().unwrap();
            let filter = PrefixFilter::load(&state.db).unwrap();
            let n = enqueue_targeted_deletions(
                &state,
                &sync_root(&state),
                "Priv/a.txt",
                &known,
                &HashSet::new(),
                &filter,
            )
            .unwrap();
            assert_eq!(n, 0);
            assert!(pending(&state, "delete").is_empty());
        }

        /// Targeted DESCENDANTS set: under a vanished in-scope folder, an excluded tracked file
        /// is skipped and its in-scope sibling is deleted.
        #[test]
        fn targeted_deletions_skip_excluded_descendants() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "A/secret.txt", b"s");
            write(&state, "A/y.txt", b"y");
            index_disk(&state);
            exclude(&state, "A/secret.txt");

            let known = state.db.list_local_files().unwrap();
            let filter = PrefixFilter::load(&state.db).unwrap();
            enqueue_targeted_deletions(
                &state,
                &sync_root(&state),
                "A",
                &known,
                &HashSet::new(),
                &filter,
            )
            .unwrap();
            let deletes = pending(&state, "delete");
            assert!(deletes.contains(&"A/y.txt".to_string()), "{deletes:?}");
            assert!(
                !deletes.contains(&"A/secret.txt".to_string()),
                "{deletes:?}"
            );
        }

        /// Targeted FOLDERS set: under a vanished in-scope folder, an excluded known sub-folder
        /// is not recursively deleted.
        #[test]
        fn targeted_deletions_skip_excluded_known_folders() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            mkdir(&state, "A/priv");
            mkdir(&state, "A/pub");
            index_disk(&state);
            exclude(&state, "A/priv");

            let known = state.db.list_local_files().unwrap();
            let filter = PrefixFilter::load(&state.db).unwrap();
            enqueue_targeted_deletions(
                &state,
                &sync_root(&state),
                "A",
                &known,
                &HashSet::new(),
                &filter,
            )
            .unwrap();
            let deletes = pending(&state, "delete");
            assert!(deletes.contains(&"A/pub".to_string()), "{deletes:?}");
            assert!(!deletes.contains(&"A/priv".to_string()), "{deletes:?}");
        }

        /// Targeted, Ancestor: a vanished Ancestor deletes the included subtree on its own
        /// account and nothing else (not itself, not its excluded siblings).
        #[test]
        fn targeted_deletions_never_delete_an_ancestor_or_its_excluded_siblings() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Fotos/2024/a.txt", b"a");
            write(&state, "Fotos/Other/b.txt", b"b");
            index_disk(&state);
            include(&state, "Fotos/2024");

            let known = state.db.list_local_files().unwrap();
            let filter = PrefixFilter::load(&state.db).unwrap();
            enqueue_targeted_deletions(
                &state,
                &sync_root(&state),
                "Fotos",
                &known,
                &HashSet::new(),
                &filter,
            )
            .unwrap();
            assert_eq!(
                pending(&state, "delete"),
                vec!["Fotos/2024".to_string(), "Fotos/2024/a.txt".to_string()]
            );
        }

        /// Watcher, Ancestor removed: the same, through the batch entry point (an Ancestor stays
        /// in the vanished set; only its deletion candidates are filtered).
        #[test]
        fn watcher_a_removed_ancestor_deletes_only_the_included_subtree() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Fotos/2024/a.txt", b"a");
            write(&state, "Fotos/Other/b.txt", b"b");
            index_disk(&state);
            include(&state, "Fotos/2024");
            std::fs::remove_dir_all(sync_root(&state).join("Fotos")).unwrap();

            process_changed_paths(&state, &["Fotos".to_string()]).unwrap();
            assert_eq!(
                pending(&state, "delete"),
                vec!["Fotos/2024".to_string(), "Fotos/2024/a.txt".to_string()]
            );
        }

        /// A local rename of an Ancestor folder becomes a remote `move`, with a WARN.
        #[test]
        fn watcher_an_ancestor_rename_is_a_move_with_a_warning() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Fotos/2024/a.txt", b"a");
            index_disk(&state);
            record_remote_state(&state, &["Fotos/2024/a.txt"]);
            include(&state, "Fotos/2024");
            std::fs::rename(
                sync_root(&state).join("Fotos"),
                sync_root(&state).join("Pics"),
            )
            .unwrap();

            let out = captured_tracing_output(|| {
                process_changed_paths(&state, &["Fotos".to_string(), "Pics".to_string()]).unwrap();
            });
            assert_eq!(
                move_jobs(&state),
                vec![("Fotos".to_string(), "Pics".to_string())]
            );
            assert!(pending(&state, "delete").is_empty());
            assert!(
                out.contains("WARN") && out.contains("above a selective-sync include"),
                "{out}"
            );
        }

        // ------------------------------ remote side (C1) -------------------------------

        /// Snapshot PRESENT loop: a tracked excluded file whose remote hash changed gets no
        /// remote-row write and no download; the in-scope neighbour does.
        #[test]
        fn snapshot_present_under_an_excluded_path_changes_nothing() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            write(&state, "Keep/k.txt", b"k");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt", "Keep/k.txt"]);
            let priv_before = remote_hash(&state, "Priv/a.txt");
            assert!(priv_before.is_some());

            exclude(&state, "Priv");
            let snap = snapshot(&[
                ("Priv/a.txt".to_string(), "NEWHASH".to_string()),
                ("Keep/k.txt".to_string(), "NEWHASH".to_string()),
            ]);
            let local = state.db.list_local_files().unwrap();
            reconcile_fetched_snapshot(&state, &local, &snap).unwrap();

            assert_eq!(remote_hash(&state, "Priv/a.txt"), priv_before);
            assert_eq!(
                remote_hash(&state, "Keep/k.txt").as_deref(),
                Some("NEWHASH")
            );
            assert_eq!(pending(&state, "download"), vec!["Keep/k.txt".to_string()]);
        }

        /// Snapshot ABSENT loop: a tracked excluded file missing from the snapshot is not
        /// "deleted remotely": no `local_delete`, remote row kept.
        #[test]
        fn snapshot_absent_under_an_excluded_path_enqueues_no_local_delete() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            write(&state, "Keep/k.txt", b"k");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt", "Keep/k.txt"]);

            exclude(&state, "Priv");
            let snap = snapshot(&[("Keep/k.txt".to_string(), hash_of(&state, "Keep/k.txt"))]);
            let local = state.db.list_local_files().unwrap();
            reconcile_fetched_snapshot(&state, &local, &snap).unwrap();

            assert!(
                pending(&state, "local_delete").is_empty(),
                "{:?}",
                summary(&state)
            );
            assert!(remote_hash(&state, "Priv/a.txt").is_some());
            assert!(sync_root(&state).join("Priv/a.txt").exists());
        }

        /// Breaker count (numerator): 30 excluded files absent from the snapshot do not trip it.
        #[test]
        fn snapshot_breaker_does_not_count_excluded_paths() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            let mut priv_rels = Vec::new();
            for i in 0..30 {
                let rel = format!("Priv/f{i}.txt");
                write(&state, &rel, format!("p{i}").as_bytes());
                priv_rels.push(rel);
            }
            write(&state, "Keep/k.txt", b"k");
            index_disk(&state);
            let mut all: Vec<&str> = priv_rels.iter().map(String::as_str).collect();
            all.push("Keep/k.txt");
            record_remote_state(&state, &all);

            exclude(&state, "Priv");
            let snap = snapshot(&[("Keep/k.txt".to_string(), hash_of(&state, "Keep/k.txt"))]);
            let local = state.db.list_local_files().unwrap();
            reconcile_fetched_snapshot(&state, &local, &snap).unwrap();

            assert!(!mass_delete_pause_active(&state).unwrap());
            assert!(pending(&state, "local_delete").is_empty());
        }

        /// Breaker count (denominator): 25 of 25 synced files absent trips it even with 300
        /// excluded tracked files that would dilute it below 10%.
        #[test]
        fn snapshot_breaker_denominator_counts_only_the_synced_zone() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            let mut rels = Vec::new();
            for i in 0..300 {
                let rel = format!("Priv/f{i}.txt");
                write(&state, &rel, format!("p{i}").as_bytes());
                rels.push(rel);
            }
            for i in 0..25 {
                let rel = format!("Keep/k{i}.txt");
                write(&state, &rel, format!("k{i}").as_bytes());
                rels.push(rel);
            }
            index_disk(&state);
            record_remote_state(&state, &rels.iter().map(String::as_str).collect::<Vec<_>>());

            exclude(&state, "Priv");
            let local = state.db.list_local_files().unwrap();
            reconcile_fetched_snapshot(&state, &local, &HashMap::new()).unwrap();

            assert!(
                mass_delete_pause_active(&state).unwrap(),
                "everything in scope vanishing from the snapshot is a mass deletion"
            );
            assert!(pending(&state, "local_delete").is_empty());
        }

        /// Delta Upsert arm: an upsert under an excluded path writes no row and enqueues no
        /// download; the in-scope neighbour is processed normally.
        #[test]
        fn delta_upsert_under_an_excluded_path_changes_nothing() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            write(&state, "Keep/k.txt", b"k");
            index_disk(&state);
            let first = vec![
                file_entry("Priv/a.txt", &hash_of(&state, "Priv/a.txt"), "rev1"),
                file_entry("Keep/k.txt", &hash_of(&state, "Keep/k.txt"), "rev1"),
            ];
            apply_delta_entries(&state, &first, &HashSet::new(), &[]).unwrap();
            let priv_before = remote_hash(&state, "Priv/a.txt");
            assert!(priv_before.is_some());

            exclude(&state, "Priv");
            let changed = vec![
                file_entry("Priv/a.txt", "NEWHASH", "rev2"),
                file_entry("Keep/k.txt", "NEWHASH", "rev2"),
            ];
            apply_delta_entries(&state, &changed, &HashSet::new(), &[]).unwrap();

            assert_eq!(remote_hash(&state, "Priv/a.txt"), priv_before);
            assert_eq!(
                remote_hash(&state, "Keep/k.txt").as_deref(),
                Some("NEWHASH")
            );
            assert_eq!(pending(&state, "download"), vec!["Keep/k.txt".to_string()]);
        }

        /// Delta Remove arm: a remote delete under an excluded path enqueues no `local_delete`
        /// and keeps the row; the in-scope neighbour is handled normally.
        #[test]
        fn delta_remove_under_an_excluded_path_changes_nothing() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            write(&state, "Keep/k.txt", b"k");
            index_disk(&state);
            let first = vec![
                file_entry("Priv/a.txt", &hash_of(&state, "Priv/a.txt"), "rev1"),
                file_entry("Keep/k.txt", &hash_of(&state, "Keep/k.txt"), "rev1"),
            ];
            apply_delta_entries(&state, &first, &HashSet::new(), &[]).unwrap();

            exclude(&state, "Priv");
            let removed = vec![deleted_entry("Priv/a.txt"), deleted_entry("Keep/k.txt")];
            apply_delta_entries(&state, &removed, &HashSet::new(), &[]).unwrap();

            assert_eq!(
                pending(&state, "local_delete"),
                vec!["Keep/k.txt".to_string()]
            );
            assert!(remote_hash(&state, "Priv/a.txt").is_some());
        }

        // ------------------------------- drain (H7) ------------------------------------

        const NO_LOOKUP: fn(&str) -> crate::error::AppResult<Option<RemoteFileMeta>> =
            |_| panic!("the verification lookup must not run");

        fn job_row(state: &AppState, job_type: &str) -> SyncJobRow {
            jobs(state)
                .into_iter()
                .find(|j| j.job_type == job_type)
                .expect("job")
        }

        fn assert_settled_not_run(job: &SyncJobRow) {
            assert_eq!(job.status, "done", "{:?}", (&job.job_type, &job.last_error));
            assert_eq!(job.last_error.as_deref(), Some(SKIPPED_EXCLUDED_REASON));
        }

        /// An upload queued before the exclusion, source since gone. Run, it would cancel
        /// itself and forget the local row; settled, the row stays.
        #[test]
        fn drain_settles_an_excluded_upload_with_a_missing_source() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            scan_local_changes_only(&state).unwrap();
            exclude(&state, "Priv");
            std::fs::remove_file(sync_root(&state).join("Priv/a.txt")).unwrap();

            assert!(process_sync_queue_core(&state, NO_LOOKUP).unwrap());

            assert_settled_not_run(&job_row(&state, "upload"));
            assert!(state.db.get_local_file("Priv/a.txt").unwrap().is_some());
        }

        /// A delete queued before the exclusion, a `.cloudsc` now on disk. Run, it would be
        /// swallowed as a dehydration and finish with a NULL `last_error`.
        #[test]
        fn drain_settles_an_excluded_delete_with_a_cloudsc_on_disk() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            index_disk(&state);
            std::fs::remove_file(sync_root(&state).join("Priv/a.txt")).unwrap();
            scan_local_changes_only(&state).unwrap();
            assert_eq!(pending(&state, "delete"), vec!["Priv/a.txt".to_string()]);
            write(&state, "Priv/a.txt.cloudsc", b"{}");
            exclude(&state, "Priv");

            assert!(process_sync_queue_core(&state, NO_LOOKUP).unwrap());

            assert_settled_not_run(&job_row(&state, "delete"));
        }

        /// A verified `local_delete` (the snapshot's inferred absence) queued before the
        /// exclusion: not executed, the lookup is never asked, the file stays.
        #[test]
        fn drain_settles_an_excluded_verified_local_delete_without_asking_dropbox() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt"]);
            let local = state.db.list_local_files().unwrap();
            reconcile_fetched_snapshot(&state, &local, &HashMap::new()).unwrap();
            let queued = job_row(&state, "local_delete");
            assert!(queued.delta_deferred, "fixture must be a verified delete");
            exclude(&state, "Priv");

            let asked = Cell::new(false);
            assert!(process_sync_queue_core(&state, |_| {
                asked.set(true);
                Ok(None)
            })
            .unwrap());

            assert!(!asked.get());
            assert_settled_not_run(&job_row(&state, "local_delete"));
            assert!(sync_root(&state).join("Priv/a.txt").exists());
        }

        /// A hydrate job for a placeholder that no longer exists. Run, it is an idempotent
        /// no-op ending with a NULL `last_error`.
        #[test]
        fn drain_settles_an_excluded_hydrate_with_a_missing_placeholder() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            exclude(&state, "Priv");
            state
                .db
                .enqueue_job("hydrate_cloudsc", Some("Priv/a.txt.cloudsc"), None)
                .unwrap();

            assert!(process_sync_queue_core(&state, NO_LOOKUP).unwrap());

            assert_settled_not_run(&job_row(&state, "hydrate_cloudsc"));
        }

        /// "Retry failed jobs" brings an excluded failed job back; the drain settles it.
        #[test]
        fn drain_settles_a_retried_excluded_job() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            scan_local_changes_only(&state).unwrap();
            let id = job_row(&state, "upload").id;
            let picked = state.db.pick_next_due_job().unwrap().unwrap();
            assert_eq!(picked.id, id);
            state.db.mark_job_failed(id, 5, Some("boom")).unwrap();
            exclude(&state, "Priv");
            // Source gone, so a (wrongly) executed upload cancels itself locally and never
            // reaches the token; the settled marker is what tells the two outcomes apart.
            std::fs::remove_file(sync_root(&state).join("Priv/a.txt")).unwrap();
            assert_eq!(state.db.requeue_failed_jobs().unwrap(), 1);

            assert!(process_sync_queue_core(&state, NO_LOOKUP).unwrap());

            assert_settled_not_run(&job_row(&state, "upload"));
        }

        /// The control: an in-scope job still runs, and finishes with a NULL `last_error`.
        #[test]
        fn drain_still_runs_an_in_scope_job() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            exclude(&state, "Priv");
            state
                .db
                .enqueue_job("local_delete", None, Some("Keep/gone.txt"))
                .unwrap();

            assert!(process_sync_queue_core(&state, NO_LOOKUP).unwrap());

            let job = job_row(&state, "local_delete");
            assert_eq!(job.status, "done");
            assert_eq!(job.last_error, None);
        }

        /// M1, DRAINED (reviewer finding): renaming a folder above an include is enqueued as a
        /// `move` with a WARN, and the drain used to settle it as "excluded" (Ancestor to
        /// Excluded is neither side Synced), so the rename never reached Dropbox. The move is
        /// run through the real dispatch with the network call replaced by a recorder.
        #[test]
        fn drain_runs_an_ancestor_rename_move_instead_of_settling_it() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Fotos/2024/a.txt", b"a");
            index_disk(&state);
            record_remote_state(&state, &["Fotos/2024/a.txt"]);
            include(&state, "Fotos/2024");
            std::fs::rename(
                sync_root(&state).join("Fotos"),
                sync_root(&state).join("Pics"),
            )
            .unwrap();
            // Through the watcher, as production does: the rename is correlated into a move.
            process_changed_paths(&state, &["Fotos".to_string(), "Pics".to_string()]).unwrap();
            assert_eq!(
                move_jobs(&state),
                vec![("Fotos".to_string(), "Pics".to_string())],
                "{:?}",
                summary(&state)
            );

            let ran = Cell::new(None);
            assert!(process_sync_queue_with(
                &state,
                NO_LOOKUP,
                |from, to| {
                    ran.set(Some((from.to_string(), to.to_string())));
                    Ok(())
                },
                |rel, _| panic!("unexpected upload of {rel}"),
            )
            .unwrap());

            assert_eq!(ran.take(), Some(("Fotos".to_string(), "Pics".to_string())));
            let job = job_row(&state, "move");
            assert_eq!(job.status, "done");
            assert_eq!(job.last_error, None, "performed, not settled as excluded");
        }

        fn job(job_type: &str, source: Option<&str>, target: Option<&str>) -> SyncJobRow {
            SyncJobRow {
                id: 1,
                job_type: job_type.to_string(),
                source_path: source.map(str::to_string),
                target_path: target.map(str::to_string),
                status: "queued".to_string(),
                attempt_count: 0,
                next_retry_at: None,
                updated_at: String::new(),
                last_error: None,
                delete_parent_rev: None,
                delta_deferred: false,
            }
        }

        /// The pure rule. `Priv` is excluded; with include `Fotos/2024`, `Fotos` is an
        /// Ancestor and `Other` is outside the include.
        #[test]
        fn drain_skip_reason_rule() {
            let some = Some(SKIPPED_EXCLUDED_REASON);
            let ex = PrefixFilter::new(&[], &["Priv".to_string()]);
            for ty in [
                "upload",
                "delete",
                "local_delete",
                "download",
                "hydrate_cloudsc",
            ] {
                assert_eq!(
                    drain_skip_reason(&job(ty, Some("Priv/a"), Some("Priv/a")), &ex),
                    some,
                    "{ty}"
                );
                assert_eq!(
                    drain_skip_reason(&job(ty, Some("Keep/a"), Some("Keep/a")), &ex),
                    None,
                    "{ty}"
                );
            }
            // `.cloudsc` is stripped; case and boundary follow the predicate.
            assert_eq!(
                drain_skip_reason(&job("hydrate_cloudsc", Some("priv/a.cloudsc"), None), &ex),
                some
            );
            assert_eq!(
                drain_skip_reason(&job("download", None, Some("Priv2/a")), &ex),
                None
            );
            // The arms read the same field the dispatch does: `download` the target,
            // `upload` and `hydrate_cloudsc` the SOURCE ONLY (an upload whose source is in
            // scope is not skipped because its target is not).
            assert_eq!(
                drain_skip_reason(&job("download", None, Some("Priv/a")), &ex),
                some
            );
            assert_eq!(
                drain_skip_reason(&job("upload", Some("Priv/a"), None), &ex),
                some
            );
            assert_eq!(
                drain_skip_reason(&job("upload", Some("Keep/a"), Some("Priv/a")), &ex),
                None
            );
            assert_eq!(
                drain_skip_reason(&job("upload", None, Some("Priv/a")), &ex),
                None,
                "dispatch fails an upload with no source; it does not read the target"
            );
            assert_eq!(
                drain_skip_reason(&job("hydrate_cloudsc", Some("Keep/a"), Some("Priv/a")), &ex),
                None
            );
            // A job with no path, or an unknown type, is left to fail where it always did.
            assert_eq!(drain_skip_reason(&job("upload", None, None), &ex), None);
            assert_eq!(
                drain_skip_reason(&job("mystery", Some("Priv/a"), None), &ex),
                None
            );

            // move: skipped only when BOTH sides are Excluded.
            let mv = |a: &str, b: &str| drain_skip_reason(&job("move", Some(a), Some(b)), &ex);
            assert_eq!(mv("Priv/a", "Priv/b"), some);
            assert_eq!(mv("Keep/a", "Priv/a"), None);
            assert_eq!(mv("Priv/a", "Keep/a"), None);
            assert_eq!(mv("Keep/a", "Keep/b"), None);
            assert_eq!(
                drain_skip_reason(&job("move", Some("Priv/a"), None), &ex),
                None
            );

            // An Ancestor is not Synced; an include behaves like an exclude for the rest.
            let inc = PrefixFilter::new(&["Fotos/2024".to_string()], &[]);
            assert_eq!(
                drain_skip_reason(&job("delete", None, Some("Fotos")), &inc),
                some
            );
            assert_eq!(
                drain_skip_reason(&job("delete", None, Some("Fotos/2024/a")), &inc),
                None
            );
            assert_eq!(
                drain_skip_reason(&job("upload", Some("Other/a"), None), &inc),
                some
            );
            // M1: a move runs unless BOTH sides are Excluded; an Ancestor counts as in scope.
            let mvi = |a: &str, b: &str| drain_skip_reason(&job("move", Some(a), Some(b)), &inc);
            assert_eq!(mvi("Fotos", "Pics"), None, "Ancestor -> Excluded runs");
            assert_eq!(mvi("Pics", "Fotos"), None, "Excluded -> Ancestor runs");
            assert_eq!(mvi("Fotos", "Imgs"), None, "Ancestor -> Excluded runs");
            assert_eq!(mvi("Other/a", "Pics/a"), some, "both Excluded");
            assert_eq!(mvi("Fotos/2024/a", "Pics/a"), None, "Synced -> Excluded");
            // No lists, nothing is ever skipped.
            let none = PrefixFilter::default();
            assert_eq!(
                drain_skip_reason(&job("delete", None, Some("Priv/a")), &none),
                None
            );
        }

        /// `mark_job_settled` writes the DBSYNC-113 marker and nothing else changes status.
        #[test]
        fn mark_job_settled_writes_done_with_the_reason() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            state
                .db
                .enqueue_job("upload", Some("a"), Some("a"))
                .unwrap();
            let id = jobs(&state)[0].id;
            state.db.mark_job_settled(id, "why").unwrap();
            let row = &jobs(&state)[0];
            assert_eq!(
                (row.status.as_str(), row.last_error.as_deref()),
                ("done", Some("why"))
            );
            assert!(state.db.pick_next_due_job().unwrap().is_none());
        }

        /// A download of an excluded path is an error, not a silent `Ok(())`, and the scope
        /// check touches no token (`ensure_download_in_scope` is the pure part of the entry).
        #[test]
        fn download_scope_check_errors_for_an_excluded_path() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            exclude(&state, "Priv");
            let err = crate::dropbox_transfer::ensure_download_in_scope(&state, "Priv/a.txt")
                .expect_err("excluded");
            assert!(
                err.to_string().contains("excluded by selective sync"),
                "{err}"
            );
            crate::dropbox_transfer::ensure_download_in_scope(&state, "Keep/a.txt")
                .expect("in scope");
        }

        // ===========================================================================
        // Slice 3 (#214): applying an exclusion to the local copy, moves across the
        // boundary, and the protected folder delete.
        // ===========================================================================

        use super::super::{scan_local_half as scan_local_half_raw, SPLIT_PROTECTED_DELETE_REASON};

        /// `scan_local_half` drains the PROCESS-WIDE deferred-paths set, so any test that runs it
        /// can steal the paths another one just remembered. Every test here takes the shared guard
        /// for the call (the test that owns the set holds the guard itself and calls the raw one).
        fn scan_local_half(state: &AppState) -> crate::error::AppResult<usize> {
            let _serial = crate::fs_watcher::pending_test_guard();
            scan_local_half_raw(state)
        }
        use crate::cloudsc_ops::{apply_exclusions, ExclusionReport};

        fn apply(state: &AppState) -> ExclusionReport {
            apply_exclusions(state).expect("apply_exclusions")
        }

        fn on_disk(state: &AppState, rel: &str) -> bool {
            std::fs::symlink_metadata(sync_root(state).join(rel)).is_ok()
        }

        fn local_paths(state: &AppState) -> Vec<String> {
            let mut v: Vec<String> = state
                .db
                .list_local_files()
                .unwrap()
                .into_iter()
                .map(|r| r.relative_path)
                .collect();
            v.sort();
            v
        }

        /// Every job that is not `done`, as `(type, target)`, sorted: what is still to run.
        fn active(state: &AppState) -> Vec<(String, String)> {
            let mut v: Vec<(String, String)> = jobs(state)
                .into_iter()
                .filter(|j| j.status != "done")
                .map(|j| (j.job_type, j.target_path.unwrap_or_default()))
                .collect();
            v.sort();
            v
        }

        fn t(job_type: &str, target: &str) -> (String, String) {
            (job_type.to_string(), target.to_string())
        }

        /// Completes the queued move the way a successful `move_v2` does: the production index
        /// rewrite, then the job done (no network).
        fn complete_move(state: &AppState, from: &str, to: &str) {
            crate::dropbox_transfer::apply_confirmed_move(state, from, to).unwrap();
            settle(state);
        }

        // ------------------------------- apply pass ------------------------------------

        /// A: excluding a folder that is already local removes its synced copy (files,
        /// subfolders, the folder), forgets it in every index, and never reaches Dropbox: no
        /// delete job from the next scan or from a watcher batch over the removed paths.
        #[test]
        fn apply_removes_the_synced_copy_and_leaves_no_remote_delete() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            write(&state, "Priv/sub/b.txt", b"b");
            write(&state, "Keep/k.txt", b"k");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt", "Priv/sub/b.txt", "Keep/k.txt"]);
            assert_eq!(known_folders(&state), vec!["Keep", "Priv", "Priv/sub"]);

            exclude(&state, "Priv");
            let report = apply(&state);

            assert!(
                !on_disk(&state, "Priv"),
                "the whole excluded folder is gone"
            );
            assert!(on_disk(&state, "Keep/k.txt"));
            assert!(
                report.kept.is_empty() && report.errors.is_empty(),
                "{report:?}"
            );
            let mut removed = report.removed.clone();
            removed.sort();
            assert_eq!(
                removed,
                vec!["Priv/", "Priv/a.txt", "Priv/sub/", "Priv/sub/b.txt"]
            );
            assert_eq!(local_paths(&state), vec!["Keep/k.txt"]);
            assert_eq!(known_folders(&state), vec!["Keep"]);
            assert!(remote_hash(&state, "Priv/a.txt").is_none());
            assert!(remote_hash(&state, "Priv/sub/b.txt").is_none());
            assert!(
                remote_hash(&state, "Keep/k.txt").is_some(),
                "in-scope rows untouched"
            );

            scan_local_changes_only(&state).unwrap();
            process_changed_paths(
                &state,
                &[
                    "Priv".to_string(),
                    "Priv/a.txt".to_string(),
                    "Priv/sub".to_string(),
                    "Priv/sub/b.txt".to_string(),
                ],
            )
            .unwrap();
            assert!(active(&state).is_empty(), "{:?}", summary(&state));
        }

        /// Un-excluding right after the removal enqueues nothing: no index row survived that
        /// could read as a deletion (a stale `known_folders` row would be a RECURSIVE remote
        /// delete of the folder; a stale file row a delete of the file).
        #[test]
        fn un_excluding_after_the_removal_enqueues_nothing() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            write(&state, "Priv/sub/b.txt", b"b");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt", "Priv/sub/b.txt"]);
            exclude(&state, "Priv");
            apply(&state);

            exclude(&state, "");
            scan_local_changes_only(&state).unwrap();
            process_changed_paths(&state, &["Priv".to_string(), "Priv/a.txt".to_string()]).unwrap();
            assert!(active(&state).is_empty(), "{:?}", summary(&state));
            assert!(apply(&state).is_empty(), "an inactive filter does nothing");
        }

        /// DBSYNC-114 C3 (reviewer probe `probe_stale_ancestor_row_after_unclude`). Folders get
        /// their `known_folders` row while the filter is off. Including a subfolder turns their
        /// parent into an Ancestor; the user then deletes the parent (everything outside the
        /// include is already gone from disk, the include's content with it) and later removes
        /// the include. The parent is Synced again and its stale row, missing on disk, used to
        /// become a RECURSIVE remote `delete_v2` of `Fotos`, taking `Fotos/Other` with it.
        #[test]
        fn a_stale_ancestor_folder_row_cannot_become_a_recursive_delete_after_the_unincluding() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Fotos/2024/a.txt", b"a");
            write(&state, "Fotos/Other/b.txt", b"b");
            index_disk(&state);
            record_remote_state(&state, &["Fotos/2024/a.txt", "Fotos/Other/b.txt"]);
            assert!(known_folders(&state).contains(&"Fotos".to_string()));

            include(&state, "Fotos/2024");
            scan_local_half(&state).unwrap();
            assert!(
                !known_folders(&state)
                    .iter()
                    .any(|f| f == "Fotos" || f == "Fotos/Other"),
                "the apply pass forgets every non-Synced folder, Ancestor included: {:?}",
                known_folders(&state)
            );
            assert!(!on_disk(&state, "Fotos/Other"));

            std::fs::remove_dir_all(sync_root(&state).join("Fotos")).unwrap();
            scan_local_half(&state).unwrap();
            settle(&state);

            include(&state, "");
            scan_local_half(&state).unwrap();
            let deletes = pending(&state, "delete");
            assert!(
                !deletes.iter().any(|d| d == "Fotos" || d == "Fotos/Other"),
                "a recursive delete of the folder (and its excluded sibling): {:?}",
                summary(&state)
            );
        }

        /// A file with edits Dropbox does not have is kept (content intact, directory too) and
        /// logged at WARN. It is forgotten by both indexes, so it is a stranger afterwards.
        #[test]
        fn apply_keeps_an_unsynced_file_and_makes_it_a_stranger() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"synced");
            write(&state, "Priv/b.txt", b"synced too");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt", "Priv/b.txt"]);
            write(&state, "Priv/a.txt", b"edited, never uploaded");

            exclude(&state, "Priv");
            let mut report = ExclusionReport::default();
            let logs = captured_tracing_output(|| report = apply(&state));

            assert_eq!(report.kept, vec!["Priv/a.txt"]);
            assert_eq!(
                std::fs::read(sync_root(&state).join("Priv/a.txt")).unwrap(),
                b"edited, never uploaded"
            );
            assert!(
                !on_disk(&state, "Priv/b.txt"),
                "the synced sibling is removed"
            );
            assert!(
                on_disk(&state, "Priv"),
                "a directory holding a kept file stays"
            );
            assert!(
                logs.contains("WARN") && logs.contains("Priv/a.txt"),
                "{logs}"
            );
            assert!(
                local_paths(&state).is_empty(),
                "the kept file's row is dropped"
            );
            assert!(remote_hash(&state, "Priv/a.txt").is_none());

            // Un-exclude: the scan meets it as a brand-new file and enqueues its upload. At
            // drain time the guard finds the different version Dropbox holds and resolves the
            // collision (DBSYNC-114 C1, round 3): the local bytes become a conflicted copy, the
            // original path is released to Dropbox's version, Dropbox is untouched, no failure.
            exclude(&state, "");
            scan_local_changes_only(&state).unwrap();
            assert_eq!(pending(&state, "upload"), vec!["Priv/a.txt".to_string()]);
            assert!(pending(&state, "delete").is_empty());
            let dbx = Dropbox::new();
            dbx.holds_foreign("Priv/a.txt");
            drain(&state, &dbx);
            assert!(
                dbx.sent.borrow().is_empty(),
                "nothing was sent over Dropbox"
            );
            assert_eq!(dbx.rev("Priv/a.txt").as_deref(), Some(FOREIGN_REV));
            let copies = conflicted_copies(&state, "Priv");
            assert_eq!(copies.len(), 1, "{copies:?}");
            assert_eq!(
                std::fs::read(sync_root(&state).join(&copies[0])).unwrap(),
                b"edited, never uploaded"
            );
            assert!(jobs(&state).iter().all(|j| j.status != "failed"));
        }

        const FOREIGN_REV: &str = "FOREIGN-REV";
        const FOREIGN_HASH: &str = "FOREIGN-HASH";

        /// Dropbox behind the drain's two network halves (the remote lookup and the send), so
        /// the REAL `upload_local_file_with` -- vanished-file branch, guard, conflicted-copy
        /// resolution, identical skip, landing, the I5 follow-up -- runs against a world a test
        /// controls. `send` stores the bytes it was handed under a fresh `OURS-n` rev (an
        /// overwrite, like the real upload), and `files` is what Dropbox holds.
        struct Dropbox {
            /// Keyed by the FOLDED path, like real Dropbox (case-insensitive); the value keeps
            /// the spelling the file was stored under.
            files: RefCell<HashMap<String, (String, RemoteFileMeta)>>,
            sent: RefCell<Vec<String>>,
            rev_seq: Cell<u32>,
        }

        impl Dropbox {
            fn new() -> Self {
                Dropbox {
                    files: RefCell::new(HashMap::new()),
                    sent: RefCell::new(Vec::new()),
                    rev_seq: Cell::new(0),
                }
            }

            fn put(&self, rel: &str, hash: &str, rev: &str) {
                let meta = RemoteFileMeta {
                    content_hash: hash.to_string(),
                    rev: rev.to_string(),
                    modified_ts: 0,
                    id: None,
                };
                let mut files = self.files.borrow_mut();
                // An overwrite keeps the spelling the file already has, like Dropbox.
                let display = files
                    .get(&crate::path_util::fold(rel))
                    .map_or_else(|| rel.to_string(), |(d, _)| d.clone());
                files.insert(crate::path_util::fold(rel), (display, meta));
            }

            /// What Dropbox holds at `rel` (any spelling).
            fn lookup(&self, rel: &str) -> Option<RemoteFileMeta> {
                self.files
                    .borrow()
                    .get(&crate::path_util::fold(rel))
                    .map(|(_, m)| m.clone())
            }

            fn remove(&self, rel: &str) {
                self.files.borrow_mut().remove(&crate::path_util::fold(rel));
            }

            /// Someone else's file at `rel`, which this client has never seen.
            fn holds_foreign(&self, rel: &str) {
                self.put(rel, FOREIGN_HASH, FOREIGN_REV);
            }

            /// What the sweep records for `rel`: the real reconcile of Dropbox's current row.
            fn sweep(&self, state: &AppState, rel: &str) {
                let meta = self.lookup(rel).unwrap();
                crate::remote_index::reconcile_remote_present(state, rel, &meta).unwrap();
            }

            fn rev(&self, rel: &str) -> Option<String> {
                self.lookup(rel).map(|m| m.rev)
            }

            fn hash(&self, rel: &str) -> Option<String> {
                self.lookup(rel).map(|m| m.content_hash)
            }

            fn paths(&self) -> Vec<String> {
                let mut v: Vec<String> = self
                    .files
                    .borrow()
                    .values()
                    .map(|(d, _)| d.clone())
                    .collect();
                v.sort();
                v
            }

            fn send(&self, rel: &str, hash: String) -> crate::models::UploadCommitResponse {
                self.rev_seq.set(self.rev_seq.get() + 1);
                let rev = format!("OURS-{}", self.rev_seq.get());
                self.put(rel, &hash, &rev);
                self.sent.borrow_mut().push(rel.to_string());
                crate::models::UploadCommitResponse {
                    id: None,
                    content_hash: Some(hash),
                    rev: Some(rev),
                    server_modified: None,
                }
            }
        }

        /// Runs ONE due job through the real drain. `mid_flight(rel)` runs while an upload is
        /// "on the wire": after the bytes were read for the send and before Dropbox has them,
        /// which is when the user (or the watcher) can still act on the file.
        fn drain_with(state: &AppState, dbx: &Dropbox, mid_flight: &dyn Fn(&str)) -> bool {
            assert!(
                pending(state, "delete").is_empty(),
                "a delete job is queued; run it with `apply_deletes` (the drain would use the network)"
            );
            process_sync_queue_with(
                state,
                NO_LOOKUP,
                |from, to| panic!("unexpected move {from} -> {to}"),
                |rel, _job_id| {
                    crate::dropbox_transfer::upload_local_file_with(
                        state,
                        rel,
                        |p| Ok(dbx.lookup(p)),
                        |_file, _len, dropbox_path| {
                            let key = crate::path_util::key_from_dropbox(dropbox_path);
                            let hash = hash_of(state, &key);
                            mid_flight(&key);
                            Ok(Some(dbx.send(&key, hash)))
                        },
                    )
                },
            )
            .unwrap()
        }

        fn drain(state: &AppState, dbx: &Dropbox) -> bool {
            drain_with(state, dbx, &|_| {})
        }

        /// Drains every due job.
        fn drain_all(state: &AppState, dbx: &Dropbox) {
            while drain(state, dbx) {}
        }

        /// Runs the queued remote deletions against the fake Dropbox with `delete_v2`'s
        /// semantics: a `parent_rev` that no longer matches leaves the file alone, no rev
        /// deletes the path, and a path takes everything beneath it with it. Returns what was
        /// asked, `(target, parent_rev)`.
        fn apply_deletes(state: &AppState, dbx: &Dropbox) -> Vec<(String, Option<String>)> {
            let mut asked = Vec::new();
            for j in jobs(state) {
                if j.job_type != "delete" || j.status == "done" {
                    continue;
                }
                let target = j.target_path.clone().unwrap();
                asked.push((target.clone(), j.delete_parent_rev.clone()));
                {
                    match &j.delete_parent_rev {
                        Some(rev) => {
                            if dbx.lookup(&target).is_some_and(|m| &m.rev == rev) {
                                dbx.remove(&target);
                            }
                        }
                        None => {
                            dbx.remove(&target);
                            let under = crate::path_util::fold(&format!("{target}/"));
                            dbx.files.borrow_mut().retain(|k, _| !k.starts_with(&under));
                        }
                    }
                }
                state.db.mark_job_completed(j.id).unwrap();
            }
            asked
        }

        /// I2 as the fake Dropbox sees it: the foreign file survived whatever was asked, and
        /// nothing asked carried its rev or targeted it (or a folder above it).
        fn assert_foreign_untouched(
            dbx: &Dropbox,
            foreign: &str,
            asked: &[(String, Option<String>)],
        ) {
            assert_eq!(dbx.rev(foreign).as_deref(), Some(FOREIGN_REV), "{asked:?}");
            for (target, rev) in asked {
                assert_ne!(rev.as_deref(), Some(FOREIGN_REV), "{asked:?}");
                assert!(
                    foreign != target && !foreign.starts_with(&format!("{target}/")),
                    "a delete targets the foreign file or a folder above it: {asked:?}"
                );
            }
        }

        /// Keys of the conflicted copies directly inside `dir` (a root-relative folder; `""`
        /// is the root).
        fn conflicted_copies(state: &AppState, dir: &str) -> Vec<String> {
            let abs = sync_root(state).join(dir);
            let mut v: Vec<String> = std::fs::read_dir(abs)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().contains("(conflicted copy"))
                .map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    if dir.is_empty() {
                        name
                    } else {
                        format!("{dir}/{name}")
                    }
                })
                .collect();
            v.sort();
            v
        }

        /// I1 + I3 + I4: a new local file that collides with a file Dropbox holds and this
        /// client never saw. Resolved in ONE drain: Dropbox untouched, the local bytes kept as
        /// a conflicted copy, the original path untracked and free for Dropbox's version, the
        /// job `done` (no failure, so no tray Error), a conflict row for the Flyout, nothing
        /// armed on the original path. The copy is then picked up like any new file.
        #[test]
        fn a_new_file_colliding_with_unseen_dropbox_content_becomes_a_conflicted_copy() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Docs/a.txt", b"my local bytes");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            dbx.holds_foreign("Docs/a.txt");

            assert!(drain(&state, &dbx));

            assert!(dbx.sent.borrow().is_empty(), "I1: nothing was overwritten");
            assert_eq!(dbx.rev("Docs/a.txt").as_deref(), Some(FOREIGN_REV));
            assert_eq!(dbx.hash("Docs/a.txt").as_deref(), Some(FOREIGN_HASH));
            // I3: the bytes survive, under the conflicted-copy name, and the original is released.
            let copies = conflicted_copies(&state, "Docs");
            assert_eq!(copies.len(), 1, "{copies:?}");
            assert_eq!(
                std::fs::read(sync_root(&state).join(&copies[0])).unwrap(),
                b"my local bytes"
            );
            assert!(!on_disk(&state, "Docs/a.txt"));
            // I4: nothing armed or tracked at the original path, the job is done.
            assert!(state.db.get_local_file("Docs/a.txt").unwrap().is_none());
            assert!(!state.db.is_upload_unconfirmed("Docs/a.txt").unwrap());
            assert!(
                state.db.get_remote_file("Docs/a.txt").unwrap().is_none(),
                "Dropbox's version is not recorded under any row of ours"
            );
            let upload = job_row(&state, "upload");
            assert_eq!(upload.status, "done", "{:?}", upload.last_error);
            assert!(
                jobs(&state).iter().all(|j| j.status != "failed"),
                "no failed job, so no tray Error"
            );
            // The conflict is recorded the way a download conflict is.
            let conflicts = state.db.list_recent_conflicts(10).unwrap();
            assert_eq!(conflicts.len(), 1);
            assert_eq!(conflicts[0].local_path, "Docs/a.txt");
            assert_eq!(
                conflicts[0].conflicted_copy_path.as_deref(),
                Some(copies[0].as_str())
            );
            assert!(!conflicts[0].remote_deleted);

            // The copy is an ordinary new file: the scan picks it up and it uploads.
            scan_local_changes_only(&state).unwrap();
            assert_eq!(pending(&state, "upload"), vec![copies[0].clone()]);
            drain_all(&state, &dbx);
            assert_eq!(dbx.sent.borrow().clone(), vec![copies[0].clone()]);
            assert_eq!(dbx.hash(&copies[0]).unwrap(), hash_of(&state, &copies[0]));
            assert_eq!(dbx.rev("Docs/a.txt").as_deref(), Some(FOREIGN_REV));
            assert!(!state.db.is_upload_unconfirmed(&copies[0]).unwrap());
        }

        /// The production upload body against the fake Dropbox, outside the queue (so a test
        /// controls each attempt). `lose_response`: Dropbox stores the bytes, the answer never
        /// arrives.
        fn upload_once(
            state: &AppState,
            dbx: &Dropbox,
            rel: &str,
            lose_response: bool,
        ) -> crate::error::AppResult<()> {
            crate::dropbox_transfer::upload_local_file_with(
                state,
                rel,
                |p| Ok(dbx.lookup(p)),
                |_file, _len, dropbox_path| {
                    let key = crate::path_util::key_from_dropbox(dropbox_path);
                    let hash = hash_of(state, &key);
                    let answer = dbx.send(&key, hash);
                    if lose_response {
                        Err(crate::error::AppError::Network("response lost".into()))
                    } else {
                        Ok(Some(answer))
                    }
                },
            )
        }

        fn conflict_id(state: &AppState) -> i64 {
            state.db.list_recent_conflicts(1).unwrap()[0].id
        }

        /// A collision at `Docs/a.txt` that the drain resolved, then swept: Dropbox's version
        /// is recorded, a `.cloudsc` sidecar is planted for it (what a macOS sweep does), the
        /// local bytes sit in a conflicted copy. Returns `(state, dbx, copy_rel)`.
        fn resolved_collision(tmp: &std::path::Path) -> (AppState, Dropbox, String) {
            let state = build_state(tmp);
            write(&state, "Docs/a.txt", b"my local bytes");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            dbx.holds_foreign("Docs/a.txt");
            assert!(drain(&state, &dbx));
            dbx.sweep(&state, "Docs/a.txt");
            write(&state, "Docs/a.txt.cloudsc", b"{}");
            let copies = conflicted_copies(&state, "Docs");
            assert_eq!(copies.len(), 1);
            (state, dbx, copies[0].clone())
        }

        /// M2. Keep Local on an upload-collision conflict means "my version wins", on purpose:
        /// the promoted file replaces Dropbox's version (the user saw both and chose), the
        /// planted sidecar of the replaced version is gone, no second conflict is made, and a
        /// copy that had already reached Dropbox is removed from it.
        #[test]
        fn keep_local_on_an_upload_collision_replaces_the_dropbox_version() {
            for copy_uploaded in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let (state, dbx, copy) = resolved_collision(tmp.path());
                if copy_uploaded {
                    scan_local_changes_only(&state).unwrap();
                    drain_all(&state, &dbx);
                    assert_eq!(dbx.sent.borrow().clone(), vec![copy.clone()]);
                }
                let ctx = format!("copy_uploaded={copy_uploaded}");

                resolve_conflict_internal(&state, conflict_id(&state), ConflictAction::KeepLocal)
                    .unwrap();

                let root = sync_root(&state);
                assert_eq!(
                    std::fs::read(root.join("Docs/a.txt")).unwrap(),
                    b"my local bytes",
                    "{ctx}"
                );
                assert!(!root.join("Docs/a.txt.cloudsc").exists(), "{ctx}");
                assert!(!on_disk(&state, &copy), "{ctx}");
                assert_eq!(
                    state.db.get_local_file("Docs/a.txt").unwrap().unwrap().hash,
                    hash_of(&state, "Docs/a.txt"),
                    "{ctx}"
                );
                let before_sent = dbx.sent.borrow().len();
                apply_deletes(&state, &dbx);
                drain_all(&state, &dbx);

                assert_eq!(
                    dbx.sent.borrow()[before_sent..].to_vec(),
                    vec!["Docs/a.txt".to_string()],
                    "{ctx}: the upload replaced Dropbox's version on purpose"
                );
                assert_eq!(
                    dbx.hash("Docs/a.txt").unwrap(),
                    hash_of(&state, "Docs/a.txt"),
                    "{ctx}"
                );
                assert!(dbx.rev("Docs/a.txt").unwrap().starts_with("OURS"), "{ctx}");
                assert!(
                    conflicted_copies(&state, "Docs").is_empty(),
                    "{ctx}: no second conflicted copy"
                );
                assert!(
                    state.db.list_recent_conflicts(10).unwrap().is_empty(),
                    "{ctx}: no new conflict row"
                );
                assert_eq!(dbx.paths(), vec!["Docs/a.txt".to_string()], "{ctx}");
                assert!(jobs(&state).iter().all(|j| j.status == "done"), "{ctx}");
                assert!(
                    !state.db.is_upload_unconfirmed("Docs/a.txt").unwrap(),
                    "{ctx}"
                );
            }
        }

        /// I1. Keep Local when the conflicted copy is gone (the user deleted or moved it and
        /// made a NEW file at the primary path): nothing was promoted, so the guard stays
        /// armed and the upload meets Dropbox's version as a collision, not an overwrite.
        #[test]
        fn keep_local_without_a_copy_leaves_the_collision_guard_armed() {
            let tmp = tempfile::tempdir().unwrap();
            let (state, dbx, copy) = resolved_collision(tmp.path());
            std::fs::remove_file(sync_root(&state).join(&copy)).unwrap();
            state.db.remove_local_file(&copy).unwrap();
            write(&state, "Docs/a.txt", b"brand new bytes");

            resolve_conflict_internal(&state, conflict_id(&state), ConflictAction::KeepLocal)
                .unwrap();
            assert!(
                state.db.get_local_file("Docs/a.txt").unwrap().is_none(),
                "no row was written for bytes nobody reviewed"
            );
            drain_all(&state, &dbx);

            assert!(dbx.sent.borrow().is_empty(), "{:?}", dbx.sent.borrow());
            assert_eq!(dbx.rev("Docs/a.txt").as_deref(), Some(FOREIGN_REV));
            assert_eq!(conflicted_copies(&state, "Docs").len(), 1);
        }

        /// M2. Use Remote on the same conflict: the local copy is discarded, Dropbox's
        /// version and its placeholder are untouched, nothing is sent.
        #[test]
        fn use_remote_on_an_upload_collision_keeps_the_dropbox_version() {
            let tmp = tempfile::tempdir().unwrap();
            let (state, dbx, copy) = resolved_collision(tmp.path());

            resolve_conflict_internal(&state, conflict_id(&state), ConflictAction::UseRemote)
                .unwrap();
            drain_all(&state, &dbx);

            assert!(!on_disk(&state, &copy));
            assert!(sync_root(&state).join("Docs/a.txt.cloudsc").exists());
            assert!(dbx.sent.borrow().is_empty());
            assert!(pending(&state, "delete").is_empty());
            assert_eq!(dbx.rev("Docs/a.txt").as_deref(), Some(FOREIGN_REV));
            assert!(state.db.list_recent_conflicts(10).unwrap().is_empty());
        }

        /// M2. Keep Both: the copy uploads as an ordinary new file, Dropbox's version stays.
        #[test]
        fn keep_both_on_an_upload_collision_uploads_the_copy_only() {
            let tmp = tempfile::tempdir().unwrap();
            let (state, dbx, copy) = resolved_collision(tmp.path());

            resolve_conflict_internal(&state, conflict_id(&state), ConflictAction::KeepBoth)
                .unwrap();
            drain_all(&state, &dbx);

            assert_eq!(dbx.sent.borrow().clone(), vec![copy.clone()]);
            assert_eq!(dbx.hash(&copy).unwrap(), hash_of(&state, &copy));
            assert_eq!(dbx.rev("Docs/a.txt").as_deref(), Some(FOREIGN_REV));
            assert!(on_disk(&state, &copy));
            assert!(state.db.list_recent_conflicts(10).unwrap().is_empty());
        }

        /// M3. The colliding file is MOVED aside, not copied and unlinked: same inode (so a
        /// writer that still holds the file open writes into the conflicted copy, and a byte
        /// written just before the resolution is not lost).
        #[cfg(unix)]
        #[test]
        fn the_colliding_file_is_renamed_so_an_open_writer_still_reaches_the_copy() {
            use std::io::Write;
            use std::os::unix::fs::MetadataExt;
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Docs/a.txt", b"my local bytes");
            let mut handle = std::fs::OpenOptions::new()
                .append(true)
                .open(sync_root(&state).join("Docs/a.txt"))
                .unwrap();
            let inode = std::fs::metadata(sync_root(&state).join("Docs/a.txt"))
                .unwrap()
                .ino();
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            dbx.holds_foreign("Docs/a.txt");

            drain(&state, &dbx);

            let copies = conflicted_copies(&state, "Docs");
            assert_eq!(copies.len(), 1);
            let copy_abs = sync_root(&state).join(&copies[0]);
            assert_eq!(std::fs::metadata(&copy_abs).unwrap().ino(), inode);
            handle.write_all(b" +late").unwrap();
            handle.flush().unwrap();
            assert_eq!(std::fs::read(&copy_abs).unwrap(), b"my local bytes +late");
        }

        /// m2. The first upload landed but its answer was lost; the user edits before the retry.
        /// Dropbox then holds OUR earlier bytes, not a stranger's file: the edit replaces them
        /// instead of becoming a conflicted copy.
        #[test]
        fn an_edit_after_a_lost_upload_response_replaces_our_own_bytes() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "n.txt", b"version one");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            assert!(upload_once(&state, &dbx, "n.txt", true).is_err());
            // The attempts ran out (a `failed` job is not active, so the edit below is an
            // ordinary plain change, not the concurrent-update conflict of a pending job).
            let job = job_row(&state, "upload");
            state
                .db
                .mark_job_failed(job.id, 5, Some("response lost"))
                .unwrap();
            assert_eq!(dbx.hash("n.txt").unwrap(), hash_of(&state, "n.txt"));
            assert!(state.db.is_upload_unconfirmed("n.txt").unwrap());
            write(&state, "n.txt", b"version two, edited");
            scan_local_changes_only(&state).unwrap();

            upload_once(&state, &dbx, "n.txt", false).unwrap();

            assert!(conflicted_copies(&state, "").is_empty());
            assert!(state.db.list_recent_conflicts(10).unwrap().is_empty());
            assert_eq!(dbx.hash("n.txt").unwrap(), hash_of(&state, "n.txt"));
            assert_eq!(dbx.sent.borrow().len(), 2);
            assert!(!state.db.is_upload_unconfirmed("n.txt").unwrap());
        }

        /// m2, the other side: a stranger's file that is NOT what this client sent is still a
        /// collision after a lost response.
        #[test]
        fn a_foreign_file_after_a_lost_upload_response_is_still_a_collision() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "n.txt", b"version one");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            assert!(upload_once(&state, &dbx, "n.txt", true).is_err());
            // The attempts ran out (a `failed` job is not active, so the edit below is an
            // ordinary plain change, not the concurrent-update conflict of a pending job).
            let job = job_row(&state, "upload");
            state
                .db
                .mark_job_failed(job.id, 5, Some("response lost"))
                .unwrap();
            dbx.holds_foreign("n.txt");
            write(&state, "n.txt", b"version two, edited");
            scan_local_changes_only(&state).unwrap();

            upload_once(&state, &dbx, "n.txt", false).unwrap();

            assert_eq!(conflicted_copies(&state, "").len(), 1);
            assert_eq!(dbx.rev("n.txt").as_deref(), Some(FOREIGN_REV));
        }

        /// m3. The restart sequence: a new file's upload failed for good, its folder was
        /// deleted, and the startup cleanup completes the failed job. The deletion pass then
        /// releases the file's stale marker; the folder pass of the SAME pass must still see
        /// it and send no recursive delete (it would take someone else's `D/f` with it).
        #[test]
        fn a_marker_released_in_the_pass_still_protects_the_folder_delete() {
            for watcher in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let state = build_state(tmp.path());
                write(&state, "D/f.txt", b"never uploaded");
                write(&state, "Other/keep.txt", b"keep");
                write(&state, "Other/keep2.txt", b"keep");
                write(&state, "Other/keep3.txt", b"keep");
                scan_local_changes_only(&state).unwrap();
                assert!(state.db.is_upload_unconfirmed("D/f.txt").unwrap());
                let job = jobs(&state)
                    .into_iter()
                    .find(|j| j.target_path.as_deref() == Some("D/f.txt"))
                    .unwrap();
                state.db.mark_job_failed(job.id, 5, Some("boom")).unwrap();
                std::fs::remove_dir_all(sync_root(&state).join("D")).unwrap();
                assert_eq!(
                    super::super::cleanup_stale_upload_state(&state).unwrap(),
                    1,
                    "the startup cleanup completes the failed job"
                );

                if watcher {
                    process_changed_paths(&state, &["D/f.txt".to_string(), "D".to_string()])
                        .unwrap();
                } else {
                    scan_local_changes_only(&state).unwrap();
                }

                let ctx = format!("watcher={watcher}");
                assert!(
                    !state.db.is_upload_unconfirmed("D/f.txt").unwrap(),
                    "{ctx}: the file pass released the stale marker"
                );
                let deletes: Vec<_> = pending(&state, "delete")
                    .into_iter()
                    .filter(|t| t == "D" || t.starts_with("D/"))
                    .collect();
                assert!(deletes.is_empty(), "{ctx}: {deletes:?}");
            }
        }

        /// W1. A plain `load` does not read the first-upload markers (it runs per drained job
        /// and per download); only the deletion-pass constructor snapshots them, and its
        /// lookup is boundary-safe.
        #[test]
        fn only_the_deletion_pass_filter_snapshots_the_markers() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            state.db.mark_upload_unconfirmed("D/sub/f.txt").unwrap();

            let plain = PrefixFilter::load(&state.db).unwrap();
            assert!(!plain.unconfirmed_beneath("D"));
            assert!(!plain.unconfirmed_beneath("D/sub/f.txt"));

            let pass = PrefixFilter::load_for_deletion_pass(&state.db).unwrap();
            for hit in ["D", "D/sub", "D/sub/f.txt"] {
                assert!(pass.unconfirmed_beneath(hit), "{hit}");
            }
            for miss in ["D/su", "D/sub/f", "D-other", "E"] {
                assert!(!pass.unconfirmed_beneath(miss), "{miss}");
            }
        }

        /// m4. A rename whose destination collides with a different Dropbox file: the debt of
        /// the source deletion is settled with an accurate warning, no error is logged and no
        /// "renamed to ... Dropbox holds both names" advisory is left to describe the foreign
        /// file as the user's rename. The source is still not deleted.
        #[test]
        fn a_rename_destination_collision_settles_the_owed_deletion_quietly() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "new.txt", b"the renamed bytes");
            state
                .db
                .upsert_remote_file("old.txt", "OLDHASH", "rev1", 0, None)
                .unwrap();
            state
                .db
                .enqueue_upload_then_delete("new.txt", "old.txt", Some("rev1"))
                .unwrap();
            let dbx = Dropbox::new();
            dbx.holds_foreign("new.txt");
            dbx.sweep(&state, "new.txt");

            let mut ran = false;
            let logs = captured_tracing_output(|| ran = drain(&state, &dbx));

            assert!(ran);
            assert!(!logs.contains("ERROR"), "{logs}");
            assert!(logs.contains("collided"), "{logs}");
            assert!(pending(&state, "delete").is_empty());
            assert_eq!(state.db.list_recent_conflicts(10).unwrap().len(), 1);
            assert_eq!(state.db.unsettled_source_deletion().unwrap(), None);
            assert!(dbx.sent.borrow().is_empty());
        }

        /// m5. Dropbox is case-insensitive: a new local `A.txt` meets Dropbox's different
        /// `a.txt` and is a collision, not a silent overwrite.
        #[test]
        fn a_case_variant_of_a_different_dropbox_file_is_a_collision() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "A.txt", b"mine");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            dbx.holds_foreign("a.txt");

            drain(&state, &dbx);

            assert!(dbx.sent.borrow().is_empty());
            assert_eq!(dbx.rev("A.txt").as_deref(), Some(FOREIGN_REV));
            assert_eq!(conflicted_copies(&state, "").len(), 1);
            assert_eq!(state.db.list_recent_conflicts(10).unwrap().len(), 1);
        }

        /// m5. Identical bytes under a case variant: nothing is sent and the file is not
        /// indexed twice (no second remote row under the local spelling).
        #[test]
        fn identical_bytes_under_a_case_variant_do_not_make_a_second_remote_row() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "A.txt", b"same bytes");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            dbx.put("a.txt", &hash_of(&state, "A.txt"), "R1");
            dbx.sweep(&state, "a.txt");

            drain(&state, &dbx);

            assert!(dbx.sent.borrow().is_empty());
            let rows: Vec<String> = state
                .db
                .list_remote_files_under("")
                .unwrap()
                .into_iter()
                .map(|r| r.relative_path)
                .collect();
            assert_eq!(rows, vec!["a.txt".to_string()]);
            assert!(!state.db.is_upload_unconfirmed("A.txt").unwrap());
            assert!(conflicted_copies(&state, "").is_empty());
        }

        /// m5. The same, with the PARENT folder spelled differently (`Docs/a.txt` locally,
        /// `docs/a.txt` on Dropbox): still one remote row.
        #[test]
        fn identical_bytes_under_a_case_variant_parent_do_not_make_a_second_remote_row() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Docs/a.txt", b"same bytes");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            dbx.put("docs/a.txt", &hash_of(&state, "Docs/a.txt"), "R1");
            dbx.sweep(&state, "docs/a.txt");

            drain(&state, &dbx);

            assert!(dbx.sent.borrow().is_empty());
            let rows: Vec<String> = state
                .db
                .list_remote_files_under("")
                .unwrap()
                .into_iter()
                .map(|r| r.relative_path)
                .collect();
            assert_eq!(rows, vec!["docs/a.txt".to_string()]);
            assert!(!state.db.is_upload_unconfirmed("Docs/a.txt").unwrap());
        }

        /// The copy goes through the same guard: if Dropbox holds something different under the
        /// copy's name too, it is conflicted again (a new name) and nothing is overwritten or lost.
        #[test]
        fn a_conflicted_copy_that_collides_again_is_conflicted_again() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "a.txt", b"mine");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            dbx.holds_foreign("a.txt");
            drain(&state, &dbx);
            let first = conflicted_copies(&state, "");
            assert_eq!(first.len(), 1);
            dbx.holds_foreign(&first[0]);

            scan_local_changes_only(&state).unwrap();
            drain(&state, &dbx);

            let second = conflicted_copies(&state, "");
            assert_eq!(
                second.len(),
                1,
                "the first copy was itself renamed: {second:?}"
            );
            assert_ne!(first, second);
            assert_eq!(
                std::fs::read(sync_root(&state).join(&second[0])).unwrap(),
                b"mine"
            );
            assert!(dbx.sent.borrow().is_empty());
            assert_eq!(dbx.rev("a.txt").as_deref(), Some(FOREIGN_REV));
            assert_eq!(dbx.rev(&first[0]).as_deref(), Some(FOREIGN_REV));
            scan_local_changes_only(&state).unwrap();
            drain_all(&state, &dbx);
            assert_eq!(dbx.sent.borrow().clone(), vec![second[0].clone()]);
        }

        /// DBSYNC-114 C1 (reviewer reproduction `rv_unexclude_stranger_has_local_row_before_
        /// upload`), the second source: a file CREATED inside the excluded zone while it was
        /// excluded (decision E; the apply pass had not seen it yet) and found by the scan
        /// after the un-exclude. It collides with a Dropbox version the client never saw.
        #[test]
        fn a_file_created_while_excluded_is_kept_as_a_conflicted_copy_after_the_unexclude() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            exclude(&state, "Priv");
            mkdir(&state, "Priv");
            write(&state, "Priv/new.txt", b"made while excluded");
            exclude(&state, "");
            scan_local_changes_only(&state).unwrap();
            assert_eq!(pending(&state, "upload"), vec!["Priv/new.txt".to_string()]);
            let dbx = Dropbox::new();
            dbx.holds_foreign("Priv/new.txt");

            drain(&state, &dbx);

            assert!(dbx.sent.borrow().is_empty());
            assert_eq!(dbx.rev("Priv/new.txt").as_deref(), Some(FOREIGN_REV));
            let copies = conflicted_copies(&state, "Priv");
            assert_eq!(copies.len(), 1);
            assert_eq!(
                std::fs::read(sync_root(&state).join(&copies[0])).unwrap(),
                b"made while excluded"
            );
            assert!(jobs(&state).iter().all(|j| j.status != "failed"));
        }

        /// The guard's scope. A brand-new file still uploads when Dropbox has nothing at the
        /// name, and is not re-sent when Dropbox already holds exactly its bytes (no copy
        /// either); both record Dropbox's row and disarm the guard.
        #[test]
        fn the_guard_lets_a_new_file_through_when_dropbox_has_nothing_or_the_same_bytes() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "n.txt", b"brand new");
            write(&state, "same.txt", b"already there");
            scan_local_changes_only(&state).unwrap();
            assert!(crate::dropbox_transfer::upload_guard_applies(&state, "n.txt").unwrap());
            let dbx = Dropbox::new();
            dbx.put("same.txt", &hash_of(&state, "same.txt"), "THEIRS-1");

            drain_all(&state, &dbx);

            assert_eq!(dbx.sent.borrow().clone(), vec!["n.txt".to_string()]);
            assert_eq!(dbx.rev("same.txt").as_deref(), Some("THEIRS-1"));
            assert!(conflicted_copies(&state, "").is_empty());
            for p in ["n.txt", "same.txt"] {
                assert!(!state.db.is_upload_unconfirmed(p).unwrap(), "{p}");
                assert!(state.db.get_remote_file(p).unwrap().is_some(), "{p}");
            }
            assert_eq!(
                state.db.get_remote_file("n.txt").unwrap().unwrap().rev,
                "OURS-1",
                "the rev Dropbox returned is the one recorded"
            );
            assert!(jobs(&state).iter().all(|j| j.status == "done"));
        }

        /// Minor: a failure to disarm the marker after the bytes landed must not leave the
        /// path guarded forever. The landing and the disarming are one transaction (so the
        /// failed attempt records nothing), the job retries, and the retry passes the guard
        /// because Dropbox now holds exactly the local bytes: no second upload, no conflicted copy.
        #[test]
        fn a_failed_marker_clear_after_a_landed_upload_does_not_guard_the_path_forever() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "a.txt", b"mine");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            let conn = rusqlite::Connection::open(tmp.path().join("db").join("app.db")).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER inject_clear_failure BEFORE DELETE ON unconfirmed_uploads \
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();

            drain(&state, &dbx);

            assert_eq!(dbx.sent.borrow().clone(), vec!["a.txt".to_string()]);
            assert!(
                state.db.is_upload_unconfirmed("a.txt").unwrap(),
                "the injected failure left the marker"
            );
            assert!(
                state.db.get_remote_file("a.txt").unwrap().is_none(),
                "one transaction: nothing was recorded either"
            );
            assert_eq!(job_row(&state, "upload").status, "retry_wait");

            conn.execute_batch(
                "DROP TRIGGER inject_clear_failure; \
                 UPDATE sync_jobs SET next_retry_at = '2000-01-01T00:00:00+00:00';",
            )
            .unwrap();
            drain(&state, &dbx);

            assert_eq!(
                dbx.sent.borrow().len(),
                1,
                "the retry must not upload the same bytes again"
            );
            assert!(
                conflicted_copies(&state, "").is_empty(),
                "and must not conflict with its own upload"
            );
            assert!(!state.db.is_upload_unconfirmed("a.txt").unwrap());
            assert_eq!(
                state.db.get_remote_file("a.txt").unwrap().unwrap().rev,
                "OURS-1"
            );
            assert_eq!(job_row(&state, "upload").status, "done");
            // And an ordinary edit afterwards is not guarded.
            write(&state, "a.txt", b"mine, edited");
            scan_local_changes_only(&state).unwrap();
            assert!(!crate::dropbox_transfer::upload_guard_applies(&state, "a.txt").unwrap());
        }

        /// K1 (round 2, redone for round 3): a remote edit arriving while the new file's
        /// upload has not landed would be downloaded over bytes Dropbox never had. The
        /// download's conflict guard keeps them as a conflicted copy, and the queued upload
        /// then has nothing to overwrite with.
        #[test]
        fn a_remote_edit_before_the_upload_lands_never_overwrites_the_new_file() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "a.txt", b"local, never uploaded");
            scan_local_changes_only(&state).unwrap();
            assert!(state.db.is_upload_unconfirmed("a.txt").unwrap());
            let meta = |h: &str, r: &str| RemoteFileMeta {
                content_hash: h.into(),
                rev: r.into(),
                modified_ts: 0,
                id: None,
            };
            // The sweep sees Dropbox's file, then an edit of it.
            crate::remote_index::reconcile_remote_present(&state, "a.txt", &meta("R1", "rev1"))
                .unwrap();
            let n =
                crate::remote_index::reconcile_remote_present(&state, "a.txt", &meta("R2", "rev2"))
                    .unwrap();
            assert_eq!(n, 1, "the remote edit enqueues a download");

            let copied = land_download(&state, "a.txt", b"the collaborator's edit");
            assert!(copied, "the never-uploaded bytes must be preserved first");
            let copies = conflicted_copies(&state, "");
            assert_eq!(copies.len(), 1);
            assert_eq!(
                std::fs::read(sync_root(&state).join(&copies[0])).unwrap(),
                b"local, never uploaded"
            );
            assert!(!state.db.list_recent_conflicts(10).unwrap().is_empty());

            // The upload job queued for a.txt now finds Dropbox holding the downloaded bytes.
            let dbx = Dropbox::new();
            dbx.put("a.txt", &hash_of(&state, "a.txt"), "rev2");
            scan_local_changes_only(&state).unwrap();
            assert!(pending(&state, "upload").contains(&copies[0]));
            for j in jobs(&state).iter().filter(|j| j.job_type == "download") {
                state.db.mark_job_completed(j.id).unwrap();
            }
            drain_all(&state, &dbx);
            assert_eq!(dbx.sent.borrow().clone(), vec![copies[0].clone()]);
            assert_eq!(dbx.rev("a.txt").as_deref(), Some("rev2"));
        }

        /// CRIT-1 world: a synced `Dir/b.txt`, and a new `Dir/a.txt` whose upload has not
        /// landed while Dropbox holds someone else's `Dir/a.txt` (the sweep has recorded it).
        /// Then `rm -rf Dir`. `failed_upload`: the upload had already failed (awaiting Retry).
        fn crit1_world(state: &AppState, failed_upload: bool) -> Dropbox {
            write(state, "Dir/b.txt", b"synced");
            index_disk(state);
            record_remote_state(state, &["Dir/b.txt"]);
            write(state, "Dir/a.txt", b"local, never uploaded");
            scan_local_changes_only(state).unwrap();
            let dbx = Dropbox::new();
            dbx.put("Dir/b.txt", &hash_of(state, "Dir/b.txt"), "rev1");
            dbx.holds_foreign("Dir/a.txt");
            dbx.sweep(state, "Dir/a.txt");
            if failed_upload {
                let job = jobs(state)
                    .into_iter()
                    .find(|j| j.job_type == "upload")
                    .unwrap();
                state.db.mark_job_failed(job.id, 1, Some("boom")).unwrap();
            }
            std::fs::remove_dir_all(sync_root(state).join("Dir")).unwrap();
            dbx
        }

        /// After the deletion events: Dropbox's own file is untouched, the synced sibling is
        /// deleted one by one against ITS rev, and the never-landed file's upload job, when it
        /// runs (after "Retry failed jobs" if it had failed), settles without a delete.
        fn assert_crit1_outcome(state: &AppState, dbx: &Dropbox, ctx: &str) {
            let asked = apply_deletes(state, dbx);
            assert_foreign_untouched(dbx, "Dir/a.txt", &asked);
            assert_eq!(
                asked,
                vec![("Dir/b.txt".to_string(), Some("rev1".to_string()))],
                "{ctx}: only the synced file is deleted, one by one"
            );
            assert!(dbx.rev("Dir/b.txt").is_none(), "{ctx}");
            state.db.requeue_failed_jobs().unwrap();
            drain_all(state, dbx);
            assert_foreign_untouched(dbx, "Dir/a.txt", &[]);
            assert!(
                pending(state, "delete").is_empty(),
                "{ctx}: {:?}",
                summary(state)
            );
            assert!(
                state.db.get_local_file("Dir/a.txt").unwrap().is_none(),
                "{ctx}"
            );
            assert!(
                !state.db.is_upload_unconfirmed("Dir/a.txt").unwrap(),
                "{ctx}"
            );
            assert!(dbx.sent.borrow().is_empty(), "{ctx}");
        }

        /// CRIT-1: a watcher `rm -rf Dir` reports the children before the parent. The first
        /// visit of `Dir/a.txt` used to untrack it (clearing the marker) before `Dir` computed
        /// whether anything beneath it was unconfirmed, and `Dir` then re-walked a stale
        /// `known` snapshot: a recursive `delete Dir` AND a direct `delete Dir/a.txt` carrying
        /// Dropbox's rev. Children first, parent first, two batches, the full scan, and with the
        /// upload already failed.
        #[test]
        fn rm_rf_of_a_folder_with_a_never_landed_file_never_deletes_foreign_content() {
            for (shape, failed_upload) in [
                ("children first", false),
                ("parent first", false),
                ("two batches", false),
                ("scan", false),
                ("children first, upload failed", true),
                ("two batches, upload failed", true),
                ("scan, upload failed", true),
            ] {
                let tmp = tempfile::tempdir().unwrap();
                let state = build_state(tmp.path());
                let dbx = crit1_world(&state, failed_upload);
                let s = |v: &[&str]| v.iter().map(|p| p.to_string()).collect::<Vec<_>>();
                if shape.starts_with("children first") {
                    process_changed_paths(&state, &s(&["Dir/a.txt", "Dir/b.txt", "Dir"])).unwrap();
                } else if shape == "parent first" {
                    process_changed_paths(&state, &s(&["Dir", "Dir/a.txt", "Dir/b.txt"])).unwrap();
                } else if shape.starts_with("two batches") {
                    process_changed_paths(&state, &s(&["Dir/a.txt"])).unwrap();
                    process_changed_paths(&state, &s(&["Dir"])).unwrap();
                } else {
                    scan_local_changes_only(&state).unwrap();
                }
                assert_crit1_outcome(&state, &dbx, shape);
            }
        }

        /// CRIT-2: the excluded-zone fallback untracks a vanished file that cannot be paired
        /// into a move, which used to clear its marker before the folder pass looked at it:
        /// the same recursive `delete Dir`.
        #[test]
        fn a_never_landed_file_moved_into_the_excluded_zone_does_not_make_the_folder_delete_recursive(
        ) {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Dir/b.txt", b"synced");
            write(&state, "X/keep.txt", b"k");
            index_disk(&state);
            record_remote_state(&state, &["Dir/b.txt", "X/keep.txt"]);
            write(&state, "Dir/a.txt", b"local, never uploaded");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            dbx.put("Dir/b.txt", &hash_of(&state, "Dir/b.txt"), "rev1");
            dbx.put("X/keep.txt", &hash_of(&state, "X/keep.txt"), "rev1");
            dbx.holds_foreign("Dir/a.txt");
            dbx.sweep(&state, "Dir/a.txt");
            exclude(&state, "X");
            apply(&state);
            mkdir(&state, "X");
            std::fs::rename(
                sync_root(&state).join("Dir/a.txt"),
                sync_root(&state).join("X/a.txt"),
            )
            .unwrap();
            std::fs::remove_dir_all(sync_root(&state).join("Dir")).unwrap();

            scan_local_changes_only(&state).unwrap();

            let asked = apply_deletes(&state, &dbx);
            assert_foreign_untouched(&dbx, "Dir/a.txt", &asked);
            assert!(
                !asked.iter().any(|(t, _)| t == "X" || t.starts_with("X/")),
                "{asked:?}"
            );
            assert_eq!(
                std::fs::read(sync_root(&state).join("X/a.txt")).unwrap(),
                b"local, never uploaded",
                "the moved bytes stay where the user put them"
            );
        }

        /// I5, MAJOR: the user deletes a new file while its upload is IN FLIGHT. The bytes land
        /// anyway, so Dropbox must end without the file: the deletion is held until the
        /// upload's own landing (the handler does not untrack a path whose upload may still
        /// land) and then propagated against the rev Dropbox returned for OUR bytes.
        #[test]
        fn deleting_a_new_file_while_its_upload_is_in_flight_ends_with_it_gone_from_dropbox() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "n.txt", b"new");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();

            drain_with(&state, &dbx, &|rel| {
                std::fs::remove_file(sync_root(&state).join(rel)).unwrap();
                process_changed_paths(&state, &[rel.to_string()]).unwrap();
                assert!(
                    pending(&state, "delete").is_empty(),
                    "held: the bytes may still land: {:?}",
                    summary(&state)
                );
                assert!(state.db.get_local_file(rel).unwrap().is_some());
                assert!(state.db.is_upload_unconfirmed(rel).unwrap());
            });

            assert_eq!(dbx.rev("n.txt").as_deref(), Some("OURS-1"), "it landed");
            let asked = apply_deletes(&state, &dbx);
            assert_eq!(
                asked,
                vec![("n.txt".to_string(), Some("OURS-1".to_string()))],
                "deleted against our own rev"
            );
            assert!(
                dbx.paths().is_empty(),
                "Dropbox matches the user: {:?}",
                dbx.paths()
            );
            assert!(state.db.get_local_file("n.txt").unwrap().is_none());
            assert!(!state.db.is_upload_unconfirmed("n.txt").unwrap());
        }

        /// I5, MAJOR, rename flavour: `n.txt` is renamed to `m.txt` while its upload is in
        /// flight. Dropbox must end with `m.txt` only.
        #[test]
        fn renaming_a_new_file_while_its_upload_is_in_flight_ends_with_only_the_new_name() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "n.txt", b"new");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();

            drain_with(&state, &dbx, &|rel| {
                std::fs::rename(sync_root(&state).join(rel), sync_root(&state).join("m.txt"))
                    .unwrap();
                process_changed_paths(&state, &[rel.to_string(), "m.txt".to_string()]).unwrap();
            });
            assert_eq!(
                dbx.paths(),
                vec!["n.txt".to_string()],
                "the old name landed"
            );
            let asked = apply_deletes(&state, &dbx);
            assert_eq!(
                asked,
                vec![("n.txt".to_string(), Some("OURS-1".to_string()))]
            );
            drain_all(&state, &dbx);

            assert_eq!(dbx.paths(), vec!["m.txt".to_string()]);
            assert_eq!(dbx.hash("m.txt").unwrap(), hash_of(&state, "m.txt"));
            assert!(state.db.get_local_file("n.txt").unwrap().is_none());
        }

        /// I5 + I2, the queued (not started) case, scan and watcher: the file is deleted or
        /// renamed before its upload ran. Nothing was sent, so nothing is deleted on Dropbox --
        /// least of all someone else's file at the name -- and the upload job settles the row.
        #[test]
        fn deleting_or_renaming_a_new_file_before_its_upload_runs_deletes_nothing_on_dropbox() {
            for foreign in [false, true] {
                for rename in [false, true] {
                    for watcher in [false, true] {
                        let ctx = format!("foreign={foreign} rename={rename} watcher={watcher}");
                        let tmp = tempfile::tempdir().unwrap();
                        let state = build_state(tmp.path());
                        write(&state, "a.txt", b"made and removed");
                        scan_local_changes_only(&state).unwrap();
                        let dbx = Dropbox::new();
                        if foreign {
                            dbx.holds_foreign("a.txt");
                            dbx.sweep(&state, "a.txt");
                        }
                        let root = sync_root(&state);
                        if rename {
                            std::fs::rename(root.join("a.txt"), root.join("b.txt")).unwrap();
                        } else {
                            std::fs::remove_file(root.join("a.txt")).unwrap();
                        }
                        let changed: Vec<String> = if rename {
                            vec!["a.txt".into(), "b.txt".into()]
                        } else {
                            vec!["a.txt".into()]
                        };
                        if watcher {
                            process_changed_paths(&state, &changed).unwrap();
                        } else {
                            scan_local_changes_only(&state).unwrap();
                        }
                        assert!(
                            pending(&state, "delete").is_empty(),
                            "{ctx}: {:?}",
                            summary(&state)
                        );
                        assert!(pending(&state, "move").is_empty(), "{ctx}");

                        drain_all(&state, &dbx);

                        assert!(pending(&state, "delete").is_empty(), "{ctx}");
                        let asked = apply_deletes(&state, &dbx);
                        assert!(asked.is_empty(), "{ctx}: {asked:?}");
                        let expected: Vec<String> = match (foreign, rename) {
                            (true, true) => vec!["a.txt".into(), "b.txt".into()],
                            (true, false) => vec!["a.txt".into()],
                            (false, true) => vec!["b.txt".into()],
                            (false, false) => vec![],
                        };
                        assert_eq!(dbx.paths(), expected, "{ctx}");
                        if foreign {
                            assert_foreign_untouched(&dbx, "a.txt", &asked);
                        }
                        assert!(state.db.get_local_file("a.txt").unwrap().is_none(), "{ctx}");
                        assert!(!state.db.is_upload_unconfirmed("a.txt").unwrap(), "{ctx}");
                        assert!(
                            jobs(&state).iter().all(|j| j.status == "done"),
                            "{ctx}: {:?}",
                            summary(&state)
                        );
                    }
                }
            }
        }

        /// I2 + I5, the lost-response branch: the file is gone before the job sent anything and
        /// Dropbox holds bytes IDENTICAL to the row's. That state is the same whether an earlier
        /// attempt of this job landed (its answer lost) or another device put the same bytes
        /// there, so the job never deletes: it untracks, and the file stays on Dropbox (a
        /// resurrection as a placeholder in the first case, the other device's file untouched in
        /// the second).
        #[test]
        fn a_deleted_new_file_never_deletes_identical_bytes_on_dropbox() {
            for landed_ours in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let state = build_state(tmp.path());
                write(&state, "n.txt", b"new");
                scan_local_changes_only(&state).unwrap();
                let dbx = Dropbox::new();
                // Not ours: another device's identical file (nothing was sent); or ours, whose
                // response was lost. Both look the same from here.
                let rev = if landed_ours {
                    "OURS-LOST"
                } else {
                    FOREIGN_REV
                };
                dbx.put("n.txt", &hash_of(&state, "n.txt"), rev);
                std::fs::remove_file(sync_root(&state).join("n.txt")).unwrap();
                process_changed_paths(&state, &["n.txt".to_string()]).unwrap();
                assert!(pending(&state, "delete").is_empty());

                assert!(
                    drain(&state, &dbx),
                    "the upload job meets the vanished file"
                );

                assert!(
                    pending(&state, "delete").is_empty(),
                    "landed_ours={landed_ours}"
                );
                let asked = apply_deletes(&state, &dbx);
                assert!(asked.is_empty(), "landed_ours={landed_ours}: {asked:?}");
                assert_eq!(dbx.rev("n.txt").as_deref(), Some(rev));
                assert!(dbx.sent.borrow().is_empty());
                assert!(state.db.get_local_file("n.txt").unwrap().is_none());
                assert!(!state.db.is_upload_unconfirmed("n.txt").unwrap());
                assert!(jobs(&state).iter().all(|j| j.status == "done"));
            }
        }

        /// CRIT-1, second part: a path visited twice in one pass. The handler re-reads the
        /// row; once the path is untracked there is nothing left to delete.
        #[test]
        fn a_second_visit_of_an_already_untracked_path_enqueues_nothing() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "a.txt", b"synced");
            write(&state, "b.txt", b"synced");
            index_disk(&state);
            record_remote_state(&state, &["a.txt", "b.txt"]);
            std::fs::remove_file(sync_root(&state).join("a.txt")).unwrap();
            std::fs::remove_file(sync_root(&state).join("b.txt")).unwrap();
            let filter = PrefixFilter::load(&state.db).unwrap();
            let root = sync_root(&state);

            let first =
                super::super::process_local_file_deletion(&state, &filter, &root, "a.txt").unwrap();
            let second =
                super::super::process_local_file_deletion(&state, &filter, &root, "a.txt").unwrap();
            assert_eq!((first, second), (1, 0));
            assert_eq!(pending(&state, "delete"), vec!["a.txt".to_string()]);

            // Untracked by something else (the excluded-zone fallback does exactly this).
            state.db.remove_local_file("b.txt").unwrap();
            let again =
                super::super::process_local_file_deletion(&state, &filter, &root, "b.txt").unwrap();
            assert_eq!(again, 0);
            assert_eq!(pending(&state, "delete"), vec!["a.txt".to_string()]);
        }

        /// A recursive folder delete queued before an exclusion is decomposed into per-file
        /// deletes from the remote rows (`split_protected_folder_delete`). A row whose path is a
        /// never-landed local file may be someone else's version: no delete for it.
        #[test]
        fn a_split_folder_delete_skips_a_never_landed_file() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Docs/b.txt", b"synced");
            index_disk(&state);
            record_remote_state(&state, &["Docs/b.txt"]);
            write(&state, "Docs/a.txt", b"local, never uploaded");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            dbx.holds_foreign("Docs/a.txt");
            dbx.sweep(&state, "Docs/a.txt");
            for j in jobs(&state) {
                state.db.mark_job_completed(j.id).unwrap();
            }
            state.db.enqueue_delete_job("Docs", None).unwrap();
            exclude(&state, "Docs/Archive");

            assert!(process_sync_queue_core(&state, NO_LOOKUP).unwrap());

            assert_eq!(
                pending(&state, "delete"),
                vec!["Docs/b.txt".to_string()],
                "{:?}",
                summary(&state)
            );
        }

        /// The ordinary case still deletes: a file the client has uploaded (marker cleared by
        /// the landed upload) is propagated as before, against the rev Dropbox returned.
        #[test]
        fn deleting_a_confirmed_file_still_propagates() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "c.txt", b"synced");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            drain_all(&state, &dbx);
            std::fs::remove_file(sync_root(&state).join("c.txt")).unwrap();
            scan_local_changes_only(&state).unwrap();
            let asked = apply_deletes(&state, &dbx);
            assert_eq!(
                asked,
                vec![("c.txt".to_string(), Some("OURS-1".to_string()))]
            );
            assert!(dbx.paths().is_empty());
        }

        /// Stands in for the network half of a download (the bytes arrive on disk), then runs
        /// the real conflict guard and the real local-row write.
        fn land_download(state: &AppState, rel: &str, remote_bytes: &[u8]) -> bool {
            let root = sync_root(state);
            let target = root.join(rel);
            let copied =
                crate::dropbox_transfer::preserve_local_before_download(state, &root, rel, &target)
                    .unwrap();
            std::fs::write(&target, remote_bytes).unwrap();
            crate::dropbox_transfer::record_downloaded_file(state, rel, &target).unwrap();
            copied
        }

        /// M-a: a download landing over a marked path clears the marker, so the next EDIT
        /// uploads normally instead of being guarded against Dropbox's old bytes forever.
        #[test]
        fn a_download_landing_over_a_marked_path_disarms_the_guard() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "e.txt", b"v1");
            scan_local_changes_only(&state).unwrap();
            assert!(state.db.is_upload_unconfirmed("e.txt").unwrap());
            // Dropbox holds a different version (the sweep recorded it), which is downloaded.
            apply_delta_entries(
                &state,
                &[file_entry("e.txt", "REMOTE", "rev2")],
                &HashSet::new(),
                &[],
            )
            .unwrap();
            assert!(
                state.db.is_upload_unconfirmed("e.txt").unwrap(),
                "still guarded"
            );
            land_download(&state, "e.txt", b"remote v1");
            assert!(!state.db.is_upload_unconfirmed("e.txt").unwrap());

            write(&state, "e.txt", b"my edit");
            scan_local_changes_only(&state).unwrap();
            assert!(pending(&state, "upload").contains(&"e.txt".to_string()));
            assert!(
                !crate::dropbox_transfer::upload_guard_applies(&state, "e.txt").unwrap(),
                "an edit to a synced file is not guarded"
            );
        }

        /// M-a: a confirmed move retires the old name's marker (and the marker is not carried
        /// to the new name), file and folder.
        #[test]
        fn a_confirmed_move_retires_the_marker() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "old.txt", b"x");
            write(&state, "D/in.txt", b"y");
            scan_local_changes_only(&state).unwrap();
            assert!(state.db.is_upload_unconfirmed("old.txt").unwrap());
            assert!(state.db.is_upload_unconfirmed("D/in.txt").unwrap());
            crate::dropbox_transfer::apply_confirmed_move(&state, "old.txt", "new.txt").unwrap();
            crate::dropbox_transfer::apply_confirmed_move(&state, "D", "E").unwrap();
            for p in ["old.txt", "new.txt", "D/in.txt", "E/in.txt"] {
                assert!(!state.db.is_upload_unconfirmed(p).unwrap(), "{p}");
            }
            assert!(!state.db.has_unconfirmed_upload_under("D").unwrap());
        }

        /// M-a: when the sweep finds Dropbox holding exactly the bytes of the local row, the
        /// first upload is effectively confirmed; a DIFFERENT remote version keeps the guard.
        #[test]
        fn a_remote_row_equal_to_the_local_row_disarms_the_guard_and_a_different_one_does_not() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "s.txt", b"same");
            write(&state, "d.txt", b"different");
            scan_local_changes_only(&state).unwrap();
            let meta = |h: String| RemoteFileMeta {
                content_hash: h,
                rev: "r".into(),
                modified_ts: 0,
                id: None,
            };
            crate::remote_index::reconcile_remote_present(
                &state,
                "s.txt",
                &meta(hash_of(&state, "s.txt")),
            )
            .unwrap();
            crate::remote_index::reconcile_remote_present(&state, "d.txt", &meta("other".into()))
                .unwrap();
            assert!(!state.db.is_upload_unconfirmed("s.txt").unwrap());
            assert!(state.db.is_upload_unconfirmed("d.txt").unwrap());
        }

        /// After a collision nothing special remains: the collaborator deletes their file, the
        /// sweep learns of it, and the user makes a new file at the name -- an ordinary new
        /// file again.
        #[test]
        fn after_a_collision_the_original_name_is_an_ordinary_name_again() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "a.txt", b"local, never uploaded");
            scan_local_changes_only(&state).unwrap();
            let dbx = Dropbox::new();
            dbx.holds_foreign("a.txt");
            drain(&state, &dbx);
            dbx.remove("a.txt");
            crate::remote_index::reconcile_remote_absent(&state, "a.txt").unwrap();
            assert!(pending(&state, "local_delete").is_empty());

            write(&state, "a.txt", b"second try");
            scan_local_changes_only(&state).unwrap();
            drain_all(&state, &dbx);
            assert_eq!(dbx.hash("a.txt").unwrap(), hash_of(&state, "a.txt"));
        }

        /// M-c: exclude -> un-exclude -> exclude of the SAME path must clean the remote rows
        /// the sweep wrote while it was un-excluded.
        #[test]
        fn exclude_unexclude_reexclude_cleans_the_remote_rows_again() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"synced");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt"]);
            exclude(&state, "Priv");
            apply(&state);
            assert!(
                remote_hash(&state, "Priv/a.txt").is_none(),
                "first exclusion cleans"
            );

            exclude(&state, "");
            apply(&state);
            // The sweep, un-excluded, records Dropbox's file again.
            apply_delta_entries(
                &state,
                &[file_entry("Priv/a.txt", "H", "rev9")],
                &HashSet::new(),
                &[],
            )
            .unwrap();
            assert!(remote_hash(&state, "Priv/a.txt").is_some());

            exclude(&state, "Priv");
            apply(&state);
            assert!(
                remote_hash(&state, "Priv/a.txt").is_none(),
                "the second exclusion must clean again"
            );
        }

        /// Minor (TOCTOU): the file is verified against Dropbox, then the user saves into it
        /// before the unlink. The hook writes in exactly that window.
        #[test]
        fn apply_keeps_a_file_that_changed_between_the_hash_check_and_the_unlink() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"synced");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt"]);
            exclude(&state, "Priv");

            let mut report = ExclusionReport::default();
            let mut kept = HashSet::new();
            let abs = sync_root(&state).join("Priv/a.txt");
            crate::cloudsc_ops::remove_excluded_file_with(
                &state,
                &sync_root(&state),
                "Priv/a.txt",
                &abs,
                &mut report,
                &mut kept,
                || std::fs::write(&abs, b"saved a moment too late for the hash").unwrap(),
            );

            assert_eq!(report.kept, vec!["Priv/a.txt"], "{report:?}");
            assert!(report.removed.is_empty());
            assert_eq!(
                std::fs::read(&abs).unwrap(),
                b"saved a moment too late for the hash"
            );
            assert!(local_paths(&state).is_empty(), "kept means untracked");
        }

        /// Minor: a file the pass cannot read to verify is KEPT, and kept means untracked. A
        /// row left behind turns the file's later disappearance into a remote delete once the
        /// path is synced again.
        #[cfg(unix)]
        #[test]
        fn apply_untracks_a_file_it_could_not_read() {
            use std::os::unix::fs::PermissionsExt;
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"synced");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt"]);
            let abs = sync_root(&state).join("Priv/a.txt");
            std::fs::set_permissions(&abs, std::fs::Permissions::from_mode(0o000)).unwrap();
            exclude(&state, "Priv");

            let report = apply(&state);
            std::fs::set_permissions(&abs, std::fs::Permissions::from_mode(0o644)).unwrap();

            assert_eq!(report.kept, vec!["Priv/a.txt"], "{report:?}");
            assert!(!report.errors.is_empty());
            assert!(abs.exists());
            assert!(
                local_paths(&state).is_empty(),
                "the unreadable file's row must be dropped: {:?}",
                local_paths(&state)
            );
        }

        /// Minor: the row is keyed byte-exactly but the disk is not. A file renamed to another
        /// case (APFS keeps one file) is walked under the new name; its row under the old name
        /// must still go with it.
        #[cfg(target_os = "macos")]
        #[test]
        fn apply_drops_the_case_variant_row_of_a_kept_file() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/Case.txt", b"synced");
            index_disk(&state);
            record_remote_state(&state, &["Priv/Case.txt"]);
            let root = sync_root(&state);
            std::fs::rename(root.join("Priv/Case.txt"), root.join("Priv/case.txt")).unwrap();
            write(&state, "Priv/case.txt", b"edited, never uploaded");
            exclude(&state, "Priv");

            let report = apply(&state);

            assert_eq!(report.kept, vec!["Priv/case.txt"], "{report:?}");
            assert!(
                local_paths(&state).is_empty(),
                "a row under another case survived: {:?}",
                local_paths(&state)
            );
        }

        /// Minor: a file that stays kept is found by every scan; it is reported once, not on
        /// every tick. A file that stops being kept and is kept again is reported again.
        #[test]
        fn a_kept_file_is_logged_once_not_every_tick() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"synced");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt"]);
            write(&state, "Priv/a.txt", b"edited");
            exclude(&state, "Priv");

            let count = |logs: &str| logs.matches("kept an excluded file on disk").count();
            let first = captured_tracing_output(|| {
                apply(&state);
            });
            let second = captured_tracing_output(|| {
                let again = apply(&state);
                assert_eq!(again.kept, vec!["Priv/a.txt"], "still reported as kept");
            });
            assert_eq!(count(&first), 1, "{first}");
            assert_eq!(count(&second), 0, "{second}");

            // Gone, then back: a new condition, reported again.
            std::fs::remove_file(sync_root(&state).join("Priv/a.txt")).unwrap();
            apply(&state);
            write(&state, "Priv/a.txt", b"back");
            let third = captured_tracing_output(|| {
                apply(&state);
            });
            assert_eq!(count(&third), 1, "{third}");
        }

        /// Minor (per-tick cost): the full remote listing is done once per filter, so a filter
        /// that CHANGES must clean again.
        #[test]
        fn a_changed_filter_drops_the_remote_rows_of_the_newly_excluded_path() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "A/a.txt", b"a");
            write(&state, "B/b.txt", b"b");
            index_disk(&state);
            record_remote_state(&state, &["A/a.txt", "B/b.txt"]);

            exclude(&state, "A");
            apply(&state);
            assert!(remote_hash(&state, "A/a.txt").is_none());
            assert!(remote_hash(&state, "B/b.txt").is_some());

            exclude(&state, "A,B");
            apply(&state);
            assert!(
                remote_hash(&state, "B/b.txt").is_none(),
                "the second filter was never cleaned"
            );
        }

        /// A file the index never knew (created or dropped in after the exclusion) is kept.
        #[test]
        fn apply_keeps_an_untracked_file() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            exclude(&state, "Priv");
            write(&state, "Priv/new.txt", b"never synced from here");

            let report = apply(&state);
            assert_eq!(report.kept, vec!["Priv/new.txt"]);
            assert!(report.removed.is_empty());
            assert!(on_disk(&state, "Priv/new.txt"));
            assert!(active(&state).is_empty());
        }

        /// A job that names the path (here an upload racing the exclusion) defers its removal
        /// for the pass: nothing is unlinked or untracked, the path is reported busy. The file
        /// is byte-identical to the synced copy, so only the job protects it.
        #[test]
        fn apply_respects_an_active_job() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"v1");
            write(&state, "Priv/other.txt", b"o");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt", "Priv/other.txt"]);
            write(&state, "Priv/a.txt", b"v2");
            scan_local_changes_only(&state).unwrap();
            assert_eq!(pending(&state, "upload"), vec!["Priv/a.txt".to_string()]);
            write(&state, "Priv/a.txt", b"v1"); // back to the remote bytes: fully synced

            exclude(&state, "Priv");
            let report = apply(&state);

            assert_eq!(report.busy, vec!["Priv/a.txt"]);
            assert!(on_disk(&state, "Priv/a.txt"));
            assert!(state.db.get_local_file("Priv/a.txt").unwrap().is_some());
            assert!(
                !on_disk(&state, "Priv/other.txt"),
                "the idle sibling is removed"
            );
            assert!(
                on_disk(&state, "Priv"),
                "its directory stays while it is busy"
            );
        }

        /// Inactive filters (none, or entries that parse to nothing) touch nothing.
        #[test]
        fn apply_with_an_inactive_filter_does_nothing() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt"]);
            for csv in ["", " / ", "/,,"] {
                exclude(&state, csv);
                include(&state, csv);
                assert!(apply(&state).is_empty(), "csv {csv:?}");
                assert!(on_disk(&state, "Priv/a.txt"));
            }
        }

        /// Excluded `.cloudsc` placeholders (file and folder) are removed; others stay.
        #[test]
        fn apply_removes_excluded_cloudsc_placeholders() {
            use crate::cloudsc::write_cloudsc_placeholder_file;
            use crate::models::CloudscMeta;
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            let ph = |rel: &str, tag: &str| {
                write_cloudsc_placeholder_file(
                    &sync_root(&state).join(format!("{rel}.cloudsc")),
                    &CloudscMeta {
                        version: 1,
                        tag: tag.to_string(),
                        remote_path_display: format!("/{rel}"),
                    },
                )
                .unwrap();
            };
            ph("Priv/x.txt", "file");
            ph("Priv/Deep", "folder");
            ph("Keep/y.txt", "file");
            exclude(&state, "Priv");

            let report = apply(&state);
            assert!(!on_disk(&state, "Priv"), "{report:?}");
            assert!(on_disk(&state, "Keep/y.txt.cloudsc"));
            assert!(report.removed.contains(&"Priv/x.txt.cloudsc".to_string()));
            assert!(report.removed.contains(&"Priv/Deep.cloudsc".to_string()));
            assert!(active(&state).is_empty());
        }

        /// Include list: everything outside the entries goes like an exclude, an Ancestor
        /// folder stays as a directory but a synced file directly in it is removed, and the
        /// included subtree is untouched. Placeholders follow the same rule (an Ancestor FOLDER
        /// placeholder is kept, the way down).
        #[test]
        fn apply_under_an_include_list_removes_everything_outside_it() {
            use crate::cloudsc::write_cloudsc_placeholder_file;
            use crate::models::CloudscMeta;
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Fotos/2024/p.jpg", b"p");
            write(&state, "Fotos/loose.txt", b"l");
            write(&state, "Other/o.txt", b"o");
            write(&state, "r.txt", b"r");
            index_disk(&state);
            record_remote_state(
                &state,
                &[
                    "Fotos/2024/p.jpg",
                    "Fotos/loose.txt",
                    "Other/o.txt",
                    "r.txt",
                ],
            );
            let ph = |rel: &str, tag: &str| {
                write_cloudsc_placeholder_file(
                    &sync_root(&state).join(format!("{rel}.cloudsc")),
                    &CloudscMeta {
                        version: 1,
                        tag: tag.to_string(),
                        remote_path_display: format!("/{rel}"),
                    },
                )
                .unwrap();
            };
            ph("Z", "folder"); // outside the include: removed
            ph("Fotos/f.txt", "file");

            include(&state, "Fotos/2024");
            apply(&state);

            assert!(on_disk(&state, "Fotos/2024/p.jpg"));
            assert!(on_disk(&state, "Fotos"), "the Ancestor stays a directory");
            assert!(!on_disk(&state, "Fotos/loose.txt"));
            assert!(!on_disk(&state, "Other"));
            assert!(!on_disk(&state, "r.txt"));
            assert!(!on_disk(&state, "Z.cloudsc"), "outside the include");
            assert!(
                !on_disk(&state, "Fotos/f.txt.cloudsc"),
                "a file in an Ancestor"
            );
            assert_eq!(local_paths(&state), vec!["Fotos/2024/p.jpg"]);
            assert!(known_folders(&state).contains(&"Fotos/2024".to_string()));

            scan_local_changes_only(&state).unwrap();
            assert!(active(&state).is_empty(), "{:?}", summary(&state));
        }

        /// A failed unlink rolls the untrack back: the file stays, tracked, fully synced.
        #[cfg(unix)]
        #[test]
        fn apply_rolls_the_untrack_back_when_the_unlink_fails() {
            use std::os::unix::fs::PermissionsExt;
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt"]);
            exclude(&state, "Priv");
            let dir = sync_root(&state).join("Priv");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

            let report = apply(&state);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

            assert!(on_disk(&state, "Priv/a.txt"));
            assert_eq!(report.errors.len(), 1, "{report:?}");
            assert!(report.removed.is_empty());
            let row = state.db.get_local_file("Priv/a.txt").unwrap();
            assert_eq!(
                row.map(|r| r.hash),
                Some(hash_of(&state, "Priv/a.txt")),
                "tracked again with its hash"
            );
        }

        /// The pass runs inside `scan_local_half`: one call both removes the excluded synced
        /// file and enqueues nothing (not even for the folder it empties). It proves the pass
        /// is called, NOT that it runs before the scan (it need not; see the comment there).
        #[test]
        fn scan_local_half_runs_the_apply_pass() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Priv/a.txt", b"a");
            write(&state, "Keep/k.txt", b"k");
            index_disk(&state);
            record_remote_state(&state, &["Priv/a.txt", "Keep/k.txt"]);
            exclude(&state, "Priv");

            scan_local_half(&state).unwrap();

            assert!(!on_disk(&state, "Priv"));
            assert!(known_folders(&state) == vec!["Keep"]);
            assert!(active(&state).is_empty(), "{:?}", summary(&state));
        }

        /// The order that DOES have an observable effect: the deferred watcher paths are drained
        /// (a move into the excluded folder is correlated and queued) BEFORE the apply pass looks
        /// at the excluded copy. With the pass first, the moved file is reported as a "kept"
        /// untracked file and WARNed about although it is about to be moved.
        #[test]
        fn scan_local_half_drains_before_it_applies_exclusions() {
            let _serial = crate::fs_watcher::pending_test_guard();
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/a.txt", b"payload");
            index_disk(&state);
            record_remote_state(&state, &["Src/a.txt"]);
            exclude(&state, "Priv");
            mkdir(&state, "Priv");
            std::fs::rename(
                sync_root(&state).join("Src/a.txt"),
                sync_root(&state).join("Priv/a.txt"),
            )
            .unwrap();
            let _ = crate::fs_watcher::take_pending();
            crate::fs_watcher::remember_dropped(&[
                "Src/a.txt".to_string(),
                "Priv/a.txt".to_string(),
            ]);

            let logs = captured_tracing_output(|| {
                scan_local_half_raw(&state).unwrap();
            });

            assert_eq!(
                move_jobs(&state),
                vec![("Src/a.txt".to_string(), "Priv/a.txt".to_string())]
            );
            assert!(!logs.contains("kept an excluded file"), "{logs}");
            assert!(on_disk(&state, "Priv/a.txt"), "left for the move to finish");
        }

        // ---------------------------- hydration refused --------------------------------

        #[test]
        fn hydration_refusal_rule() {
            use crate::cloudsc_ops::hydration_refusal;
            let ex = PrefixFilter::new(&[], &["Priv".to_string()]);
            assert!(hydration_refusal(&ex, "Priv/a.txt.cloudsc", "file").is_err());
            assert!(hydration_refusal(&ex, "Priv.cloudsc", "folder").is_err());
            assert!(
                hydration_refusal(&ex, "priv/a.txt", "file").is_err(),
                "case, no suffix"
            );
            assert!(
                hydration_refusal(&ex, "Privy/a.txt.cloudsc", "file").is_ok(),
                "boundary"
            );
            let inc = PrefixFilter::new(&["Fotos/2024".to_string()], &[]);
            assert!(
                hydration_refusal(&inc, "Fotos.cloudsc", "folder").is_ok(),
                "the way down"
            );
            assert!(hydration_refusal(&inc, "Fotos.cloudsc", "file").is_err());
            assert!(hydration_refusal(&inc, "Other.cloudsc", "folder").is_err());
            assert!(hydration_refusal(&inc, "Fotos/2024/x.cloudsc", "file").is_ok());
        }

        /// H3/H5 end to end on real placeholders: an excluded folder placeholder is not turned
        /// into an empty real directory, a file placeholder is not consumed. No token is read
        /// (the refusal precedes every network call).
        #[test]
        fn hydrating_an_excluded_placeholder_errors_and_leaves_it() {
            use crate::cloudsc::write_cloudsc_placeholder_file;
            use crate::cloudsc_ops::hydrate_cloudsc_placeholder_internal;
            use crate::models::CloudscMeta;
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            for (rel, tag) in [("Priv", "folder"), ("Priv2/x.txt", "file")] {
                write_cloudsc_placeholder_file(
                    &sync_root(&state).join(format!("{rel}.cloudsc")),
                    &CloudscMeta {
                        version: 1,
                        tag: tag.to_string(),
                        remote_path_display: format!("/{rel}"),
                    },
                )
                .unwrap();
            }
            exclude(&state, "Priv,Priv2");

            // Fail-local fixture: were the refusal missing, hydrating the FOLDER placeholder
            // would go on to list the folder on Dropbox (token, keychain, network). A read-only
            // sync root makes its first step, creating the directory, fail instead, with a
            // different error, so a broken refusal fails the assertions below without any I/O
            // outside the temp dir.
            #[cfg(unix)]
            let _restore = {
                use std::os::unix::fs::PermissionsExt;
                struct Restore(PathBuf);
                impl Drop for Restore {
                    fn drop(&mut self) {
                        let _ = std::fs::set_permissions(
                            &self.0,
                            std::fs::Permissions::from_mode(0o755),
                        );
                    }
                }
                let root = sync_root(&state);
                std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
                Restore(root)
            };

            for ph in ["Priv.cloudsc", "Priv2/x.txt.cloudsc"] {
                let err = hydrate_cloudsc_placeholder_internal(&state, ph).expect_err(ph);
                // `hydration_refusal`'s own message. The download helper that a file placeholder
                // reaches without it says "it is not downloaded" instead, so asserting the
                // shared "excluded by selective sync" prefix let the file leg pass with the
                // refusal deleted.
                assert!(
                    err.to_string().contains("its placeholder is left as it is"),
                    "{err}"
                );
                assert!(on_disk(&state, ph), "{ph} must stay");
            }
            assert!(
                !on_disk(&state, "Priv"),
                "no empty real directory was created"
            );
            assert!(!on_disk(&state, "Priv2/x.txt"));
        }

        // ------------------------ F: moves across the boundary -------------------------

        /// F, watcher, file: the move is correlated (slice 2); once it completes, the apply
        /// pass finds a fully synced copy under the excluded prefix and removes it, with no
        /// delete or upload ever queued.
        #[test]
        fn watcher_move_into_excluded_file_is_a_move_then_the_copy_is_removed() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/a.txt", b"payload");
            index_disk(&state);
            record_remote_state(&state, &["Src/a.txt"]);
            exclude(&state, "Priv");
            std::fs::create_dir_all(sync_root(&state).join("Priv")).unwrap();
            std::fs::rename(
                sync_root(&state).join("Src/a.txt"),
                sync_root(&state).join("Priv/a.txt"),
            )
            .unwrap();
            process_changed_paths(&state, &["Src/a.txt".to_string(), "Priv/a.txt".to_string()])
                .unwrap();
            assert_eq!(active(&state), vec![t("move", "Priv/a.txt")]);

            // While the move is queued the pass leaves the file alone.
            let during = apply(&state);
            assert_eq!(during.busy, vec!["Priv/a.txt"]);
            assert!(on_disk(&state, "Priv/a.txt"));

            complete_move(&state, "Src/a.txt", "Priv/a.txt");
            let after = apply(&state);
            assert!(
                after.removed.contains(&"Priv/a.txt".to_string()),
                "{after:?}"
            );
            assert!(!on_disk(&state, "Priv"));
            assert!(local_paths(&state).is_empty());
            assert!(remote_hash(&state, "Priv/a.txt").is_none());
            scan_local_changes_only(&state).unwrap();
            assert!(active(&state).is_empty(), "{:?}", summary(&state));
        }

        /// F, watcher, folder: a folder moved into an excluded one is one folder `move`; after
        /// it completes the whole copy goes, and the folder rows moved with it are untracked.
        #[test]
        fn watcher_move_into_excluded_folder_is_a_move_then_the_copy_is_removed() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/d/a.txt", b"aaa");
            write(&state, "Src/d/b.txt", b"bbb");
            index_disk(&state);
            record_remote_state(&state, &["Src/d/a.txt", "Src/d/b.txt"]);
            exclude(&state, "Priv");
            std::fs::create_dir_all(sync_root(&state).join("Priv")).unwrap();
            std::fs::rename(
                sync_root(&state).join("Src/d"),
                sync_root(&state).join("Priv/d"),
            )
            .unwrap();
            process_changed_paths(&state, &["Src/d".to_string(), "Priv/d".to_string()]).unwrap();
            assert_eq!(
                move_jobs(&state),
                vec![("Src/d".to_string(), "Priv/d".to_string())]
            );
            assert_eq!(active(&state), vec![t("move", "Priv/d")]);

            complete_move(&state, "Src/d", "Priv/d");
            let report = apply(&state);
            assert!(
                report.kept.is_empty() && report.errors.is_empty(),
                "{report:?}"
            );
            assert!(!on_disk(&state, "Priv"));
            assert!(local_paths(&state).is_empty());
            assert_eq!(known_folders(&state), vec!["Src"]);
            scan_local_changes_only(&state).unwrap();
            assert!(active(&state).is_empty(), "{:?}", summary(&state));
        }

        /// H10, scan, file: the watcher missed the move. The scan pairs the vanished tracked
        /// file with the untracked excluded file of the same size AND hash: a `move`, not a
        /// `delete`. Driven through `scan_local_half`, so the pass that runs before it (which
        /// sees an untracked excluded file) must not remove it. Then the whole flow completes.
        #[test]
        fn scan_fallback_turns_a_missed_move_into_an_excluded_folder_into_a_move() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/a.txt", b"payload");
            index_disk(&state);
            record_remote_state(&state, &["Src/a.txt"]);
            exclude(&state, "Priv");
            std::fs::create_dir_all(sync_root(&state).join("Priv")).unwrap();
            std::fs::rename(
                sync_root(&state).join("Src/a.txt"),
                sync_root(&state).join("Priv/a.txt"),
            )
            .unwrap();

            scan_local_half(&state).unwrap();

            assert_eq!(
                move_jobs(&state),
                vec![("Src/a.txt".to_string(), "Priv/a.txt".to_string())]
            );
            assert_eq!(active(&state), vec![t("move", "Priv/a.txt")]);
            assert!(on_disk(&state, "Priv/a.txt"), "kept until the move is done");

            // A further tick while the move is queued adds nothing.
            scan_local_half(&state).unwrap();
            assert_eq!(active(&state), vec![t("move", "Priv/a.txt")]);

            complete_move(&state, "Src/a.txt", "Priv/a.txt");
            scan_local_half(&state).unwrap();
            assert!(!on_disk(&state, "Priv"));
            assert!(active(&state).is_empty(), "{:?}", summary(&state));
        }

        /// The fallback needs the SAME bytes: a same-size, different-content file under ANOTHER
        /// name is not the moved file, so the vanished one is deleted as before and nothing in
        /// the excluded zone is touched. (Under the SAME name it would be suppressed instead:
        /// see `scan_a_same_named_file_in_the_excluded_zone_suppresses_the_delete`.)
        #[test]
        fn scan_fallback_requires_the_same_content_hash() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/a.txt", b"payload");
            index_disk(&state);
            record_remote_state(&state, &["Src/a.txt"]);
            exclude(&state, "Priv");
            std::fs::remove_file(sync_root(&state).join("Src/a.txt")).unwrap();
            write(&state, "Priv/other.txt", b"PAYLOAD"); // same size, different bytes, other name

            scan_local_changes_only(&state).unwrap();

            assert!(move_jobs(&state).is_empty());
            assert_eq!(pending(&state, "delete"), vec!["Src/a.txt".to_string()]);
            assert!(on_disk(&state, "Priv/other.txt"));
        }

        /// DBSYNC-114 C2 (maintainer decision 2026-10-19): a vanished synced file whose NAME
        /// reappears untracked in the excluded zone is never a remote delete, even when the
        /// bytes differ. It is untracked so the decision is not re-made every tick, and the
        /// remote row stays (the listing sweep writes the placeholder).
        #[test]
        fn scan_a_same_named_file_in_the_excluded_zone_suppresses_the_delete() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/a.txt", b"payload");
            index_disk(&state);
            record_remote_state(&state, &["Src/a.txt"]);
            exclude(&state, "Priv");
            std::fs::remove_file(sync_root(&state).join("Src/a.txt")).unwrap();
            write(&state, "Priv/a.txt", b"PAYLOAD");

            let first = captured_tracing_output(|| {
                scan_local_changes_only(&state).unwrap();
            });
            assert!(
                pending(&state, "delete").is_empty(),
                "{:?}",
                summary(&state)
            );
            assert!(move_jobs(&state).is_empty());
            assert!(first.contains("NOT sending a remote delete"), "{first}");
            assert!(
                state.db.get_local_file("Src/a.txt").unwrap().is_none(),
                "untracked, so it is not re-decided every tick"
            );
            assert!(
                remote_hash(&state, "Src/a.txt").is_some(),
                "the remote row stays"
            );

            let second = captured_tracing_output(|| {
                scan_local_changes_only(&state).unwrap();
            });
            assert!(pending(&state, "delete").is_empty());
            assert!(!second.contains("NOT sending a remote delete"), "{second}");
        }

        /// H10, scan, folder: a vanished known folder whose name reappears as an untracked
        /// excluded folder is NOT deleted on Dropbox, and the log says why. Its files pair
        /// into moves by hash. (Empty `Src/e` has no files, so only the name rule protects it.)
        #[test]
        fn scan_fallback_never_deletes_a_folder_whose_name_reappears_in_the_excluded_zone() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/d/a.txt", b"aaa");
            mkdir(&state, "Src/e");
            index_disk(&state);
            record_remote_state(&state, &["Src/d/a.txt"]);
            assert!(known_folders(&state).contains(&"Src/d".to_string()));
            assert!(known_folders(&state).contains(&"Src/e".to_string()));
            exclude(&state, "Priv");
            std::fs::create_dir_all(sync_root(&state).join("Priv")).unwrap();
            std::fs::rename(
                sync_root(&state).join("Src/d"),
                sync_root(&state).join("Priv/d"),
            )
            .unwrap();
            std::fs::rename(
                sync_root(&state).join("Src/e"),
                sync_root(&state).join("Priv/e"),
            )
            .unwrap();

            let logs = captured_tracing_output(|| {
                scan_local_changes_only(&state).unwrap();
            });

            assert!(
                pending(&state, "delete").is_empty(),
                "{:?}",
                summary(&state)
            );
            assert_eq!(
                move_jobs(&state),
                vec![("Src/d/a.txt".to_string(), "Priv/d/a.txt".to_string())]
            );
            assert!(logs.contains("NOT sending a remote delete"), "{logs}");
            assert!(logs.contains("Src/e") && logs.contains("Priv/e"), "{logs}");
            // Decided once (C2): the folder rows are gone, so the next tick has nothing to
            // re-walk, re-decide or re-log, and still sends no delete.
            assert!(
                !known_folders(&state)
                    .iter()
                    .any(|f| f == "Src/d" || f == "Src/e"),
                "{:?}",
                known_folders(&state)
            );
            let again = captured_tracing_output(|| {
                scan_local_changes_only(&state).unwrap();
            });
            assert!(pending(&state, "delete").is_empty());
            assert!(!again.contains("NOT sending a remote delete"), "{again}");
        }

        /// The EXACT-pair move needs Dropbox to hold THESE bytes. Here the local edit was
        /// queued for upload but never landed, so the remote copy differs from the index row:
        /// moving it would move the OLD bytes and lose the edit, so no `move`. And since the
        /// edited bytes now sit in the excluded zone, no `delete` either (C2): the file is
        /// untracked and comes back as a placeholder of the Dropbox version. Reviewer
        /// reproduction `rv_file_move_into_excluded_after_remote_edit...`, scan flavour.
        #[test]
        fn scan_an_edited_file_moved_into_the_excluded_zone_is_neither_moved_nor_deleted() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/a.txt", b"v1");
            index_disk(&state);
            record_remote_state(&state, &["Src/a.txt"]);
            write(&state, "Src/a.txt", b"v2");
            index_disk(&state); // the upload "completes" without the remote row changing
            assert_ne!(
                remote_hash(&state, "Src/a.txt"),
                Some(hash_of(&state, "Src/a.txt"))
            );
            exclude(&state, "Priv");
            std::fs::create_dir_all(sync_root(&state).join("Priv")).unwrap();
            std::fs::rename(
                sync_root(&state).join("Src/a.txt"),
                sync_root(&state).join("Priv/a.txt"),
            )
            .unwrap();

            scan_local_changes_only(&state).unwrap();

            assert!(move_jobs(&state).is_empty());
            assert!(
                pending(&state, "delete").is_empty(),
                "{:?}",
                summary(&state)
            );
            assert!(state.db.get_local_file("Src/a.txt").unwrap().is_none());
            assert!(remote_hash(&state, "Src/a.txt").is_some());
            assert_eq!(
                std::fs::read(sync_root(&state).join("Priv/a.txt")).unwrap(),
                b"v2"
            );
        }

        /// C2, scan, file, content rule alone: edited, moved AND renamed (no namesake), its
        /// bytes equal the row hash of the vanished file.
        #[test]
        fn scan_a_renamed_edited_file_in_the_excluded_zone_is_found_by_its_hash() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/a.txt", b"v1");
            index_disk(&state);
            record_remote_state(&state, &["Src/a.txt"]);
            write(&state, "Src/a.txt", b"v2 edited");
            index_disk(&state);
            exclude(&state, "Priv");
            std::fs::create_dir_all(sync_root(&state).join("Priv")).unwrap();
            std::fs::rename(
                sync_root(&state).join("Src/a.txt"),
                sync_root(&state).join("Priv/renamed.txt"),
            )
            .unwrap();

            scan_local_changes_only(&state).unwrap();

            assert!(move_jobs(&state).is_empty());
            assert!(
                pending(&state, "delete").is_empty(),
                "{:?}",
                summary(&state)
            );
        }

        /// C2, folder with a pending upload inside (reviewer reproduction
        /// `rv_move_into_excluded_with_pending_upload_becomes_remote_delete`), watcher: the
        /// correlator refuses (queued work on a child), and the fallback used to be a remote
        /// delete of every child and the folder. Now: no delete of anything, no upload; the
        /// rows are untracked; the edited file survives in the excluded zone.
        #[test]
        fn watcher_a_folder_with_a_pending_upload_moved_into_the_excluded_zone_deletes_nothing() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Docs/a.txt", b"aaaa");
            write(&state, "Docs/b.txt", b"bbbb");
            index_disk(&state);
            record_remote_state(&state, &["Docs/a.txt", "Docs/b.txt"]);
            exclude(&state, "Priv");
            mkdir(&state, "Priv");
            write(&state, "Docs/b.txt", b"bbbb edited");
            process_changed_paths(&state, &["Docs/b.txt".to_string()]).unwrap();
            assert_eq!(pending(&state, "upload"), vec!["Docs/b.txt".to_string()]);
            std::fs::rename(
                sync_root(&state).join("Docs"),
                sync_root(&state).join("Priv/Docs"),
            )
            .unwrap();

            process_changed_paths(&state, &["Docs".to_string(), "Priv/Docs".to_string()]).unwrap();

            assert!(
                pending(&state, "delete").is_empty(),
                "{:?}",
                summary(&state)
            );
            assert!(!known_folders(&state).contains(&"Docs".to_string()));
            // The clean child still pairs into a move (its row stays for the move to rewrite);
            // the child with the pending upload is untracked.
            assert_eq!(
                move_jobs(&state),
                vec![("Docs/a.txt".to_string(), "Priv/Docs/a.txt".to_string())]
            );
            assert_eq!(local_paths(&state), vec!["Docs/a.txt".to_string()]);
            assert_eq!(
                std::fs::read(sync_root(&state).join("Priv/Docs/b.txt")).unwrap(),
                b"bbbb edited"
            );
            assert!(remote_hash(&state, "Docs/b.txt").is_some());
            // And it stays decided.
            scan_local_changes_only(&state).unwrap();
            assert!(
                pending(&state, "delete").is_empty(),
                "{:?}",
                summary(&state)
            );
        }

        /// The same folder, found by the scan instead of the watcher: no delete (the folder
        /// name rule), the pending-upload child included, and no repeat on the next tick.
        #[test]
        fn scan_a_folder_with_a_pending_upload_moved_into_the_excluded_zone_deletes_nothing() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Docs/a.txt", b"aaaa");
            write(&state, "Docs/b.txt", b"bbbb");
            index_disk(&state);
            record_remote_state(&state, &["Docs/a.txt", "Docs/b.txt"]);
            exclude(&state, "Priv");
            mkdir(&state, "Priv");
            write(&state, "Docs/b.txt", b"bbbb edited");
            scan_local_changes_only(&state).unwrap();
            assert_eq!(pending(&state, "upload"), vec!["Docs/b.txt".to_string()]);
            std::fs::rename(
                sync_root(&state).join("Docs"),
                sync_root(&state).join("Priv/Docs"),
            )
            .unwrap();

            scan_local_changes_only(&state).unwrap();

            assert!(
                pending(&state, "delete").is_empty(),
                "{:?}",
                summary(&state)
            );
            assert!(!known_folders(&state).contains(&"Docs".to_string()));
            let again = captured_tracing_output(|| {
                scan_local_changes_only(&state).unwrap();
            });
            assert!(pending(&state, "delete").is_empty());
            assert!(
                !again.contains("NOT sending a remote delete"),
                "decided once: {again}"
            );
        }

        /// C2, watcher, file (reviewer reproduction `rv_file_move_into_excluded_after_remote_
        /// edit_becomes_remote_delete`): another device edited the file (delta applied, so
        /// Dropbox holds bytes this client's row does not), then it was moved into the
        /// excluded zone. The exact pairing needs Dropbox to hold the row's bytes, so no
        /// `move`; it used to fall through to a remote delete of the other device's version.
        #[test]
        fn watcher_a_file_edited_remotely_then_moved_into_the_excluded_zone_is_not_deleted() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Docs/a.txt", b"aaaa");
            index_disk(&state);
            record_remote_state(&state, &["Docs/a.txt"]);
            exclude(&state, "Priv");
            mkdir(&state, "Priv");
            let pending_downloads = HashSet::new();
            apply_delta_entries(
                &state,
                &[file_entry("Docs/a.txt", "OTHERDEVICE", "rev2")],
                &pending_downloads,
                &[],
            )
            .unwrap();
            std::fs::rename(
                sync_root(&state).join("Docs/a.txt"),
                sync_root(&state).join("Priv/a.txt"),
            )
            .unwrap();

            process_changed_paths(
                &state,
                &["Docs/a.txt".to_string(), "Priv/a.txt".to_string()],
            )
            .unwrap();

            assert!(
                pending(&state, "delete").is_empty(),
                "{:?}",
                summary(&state)
            );
            assert!(move_jobs(&state).is_empty());
            assert!(state.db.get_local_file("Docs/a.txt").unwrap().is_none());
            assert!(remote_hash(&state, "Docs/a.txt").is_some());
        }

        /// C2: the false positive is bounded. A file deleted for real while an UNRELATED file of
        /// the same name sits in the excluded zone is not deleted on Dropbox either (it comes
        /// back as a placeholder), but the decision is made ONCE: untracked, no job, no repeat,
        /// and nothing else is held back (an unrelated real delete in the same scan goes out).
        #[test]
        fn a_wrongly_suppressed_delete_ends_as_a_placeholder_once_and_blocks_nothing() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/notes.txt", b"mine");
            write(&state, "Src/other.txt", b"other");
            index_disk(&state);
            record_remote_state(&state, &["Src/notes.txt", "Src/other.txt"]);
            exclude(&state, "Priv");
            write(&state, "Priv/notes.txt", b"somebody else's, unrelated");
            std::fs::remove_file(sync_root(&state).join("Src/notes.txt")).unwrap();
            std::fs::remove_file(sync_root(&state).join("Src/other.txt")).unwrap();

            scan_local_changes_only(&state).unwrap();
            scan_local_changes_only(&state).unwrap();

            assert_eq!(pending(&state, "delete"), vec!["Src/other.txt".to_string()]);
            assert!(remote_hash(&state, "Src/notes.txt").is_some());
            assert!(state.db.get_local_file("Src/notes.txt").unwrap().is_none());
        }

        /// An excluded file the index already tracks is not "the moved file" (it is stale state
        /// the apply pass will clean up), even when its bytes equal the vanished one's.
        #[test]
        fn scan_fallback_ignores_a_tracked_excluded_file() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/a.txt", b"same bytes");
            write(&state, "Priv/a.txt", b"same bytes");
            index_disk(&state);
            record_remote_state(&state, &["Src/a.txt"]); // Dropbox has no row for Priv/a.txt
            exclude(&state, "Priv");
            std::fs::remove_file(sync_root(&state).join("Src/a.txt")).unwrap();

            scan_local_changes_only(&state).unwrap();

            assert!(move_jobs(&state).is_empty());
            assert_eq!(pending(&state, "delete"), vec!["Src/a.txt".to_string()]);
        }

        /// A vanished folder with no namesake in the excluded zone is deleted as always.
        #[test]
        fn scan_fallback_leaves_an_ordinary_folder_delete_alone() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/d/a.txt", b"aaa");
            index_disk(&state);
            exclude(&state, "Priv");
            mkdir(&state, "Priv/unrelated");
            std::fs::remove_dir_all(sync_root(&state).join("Src/d")).unwrap();
            scan_local_changes_only(&state).unwrap();
            assert_eq!(
                pending(&state, "delete"),
                vec!["Src/d".to_string(), "Src/d/a.txt".to_string()]
            );
        }

        // ----------------------- M4: an unreadable corner of the excluded zone -----------

        /// A directory in the excluded zone nobody can list (permissions) is a STANDING
        /// condition. It used to set `walk_incomplete`, which cleared every deletion of every
        /// scan, forever. Now: a vanished synced file with no counterpart is still deleted, and
        /// the unreadable entry is reported once, not every tick.
        #[cfg(unix)]
        #[test]
        fn a_permanently_unreadable_excluded_folder_does_not_block_deletions() {
            use std::os::unix::fs::PermissionsExt;
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Src/gone.txt", b"payload");
            index_disk(&state);
            record_remote_state(&state, &["Src/gone.txt"]);
            exclude(&state, "Priv");
            mkdir(&state, "Priv/locked");
            let locked = sync_root(&state).join("Priv/locked");
            write(&state, "Priv/locked/inner.txt", b"x");
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            std::fs::remove_file(sync_root(&state).join("Src/gone.txt")).unwrap();

            let first = captured_tracing_output(|| {
                scan_local_changes_only(&state).unwrap();
            });
            let second = captured_tracing_output(|| {
                scan_local_changes_only(&state).unwrap();
            });
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

            assert_eq!(
                pending(&state, "delete"),
                vec!["Src/gone.txt".to_string()],
                "{first}"
            );
            assert!(!first.contains("postponed"), "{first}");
            assert_eq!(first.matches("cannot be read").count(), 1, "{first}");
            assert_eq!(
                second.matches("cannot be read").count(),
                0,
                "once: {second}"
            );
        }

        /// The classification itself, and its two outcomes. A vanished entry or an interrupted
        /// read is expected to pass by the next scan: postpone ALL deletions (any candidate
        /// could have moved into what could not be read). A standing error holds nothing back.
        #[test]
        fn walk_errors_are_classified_and_only_transient_ones_postpone() {
            use super::super::{note_unreadable_excluded_entry, walk_error_is_transient};
            use std::io::ErrorKind as K;
            for k in [K::NotFound, K::Interrupted, K::WouldBlock, K::TimedOut] {
                assert!(walk_error_is_transient(k), "{k:?}");
            }
            for k in [K::PermissionDenied, K::InvalidData, K::Other] {
                assert!(!walk_error_is_transient(k), "{k:?}");
            }
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            let mut transient = super::super::ExcludedZoneFallback::default();
            note_unreadable_excluded_entry(&state, &mut transient, "Priv/x", Some(K::NotFound));
            assert!(transient.postpone_all);
            let mut standing = super::super::ExcludedZoneFallback::default();
            note_unreadable_excluded_entry(
                &state,
                &mut standing,
                "Priv/y",
                Some(K::PermissionDenied),
            );
            assert!(!standing.postpone_all);
        }

        /// A postponement is applied to the deletion sets, never as a deletion: `postpone_all`
        /// clears them (the rows remain, so the next scan decides), `postponed_files` clears
        /// only the named candidates (those a failed hash could have matched).
        #[test]
        fn postponement_removes_candidates_from_the_deletions_and_nothing_else() {
            use super::super::{apply_excluded_zone_outcome, ExcludedZoneFallback};
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            let mut pending_targets = HashSet::new();
            let files = || vec!["A/x.txt".to_string(), "B/y.txt".to_string()];
            let folders = || vec!["A".to_string(), "B".to_string()];

            let mut some = ExcludedZoneFallback::default();
            some.postponed_files.insert("A/x.txt".to_string());
            let (mut f, mut d) = (files(), folders());
            apply_excluded_zone_outcome(&state, &some, &[], &mut pending_targets, &mut f, &mut d)
                .unwrap();
            assert_eq!(f, vec!["B/y.txt".to_string()]);
            assert_eq!(d, folders(), "folders are untouched by a file postponement");

            let all = ExcludedZoneFallback {
                postpone_all: true,
                ..Default::default()
            };
            let (mut f, mut d) = (files(), folders());
            apply_excluded_zone_outcome(&state, &all, &[], &mut pending_targets, &mut f, &mut d)
                .unwrap();
            assert!(f.is_empty() && d.is_empty());
        }

        /// Excluded -> included: the destination is a new file that uploads; the excluded
        /// source is never a rename source, so no move, no delete. Watcher and scan.
        ///
        /// The source is TRACKED and known to Dropbox (the state right after the Save, before
        /// the apply pass ran): that is what makes this test able to fail. An untracked source
        /// never correlates or deletes anyway, so with one the assertions held on `main`.
        #[test]
        fn moving_out_of_an_excluded_folder_uploads_as_new_without_move_or_delete() {
            for via_watcher in [true, false] {
                let tmp = tempfile::tempdir().unwrap();
                let state = build_state(tmp.path());
                write(&state, "Priv/a.txt", b"payload");
                index_disk(&state);
                record_remote_state(&state, &["Priv/a.txt"]);
                exclude(&state, "Priv"); // Save; the apply pass has not run yet
                std::fs::create_dir_all(sync_root(&state).join("Keep")).unwrap();
                std::fs::rename(
                    sync_root(&state).join("Priv/a.txt"),
                    sync_root(&state).join("Keep/a.txt"),
                )
                .unwrap();
                if via_watcher {
                    process_changed_paths(
                        &state,
                        &["Priv/a.txt".to_string(), "Keep/a.txt".to_string()],
                    )
                    .unwrap();
                } else {
                    scan_local_changes_only(&state).unwrap();
                }
                assert!(move_jobs(&state).is_empty(), "watcher={via_watcher}");
                assert_eq!(
                    active(&state),
                    vec![t("upload", "Keep/a.txt")],
                    "watcher={via_watcher}"
                );
            }
        }

        // ------------------------ protected delete of a parent -------------------------

        /// Builds: `Docs/a.txt`, `Docs/sub/c.txt` and `Docs/Archive/b.txt` indexed and on
        /// Dropbox, then `Docs/Archive` excluded and its copy removed by the real pass.
        fn protected_fixture(state: &AppState) {
            write(state, "Docs/a.txt", b"a");
            write(state, "Docs/sub/c.txt", b"c");
            write(state, "Docs/Archive/b.txt", b"b");
            index_disk(state);
            record_remote_state(
                state,
                &["Docs/a.txt", "Docs/sub/c.txt", "Docs/Archive/b.txt"],
            );
            exclude(state, "Docs/Archive");
            let report = apply(state);
            assert!(
                report.kept.is_empty() && report.errors.is_empty(),
                "{report:?}"
            );
            assert!(!on_disk(state, "Docs/Archive"));
        }

        /// The recursive delete of `Docs` is never sent; the synced files go one by one, the
        /// unprotected subfolder (nothing excluded beneath it) may still be deleted whole.
        const PROTECTED_EXPECTED: [&str; 3] = ["Docs/a.txt", "Docs/sub", "Docs/sub/c.txt"];

        #[test]
        fn protected_parent_delete_via_the_scan_only_deletes_the_synced_files() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            protected_fixture(&state);
            std::fs::remove_dir_all(sync_root(&state).join("Docs")).unwrap();

            let logs = captured_tracing_output(|| {
                scan_local_changes_only(&state).unwrap();
            });

            assert_eq!(pending(&state, "delete"), PROTECTED_EXPECTED);
            assert!(logs.contains("excluded path beneath"), "{logs}");
            assert!(!known_folders(&state).contains(&"Docs".to_string()));
        }

        #[test]
        fn protected_parent_delete_via_the_watcher_only_deletes_the_synced_files() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            protected_fixture(&state);
            std::fs::remove_dir_all(sync_root(&state).join("Docs")).unwrap();

            process_changed_paths(&state, &["Docs".to_string()]).unwrap();

            assert_eq!(pending(&state, "delete"), PROTECTED_EXPECTED);
        }

        #[test]
        fn protected_parent_delete_via_targeted_deletions_only_deletes_the_synced_files() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            protected_fixture(&state);
            std::fs::remove_dir_all(sync_root(&state).join("Docs")).unwrap();
            let known = state.db.list_local_files().unwrap();
            let filter = PrefixFilter::load(&state.db).unwrap();

            enqueue_targeted_deletions(
                &state,
                &sync_root(&state),
                "Docs",
                &known,
                &HashSet::new(),
                &filter,
            )
            .unwrap();

            assert_eq!(pending(&state, "delete"), PROTECTED_EXPECTED);
        }

        /// Without an excluded path beneath, the same delete is the ordinary recursive one.
        #[test]
        fn an_unprotected_parent_delete_is_still_recursive() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Docs/a.txt", b"a");
            index_disk(&state);
            exclude(&state, "Elsewhere");
            std::fs::remove_dir_all(sync_root(&state).join("Docs")).unwrap();
            scan_local_changes_only(&state).unwrap();
            assert_eq!(
                pending(&state, "delete"),
                vec!["Docs".to_string(), "Docs/a.txt".to_string()]
            );
        }

        /// Puts every queued job except the one for `keep_due` into `retry_wait` with a future
        /// retry time, exactly what one transient failure does: they stay queued work, but only
        /// `keep_due` is picked by the drain (no job that would reach the network runs).
        fn park_all_but(state: &AppState, keep_due: &str) {
            for j in jobs(state) {
                if j.status == "queued" && j.target_path.as_deref() != Some(keep_due) {
                    let later = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
                    state
                        .db
                        .mark_job_retry_wait(j.id, 1, &later, Some("transient"))
                        .unwrap();
                }
            }
        }

        fn delete_jobs_for(state: &AppState, target: &str) -> Vec<SyncJobRow> {
            jobs(state)
                .into_iter()
                .filter(|j| j.job_type == "delete" && j.target_path.as_deref() == Some(target))
                .collect()
        }

        /// M3, case 1 (the file deletes are still QUEUED work, in `retry_wait` after one
        /// transient failure, when the recursive folder `delete` of `Docs` comes up; `Docs/
        /// Archive` was excluded in between). The folder job is settled with the split reason
        /// and never run; the split COLLAPSES onto the queued file delete (same row, still one,
        /// rev refreshed from the remote row) instead of adding a second; the excluded file's
        /// own delete is left alone to be settled as excluded when it comes due.
        #[test]
        fn drain_split_collapses_onto_file_deletes_that_are_still_queued() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            write(&state, "Docs/a.txt", b"a");
            write(&state, "Docs/Archive/b.txt", b"b");
            index_disk(&state);
            record_remote_state(&state, &["Docs/a.txt", "Docs/Archive/b.txt"]);
            std::fs::remove_dir_all(sync_root(&state).join("Docs")).unwrap();
            scan_local_changes_only(&state).unwrap();
            let a_before = delete_jobs_for(&state, "Docs/a.txt");
            assert_eq!(a_before.len(), 1, "{:?}", summary(&state));
            park_all_but(&state, "Docs");
            write(&state, "Docs.cloudsc", b"{}"); // a wrongly RUN delete ends locally, not on the network
            exclude(&state, "Docs/Archive");

            assert!(process_sync_queue_core(&state, NO_LOOKUP).unwrap());

            let docs = delete_jobs_for(&state, "Docs");
            assert_eq!(docs.len(), 1);
            assert_eq!(docs[0].status, "done");
            assert_eq!(
                docs[0].last_error.as_deref(),
                Some(SPLIT_PROTECTED_DELETE_REASON)
            );
            let a_after = delete_jobs_for(&state, "Docs/a.txt");
            assert_eq!(
                a_after.len(),
                1,
                "collapsed, not duplicated: {:?}",
                summary(&state)
            );
            assert_eq!(a_after[0].id, a_before[0].id);
            assert_eq!(
                a_after[0].status, "retry_wait",
                "the same row, untouched but for its rev"
            );
            assert_eq!(a_after[0].delete_parent_rev.as_deref(), Some("rev1"));
            let b = delete_jobs_for(&state, "Docs/Archive/b.txt");
            assert_eq!(
                b.len(),
                1,
                "no second delete for the excluded file: {:?}",
                summary(&state)
            );
            assert_eq!(b[0].status, "retry_wait", "left alone");
        }

        /// M3, case 2, the one that FAILS if the split queues nothing: no file delete exists
        /// for `Docs/a.txt` (its local row never existed: it is a `.cloudsc` placeholder, which
        /// is what a never-downloaded file is, so the folder delete was the only job). The
        /// split must derive the file delete from the REMOTE rows.
        #[test]
        fn drain_split_queues_the_file_deletes_a_placeholder_only_folder_needs() {
            let tmp = tempfile::tempdir().unwrap();
            let state = build_state(tmp.path());
            // Two files Dropbox has and this machine never downloaded: a remote row each (from
            // the delta, as production writes them), no local row, a placeholder on disk.
            write(&state, "Docs/a.txt.cloudsc", b"{}");
            write(&state, "Docs/Archive/b.txt.cloudsc", b"{}");
            apply_delta_entries(
                &state,
                &[
                    file_entry("Docs/a.txt", "HA", "rev1"),
                    file_entry("Docs/Archive/b.txt", "HB", "rev1"),
                ],
                &HashSet::new(),
                &[],
            )
            .unwrap();
            scan_local_changes_only(&state).unwrap();
            settle(&state);
            assert!(state.db.get_local_file("Docs/a.txt").unwrap().is_none());
            assert!(remote_hash(&state, "Docs/a.txt").is_some());
            std::fs::remove_dir_all(sync_root(&state).join("Docs")).unwrap();
            scan_local_changes_only(&state).unwrap();
            assert!(
                delete_jobs_for(&state, "Docs/a.txt").is_empty(),
                "no file delete exists, only folder deletes: {:?}",
                summary(&state)
            );
            park_all_but(&state, "Docs");
            exclude(&state, "Docs/Archive");

            assert!(process_sync_queue_core(&state, NO_LOOKUP).unwrap());

            assert_eq!(delete_jobs_for(&state, "Docs")[0].status, "done");
            let a = delete_jobs_for(&state, "Docs/a.txt");
            assert_eq!(a.len(), 1, "{:?}", summary(&state));
            assert_eq!(a[0].status, "queued");
            assert_eq!(a[0].delete_parent_rev.as_deref(), Some("rev1"));
            assert!(
                delete_jobs_for(&state, "Docs/Archive/b.txt").is_empty(),
                "the excluded file is never queued"
            );
        }

        #[test]
        fn delete_job_endangers_excluded_rule() {
            use super::super::delete_job_endangers_excluded;
            let job = |ty: &str, target: &str| self::job(ty, Some(target), Some(target));
            let f = PrefixFilter::new(&[], &["Docs/Archive".to_string()]);
            assert!(delete_job_endangers_excluded(&job("delete", "Docs"), &f));
            assert!(
                delete_job_endangers_excluded(&job("delete", ""), &f),
                "the root"
            );
            assert!(!delete_job_endangers_excluded(
                &job("delete", "Docs/a.txt"),
                &f
            ));
            assert!(!delete_job_endangers_excluded(&job("delete", "Other"), &f));
            assert!(
                !delete_job_endangers_excluded(&job("delete", "Docs/Archive"), &f),
                "that one is settled as excluded"
            );
            assert!(!delete_job_endangers_excluded(&job("upload", "Docs"), &f));
            assert!(!delete_job_endangers_excluded(
                &job("delete", "Docs"),
                &PrefixFilter::default()
            ));
        }
    }

    /// DBSYNC-111 slice 2: a Finder rename of a folder that holds only `.cloudsc` placeholders
    /// is a remote `move`, never a recursive delete. State is built through the pipeline: the
    /// sidecar writer, a scan that registers the folders, then `fs::rename`.
    #[cfg(not(windows))]
    mod placeholder_folder_rename {
        use super::*;
        use crate::cloudsc::write_cloudsc_placeholder_file;
        use crate::models::CloudscMeta;
        use crate::sync_pipeline::process_sync_queue_with;
        use std::path::Path;

        fn sidecar(dir: &Path, name: &str, remote: &str) {
            let meta = CloudscMeta {
                version: 1,
                tag: "file".to_string(),
                remote_path_display: remote.to_string(),
            };
            write_cloudsc_placeholder_file(&dir.join(format!("{name}.cloudsc")), &meta).unwrap();
        }

        /// `Old/{a,b}` as sidecars, registered by a scan.
        fn flat(state: &AppState) {
            let old = sync_root(state).join("Old");
            sidecar(&old, "a", "/Old/a");
            sidecar(&old, "b", "/Old/b");
            scan_local_changes_only(state).unwrap();
            assert!(state
                .db
                .list_known_folders()
                .unwrap()
                .contains(&"Old".to_string()));
        }

        /// `Old/Sub/{c}`; `Old` holds only `Sub`.
        fn nested(state: &AppState) {
            sidecar(&sync_root(state).join("Old/Sub"), "c", "/Old/Sub/c");
            scan_local_changes_only(state).unwrap();
        }

        fn rename(state: &AppState) {
            let root = sync_root(state);
            std::fs::rename(root.join("Old"), root.join("New")).unwrap();
        }

        fn only_one_move(state: &AppState) {
            assert_eq!(
                move_jobs(state),
                vec![("Old".to_string(), "New".to_string())]
            );
            assert!(delete_jobs(state).is_empty(), "{:?}", delete_jobs(state));
        }

        fn nothing(state: &AppState) {
            assert!(move_jobs(state).is_empty(), "{:?}", move_jobs(state));
            assert!(delete_jobs(state).is_empty(), "{:?}", delete_jobs(state));
        }

        fn tracked(state: &AppState, f: &str) -> bool {
            state
                .db
                .list_known_folders()
                .unwrap()
                .iter()
                .any(|x| x == f)
        }

        fn watch(state: &AppState, paths: &[&str]) {
            let p: Vec<String> = paths.iter().map(|s| s.to_string()).collect();
            process_changed_paths(state, &p).unwrap();
        }

        #[test]
        fn watcher_rename_is_one_move_and_no_delete() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            rename(&state);
            watch(&state, &["Old", "New"]);
            only_one_move(&state);
            // The scan that follows (the move is still queued) adds nothing.
            scan_local_changes_only(&state).unwrap();
            only_one_move(&state);
        }

        #[test]
        fn scan_rename_is_one_move_and_no_delete() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            rename(&state);
            scan_local_changes_only(&state).unwrap();
            only_one_move(&state);
            scan_local_changes_only(&state).unwrap();
            only_one_move(&state);
        }

        #[test]
        fn nested_rename_moves_the_outer_folder_only() {
            for via_watcher in [true, false] {
                let tmp = tempdir().unwrap();
                let state = build_state(tmp.path());
                nested(&state);
                // Rename the outer folder; the sidecars still name /Old/Sub/c.
                let root = sync_root(&state);
                std::fs::rename(root.join("Old"), root.join("New")).unwrap();
                if via_watcher {
                    watch(&state, &["Old", "Old/Sub", "New", "New/Sub"]);
                } else {
                    scan_local_changes_only(&state).unwrap();
                }
                only_one_move(&state);
            }
        }

        #[test]
        fn delete_without_reappearance_is_deleted_by_the_scan() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            std::fs::remove_dir_all(sync_root(&state).join("Old")).unwrap();
            scan_local_changes_only(&state).unwrap();
            assert_eq!(delete_jobs(&state), vec!["Old".to_string()]);
            assert!(move_jobs(&state).is_empty());
        }

        #[test]
        fn watcher_defers_a_vanished_placeholder_only_folder_to_the_scan() {
            // The batch carries only Old: no delete, and the row stays for the scan.
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            rename(&state);
            watch(&state, &["Old"]);
            nothing(&state);
            assert!(tracked(&state, "Old"));
            // The next scan pairs it with New.
            scan_local_changes_only(&state).unwrap();
            only_one_move(&state);
        }

        #[test]
        fn watcher_deferral_ends_in_a_scan_delete_when_nothing_reappears() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            std::fs::remove_dir_all(sync_root(&state).join("Old")).unwrap();
            watch(&state, &["Old"]);
            nothing(&state);
            assert!(tracked(&state, "Old"));
            scan_local_changes_only(&state).unwrap();
            assert_eq!(delete_jobs(&state), vec!["Old".to_string()]);
        }

        #[test]
        fn an_empty_folder_is_deleted_one_scan_later_not_by_the_watcher() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            std::fs::create_dir_all(sync_root(&state).join("Empty")).unwrap();
            scan_local_changes_only(&state).unwrap();
            std::fs::remove_dir(sync_root(&state).join("Empty")).unwrap();
            watch(&state, &["Empty"]);
            nothing(&state);
            scan_local_changes_only(&state).unwrap();
            assert_eq!(delete_jobs(&state), vec!["Empty".to_string()]);
        }

        #[test]
        fn a_folder_with_tracked_files_keeps_todays_watcher_path() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = sync_root(&state);
            std::fs::create_dir_all(root.join("Mixed")).unwrap();
            std::fs::write(root.join("Mixed/f.txt"), b"hi").unwrap();
            sidecar(&root.join("Mixed"), "g", "/Mixed/g");
            let (hash, size, mtime) =
                crate::path_util::hash_file(&root.join("Mixed/f.txt")).unwrap();
            state.db.upsert_known_folder("Mixed").unwrap();
            state
                .db
                .upsert_local_file("Mixed/f.txt", &hash, size, mtime)
                .unwrap();
            state
                .db
                .upsert_remote_file("Mixed/f.txt", &hash, "r1", mtime, Some("id:F"))
                .unwrap();
            std::fs::remove_dir_all(root.join("Mixed")).unwrap();
            watch(&state, &["Mixed"]);
            let mut d = delete_jobs(&state);
            d.sort();
            assert_eq!(d, vec!["Mixed".to_string(), "Mixed/f.txt".to_string()]);
        }

        #[test]
        fn an_unrelated_new_folder_does_not_save_a_deleted_one() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            let root = sync_root(&state);
            std::fs::remove_dir_all(root.join("Old")).unwrap();
            sidecar(&root.join("Fresh"), "x", "/Other/x");
            scan_local_changes_only(&state).unwrap();
            assert_eq!(delete_jobs(&state), vec!["Old".to_string()]);
            assert!(move_jobs(&state).is_empty());
        }

        #[test]
        fn a_destination_with_tracked_files_is_a_folder_in_its_own_right() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            rename(&state);
            let root = sync_root(&state);
            std::fs::write(root.join("New/mine.txt"), b"mine").unwrap();
            let (hash, size, mtime) =
                crate::path_util::hash_file(&root.join("New/mine.txt")).unwrap();
            state
                .db
                .upsert_local_file("New/mine.txt", &hash, size, mtime)
                .unwrap();
            watch(&state, &["Old", "New"]);
            assert!(move_jobs(&state).is_empty(), "{:?}", move_jobs(&state));
            assert!(delete_jobs(&state).is_empty());
            assert!(!tracked(&state, "Old"));
        }

        #[test]
        fn a_copy_is_neither_moved_nor_deleted() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            let root = sync_root(&state);
            std::fs::create_dir_all(root.join("Old copy")).unwrap();
            for n in ["a", "b"] {
                std::fs::copy(
                    root.join(format!("Old/{n}.cloudsc")),
                    root.join(format!("Old copy/{n}.cloudsc")),
                )
                .unwrap();
            }
            watch(&state, &["Old", "Old copy"]);
            scan_local_changes_only(&state).unwrap();
            nothing(&state);
        }

        #[test]
        fn disagreeing_sidecars_untrack_and_never_delete() {
            for via_watcher in [true, false] {
                let tmp = tempdir().unwrap();
                let state = build_state(tmp.path());
                flat(&state);
                rename(&state);
                sidecar(&sync_root(&state).join("New"), "b", "/Other/x");
                if via_watcher {
                    watch(&state, &["Old", "New"]);
                } else {
                    scan_local_changes_only(&state).unwrap();
                }
                nothing(&state);
                assert!(!tracked(&state, "Old"));
                scan_local_changes_only(&state).unwrap();
                nothing(&state);
            }
        }

        #[test]
        fn an_occupied_destination_untracks_the_subtree_and_never_deletes() {
            for via_watcher in [true, false] {
                let tmp = tempdir().unwrap();
                let state = build_state(tmp.path());
                nested(&state);
                let root = sync_root(&state);
                std::fs::rename(root.join("Old"), root.join("New")).unwrap();
                state
                    .db
                    .upsert_remote_file("New/z", "h", "r", 1, Some("id:Z"))
                    .unwrap();
                if via_watcher {
                    watch(&state, &["Old", "Old/Sub", "New"]);
                } else {
                    scan_local_changes_only(&state).unwrap();
                }
                nothing(&state);
                assert!(!tracked(&state, "Old") && !tracked(&state, "Old/Sub"));
            }
        }

        #[test]
        fn a_move_dropbox_refused_untracks_and_never_deletes() {
            for via_watcher in [true, false] {
                let tmp = tempdir().unwrap();
                let state = build_state(tmp.path());
                flat(&state);
                rename(&state);
                scan_local_changes_only(&state).unwrap();
                only_one_move(&state);
                crate::dropbox_transfer::rederive_refused_move(&state, "Old", "New", true).unwrap();
                let id = state
                    .db
                    .list_recent_jobs(50)
                    .unwrap()
                    .into_iter()
                    .find(|j| j.job_type == "move")
                    .unwrap()
                    .id;
                state.db.mark_job_completed(id).unwrap();
                if via_watcher {
                    watch(&state, &["Old", "New"]);
                } else {
                    scan_local_changes_only(&state).unwrap();
                }
                assert!(delete_jobs(&state).is_empty(), "{:?}", delete_jobs(&state));
                assert_eq!(move_jobs(&state).len(), 1, "no second proposal");
                assert!(!tracked(&state, "Old"));
            }
        }

        #[test]
        fn refusal_alone_blocks_the_delete_without_a_prior_pairing() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            rename(&state);
            scan_local_changes_only(&state).unwrap();
            crate::dropbox_transfer::rederive_refused_move(&state, "Old", "New", true).unwrap();
            scan_local_changes_only(&state).unwrap();
            assert!(delete_jobs(&state).is_empty());
        }

        #[test]
        fn queued_work_postpones_then_the_scan_pairs_once_it_drains() {
            for via_watcher in [true, false] {
                let tmp = tempdir().unwrap();
                let state = build_state(tmp.path());
                flat(&state);
                state
                    .db
                    .enqueue_job("upload", Some("Old/a"), Some("Old/a"))
                    .unwrap();
                rename(&state);
                if via_watcher {
                    watch(&state, &["Old", "New"]);
                } else {
                    scan_local_changes_only(&state).unwrap();
                }
                nothing(&state);
                assert!(tracked(&state, "Old"), "left for the next pass");
                assert!(!tracked(&state, "New"), "destination stays new");
                let id = state.db.list_recent_jobs(50).unwrap()[0].id;
                state.db.mark_job_completed(id).unwrap();
                scan_local_changes_only(&state).unwrap();
                only_one_move(&state);
            }
        }

        /// The copy's sidecars still name `/Old`, so deleting `/Old` would break them: the
        /// original's Dropbox folder is moved to the copy instead, never deleted.
        #[test]
        fn a_copy_then_the_original_deleted_moves_the_original_to_the_copy() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            let root = sync_root(&state);
            std::fs::create_dir_all(root.join("Copy")).unwrap();
            std::fs::copy(root.join("Old/a.cloudsc"), root.join("Copy/a.cloudsc")).unwrap();
            scan_local_changes_only(&state).unwrap(); // Copy is registered
            std::fs::remove_dir_all(root.join("Old")).unwrap();
            scan_local_changes_only(&state).unwrap();
            assert_eq!(
                move_jobs(&state),
                vec![("Old".to_string(), "Copy".to_string())]
            );
            assert!(delete_jobs(&state).is_empty());
        }

        /// A sidecar nobody can pair (here: loose in the sync root) that still names the
        /// vanished folder stops its deletion.
        #[test]
        fn a_sidecar_that_cannot_be_paired_still_stops_the_delete() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            let root = sync_root(&state);
            sidecar(&root, "a", "/Old/a");
            std::fs::remove_dir_all(root.join("Old")).unwrap();
            scan_local_changes_only(&state).unwrap();
            nothing(&state);
            assert!(!tracked(&state, "Old"));
        }

        /// Two candidates: the registered long-standing copy and the new folder. The new one wins.
        #[test]
        fn a_new_destination_is_preferred_over_a_registered_copy() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            let root = sync_root(&state);
            std::fs::create_dir_all(root.join("Aaa")).unwrap();
            std::fs::copy(root.join("Old/a.cloudsc"), root.join("Aaa/a.cloudsc")).unwrap();
            std::fs::copy(root.join("Old/b.cloudsc"), root.join("Aaa/b.cloudsc")).unwrap();
            scan_local_changes_only(&state).unwrap();
            rename(&state);
            scan_local_changes_only(&state).unwrap();
            assert_eq!(
                move_jobs(&state),
                vec![("Old".to_string(), "New".to_string())]
            );
            assert!(delete_jobs(&state).is_empty());
        }

        #[test]
        fn sidecars_are_rewritten_after_a_confirmed_move() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = sync_root(&state);
            sidecar(&root.join("Old/Sub"), "c", "/Old/Sub/c");
            sidecar(&root.join("Old"), "a", "/Old/a");
            sidecar(&root.join("Old"), "x", "/Other/x");
            scan_local_changes_only(&state).unwrap();
            rename(&state);
            crate::dropbox_transfer::apply_confirmed_move(&state, "Old", "New").unwrap();
            let read = |p: &str| {
                crate::cloudsc::read_cloudsc_placeholder_file(&root.join(p))
                    .unwrap()
                    .remote_path_display
            };
            assert_eq!(read("New/a.cloudsc"), "/New/a");
            assert_eq!(read("New/Sub/c.cloudsc"), "/New/Sub/c");
            assert_eq!(read("New/x.cloudsc"), "/Other/x");
        }

        /// Drain every due `move` through the real dispatch with a fake Dropbox that lands the
        /// move (the network-free index rewrite). Returns the moves that reached "Dropbox".
        fn drain(state: &AppState) -> Vec<(String, String)> {
            let landed = std::cell::RefCell::new(Vec::new());
            for _ in 0..8 {
                let more = process_sync_queue_with(
                    state,
                    |_| Ok(None),
                    |from, to| {
                        landed.borrow_mut().push((from.to_string(), to.to_string()));
                        crate::dropbox_transfer::apply_confirmed_move(state, from, to)
                    },
                    // An upload is left queued (fails into retry_wait): these tests only drain moves.
                    |rel, _| {
                        Err(crate::error::AppError::Sync(format!(
                            "test: upload of {rel} not run"
                        )))
                    },
                )
                .unwrap();
                if !more {
                    break;
                }
            }
            landed.into_inner()
        }

        fn pass(state: &AppState, via_watcher: bool, paths: &[&str]) {
            if via_watcher {
                watch(state, paths);
            } else {
                scan_local_changes_only(state).unwrap();
            }
        }

        fn queued_moves(state: &AppState) -> usize {
            state
                .db
                .list_recent_jobs(50)
                .unwrap()
                .into_iter()
                .filter(|j| j.job_type == "move" && j.status != "done")
                .count()
        }

        #[test]
        fn renaming_back_before_the_move_lands_deletes_nothing() {
            for via_watcher in [true, false] {
                let tmp = tempdir().unwrap();
                let state = build_state(tmp.path());
                flat(&state);
                let root = sync_root(&state);
                rename(&state);
                pass(&state, via_watcher, &["Old", "New"]);
                assert_eq!(queued_moves(&state), 1);
                std::fs::rename(root.join("New"), root.join("Old")).unwrap();
                pass(&state, via_watcher, &["Old", "New"]);
                let landed = drain(&state);
                assert!(
                    landed.is_empty(),
                    "a stale move must not reach Dropbox: {landed:?}"
                );
                assert_eq!(queued_moves(&state), 0, "settled, not left retrying");
                scan_local_changes_only(&state).unwrap();
                scan_local_changes_only(&state).unwrap();
                assert!(delete_jobs(&state).is_empty(), "{:?}", delete_jobs(&state));
                assert!(tracked(&state, "Old"));
                assert!(!tracked(&state, "New"));
                assert!(root.join("Old/a.cloudsc").exists());
            }
        }

        #[test]
        fn renaming_again_before_the_move_lands_ends_in_one_move_to_the_last_name() {
            for via_watcher in [true, false] {
                let tmp = tempdir().unwrap();
                let state = build_state(tmp.path());
                flat(&state);
                let root = sync_root(&state);
                rename(&state);
                pass(&state, via_watcher, &["Old", "New"]);
                std::fs::rename(root.join("New"), root.join("Newer")).unwrap();
                pass(&state, via_watcher, &["New", "Newer"]);
                let landed = drain(&state);
                assert!(
                    landed.is_empty(),
                    "the stale move must not land: {landed:?}"
                );
                scan_local_changes_only(&state).unwrap();
                assert!(delete_jobs(&state).is_empty(), "{:?}", delete_jobs(&state));
                let landed = drain(&state);
                assert_eq!(landed, vec![("Old".to_string(), "Newer".to_string())]);
                scan_local_changes_only(&state).unwrap();
                assert!(delete_jobs(&state).is_empty(), "{:?}", delete_jobs(&state));
            }
        }

        #[test]
        fn renamed_then_deleted_before_the_move_lands_deletes_only_the_original() {
            for via_watcher in [true, false] {
                let tmp = tempdir().unwrap();
                let state = build_state(tmp.path());
                flat(&state);
                let root = sync_root(&state);
                rename(&state);
                pass(&state, via_watcher, &["Old", "New"]);
                std::fs::remove_dir_all(root.join("New")).unwrap();
                pass(&state, via_watcher, &["New"]);
                assert!(drain(&state).is_empty());
                scan_local_changes_only(&state).unwrap();
                assert_eq!(delete_jobs(&state), vec!["Old".to_string()]);
            }
        }

        #[test]
        fn batches_split_across_the_rename_still_pair() {
            for new_first in [true, false] {
                let tmp = tempdir().unwrap();
                let state = build_state(tmp.path());
                flat(&state);
                rename(&state);
                if new_first {
                    watch(&state, &["New"]);
                    watch(&state, &["Old"]);
                } else {
                    watch(&state, &["Old"]);
                    watch(&state, &["New"]);
                }
                nothing(&state);
                assert!(
                    !tracked(&state, "New"),
                    "the watcher leaves a placeholder-only folder to the scan"
                );
                scan_local_changes_only(&state).unwrap();
                only_one_move(&state);
            }
        }

        #[test]
        fn the_sidecar_walk_is_done_once_per_scan() {
            // Three vanished folders, nothing points into any: the whole root is read once.
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = sync_root(&state);
            for n in ["E1", "E2", "E3"] {
                std::fs::create_dir_all(root.join(n)).unwrap();
            }
            scan_local_changes_only(&state).unwrap();
            for n in ["E1", "E2", "E3"] {
                std::fs::remove_dir(root.join(n)).unwrap();
            }
            crate::cloudsc::SIDECAR_ROOT_WALKS.with(|c| c.set(0));
            scan_local_changes_only(&state).unwrap();
            assert_eq!(crate::cloudsc::SIDECAR_ROOT_WALKS.with(|c| c.get()), 1);
            let mut d = delete_jobs(&state);
            d.sort();
            assert_eq!(d, vec!["E1", "E2", "E3"]);
        }

        // ---- Mixed folders (tracked files + placeholders), DBSYNC-111 ----

        /// `Old/f.txt` (tracked and uploaded) beside the placeholder `Old/a` (cloud only).
        fn mixed(state: &AppState) {
            let root = sync_root(state);
            std::fs::create_dir_all(root.join("Old")).unwrap();
            std::fs::write(root.join("Old/f.txt"), b"hello").unwrap();
            sidecar(&root.join("Old"), "a", "/Old/a");
            let (hash, size, mtime) = crate::path_util::hash_file(&root.join("Old/f.txt")).unwrap();
            state.db.upsert_known_folder("Old").unwrap();
            state
                .db
                .upsert_local_file("Old/f.txt", &hash, size, mtime)
                .unwrap();
            state
                .db
                .upsert_remote_file("Old/f.txt", &hash, "r1", mtime, Some("id:F"))
                .unwrap();
            scan_local_changes_only(state).unwrap();
            nothing(state);
        }

        fn recursive_old_delete(state: &AppState) -> bool {
            delete_jobs(state).iter().any(|d| d == "Old")
        }

        /// Upload targets that are still going to run (a settled job is history).
        fn live_uploads(state: &AppState) -> Vec<String> {
            state
                .db
                .list_recent_jobs(500)
                .unwrap()
                .into_iter()
                .filter(|j| j.job_type == "upload")
                .filter(|j| matches!(j.status.as_str(), "queued" | "retry_wait" | "running"))
                .filter_map(|j| j.target_path)
                .collect()
        }

        /// After the pair: one move to `to`, nothing deleted, no upload left for the files that
        /// travel; landing it keeps the placeholder pointing at the new name.
        fn lands_as_one_move(state: &AppState, to: &str) {
            assert_eq!(
                move_jobs(state)
                    .into_iter()
                    .filter(|(_, t)| t == to)
                    .collect::<Vec<_>>(),
                vec![("Old".to_string(), to.to_string())]
            );
            assert!(delete_jobs(state).is_empty(), "{:?}", delete_jobs(state));
            assert_eq!(
                drain(state),
                vec![("Old".to_string(), to.to_string())],
                "the move reaches Dropbox"
            );
            let root = sync_root(state);
            let meta = crate::cloudsc::read_cloudsc_placeholder_file(
                &root.join(format!("{to}/a.cloudsc")),
            )
            .unwrap();
            assert_eq!(meta.remote_path_display, format!("/{to}/a"));
        }

        fn no_conflicted_copy(state: &AppState) {
            assert!(
                !live_uploads(state).iter().any(|t| t.contains("conflicted")),
                "{:?}",
                live_uploads(state)
            );
        }

        #[test]
        fn mixed_folder_renamed_twice_before_the_move_lands_is_one_move_to_the_last_name() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            let root = sync_root(&state);
            rename(&state);
            watch(&state, &["Old", "New"]);
            assert_eq!(
                move_jobs(&state),
                vec![("Old".to_string(), "New".to_string())]
            );
            std::fs::rename(root.join("New"), root.join("Newer")).unwrap();
            watch(&state, &["New", "Newer"]);
            assert!(drain(&state).is_empty(), "the stale move must not land");
            scan_local_changes_only(&state).unwrap();
            lands_as_one_move(&state, "Newer");
            scan_local_changes_only(&state).unwrap();
            assert!(delete_jobs(&state).is_empty(), "{:?}", delete_jobs(&state));
            assert!(
                live_uploads(&state).is_empty(),
                "{:?}",
                live_uploads(&state)
            );
            no_conflicted_copy(&state);
        }

        #[test]
        fn a_scan_only_rename_of_a_mixed_folder_is_one_move_then_one_more_for_a_second_rename() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            let root = sync_root(&state);
            rename(&state);
            scan_local_changes_only(&state).unwrap();
            assert_eq!(
                move_jobs(&state),
                vec![("Old".to_string(), "New".to_string())]
            );
            assert!(delete_jobs(&state).is_empty(), "{:?}", delete_jobs(&state));
            assert!(
                live_uploads(&state).is_empty(),
                "{:?}",
                live_uploads(&state)
            );
            // Renamed again before it lands.
            std::fs::rename(root.join("New"), root.join("Newer")).unwrap();
            scan_local_changes_only(&state).unwrap();
            assert!(drain(&state).is_empty());
            scan_local_changes_only(&state).unwrap();
            lands_as_one_move(&state, "Newer");
            scan_local_changes_only(&state).unwrap();
            assert!(delete_jobs(&state).is_empty(), "{:?}", delete_jobs(&state));
            no_conflicted_copy(&state);
        }

        #[test]
        fn a_scan_only_single_rename_of_a_mixed_folder_lands_cleanly() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            rename(&state);
            scan_local_changes_only(&state).unwrap();
            lands_as_one_move(&state, "New");
            scan_local_changes_only(&state).unwrap();
            assert!(delete_jobs(&state).is_empty(), "{:?}", delete_jobs(&state));
            assert!(
                live_uploads(&state).is_empty(),
                "{:?}",
                live_uploads(&state)
            );
        }

        #[test]
        fn an_edit_between_the_two_renames_is_uploaded_at_the_new_name_without_a_conflict() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            let root = sync_root(&state);
            rename(&state);
            watch(&state, &["Old", "New"]);
            std::fs::rename(root.join("New"), root.join("Newer")).unwrap();
            std::fs::write(root.join("Newer/f.txt"), b"edited meanwhile").unwrap();
            watch(&state, &["New", "Newer"]);
            assert!(drain(&state).is_empty());
            scan_local_changes_only(&state).unwrap();
            lands_as_one_move(&state, "Newer");
            // The moved row still holds the old bytes: the edit is an ordinary modified-file
            // upload at the new name.
            scan_local_changes_only(&state).unwrap();
            assert_eq!(live_uploads(&state), vec!["Newer/f.txt".to_string()]);
            assert!(delete_jobs(&state).is_empty(), "{:?}", delete_jobs(&state));
            no_conflicted_copy(&state);
        }

        #[test]
        fn a_mixed_folder_missing_one_of_its_files_is_not_guessed_at() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            let root = sync_root(&state);
            let g = root.join("Old/g.txt");
            std::fs::write(&g, b"second").unwrap();
            let (hash, size, mtime) = crate::path_util::hash_file(&g).unwrap();
            state
                .db
                .upsert_local_file("Old/g.txt", &hash, size, mtime)
                .unwrap();
            state
                .db
                .upsert_remote_file("Old/g.txt", &hash, "r2", mtime, Some("id:G"))
                .unwrap();
            rename(&state);
            std::fs::remove_file(root.join("New/g.txt")).unwrap();
            scan_local_changes_only(&state).unwrap();
            assert!(move_jobs(&state).is_empty(), "{:?}", move_jobs(&state));
            assert!(!recursive_old_delete(&state), "{:?}", delete_jobs(&state));
        }

        #[test]
        fn a_mixed_folder_whose_sidecars_disagree_is_not_guessed_at() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            let root = sync_root(&state);
            sidecar(&root.join("Old"), "b", "/Old/b");
            rename(&state);
            sidecar(&root.join("New"), "b", "/Other/x");
            scan_local_changes_only(&state).unwrap();
            assert!(move_jobs(&state).is_empty(), "{:?}", move_jobs(&state));
            assert!(!recursive_old_delete(&state), "{:?}", delete_jobs(&state));
        }

        #[test]
        fn a_mixed_folder_into_a_destination_dropbox_holds_is_not_moved() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            rename(&state);
            state
                .db
                .upsert_remote_file("New/elsewhere.txt", "h", "r", 1, None)
                .unwrap();
            scan_local_changes_only(&state).unwrap();
            assert!(move_jobs(&state).is_empty(), "{:?}", move_jobs(&state));
            assert!(!recursive_old_delete(&state), "{:?}", delete_jobs(&state));
        }

        #[test]
        fn a_mixed_folder_into_a_destination_with_other_tracked_files_is_not_moved() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            rename(&state);
            let root = sync_root(&state);
            std::fs::write(root.join("New/other.txt"), b"x").unwrap();
            let (h, size, mtime) =
                crate::path_util::hash_file(&root.join("New/other.txt")).unwrap();
            state
                .db
                .upsert_local_file("New/other.txt", &h, size, mtime)
                .unwrap();
            scan_local_changes_only(&state).unwrap();
            assert!(move_jobs(&state).is_empty(), "{:?}", move_jobs(&state));
            assert!(!recursive_old_delete(&state), "{:?}", delete_jobs(&state));
        }

        #[test]
        fn a_mixed_folders_queued_work_postpones_the_pair() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            rename(&state);
            state
                .db
                .enqueue_job("upload", Some("Old/f.txt"), Some("Old/f.txt"))
                .unwrap();
            scan_local_changes_only(&state).unwrap();
            assert!(move_jobs(&state).is_empty());
            assert!(
                delete_jobs(&state).is_empty(),
                "neither move nor delete this pass: {:?}",
                delete_jobs(&state)
            );
        }

        #[test]
        fn a_mixed_folders_destination_with_queued_work_postpones_the_pair() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            rename(&state);
            state
                .db
                .enqueue_job("upload", Some("New/z.txt"), Some("New/z.txt"))
                .unwrap();
            scan_local_changes_only(&state).unwrap();
            assert!(move_jobs(&state).is_empty(), "{:?}", move_jobs(&state));
            assert!(delete_jobs(&state).is_empty(), "{:?}", delete_jobs(&state));
        }

        #[test]
        fn a_mixed_folder_renamed_back_before_the_move_lands_deletes_nothing() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            let root = sync_root(&state);
            rename(&state);
            watch(&state, &["Old", "New"]);
            std::fs::rename(root.join("New"), root.join("Old")).unwrap();
            watch(&state, &["Old", "New"]);
            assert!(drain(&state).is_empty());
            scan_local_changes_only(&state).unwrap();
            assert!(delete_jobs(&state).is_empty(), "{:?}", delete_jobs(&state));
            assert!(tracked(&state, "Old"));
        }

        #[test]
        fn a_single_rename_of_a_mixed_folder_is_still_one_move_and_the_sidecar_follows() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            let root = sync_root(&state);
            rename(&state);
            watch(&state, &["Old", "New"]);
            only_one_move(&state);
            assert_eq!(drain(&state), vec![("Old".to_string(), "New".to_string())]);
            scan_local_changes_only(&state).unwrap();
            assert!(delete_jobs(&state).is_empty(), "{:?}", delete_jobs(&state));
            let meta =
                crate::cloudsc::read_cloudsc_placeholder_file(&root.join("New/a.cloudsc")).unwrap();
            assert_eq!(meta.remote_path_display, "/New/a");
        }

        #[test]
        fn a_genuinely_deleted_mixed_folder_is_still_deleted() {
            for via_watcher in [true, false] {
                let tmp = tempdir().unwrap();
                let state = build_state(tmp.path());
                mixed(&state);
                std::fs::remove_dir_all(sync_root(&state).join("Old")).unwrap();
                pass(&state, via_watcher, &["Old"]);
                let mut d = delete_jobs(&state);
                d.sort();
                assert_eq!(d, vec!["Old".to_string(), "Old/f.txt".to_string()]);
            }
        }

        #[test]
        fn postponing_does_not_unregister_a_long_lived_destination() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            let root = sync_root(&state);
            std::fs::create_dir_all(root.join("Copy/Deep")).unwrap();
            std::fs::copy(root.join("Old/a.cloudsc"), root.join("Copy/a.cloudsc")).unwrap();
            std::fs::write(root.join("Copy/Deep/real.txt"), b"x").unwrap();
            scan_local_changes_only(&state).unwrap(); // registers Copy, queues the upload
            assert!(live_uploads(&state).contains(&"Copy/Deep/real.txt".to_string()));
            std::fs::remove_dir_all(root.join("Old")).unwrap();
            scan_local_changes_only(&state).unwrap();
            nothing(&state);
            assert!(tracked(&state, "Copy") && tracked(&state, "Copy/Deep"));
            assert!(tracked(&state, "Old"), "left for the next pass");
        }

        // ---- Round 3 ----

        /// `Old/a` (placeholder) and `Old/n.txt`, a new file whose first upload failed for good
        /// while someone else put THEIR `n.txt` on Dropbox: built through the scan and the
        /// sweep's remote-row writer.
        fn mixed_with_a_never_landed_file(state: &AppState) {
            let root = sync_root(state);
            std::fs::create_dir_all(root.join("Old")).unwrap();
            sidecar(&root.join("Old"), "a", "/Old/a");
            std::fs::write(root.join("Old/n.txt"), b"ours").unwrap();
            scan_local_changes_only(state).unwrap(); // row, marker and upload job for n.txt
            assert!(state.db.is_upload_unconfirmed("Old/n.txt").unwrap());
            let id = state
                .db
                .list_recent_jobs(50)
                .unwrap()
                .into_iter()
                .find(|j| j.job_type == "upload")
                .unwrap()
                .id;
            state.db.mark_job_failed(id, 5, Some("boom")).unwrap();
            // A sweep records the version somebody else uploaded.
            state
                .db
                .upsert_remote_file("Old/n.txt", "theirs", "r9", 1, Some("id:T"))
                .unwrap();
        }

        #[test]
        fn a_folder_with_a_never_landed_file_is_not_moved_over_someone_elses_version() {
            for via_watcher in [true, false] {
                let tmp = tempdir().unwrap();
                let state = build_state(tmp.path());
                mixed_with_a_never_landed_file(&state);
                rename(&state);
                pass(&state, via_watcher, &["Old", "New"]);
                assert!(drain(&state).is_empty(), "no move may reach Dropbox");
                scan_local_changes_only(&state).unwrap();
                assert!(move_jobs(&state).is_empty(), "{:?}", move_jobs(&state));
                assert!(!recursive_old_delete(&state), "{:?}", delete_jobs(&state));
                // Their version stays where it is; ours is an ordinary new file, guard armed.
                assert_eq!(
                    state
                        .db
                        .get_remote_file("Old/n.txt")
                        .unwrap()
                        .unwrap()
                        .content_hash,
                    "theirs"
                );
                assert!(state.db.get_remote_file("New/n.txt").unwrap().is_none());
                assert!(live_uploads(&state).contains(&"New/n.txt".to_string()));
                assert!(state.db.is_upload_unconfirmed("New/n.txt").unwrap());
            }
        }

        /// A pair whose move ends `failed` (quota, persistent 5xx) must not be proposed again
        /// on every scan: each pass settled the destination's fresh upload and a local-only
        /// edit never reached Dropbox.
        #[test]
        fn a_pair_whose_move_failed_for_good_is_not_re_paired_forever() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            let root = sync_root(&state);
            rename(&state);
            scan_local_changes_only(&state).unwrap();
            assert_eq!(move_jobs(&state).len(), 1);
            // Its last attempt fails.
            let id = state
                .db
                .list_recent_jobs(50)
                .unwrap()
                .into_iter()
                .find(|j| j.job_type == "move")
                .unwrap()
                .id;
            state
                .db
                .mark_job_retry_wait(id, 4, "2000-01-01T00:00:00+00:00", Some("x"))
                .unwrap();
            process_sync_queue_with(
                &state,
                |_| Ok(None),
                |_, _| {
                    Err(crate::error::AppError::Dropbox {
                        status: 507,
                        message: "insufficient_quota".to_string(),
                    })
                },
                |rel, _| panic!("unexpected upload of {rel}"),
            )
            .unwrap();
            assert_eq!(
                state
                    .db
                    .list_recent_jobs(50)
                    .unwrap()
                    .into_iter()
                    .find(|j| j.id == id)
                    .unwrap()
                    .status,
                "failed"
            );
            // A local-only edit under the destination, then more scans.
            std::fs::write(root.join("New/f.txt"), b"edited after the failure").unwrap();
            scan_local_changes_only(&state).unwrap();
            scan_local_changes_only(&state).unwrap();
            assert_eq!(
                move_jobs(&state).len(),
                1,
                "not proposed again: {:?}",
                move_jobs(&state)
            );
            assert!(
                live_uploads(&state).contains(&"New/f.txt".to_string()),
                "the edit is not settled by a new pair: {:?}",
                live_uploads(&state)
            );
            assert!(!recursive_old_delete(&state), "{:?}", delete_jobs(&state));
        }

        /// "Retry failed jobs" re-queues the failed move; if it then lands, the sidecars follow
        /// even though the failure had untracked the source folder.
        #[test]
        fn a_retried_failed_folder_move_still_rewrites_the_sidecars_when_it_lands() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            let root = sync_root(&state);
            rename(&state);
            scan_local_changes_only(&state).unwrap();
            // Old is no longer tracked (as after a failed pair that was set aside).
            crate::cloudsc_ops::untrack_folders_subtree(&state, "Old").unwrap();
            crate::dropbox_transfer::apply_confirmed_move(&state, "Old", "New").unwrap();
            let meta =
                crate::cloudsc::read_cloudsc_placeholder_file(&root.join("New/a.cloudsc")).unwrap();
            assert_eq!(meta.remote_path_display, "/New/a");
        }

        /// A download queued under the old name travels with a landing folder move.
        #[test]
        fn a_queued_download_under_the_old_name_follows_a_landing_folder_move() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            state
                .db
                .enqueue_job("download", Some("Old/a"), Some("Old/a"))
                .unwrap();
            crate::dropbox_transfer::apply_confirmed_move(&state, "Old", "New").unwrap();
            let jobs: Vec<_> = state
                .db
                .list_recent_jobs(50)
                .unwrap()
                .into_iter()
                .filter(|j| j.job_type == "download")
                .collect();
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].target_path.as_deref(), Some("New/a"));
            assert_eq!(jobs[0].source_path.as_deref(), Some("New/a"));
        }

        #[test]
        fn a_marker_with_identical_bytes_on_dropbox_still_keeps_the_folder_out_of_a_pair() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed_with_a_never_landed_file(&state);
            let ours = state.db.get_local_file("Old/n.txt").unwrap().unwrap().hash;
            state
                .db
                .upsert_remote_file("Old/n.txt", &ours, "r9", 1, None)
                .unwrap();
            rename(&state);
            scan_local_changes_only(&state).unwrap();
            assert!(move_jobs(&state).is_empty(), "{:?}", move_jobs(&state));
        }

        #[test]
        fn a_local_row_ahead_of_dropbox_keeps_the_folder_out_of_a_pair() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            mixed(&state);
            let root = sync_root(&state);
            // An edit whose upload then failed for good: the row is ahead of Dropbox, no marker.
            std::fs::write(root.join("Old/f.txt"), b"edited, never uploaded").unwrap();
            scan_local_changes_only(&state).unwrap();
            let id = state
                .db
                .list_recent_jobs(50)
                .unwrap()
                .into_iter()
                .find(|j| j.job_type == "upload")
                .unwrap()
                .id;
            state.db.mark_job_failed(id, 5, Some("boom")).unwrap();
            rename(&state);
            scan_local_changes_only(&state).unwrap();
            assert!(move_jobs(&state).is_empty(), "{:?}", move_jobs(&state));
            assert!(!recursive_old_delete(&state), "{:?}", delete_jobs(&state));
        }

        // ---- Round 4 ----

        /// The drain helpers inject only `move` and `upload`; a queued `delete` reaches the
        /// real `delete_remote_file_internal`. In tests that must fail loudly before any
        /// keychain read or request (the guard in `get_access_token` and `SecureStore`).
        #[test]
        #[should_panic(expected = "tests must not reach get_access_token")]
        fn a_drain_with_a_queued_delete_fails_loudly_instead_of_reaching_the_keychain() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            state
                .db
                .enqueue_delete_job("Elsewhere/gone.txt", None)
                .unwrap();
            let _ = process_sync_queue_with(
                &state,
                |_| Ok(None),
                |from, to| panic!("unexpected move {from} -> {to}"),
                |rel, _| panic!("unexpected upload of {rel}"),
            );
        }

        /// `apply_confirmed_move` of a FILE onto a path that is a directory at landing must stay
        /// a file move: the directory fallback is for sources that are not file rows.
        #[test]
        fn a_file_move_landing_on_a_directory_stays_a_file_move() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            let root = sync_root(&state);
            std::fs::create_dir_all(root.join("D")).unwrap();
            state.db.upsert_local_file("a.txt", "h", 1, 1).unwrap();
            state
                .db
                .upsert_remote_file("a.txt", "h", "r", 1, None)
                .unwrap();
            // A sidecar inside D that names a path under the SOURCE NAME as if it were a folder.
            sidecar(&root.join("D"), "x", "/a.txt/x");
            crate::dropbox_transfer::apply_confirmed_move(&state, "a.txt", "D").unwrap();
            let meta =
                crate::cloudsc::read_cloudsc_placeholder_file(&root.join("D/x.cloudsc")).unwrap();
            assert_eq!(
                meta.remote_path_display, "/a.txt/x",
                "a file move rewrites no sidecars"
            );
            assert!(
                state.db.get_local_file("D").unwrap().is_some(),
                "the file row moved to D"
            );
            assert!(state.db.get_local_file("a.txt").unwrap().is_none());
            assert!(state
                .db
                .list_local_files()
                .unwrap()
                .iter()
                .all(|r| r.relative_path != "D/"));
        }

        /// A refusal recorded for a failed folder move that later lands via "Retry failed
        /// jobs" must not outlive it, or a later NEW folder called `Old` is never paired.
        #[test]
        fn the_refusal_of_a_failed_move_goes_when_the_retry_lands() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            flat(&state);
            rename(&state);
            state.db.record_refused_move("Old", "New").unwrap();
            crate::cloudsc_ops::untrack_folders_subtree(&state, "Old").unwrap();
            crate::dropbox_transfer::apply_confirmed_move(&state, "Old", "New").unwrap();
            assert!(state.db.list_refused_moves().unwrap().is_empty());
        }

        /// The scan prunes stale refusals like the watcher does.
        #[test]
        fn the_scan_prunes_stale_refusals() {
            let tmp = tempdir().unwrap();
            let state = build_state(tmp.path());
            state.db.record_refused_move("Gone", "Else").unwrap();
            scan_local_changes_only(&state).unwrap();
            assert!(state.db.list_refused_moves().unwrap().is_empty());
        }
    }
}
