use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use tauri::{Emitter, EventTarget};
use walkdir::WalkDir;

use crate::auth_session::get_access_token;
use crate::cloudsc::{
    cloudsc_target_path, read_cloudsc_placeholder_file, write_cloudsc_placeholder_file,
};
use crate::dropbox_transfer::{delete_remote_file_internal, download_remote_file_internal};
use crate::error::{AppError, AppResult};
use crate::models::{CloudscMeta, CloudscPlaceholderInfo, DropboxEntry, DropboxListFolderResponse};
use crate::path_util::{
    fold, hash_file, is_ignored_local_path, key_from_disk, key_from_dropbox,
    normalize_dropbox_path, parse_prefix_csv, safe_join,
};
use crate::state::AppState;

/// Suffix used by [`dehydrate_file_atomic`] to move a real file aside while its
/// dehydrated placeholder is created (DBSYNC-64), and recognised by
/// [`recover_stray_dehydrate_asides`] on startup to clean up / restore any left
/// behind by a crash mid-dehydration. Kept as a single const so the writer and the
/// sweep can't drift. The `.tmp` suffix matters: `path_util::is_editor_temp_path`
/// ignores `*.tmp`, so a concurrent scan won't try to upload the aside copy.
const DEHYDRATE_ASIDE_SUFFIX: &str = ".dbsync-dehydrate.tmp";

pub(crate) fn index_remote_folder_children_as_cloudsc_placeholders_internal(
    state: &AppState,
    remote_folder_path_display: &str,
    local_dir: &Path,
) -> AppResult<usize> {
    // DBSYNC-98: the sync-folder pipeline does not run on macOS (`platform`).
    if !crate::platform::sidecar_pipeline() {
        return Ok(0);
    }
    let token = get_access_token(state)?;
    let include_prefixes = parse_prefix_csv(state.db.get_include_prefixes_csv()?);
    let exclude_prefixes = parse_prefix_csv(state.db.get_exclude_prefixes_csv()?);

    fs::create_dir_all(local_dir)
        .map_err(|e| AppError::Io(format!("failed creating local dir: {e}")))?;

    let client = &state.http_client;
    let mut created = 0usize;
    // DBSYNC-45: collect placeholder create/prune names to emit ONE
    // `placeholder-changed` event per index call (no per-file event flood on a
    // large initial sweep); the frontend logs them into the Activité feed.

    // DBSYNC-59 Slice 2: when native CfAPI placeholders are active, a remote-only
    // FILE is materialized as a real dehydrated placeholder (cloud icon) instead of a
    // `.cloudsc` sidecar. Computed once (cheap after first call). Folders keep
    // `.cloudsc` for now (folder-collapse is a separate slice).
    #[cfg(windows)]
    let cfapi_active = match state.db.get_sync_folder() {
        Ok(Some(f)) => crate::cloud_filter::placeholders_active(&f),
        _ => false,
    };

    // DBSYNC-66: on Windows, native CfAPI placeholders are the ONLY correct
    // representation of cloud-only content — never fall back to `.cloudsc`
    // sidecars (they show a broken icon and, worse, shadow the native placeholder
    // so the file never materializes correctly). If CfAPI isn't connected yet — a
    // brief startup race where this sweep runs before `CfConnectSyncRoot`
    // completes, or a restore that materializes before the connection is live —
    // DEFER instead of writing `.cloudsc`: the sweep re-runs on the next tick and
    // materializes natively once connected.
    #[cfg(windows)]
    if !cfapi_active {
        tracing::debug!("materialization sweep deferred: CfAPI not active yet (avoiding .cloudsc fallback on Windows)");
        return Ok(0);
    }

    // Page through the folder with cursor + has_more; a folder with more than one
    // page of entries (Dropbox returns up to ~2000 per page) would otherwise be
    // silently truncated to its first page.
    let mut entries_resp: DropboxListFolderResponse = {
        let response = client
            .post("https://api.dropboxapi.com/2/files/list_folder")
            .bearer_auth(token.as_str())
            .json(&serde_json::json!({
                "path": remote_folder_path_display,
                "recursive": false,
                "include_deleted": false
            }))
            .send()
            .map_err(|e| AppError::Network(format!("list_folder request failed: {e}")))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response
                .text()
                .unwrap_or_else(|_| "<unreadable body>".to_string());
            return handle_list_folder_failure(
                state,
                remote_folder_path_display,
                local_dir,
                status.as_u16(),
                &body,
            );
        }
        response
            .json()
            .map_err(|e| AppError::Other(format!("list_folder parse failed: {e}")))?
    };

    // Names of the remote children in this folder that selective sync still covers (DBSYNC-114:
    // no longer "regardless of filtering"), used below to prune placeholders whose remote
    // target is gone or now excluded.
    let mut names = SweepNames {
        remote_child_names: HashSet::new(),
        created_names: Vec::new(),
    };

    loop {
        created += materialize_listing_entries(
            state,
            entries_resp.entries,
            local_dir,
            &include_prefixes,
            &exclude_prefixes,
            &mut names,
            #[cfg(windows)]
            cfapi_active,
        )?;

        if !entries_resp.has_more {
            break;
        }
        let response = client
            .post("https://api.dropboxapi.com/2/files/list_folder/continue")
            .bearer_auth(token.as_str())
            .json(&serde_json::json!({ "cursor": entries_resp.cursor }))
            .send()
            .map_err(|e| AppError::Network(format!("list_folder/continue request failed: {e}")))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response
                .text()
                .unwrap_or_else(|_| "<unreadable body>".to_string());
            return Err(AppError::Dropbox {
                status: status.as_u16(),
                message: format!("list_folder/continue for {remote_folder_path_display}: {body}"),
            });
        }
        entries_resp = response
            .json()
            .map_err(|e| AppError::Other(format!("list_folder/continue parse failed: {e}")))?;
    }

    // Remote-wins for placeholders: a `<X>.cloudsc` whose remote target `X` no
    // longer appears in this folder's listing was deleted remotely, so prune the
    // stale placeholder. This runs ONLY after a complete, successful pagination
    // (any list error returns earlier), so a failed/partial listing never deletes
    // placeholders. Hydrated content (real files/dirs) is untouched — only
    // `.cloudsc` files are considered.
    let removed_names = prune_stale_cloudsc_placeholders(local_dir, &names.remote_child_names)?;

    emit_placeholder_changed(&names.created_names, &removed_names);
    Ok(created)
}

/// What the sweep does when `list_folder` answers non-2xx (DBSYNC-111). Network-free so it can
/// be driven directly.
///
/// - Any body containing `path/not_found` returns `Ok(0)`: a local directory with no Dropbox
///   counterpart (e.g. a local-only folder pending upload) has nothing to placeholder, and the
///   sweep must neither fail nor spam the log.
/// - On non-Windows, a REAL not-found (see [`is_list_folder_not_found`]) additionally removes
///   the folder's now-orphaned `.cloudsc` placeholders; see [`prune_gone_folder_placeholders`].
/// - Anything else is an error and removes nothing.
fn handle_list_folder_failure(
    state: &AppState,
    remote_folder_path_display: &str,
    local_dir: &Path,
    status: u16,
    body: &str,
) -> AppResult<usize> {
    if body.contains("path/not_found") {
        // The real not-found body has never been captured; log it once per folder per run so
        // the anchor can be checked against reality (DBSYNC-111 slice 3).
        if state.db.first_time(&format!(
            "list_folder_not_found:{remote_folder_path_display}"
        )) {
            tracing::info!(
                folder = %remote_folder_path_display,
                status,
                body = %body,
                "list_folder reported path/not_found"
            );
        }
        #[cfg(not(windows))]
        if is_list_folder_not_found(status, body) {
            if let Err(e) =
                prune_gone_folder_placeholders(state, remote_folder_path_display, local_dir)
            {
                tracing::warn!(
                    folder = %remote_folder_path_display,
                    error = %e,
                    "could not remove placeholders of a folder Dropbox no longer has"
                );
            }
        }
        return Ok(0);
    }
    Err(AppError::Dropbox {
        status,
        message: format!("list_folder for {remote_folder_path_display}: {body}"),
    })
}

/// True only for a genuine `list_folder` not-found: HTTP 409 AND the body's `error_summary`
/// field starts with `path/not_found`. Anchored on the field, so the text appearing in some
/// other field (e.g. `user_message`) or a different error (`path/malformed_path`,
/// `path_lookup/not_found`) does not count.
#[cfg(not(windows))]
fn is_list_folder_not_found(status: u16, body: &str) -> bool {
    status == 409 && body.contains("\"error_summary\":\"path/not_found")
}

/// The remote folder is confirmed gone: remove the `.cloudsc` placeholders that pointed into
/// it, then the directories that leaves empty (DBSYNC-111). No Dropbox call, no job.
///
/// Three gates, all of which must pass for anything to be removed:
/// - Gate 3: no active job covers the folder or names a path beneath it (a Finder rename or a
///   first upload may be in flight; the index and disk disagree until it lands);
/// - Gate 1: a sidecar is removed only if its metadata names a direct child of this remote
///   folder (folded); a copied/renamed folder's sidecars point elsewhere and stay, and an
///   unreadable sidecar stays;
/// - Gate 2: a directory is removed only if a sidecar (or a nested directory) was removed from
///   it and it is then empty (`.DS_Store` aside). Its `known_folders` subtree is untracked
///   FIRST, then `fs::remove_dir` (never `remove_dir_all`) runs, deepest first. A folder left
///   empty by a hydrated file going away is deliberately NOT cleaned.
///
/// The driver's WalkDir skips folders removed here when it later tries to read them
/// (`filter_map(|e| e.ok())`).
///
/// Returns the removed placeholder names.
#[cfg(not(windows))]
fn prune_gone_folder_placeholders(
    state: &AppState,
    remote_folder_path_display: &str,
    local_dir: &Path,
) -> AppResult<Vec<String>> {
    let sync_folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;
    let sync_folder = PathBuf::from(sync_folder);
    let key = key_from_disk(&sync_folder, local_dir)?;
    if key.is_empty() {
        return Ok(Vec::new()); // never touch the sync root
    }
    // Gate 3, read once.
    let active = state.db.active_job_paths()?;
    if crate::sync_pipeline::folder_busy_with_active_job(&key, &active) {
        return Ok(Vec::new());
    }
    let mut removed = Vec::new();
    prune_gone_dir(
        state,
        &sync_folder,
        local_dir,
        remote_folder_path_display,
        &mut removed,
    );
    emit_placeholder_changed(&[], &removed);
    Ok(removed)
}

/// One directory of [`prune_gone_folder_placeholders`]. Returns true if the directory itself
/// was removed.
#[cfg(not(windows))]
fn prune_gone_dir(
    state: &AppState,
    sync_folder: &Path,
    dir: &Path,
    remote_dir: &str,
    removed: &mut Vec<String>,
) -> bool {
    let Ok(read) = fs::read_dir(dir) else {
        return false;
    };
    let entries: Vec<_> = read.filter_map(Result::ok).collect();
    let mut removed_here = false;
    // Nested real directories first, so they are emptied (and gone) before their parent is judged.
    for entry in &entries {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            let name = entry.file_name().to_string_lossy().to_string();
            let sub_remote = format!("{}/{name}", remote_dir.trim_end_matches('/'));
            if prune_gone_dir(state, sync_folder, &entry.path(), &sub_remote, removed) {
                removed_here = true;
            }
        }
    }
    // Gate 1.
    let folded_dir = fold(remote_dir);
    for entry in &entries {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(target) = name.strip_suffix(".cloudsc") else {
            continue;
        };
        let Ok(meta) = read_cloudsc_placeholder_file(&entry.path()) else {
            continue; // unreadable: keep
        };
        let parent = meta
            .remote_path_display
            .rsplit_once('/')
            .map_or("", |(p, _)| p);
        if fold(parent) == folded_dir && fs::remove_file(entry.path()).is_ok() {
            removed.push(target.to_string());
            removed_here = true;
        }
    }
    if !removed_here {
        return false; // gate 2: nothing of ours was removed here, so this is not ours to remove
    }
    // Gate 2: empty (junk aside) after our removals.
    let only_junk = fs::read_dir(dir).is_ok_and(|r| {
        r.filter_map(Result::ok)
            .all(|e| e.file_name() == ".DS_Store")
    });
    if !only_junk {
        return false;
    }
    // Untrack BEFORE removing: if the directory went first, a scan in between would see a
    // tracked folder vanish and send a recursive remote delete. (Comment-enforced; not
    // mutation-testable, both orders end in the same state when the removal succeeds.)
    let Ok(rel) = key_from_disk(sync_folder, dir) else {
        return false;
    };
    if let Err(e) = untrack_folders_subtree(state, &rel) {
        tracing::warn!(folder = %rel, error = %e, "could not untrack folder; keeping it");
        return false;
    }
    remove_junk_only_dir_contents(dir);
    fs::remove_dir(dir).is_ok()
}

/// Names tracked across the pages of one sweep (DBSYNC-103).
struct SweepNames {
    /// [`fold`] of every remote child of the folder that selective sync still covers (an
    /// excluded child is left out, DBSYNC-114): the prune keeps a `.cloudsc` whose folded target is in here.
    remote_child_names: HashSet<String>,
    /// Display names of the placeholders created, for the one summary event.
    created_names: Vec<String>,
}

/// Creates a placeholder for every entry of one `list_folder` page that has no local
/// representation, and records the remote child names for the prune. Split out of the
/// network loop so a listing can be injected (DBSYNC-103).
///
/// Returns the number of placeholders/folders created.
#[cfg_attr(
    not(windows),
    allow(
        unused_variables,
        reason = "state is only used by the Windows CfAPI branch"
    )
)]
fn materialize_listing_entries(
    state: &AppState,
    entries: Vec<DropboxEntry>,
    local_dir: &Path,
    include_prefixes: &[String],
    exclude_prefixes: &[String],
    names: &mut SweepNames,
    #[cfg(windows)] cfapi_active: bool,
) -> AppResult<usize> {
    let mut created = 0usize;
    // Folded once for the page, not per entry.
    let scope_filter = crate::path_util::PrefixFilter::new(include_prefixes, exclude_prefixes);
    for entry in entries {
        let tag = entry.tag;
        #[cfg(windows)]
        let content_hash = entry.content_hash;
        #[cfg(windows)]
        let rev = entry.rev;
        #[cfg(windows)]
        let size = entry.size;
        #[cfg(windows)]
        let server_modified = entry.server_modified;
        let path_display = match entry.path_display {
            Some(p) => p,
            None => continue,
        };

        let child_name = path_display
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(&path_display)
            .to_string();
        let relative = key_from_dropbox(&path_display);
        // DBSYNC-114: the prune keeps only what selective sync still covers. An existing
        // placeholder under an EXCLUDED path is no longer protected by being in the remote
        // listing (removing the synced local copy of an excluded path is the apply pass).
        // An ancestor FOLDER of an include is kept, as before: it is the way down to the
        // include. Creating new placeholders is unchanged: Synced only.
        let scope = scope_filter.scope(&relative);
        let keep_name = match scope {
            crate::path_util::PathScope::Synced => true,
            crate::path_util::PathScope::Ancestor => tag == "folder",
            crate::path_util::PathScope::Excluded => false,
        };
        if keep_name {
            names.remote_child_names.insert(fold(&child_name));
        }
        if scope != crate::path_util::PathScope::Synced {
            continue;
        }

        // `child_name` is the last segment of a remote path_display: refuse a
        // name that carries embedded separators / traversal before writing it
        // to local disk (skip the poisoned entry, don't abort the sweep).
        let placeholder_path = match safe_join(local_dir, &format!("{child_name}.cloudsc")) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(name = %child_name, error = %e, "skipping unsafe placeholder name");
                continue;
            }
        };
        let target_path = cloudsc_target_path(&placeholder_path);
        // Skip if already represented locally: as a placeholder, or as a real
        // file/dir (a hydrated folder is a real dir, so we never shadow it with
        // a `<name>.cloudsc`).
        if placeholder_path.exists() {
            // DBSYNC-66: on Windows a `.cloudsc` sidecar is always wrong (a
            // leftover from an older build or from a moment CfAPI was inactive)
            // and it shadows the native placeholder — remove it and materialize
            // natively below. On non-Windows the `.cloudsc` IS the placeholder,
            // so keep it.
            #[cfg(windows)]
            {
                if let Err(e) = fs::remove_file(&placeholder_path) {
                    tracing::warn!(name = %child_name, error = %e, "failed to remove stale .cloudsc sidecar; skipping");
                    continue;
                }
            }
            #[cfg(not(windows))]
            {
                continue;
            }
        }
        if target_path.exists() {
            continue;
        }

        // DBSYNC-59 Slice 2: with native CfAPI placeholders active, represent
        // cloud-only content the native way (like Dropbox/OneDrive) instead of a
        // `.cloudsc` sidecar: a FILE becomes a real dehydrated placeholder (cloud
        // icon), a FOLDER becomes a real directory whose children are indexed as
        // placeholders on the next sweep. The non-Windows / inactive / missing-
        // metadata paths keep `.cloudsc`.
        #[cfg(windows)]
        if cfapi_active {
            if tag == "file" {
                if let (Some(ch), Some(rv), Some(sz)) =
                    (content_hash.as_deref(), rev.as_deref(), size)
                {
                    if !ch.is_empty() && !rv.is_empty() {
                        let mts = server_modified
                            .as_deref()
                            .map(crate::remote_index::parse_rfc3339_ts_to_unix)
                            .unwrap_or(0);
                        if create_remote_only_placeholder(
                            state,
                            local_dir,
                            &child_name,
                            &relative,
                            &path_display,
                            ch,
                            rv,
                            sz,
                            mts,
                        ) {
                            created += 1;
                            names.created_names.push(child_name.clone());
                        }
                        continue; // represented natively — no `.cloudsc`
                    }
                }
                // Missing content_hash/rev/size → fall through to `.cloudsc`.
            } else if tag == "folder" {
                // A cloud-only folder is a real directory (its children surface as
                // placeholders next sweep), never a `<name>.cloudsc`.
                // DBSYNC-66 Slice 1: arm this folder's own rel BEFORE creating it —
                // the shell may churn (delete-then-recreate) placeholders while
                // materializing a restored subtree, and that churn must not be
                // read as a user delete.
                #[cfg(windows)]
                crate::cloud_filter::mark_materialization(&relative);
                match fs::create_dir_all(&target_path) {
                    Ok(()) => {
                        let _ = state.db.upsert_known_folder(&relative);
                        created += 1;
                        names.created_names.push(child_name.clone());
                        // DBSYNC-67: convert this folder to an in-sync placeholder
                        // NOW, while it is still empty — CfConvertToPlaceholder
                        // only works on an empty directory (it returns 0x8007017C
                        // once the folder holds placeholder children). Doing it
                        // here, BEFORE the recursion below materializes children,
                        // is what makes Explorer render the cloud/aggregate icon
                        // instead of a stuck "syncing" glyph.
                        #[cfg(windows)]
                        crate::cloud_filter::apply_folder_state(&target_path);
                        // DBSYNC-66: recurse into the just-created folder now so a
                        // restored/new subtree materializes fully in ONE sweep
                        // (depth-first, each folder listed once) instead of one
                        // level per scan tick — the cause of the minutes-long
                        // trickle after a cloud folder restore.
                        match normalize_dropbox_path(&relative) {
                            Ok(child_remote) => {
                                match index_remote_folder_children_as_cloudsc_placeholders_internal(
                                    state,
                                    &child_remote,
                                    &target_path,
                                ) {
                                    Ok(n) => created += n,
                                    Err(e) => {
                                        tracing::warn!(rel = %relative, error = %e, "recursive materialization of subfolder failed")
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::warn!(rel = %relative, error = %e, "recursive materialization: unsafe child path")
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(name = %child_name, error = %e, "remote-only folder: create dir failed");
                    }
                }
                continue; // represented natively — no `.cloudsc`
            }
        }

        let meta = CloudscMeta {
            version: 1,
            tag,
            remote_path_display: path_display,
        };
        write_cloudsc_placeholder_file(&placeholder_path, &meta)?;
        created += 1;
        names.created_names.push(child_name.clone());
    }
    Ok(created)
}

/// Removes every `<X>.cloudsc` in `local_dir` whose target `X` is not among
/// `remote_child_names` (already [`fold`]ed) and returns the removed target names.
///
/// Both sides are folded: the placeholder keeps the name the file system gave it (NFD on a
/// volume that preserves it) while Dropbox returns NFC, and a placeholder that differs from
/// its remote child only by Unicode form or case is the same item, not a stale one
/// (DBSYNC-103).
fn prune_stale_cloudsc_placeholders(
    local_dir: &Path,
    remote_child_names: &HashSet<String>,
) -> AppResult<Vec<String>> {
    let mut removed = Vec::new();
    for dir_entry in fs::read_dir(local_dir)
        .map_err(|e| AppError::Io(format!("failed reading local dir: {e}")))?
    {
        let Ok(dir_entry) = dir_entry else { continue };
        let name = dir_entry.file_name().to_string_lossy().to_string();
        if let Some(target) = name.strip_suffix(".cloudsc") {
            if !remote_child_names.contains(&fold(target))
                && fs::remove_file(dir_entry.path()).is_ok()
            {
                removed.push(target.to_string());
            }
        }
    }
    Ok(removed)
}

/// Materialize a remote-only FILE as a native CfAPI dehydrated placeholder (Windows,
/// when active) instead of a `.cloudsc` sidecar (DBSYNC-59 Slice 2). Creates the
/// placeholder at `local_dir\child_name` (cloud icon; hydrates on open via
/// FETCH_DATA) and records it in the index as fully-synced cloud-only content —
/// local and remote rows both carry the Dropbox `content_hash`, so:
/// - the overlay shows it synced and the remote reconciler enqueues NO eager
///   download (local hash == remote hash);
/// - a native hydration-on-open is a clean no-op (downloaded bytes hash-match);
/// - a remote delete removes it via `reconcile_remote_absent` (local_delete);
/// - a user delete of the placeholder propagates as a real Dropbox delete (it is a
///   real cloud-only file, exactly like Dropbox/OneDrive online-only files).
///
/// Returns whether the placeholder was created. If the placeholder is created but an
/// index upsert fails, it is logged (rare DB error) — the file is still represented.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn create_remote_only_placeholder(
    state: &AppState,
    local_dir: &Path,
    child_name: &str,
    rel: &str,
    path_display: &str,
    content_hash: &str,
    rev: &str,
    size: i64,
    modified_ts: i64,
) -> bool {
    // DBSYNC-66 Slice 1: arm the PARENT-folder prefix BEFORE creating the placeholder
    // — covers siblings/descendants under an actively-materializing folder, whose
    // CfAPI delete-then-recreate churn must not be read as a user delete.
    #[cfg(windows)]
    {
        let arm = rel.rsplit_once('/').map(|(p, _)| p).unwrap_or(rel);
        crate::cloud_filter::mark_materialization(arm);
    }
    if !crate::cloud_filter::create_dehydrated_placeholder(
        local_dir,
        child_name,
        path_display,
        size,
    ) {
        return false;
    }
    if let Err(e) = state
        .db
        .upsert_local_file(rel, content_hash, size, modified_ts)
    {
        tracing::warn!(rel, error = %e, "remote-only placeholder: local index upsert failed");
    }
    // DBSYNC-114: the row now describes Dropbox's content, so no first upload is owed.
    if let Err(e) = state.db.clear_upload_unconfirmed(rel) {
        tracing::warn!(rel, error = %e, "remote-only placeholder: could not clear the unconfirmed-upload marker");
    }
    if let Err(e) = state
        .db
        .upsert_remote_file(rel, content_hash, rev, modified_ts, None)
    {
        tracing::warn!(rel, error = %e, "remote-only placeholder: remote index upsert failed");
    }
    true
}

/// Near-instant materialization of a newly-appeared remote FILE as a native CfAPI
/// dehydrated placeholder (Windows, when active), driven by the longpoll delta so it
/// shows locally within seconds instead of waiting for the 5-min indexer (DBSYNC-59).
/// No-op unless: placeholders are active, selective sync includes the path, the file
/// isn't already represented locally (real file / placeholder / `.cloudsc`), and the
/// parent is a real local directory (a not-yet-materialized folder surfaces the file
/// when it is indexed/expanded). `reconcile_remote_present` has already recorded the
/// remote row; this adds the placeholder + local row.
#[cfg(windows)]
pub(crate) fn materialize_remote_only_file_if_absent(
    state: &AppState,
    filter: &crate::path_util::PrefixFilter,
    rel: &str,
    path_display: &str,
    content_hash: &str,
    rev: &str,
    size: i64,
    modified_ts: i64,
) {
    if content_hash.is_empty() || rev.is_empty() {
        return;
    }
    let Ok(Some(folder)) = state.db.get_sync_folder() else {
        return;
    };
    if !crate::cloud_filter::placeholders_active(&folder) {
        return;
    }
    // The caller's per-batch filter (DBSYNC-114): not rebuilt from the database per entry.
    if !filter.file_synced(rel) {
        return;
    }
    let root = Path::new(&folder);
    let Ok(abs) = safe_join(root, rel) else {
        return;
    };
    // Already represented locally (real file, placeholder, or `.cloudsc`) → nothing to do.
    if abs.exists() || with_cloudsc_suffix(&abs).exists() {
        return;
    }
    let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) else {
        return;
    };
    if !parent.is_dir() {
        return; // parent folder not materialized yet — the indexer handles it
    }
    let name = name.to_string_lossy().to_string();
    // DBSYNC-66 Slice 1: arm rel's parent prefix before materializing (belt-and-
    // braces alongside the arm inside `create_remote_only_placeholder` itself, since
    // this is a distinct materialization driver per the Slice 1 plan).
    #[cfg(windows)]
    {
        let arm = rel.rsplit_once('/').map(|(p, _)| p).unwrap_or(rel);
        crate::cloud_filter::mark_materialization(arm);
    }
    if create_remote_only_placeholder(
        state,
        parent,
        &name,
        rel,
        path_display,
        content_hash,
        rev,
        size,
        modified_ts,
    ) {
        emit_placeholder_changed(&[name], &[]);
    }
}

/// Near-instant local prune for a remotely-deleted FILE (Windows), driven by the
/// longpoll delta. A native CfAPI placeholder is removed by `reconcile_remote_absent`
/// (its `local_delete` job); this additionally removes a legacy `<rel>.cloudsc`
/// sidecar so it disappears within seconds instead of waiting for the 5-min prune
/// (DBSYNC-59). No-op if no `.cloudsc` sidecar exists.
#[cfg(windows)]
pub(crate) fn prune_cloudsc_sidecar_for(state: &AppState, rel: &str) {
    let Ok(Some(folder)) = state.db.get_sync_folder() else {
        return;
    };
    let root = Path::new(&folder);
    let Ok(abs) = safe_join(root, rel) else {
        return;
    };
    let cloudsc = with_cloudsc_suffix(&abs);
    if cloudsc.exists() && fs::remove_file(&cloudsc).is_ok() {
        let name = abs
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| rel.to_string());
        emit_placeholder_changed(&[], &[name]);
    }
}

/// Emits a single `placeholder-changed` event summarising the `.cloudsc`
/// placeholders created/removed during one index sweep, so the flyout Activité
/// feed can show them (DBSYNC-45). No-ops when nothing changed or no `AppHandle`
/// is set. Emitting a summary (not per-file) avoids flooding the event bus on a
/// large initial index.
fn emit_placeholder_changed(created: &[String], removed: &[String]) {
    if created.is_empty() && removed.is_empty() {
        return;
    }
    let Some(handle) = crate::state::APP_HANDLE.get() else {
        return;
    };
    let payload = serde_json::json!({ "created": created, "removed": removed });
    if handle
        .emit_to(
            EventTarget::webview_window("main"),
            "placeholder-changed",
            payload.clone(),
        )
        .is_err()
    {
        let _ = handle.emit("placeholder-changed", payload);
    }
}

/// Discovers new remote content in every folder that already exists locally as a
/// real directory (the sync root plus any hydrated folder) and creates a
/// `.cloudsc` placeholder for each remote child — file OR folder — that is not
/// already represented locally.
///
/// This keeps the "folder = single `.cloudsc` placeholder" model: we only index
/// inside real directories, never descending into unopened folder placeholders
/// (they are files, so `WalkDir` doesn't recurse into them, and a hydrated folder
/// is a real dir that `target_path.exists()` already protects from being shadowed).
/// A brand-new remote folder therefore surfaces as `<name>.cloudsc` under its
/// (real) parent, exactly like a new remote file.
pub(crate) fn index_materialized_folders_as_cloudsc_placeholders_internal(
    state: &AppState,
) -> AppResult<usize> {
    // DBSYNC-98: the sync-folder pipeline does not run on macOS (`platform`).
    if !crate::platform::sidecar_pipeline() {
        return Ok(0);
    }
    let sync_folder_str = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;
    let sync_folder = PathBuf::from(&sync_folder_str);
    fs::create_dir_all(&sync_folder)
        .map_err(|e| AppError::Io(format!("failed creating sync folder: {e}")))?;

    let mut created = 0usize;
    for entry in WalkDir::new(&sync_folder)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_dir() {
            continue;
        }
        let dir = entry.path();
        let rel = key_from_disk(&sync_folder, dir)?; // "" for the sync root itself
                                                     // "" for root, "/Cocina", ...; a malformed path skips this folder only.
        let remote_path = match normalize_dropbox_path(&rel) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(rel = %rel, error = %e, "skipping folder with unsafe path");
                continue;
            }
        };
        match index_remote_folder_children_as_cloudsc_placeholders_internal(
            state,
            &remote_path,
            dir,
        ) {
            Ok(n) => created += n,
            // One unreadable folder must not abort the whole sweep.
            Err(e) => {
                tracing::error!(remote_path = %remote_path, error = %e, "index remote folder failed")
            }
        }
    }

    // DBSYNC-67: if this sweep materialized new placeholders, the aggregate cloud
    // state of the folders holding them has changed — but Explorer caches the
    // folder overlay and won't re-query it until a restart. Nudge the shell to
    // re-render every known folder now so they drop the stale "syncing" glyph and
    // show the cloud/aggregate icon promptly (windows-gated; near-free no-op for
    // folders whose overlay is already correct).
    #[cfg(windows)]
    if created > 0 {
        crate::cloud_filter::notify_shell_folders_changed(
            Some(&sync_folder_str),
            &state.db.list_known_folders().unwrap_or_default(),
        );
    }

    Ok(created)
}

pub(crate) fn list_cloudsc_placeholders(
    state: &AppState,
    limit: usize,
) -> AppResult<Vec<CloudscPlaceholderInfo>> {
    // DBSYNC-98: the sync-folder pipeline does not run on macOS (`platform`).
    if !crate::platform::sidecar_pipeline() {
        return Ok(Vec::new());
    }
    let sync_folder_str = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;
    let sync_folder = PathBuf::from(sync_folder_str);

    let mut out: Vec<CloudscPlaceholderInfo> = Vec::new();
    for entry in WalkDir::new(&sync_folder).min_depth(1) {
        let entry = entry.map_err(|e| AppError::Io(format!("walk dir error: {e}")))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy();
        if !file_name.ends_with(".cloudsc") {
            continue;
        }
        if out.len() >= limit {
            break;
        }
        let placeholder_path = entry.path();
        let meta = read_cloudsc_placeholder_file(placeholder_path)?;
        let local_rel = key_from_disk(&sync_folder, placeholder_path)?;
        out.push(CloudscPlaceholderInfo {
            local_path_display: local_rel,
            tag: meta.tag,
            remote_path_display: meta.remote_path_display,
        });
    }
    Ok(out)
}

/// Relative paths of every `.cloudsc` sidecar under the sync root, spelled exactly as
/// the file system spells them — suffix included.
///
/// A cheap sibling of [`list_cloudsc_placeholders`]. That one parses every placeholder
/// file to recover its `tag` and `remote_path_display`; a badge needs neither, and the
/// overlay refresh runs on every pass of the sync queue, so paying N file reads there
/// would be N reads per refresh for data nobody looks at.
///
/// **The `.cloudsc` suffix stays on.** Until DBSYNC-123 the macOS Finder Sync extension looked
/// keys up verbatim, as the path relative to the sync root appears on disk, so a key without the
/// suffix never matched (DBSYNC-80). A future badge reader must be given the same keys.
///
/// Folder placeholders are included: a dehydrated directory is itself a regular file on
/// disk holding the placeholder record, so `is_file()` accepts both kinds.
pub(crate) fn list_cloudsc_placeholder_rels(state: &AppState) -> AppResult<Vec<String>> {
    // No sync folder configured yet means no placeholders, not an error — unlike
    // `list_cloudsc_placeholders`, this runs unattended from the overlay refresh.
    let Some(sync_folder_str) = state.db.get_sync_folder()? else {
        return Ok(Vec::new());
    };
    let sync_folder = PathBuf::from(sync_folder_str);

    let mut out: Vec<String> = Vec::new();
    for entry in WalkDir::new(&sync_folder).min_depth(1) {
        // One unreadable directory is an environment problem, not a reason to leave
        // every badge in the folder unset: skip it and keep walking. A failure to make
        // the path relative would instead be a broken invariant (the entry came from a
        // walk rooted at `sync_folder`), so that one propagates.
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file() {
            continue;
        }
        if !entry.file_name().to_string_lossy().ends_with(".cloudsc") {
            continue;
        }
        out.push(key_from_disk(&sync_folder, entry.path())?);
    }
    Ok(out)
}

/// Pure check behind [`hydrate_cloudsc_placeholder_internal`] (DBSYNC-114 H3/H5): `Err` when
/// the placeholder at `placeholder_rel` (with or without its `.cloudsc` suffix) stands for a
/// path selective sync does not cover. A file placeholder must be [`PathScope::Synced`]; a
/// folder placeholder may also be an `Ancestor` of an include (expanding it is the way down to
/// the included folder), but never `Excluded`.
pub(crate) fn hydration_refusal(
    filter: &crate::path_util::PrefixFilter,
    placeholder_rel: &str,
    tag: &str,
) -> AppResult<()> {
    use crate::path_util::PathScope;
    let target = placeholder_rel
        .strip_suffix(".cloudsc")
        .unwrap_or(placeholder_rel);
    let allowed = match filter.scope(target) {
        PathScope::Synced => true,
        PathScope::Ancestor => tag != "file",
        PathScope::Excluded => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(AppError::Sync(format!(
            "{target} is excluded by selective sync; its placeholder is left as it is"
        )))
    }
}

pub(crate) fn hydrate_cloudsc_placeholder_internal(
    state: &AppState,
    placeholder_local_rel_path: &str,
) -> AppResult<usize> {
    // DBSYNC-98: the sync-folder pipeline does not run on macOS (`platform`).
    if !crate::platform::sidecar_pipeline() {
        return Err(AppError::Sync(crate::platform::NO_SIDECARS.to_string()));
    }
    let sync_folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;

    // `placeholder_local_rel_path` is frontend/IPC-supplied — validate it can't
    // escape the sync root before touching the filesystem.
    let placeholder_path = safe_join(Path::new(&sync_folder), placeholder_local_rel_path)?;
    if !placeholder_path.exists() {
        // Idempotent no-op: a missing `.cloudsc` means there is nothing to hydrate.
        // This happens legitimately when the file was already hydrated, or — after the
        // DBSYNC-59 transition — when it was converted to a native CfAPI placeholder,
        // so the old `.cloudsc` no longer exists. Failing here would strand a stale
        // `hydrate_cloudsc` job in `failed` forever (retry always re-fails), which
        // keeps `latest_failed_error` set and pins the tray to the Error state
        // (DBSYNC-32). Nothing is downloaded or deleted, so this is data-safe.
        tracing::info!(
            placeholder = %placeholder_local_rel_path,
            "hydrate_cloudsc: placeholder already gone, treating as no-op"
        );
        return Ok(0);
    }

    let meta = read_cloudsc_placeholder_file(&placeholder_path)?;
    let target_path = cloudsc_target_path(&placeholder_path);

    // DBSYNC-114 H3/H5: an excluded placeholder is left exactly as it is. Checked before
    // anything is created or removed: hydrating a FOLDER placeholder creates a real directory
    // first, and an empty real directory in the excluded zone is a stray the engine would
    // then have to explain.
    hydration_refusal(
        &crate::path_util::PrefixFilter::load(&state.db)?,
        placeholder_local_rel_path,
        &meta.tag,
    )?;

    if meta.tag == "file" {
        download_remote_file_internal(state, &meta.remote_path_display)?;
        fs::remove_file(&placeholder_path)
            .map_err(|e| AppError::Io(format!("failed removing placeholder: {e}")))?;
        Ok(1)
    } else {
        fs::create_dir_all(&target_path)
            .map_err(|e| AppError::Io(format!("failed creating hydrated folder: {e}")))?;
        fs::remove_file(&placeholder_path)
            .map_err(|e| AppError::Io(format!("failed removing folder placeholder: {e}")))?;

        index_remote_folder_children_as_cloudsc_placeholders_internal(
            state,
            &meta.remote_path_display,
            &target_path,
        )
    }
}

/// Free up space (DBSYNC-33): replace a fully-synced local file — or every synced
/// file under a folder — with a `.cloudsc` placeholder and delete the local copy.
///
/// The local delete must NEVER be propagated as a Dropbox delete. Two independent
/// guards ensure that: the `local_file_index` row is removed and the `.cloudsc`
/// is written BEFORE the file is deleted, so (a) the scan/watcher never sees a
/// *tracked-file* deletion and (b) the DBSYNC-45 `placeholder_exists` guard
/// suppresses any remote delete. A file with unsynced local changes is refused
/// (single file) or skipped (folder) so no data is lost.
pub(crate) fn dehydrate_path_internal(state: &AppState, rel: &str) -> AppResult<usize> {
    // DBSYNC-98: the sync-folder pipeline does not run on macOS (`platform`).
    if !crate::platform::sidecar_pipeline() {
        return Err(AppError::Sync(crate::platform::NO_SIDECARS.to_string()));
    }
    let sync_folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;
    let root = PathBuf::from(&sync_folder);
    let abs = safe_join(&root, rel)?;

    let mut created: Vec<String> = Vec::new();
    if abs.is_dir() {
        // DBSYNC-59 Slice 2: with native CfAPI placeholders active, free space the
        // native way — recursively dehydrate the folder's files into real placeholders
        // (cloud icon), keeping the directory structure (like Dropbox/OneDrive), rather
        // than collapsing to a single `<folder>.cloudsc`.
        #[cfg(windows)]
        let used_cfapi = if crate::cloud_filter::placeholders_active(&root.to_string_lossy()) {
            let mut freed = dehydrate_folder_cfapi(state, &root, rel)?;
            created.append(&mut freed);
            true
        } else {
            false
        };
        #[cfg(not(windows))]
        let used_cfapi = false;

        if !used_cfapi {
            // Collapse the whole folder into a single `<folder>.cloudsc` — the exact
            // inverse of folder hydration (which lazily re-expands one level). Rejects
            // the whole folder (touching nothing) if any file is unsynced; degrades to
            // per-file placeholders if a file is locked (DBSYNC-54).
            let mut placeholders = dehydrate_folder_collapse(state, &root, rel)?;
            created.append(&mut placeholders);
        }
    } else if abs.is_file() {
        // Already a native CfAPI dehydrated placeholder → cloud-only already; nothing
        // to free. Return before `dehydrate_one_file`, whose `is_file_fully_synced`
        // re-hash would OPEN it and trigger a recall/hydration (DBSYNC-59).
        #[cfg(windows)]
        if crate::path_util::is_dehydrated_placeholder(&abs) {
            return Ok(0);
        }
        if dehydrate_one_file(state, &root, rel)? {
            created.push(rel.to_string());
        } else {
            return Err(AppError::Sync(format!(
                "cannot free up space: '{rel}' is not fully synced"
            )));
        }
    } else {
        return Err(AppError::Sync(format!("path not found: {rel}")));
    }

    let count = created.len();
    if count > 0 {
        emit_placeholder_changed(&created, &[]);
        crate::overlay_state::refresh_overlay_state_internal(state);
        tracing::info!(count, "dehydrated (freed up space)");
    }
    Ok(count)
}

/// Is `rel` a fully-synced tracked file? i.e. present in the local index, with a
/// known remote copy, AND the ACTUAL on-disk bytes hash equal to the last-synced
/// remote hash. The on-disk re-hash is the AUTHORITATIVE freshness check (never
/// trust the possibly-stale index row): a file edited but not yet re-indexed by
/// the watcher/scan must not be treated as synced, or dehydrating it would
/// permanently lose the edit (index-freshness TOCTOU). Returns `Err` only if the
/// file can't be read.
fn is_file_fully_synced(state: &AppState, root: &Path, rel: &str) -> AppResult<bool> {
    if state.db.get_local_file(rel)?.is_none() {
        return Ok(false);
    }
    let Some(remote) = state.db.get_remote_file(rel)? else {
        return Ok(false);
    };
    let abs = safe_join(root, rel)?;
    let (on_disk_hash, _size, _mtime) = hash_file(&abs)?;
    Ok(on_disk_hash == remote.content_hash)
}

/// `<abs>.cloudsc` — the placeholder path for a file/folder at `abs`.
fn with_cloudsc_suffix(abs: &Path) -> PathBuf {
    let mut s = abs.to_path_buf().into_os_string();
    s.push(".cloudsc");
    PathBuf::from(s)
}

/// Write the `<abs>.cloudsc` placeholder for a synced file `rel`, recreating its
/// parent directory if a collapse attempt removed it (degrade path).
fn write_file_placeholder(root: &Path, rel: &str) -> AppResult<()> {
    let path = with_cloudsc_suffix(&safe_join(root, rel)?);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| AppError::Io(format!("failed creating dir for placeholder: {e}")))?;
    }
    let meta = CloudscMeta {
        version: 1,
        tag: "file".to_string(),
        remote_path_display: normalize_dropbox_path(rel)?,
    };
    write_cloudsc_placeholder_file(&path, &meta)
}

/// Dehydrate a single file iff it is fully synced. Returns `Ok(true)` if
/// dehydrated, `Ok(false)` if not synced (skipped, untouched). The ORDER of the
/// mutations is load-bearing. If the OS refuses to delete the file (locked / in
/// use), the placeholder + untrack are rolled back so the file is left fully
/// synced (never an orphan placeholder over a still-present file).
fn dehydrate_one_file(state: &AppState, root: &Path, rel: &str) -> AppResult<bool> {
    if !is_file_fully_synced(state, root, rel)? {
        return Ok(false); // unsynced (or index-stale) local edit — keep the file
    }

    // DBSYNC-59 Slice 2: when native CfAPI placeholders are active (packaged Windows
    // with a live hydration connection), free space by replacing the file with a real
    // dehydrated placeholder at the SAME path — it gets the native cloud icon and
    // hydrates on open — instead of a `.cloudsc` sidecar. Elsewhere, fall back to
    // `.cloudsc`.
    #[cfg(windows)]
    {
        if crate::cloud_filter::placeholders_active(&root.to_string_lossy()) {
            return dehydrate_one_file_cfapi(state, root, rel);
        }
    }

    let abs = safe_join(root, rel)?;
    let row = state
        .db
        .get_local_file(rel)?
        .ok_or_else(|| AppError::Sync(format!("missing index row for {rel}")))?;
    let placeholder_path = with_cloudsc_suffix(&abs);

    // 1) Write the placeholder + 2) untrack BEFORE deleting, so a concurrent
    //    scan/watcher tick can't remote-delete this path.
    write_file_placeholder(root, rel)?;
    state.db.remove_local_file(rel)?;
    // 3) Delete the local file; on failure, restore the fully-synced state.
    if let Err(e) = fs::remove_file(&abs) {
        let _ = fs::remove_file(&placeholder_path);
        state
            .db
            .upsert_local_file(rel, &row.hash, row.size_bytes, row.modified_ts)?;
        return Err(AppError::Io(format!(
            "failed removing local file for dehydrate: {e}"
        )));
    }
    Ok(true)
}

/// Free a single fully-synced file by replacing it with a native CfAPI dehydrated
/// placeholder at the SAME path (DBSYNC-59 Slice 2). The caller has already verified
/// `rel` is fully synced, so the bytes are safely on Dropbox.
///
/// Delegates to [`dehydrate_file_atomic`] (DBSYNC-64): the real file is moved aside
/// rather than deleted, so a failed `CfCreatePlaceholders` call (observed live as
/// `HRESULT(0x8007017C)`) restores the original file instead of losing it. On
/// success the row is re-tracked with the original sha256 so a later native
/// hydration-on-open (which does NOT pass through our index-updating download) is a
/// clean no-op: the hydrated bytes equal the remote, so no re-upload.
#[cfg(windows)]
fn dehydrate_one_file_cfapi(state: &AppState, root: &Path, rel: &str) -> AppResult<bool> {
    let abs = safe_join(root, rel)?;
    let row = state
        .db
        .get_local_file(rel)?
        .ok_or_else(|| AppError::Sync(format!("missing index row for {rel}")))?;
    let remote_path = normalize_dropbox_path(rel)?;
    let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) else {
        return Err(AppError::Sync(format!("invalid path for dehydrate: {rel}")));
    };
    let name = name.to_string_lossy().to_string();

    dehydrate_file_atomic(state, rel, &abs, &row, || {
        crate::cloud_filter::create_dehydrated_placeholder(
            parent,
            &name,
            &remote_path,
            row.size_bytes,
        )
    })
}

/// Atomically replace a real, fully-synced file at `abs` with a dehydrated placeholder
/// produced by `create_placeholder`. The file is MOVED ASIDE first, so a FAILED
/// placeholder op restores the original — a failed CfAPI op never loses the file
/// (DBSYNC-64). Untracks before touching the file (DBSYNC-45 remove->create guard);
/// re-tracks with the original hash on both success and restore.
fn dehydrate_file_atomic(
    state: &AppState,
    rel: &str,
    abs: &Path,
    row: &crate::storage::db::FileIndexRow,
    create_placeholder: impl FnOnce() -> bool,
) -> AppResult<bool> {
    let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) else {
        return Err(AppError::Sync(format!("invalid path for dehydrate: {rel}")));
    };
    let name = name.to_string_lossy();
    let aside = parent.join(format!("{name}{DEHYDRATE_ASIDE_SUFFIX}"));

    // 1) Untrack BEFORE touching the file so the remove→create window can't
    //    remote-delete it (DBSYNC-45).
    state.db.remove_local_file(rel)?;

    // 2) Move the real file aside (CfCreatePlaceholders/equivalent requires the
    //    target path to not already exist).
    if let Err(e) = fs::rename(abs, &aside) {
        // Couldn't move it (locked / in use) — restore the fully-synced state.
        state
            .db
            .upsert_local_file(rel, &row.hash, row.size_bytes, row.modified_ts)?;
        return Err(AppError::Io(format!(
            "failed moving local file aside for dehydrate: {e}"
        )));
    }

    // 3) Create the placeholder at the now-free `abs` path.
    if create_placeholder() {
        // Success — the placeholder now represents the file; drop the aside copy
        // (that's the point of dehydration) and re-track with the ORIGINAL sha256
        // so a later native hydration-on-open is a clean no-op.
        let _ = fs::remove_file(&aside);
        state
            .db
            .upsert_local_file(rel, &row.hash, row.size_bytes, row.modified_ts)?;
        Ok(true)
    } else {
        // Placeholder creation failed — restore the original file so nothing is
        // ever lost (DBSYNC-64). Only re-track when the restore actually put the file
        // back at `abs`: if the restore rename ALSO fails, `abs` is absent (bytes are
        // at `aside`), and re-tracking a now-absent path would make the next scan read
        // it as a single-file deletion and propagate a spurious remote delete of the
        // still-intact Dropbox copy. Leave it untracked in that critical case.
        match fs::rename(&aside, abs) {
            Ok(()) => {
                state
                    .db
                    .upsert_local_file(rel, &row.hash, row.size_bytes, row.modified_ts)?;
            }
            Err(e) => {
                tracing::error!(
                    rel,
                    aside = %aside.display(),
                    error = %e,
                    "CRITICAL: dehydrate placeholder creation failed AND restoring the \
                     original file failed; the file's bytes are still safe at the \
                     .dbsync-dehydrate.tmp aside path and must be recovered manually. \
                     Left untracked so the scan does not remote-delete the good cloud copy."
                );
            }
        }
        Err(AppError::Io(format!(
            "failed creating dehydrated placeholder for {rel}; local file restored"
        )))
    }
}

/// Startup sweep (DBSYNC-64): recover any `<name>DEHYDRATE_ASIDE_SUFFIX` files left
/// behind by [`dehydrate_file_atomic`] when the process was killed/crashed mid-swap
/// (between the move-aside and the aside's cleanup/restore). For each stray aside:
/// - its `original` path is ABSENT → the aside is the file's only surviving copy
///   (killed before/at placeholder creation, or the restore-rename never completed)
///   → rename it back to `original` to recover the data.
/// - its `original` path exists → the placeholder was already created and this is
///   just a redundant aside copy the success-path cleanup never got to remove →
///   delete it.
///
/// Fails soft: a walk error or a single entry's rename/remove error is logged and
/// skipped, never aborting the whole sweep — and never acting on an entry that
/// couldn't be read. Does not touch the local index; a recovered `original` is
/// picked up as a normal file by the next scan. Returns the count of asides handled.
pub(crate) fn recover_stray_dehydrate_asides(state: &AppState) -> AppResult<usize> {
    // DBSYNC-98: the sync-folder pipeline does not run on macOS (`platform`).
    if !crate::platform::sidecar_pipeline() {
        return Ok(0);
    }
    let Some(sync_folder) = state.db.get_sync_folder()? else {
        return Ok(0);
    };
    let root = PathBuf::from(sync_folder);
    if !root.is_dir() {
        return Ok(0);
    }

    let mut handled = 0usize;
    for entry in WalkDir::new(&root) {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(error = %e, "recover_stray_dehydrate_asides: walk entry failed, skipping");
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let aside = entry.path();
        let Some(name) = aside.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        let Some(original_name) = name.strip_suffix(DEHYDRATE_ASIDE_SUFFIX) else {
            continue;
        };
        let Some(parent) = aside.parent() else {
            continue;
        };
        let original = parent.join(original_name);

        if original.exists() {
            match fs::remove_file(aside) {
                Ok(()) => {
                    tracing::info!(aside = %aside.display(), "cleaned stray dehydration aside");
                    handled += 1;
                }
                Err(e) => {
                    tracing::error!(aside = %aside.display(), error = %e, "recover_stray_dehydrate_asides: failed removing stray aside");
                }
            }
        } else {
            match fs::rename(aside, &original) {
                Ok(()) => {
                    tracing::warn!(original = %original.display(), "recovered interrupted dehydration aside");
                    handled += 1;
                }
                Err(e) => {
                    tracing::error!(aside = %aside.display(), original = %original.display(), error = %e, "recover_stray_dehydrate_asides: failed restoring interrupted dehydration aside");
                }
            }
        }
    }
    Ok(handled)
}

/// Free space on a folder the native CfAPI way (DBSYNC-59 Slice 2): recursively turn
/// each fully-synced file under `folder_rel` into a dehydrated placeholder (cloud
/// icon), keeping the real directory structure — the Dropbox/OneDrive model, not the
/// `.cloudsc` single-entry collapse. Unsynced files (unsaved local edits) and already-
/// dehydrated files are skipped, never lost. Fails CLOSED on a walk error (never act
/// on a partial enumeration). The full subtree is enumerated BEFORE any mutation so a
/// remove+recreate never perturbs the in-flight walk. Returns the freed rels.
#[cfg(windows)]
fn dehydrate_folder_cfapi(
    state: &AppState,
    root: &Path,
    folder_rel: &str,
) -> AppResult<Vec<String>> {
    if folder_rel.is_empty() {
        return Err(AppError::Sync(
            "cannot free up space on the sync root itself".to_string(),
        ));
    }
    let abs = safe_join(root, folder_rel)?;

    let mut files: Vec<String> = Vec::new();
    for entry in WalkDir::new(&abs) {
        let entry = entry.map_err(|e| {
            AppError::Io(format!(
                "cannot free up space: could not fully read folder '{folder_rel}' ({e}); nothing changed"
            ))
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        // Skip-on-failure, not `?`: one unreadable entry must not abort the walk.
        let file_rel = match key_from_disk(root, entry.path()) {
            Ok(r) => r,
            Err(_) => continue,
        };
        if file_rel.ends_with(".cloudsc") || is_ignored_local_path(&file_rel) {
            continue;
        }
        // Already cloud-only — never re-hash it (that would hydrate it).
        if crate::path_util::is_dehydrated_placeholder(entry.path()) {
            continue;
        }
        files.push(file_rel);
    }

    let mut freed = Vec::new();
    for file_rel in files {
        // dehydrate_one_file routes to the CfAPI path (active here); Ok(false) means an
        // unsynced file to keep (never lost).
        if dehydrate_one_file(state, root, &file_rel)? {
            freed.push(file_rel);
        }
    }
    Ok(freed)
}

/// Collapse a fully-synced folder into a single `<folder>.cloudsc` (`tag:
/// "folder"`) — the inverse of folder hydration (DBSYNC-54). Returns the rel(s)
/// that became placeholders.
///
/// Rejects the WHOLE folder (touching nothing) if it contains any file that isn't
/// safe to delete: `.cloudsc` placeholders and ignored/ephemeral files are fine,
/// but any unsynced/untracked user file aborts so no edit is ever lost.
///
/// Robustness (per PO): a file the OS won't delete (locked / in use) is left fully
/// synced — its untrack is rolled back — and the operation degrades to per-file
/// dehydration of the deletable siblings (folder kept, NO folder placeholder).
///
/// The local delete must NEVER propagate to Dropbox: every file is untracked
/// before it is deleted, and the folder rows are untracked before the dirs are
/// removed (a leftover subfolder row would make `process_known_folder_deletion`
/// fire a RECURSIVE remote delete).
fn dehydrate_folder_collapse(
    state: &AppState,
    root: &Path,
    folder_rel: &str,
) -> AppResult<Vec<String>> {
    // Never collapse the sync root itself — that would delete the whole sync folder.
    if folder_rel.is_empty() {
        return Err(AppError::Sync(
            "cannot free up space on the sync root itself".to_string(),
        ));
    }
    let abs = safe_join(root, folder_rel)?;

    // Phase 1 — enumerate the subtree, FAIL CLOSED. Any walk error aborts before we
    // mutate anything: proceeding on an incomplete enumeration could later delete a
    // file we never untracked (→ a remote delete) or lose an unsynced file we never
    // got to reject. Collect the verified files, the existing `.cloudsc` children,
    // and the directories (to remove empty-only). Any unsynced/untracked user file
    // rejects the WHOLE folder.
    let mut files: Vec<(String, crate::storage::db::FileIndexRow)> = Vec::new();
    let mut cloudsc_children: Vec<PathBuf> = Vec::new();
    let mut dirs: Vec<(usize, PathBuf)> = Vec::new();
    for entry in WalkDir::new(&abs) {
        let entry = entry.map_err(|e| {
            AppError::Io(format!(
                "cannot free up space: could not fully read folder '{folder_rel}' ({e}); nothing was changed"
            ))
        })?;
        let ft = entry.file_type();
        if ft.is_dir() {
            dirs.push((entry.depth(), entry.path().to_path_buf()));
            continue;
        }
        if !ft.is_file() {
            continue; // symlink/other — left in place; it blocks the collapse (→ degrade)
        }
        // Skip-on-failure, not `?`: one unreadable entry must not abort the walk.
        let file_rel = match key_from_disk(root, entry.path()) {
            Ok(r) => r,
            Err(_) => continue,
        };
        if file_rel.ends_with(".cloudsc") {
            cloudsc_children.push(entry.path().to_path_buf());
            continue;
        }
        if is_ignored_local_path(&file_rel) {
            continue; // ignored/ephemeral — not deleted; blocks the collapse (→ degrade)
        }
        if !is_file_fully_synced(state, root, &file_rel)? {
            return Err(AppError::Sync(format!(
                "cannot free up space: folder '{folder_rel}' has unsynced changes in '{file_rel}'; sync it first"
            )));
        }
        let row = state
            .db
            .get_local_file(&file_rel)?
            .ok_or_else(|| AppError::Sync(format!("missing index row for {file_rel}")))?;
        files.push((file_rel, row));
    }

    // Phase 2 — delete each verified file (untrack-before-delete + rollback on
    // failure). A file the OS won't delete is re-tracked and left fully synced.
    let mut deleted: Vec<String> = Vec::new();
    let mut any_failed = false;
    for (file_rel, row) in &files {
        // Re-verify immediately before deleting. Phase 1's full-subtree re-hash can
        // take a while on a large folder, and a file verified early may have been
        // edited since — never delete one that no longer matches remote (that edit
        // isn't uploaded yet). Keep it synced and degrade to per-file for the rest.
        if !is_file_fully_synced(state, root, file_rel)? {
            return degrade_to_per_file(root, &deleted);
        }
        state.db.remove_local_file(file_rel)?;
        match fs::remove_file(safe_join(root, file_rel)?) {
            Ok(()) => deleted.push(file_rel.clone()),
            Err(e) => {
                state
                    .db
                    .upsert_local_file(file_rel, &row.hash, row.size_bytes, row.modified_ts)?;
                any_failed = true;
                tracing::warn!(path = %file_rel, error = %e, "dehydrate: file locked, left synced");
            }
        }
    }
    // A locked file → don't attempt the collapse; degrade to per-file for the rest.
    if any_failed {
        return degrade_to_per_file(root, &deleted);
    }

    // Remove the already-dehydrated `.cloudsc` children (subsumed by the folder
    // placeholder). If one won't delete, degrade rather than half-collapse.
    for p in &cloudsc_children {
        if fs::remove_file(p).is_err() {
            return degrade_to_per_file(root, &deleted);
        }
    }

    // Untrack the subtree's folder rows BEFORE removing the dirs — a surviving
    // subfolder row would make `process_known_folder_deletion` fire a RECURSIVE
    // remote delete.
    untrack_folders_subtree(state, folder_rel)?;

    // Remove directories deepest-first, EMPTY-ONLY (`remove_dir`, never a blanket
    // `remove_dir_all`). A dir left non-empty by a file that arrived after Phase 1,
    // or by an ignored/symlink entry, simply isn't removed — so that content is
    // preserved instead of being blown away.
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, dir) in &dirs {
        let _ = fs::remove_dir(dir); // ignores "directory not empty"
    }

    if abs.exists() {
        // The folder couldn't be fully emptied (a concurrent/ignored/symlink entry
        // remains) → degrade: represent what we freed as per-file placeholders. The
        // folder stays and is re-tracked by the next sweep.
        return degrade_to_per_file(root, &deleted);
    }

    // Fully collapsed → a single folder placeholder.
    let meta = CloudscMeta {
        version: 1,
        tag: "folder".to_string(),
        remote_path_display: normalize_dropbox_path(folder_rel)?,
    };
    write_cloudsc_placeholder_file(&with_cloudsc_suffix(&abs), &meta)?;
    Ok(vec![folder_rel.to_string()])
}

/// Write a per-file `.cloudsc` for each already-deleted file (recreating parent
/// dirs a collapse attempt may have removed). Used when a folder can't be cleanly
/// collapsed; the freed files are represented individually and the folder is kept.
fn degrade_to_per_file(root: &Path, deleted: &[String]) -> AppResult<Vec<String>> {
    for file_rel in deleted {
        write_file_placeholder(root, file_rel)?;
    }
    Ok(deleted.to_vec())
}

/// Remove every `known_folders` row for `folder_rel` and anything beneath it
/// (`folder_rel/…`). Keys are `/`-canonical, so a lexical prefix match is exact.
pub(crate) fn untrack_folders_subtree(state: &AppState, folder_rel: &str) -> AppResult<()> {
    let prefix = format!("{folder_rel}/");
    for folder in state.db.list_known_folders()? {
        if folder == folder_rel || folder.starts_with(&prefix) {
            state.db.remove_known_folder(&folder)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// DBSYNC-114: applying an exclusion to the local copy
// ---------------------------------------------------------------------------

/// What one [`apply_exclusions`] pass did. Every path is an index key (`/`-separated).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ExclusionReport {
    /// Fully synced files unlinked, `.cloudsc` placeholders removed, and (with a trailing
    /// `/`) emptied directories removed.
    pub removed: Vec<String>,
    /// Files left on disk because removing them could lose data: unsynced edits, or files
    /// the index never knew (including a file moved in from elsewhere).
    pub kept: Vec<String>,
    /// Paths skipped because a queued or running job names them, or a parent of them.
    pub busy: Vec<String>,
    /// Things that went wrong (unreadable file, unlink refused); the pass carries on.
    pub errors: Vec<String>,
    /// How many kept files this pass logged for the first time (the rest were already
    /// reported by an earlier pass of this process). Bookkeeping for the log cap only.
    pub logged_new: usize,
}

impl ExclusionReport {
    pub(crate) fn is_empty(&self) -> bool {
        self.removed.is_empty()
            && self.kept.is_empty()
            && self.busy.is_empty()
            && self.errors.is_empty()
    }
}

/// Per-pass cap on newly logged kept files, so a large unsynced folder in the excluded zone
/// does not write one WARN line per file at once.
const KEPT_LOG_CAP: usize = 20;

/// `app_config` key holding the filter signature whose excluded-zone remote rows were last
/// dropped completely. See [`apply_exclusions`].
pub(crate) const REMOTE_ROWS_CLEANED_KEY: &str = "selective_sync_remote_rows_cleaned";

/// Removes the synced local copy of everything selective sync no longer covers (DBSYNC-114
/// decision A; under an include list, of everything outside the include entries).
///
/// **Never a remote operation.** Every file is UNTRACKED before it is unlinked, so neither
/// the scan nor the watcher can read its absence as a deletion, and afterwards the index rows
/// of the excluded zone are dropped. Order and safety rules, each load-bearing:
///
/// - A file is unlinked only if [`is_file_fully_synced`] re-hashed it against the remote
///   copy. If the unlink fails the untrack is rolled back, as in [`dehydrate_one_file`].
/// - An unsynced or untracked file is KEPT and logged at WARN. Its index rows are dropped, so
///   after an un-exclude the scan meets it as a brand-new file: it enqueues the upload AND
///   records the path in `unconfirmed_uploads`, which keeps the upload's clobber guard armed
///   (`upload_guard_applies`). At drain time the upload looks up what Dropbox holds at that
///   path; when it is a different file, the local bytes are moved aside to a conflicted copy
///   (renamed, never copied and unlinked), the path is released to Dropbox's version, a
///   conflict row is recorded, and the job ends `done` (nothing is overwritten or deleted).
///   The limits are exact: the lookup and the
///   upload are two requests and the upload is sent as `overwrite` without a revision
///   precondition, so a version Dropbox gains between them is not protected; and the guard
///   exists only for uploads enqueued AFTER the scan has met the file (an upload job already
///   queued or running when the filter changes is not covered by this pass). (Dropping the
///   rows alone does NOT arm the guard: the scan re-creates the local row when it enqueues the
///   upload, and the guard used to key on that row.)
/// - Anything named by an active job (or under a folder one names) is skipped for this pass.
/// - `known_folders` rows of the excluded zone are removed BEFORE any directory is, because
///   a surviving row for a vanished folder is a recursive remote `delete_v2`. Directories go
///   deepest-first with `remove_dir` (empty-only); `remove_dir_all` is never used.
/// - Ancestor folders of an include are kept as directories; files directly in them are
///   removed like any other excluded file.
///
/// Does nothing when the filter is inactive. A failure on one entry is reported and the pass
/// continues. Windows CfAPI placeholders are never opened (DBSYNC-89).
pub(crate) fn apply_exclusions(state: &AppState) -> AppResult<ExclusionReport> {
    use crate::path_util::{PathScope, PrefixFilter};
    let mut report = ExclusionReport::default();
    let filter = PrefixFilter::load(&state.db)?;
    if filter.is_inactive() {
        // With no filter the sweep writes remote rows for every path, so a "cleaned" record
        // from an earlier filter no longer describes the index. Forget it, or exclude ->
        // un-exclude -> exclude of the same path reads as already cleaned and skips the pass,
        // leaving the remote rows of the excluded zone behind (DBSYNC-114).
        if state
            .db
            .get_app_config(REMOTE_ROWS_CLEANED_KEY)?
            .is_some_and(|s| !s.is_empty())
        {
            state.db.set_app_config(REMOTE_ROWS_CLEANED_KEY, "")?;
        }
        return Ok(report);
    }
    let Some(folder) = state.db.get_sync_folder()? else {
        return Ok(report);
    };
    let root = PathBuf::from(folder);
    // An unmounted or missing root must not read as "everything is gone".
    if !root.is_dir() {
        return Ok(report);
    }
    let active = state.db.active_job_paths()?;
    let busy = |rel: &str| crate::sync_pipeline::covered_by_active_job(rel, &active);

    // Folded keys (see the leftover-row loop below).
    let mut kept_tracked: HashSet<String> = HashSet::new();
    let mut excluded_dirs: Vec<(usize, PathBuf, String)> = Vec::new();
    let mut removed_placeholders: Vec<String> = Vec::new();

    let mut walker = WalkDir::new(&root).min_depth(1).into_iter();
    while let Some(entry) = walker.next() {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                report.errors.push(format!("walk: {e}"));
                continue;
            }
        };
        let Ok(rel) = key_from_disk(&root, entry.path()) else {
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
                    excluded_dirs.push((entry.depth(), entry.path().to_path_buf(), rel));
                }
                PathScope::Ancestor => {}
                PathScope::Synced => {
                    // Nothing excluded beneath: the whole subtree stays, do not read it.
                    if !filter.excluded_beneath(&rel) {
                        walker.skip_current_dir();
                    }
                }
            }
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }

        if let Some(target) = rel.strip_suffix(".cloudsc") {
            // A placeholder of an excluded path is only a pointer; it holds no user data.
            let excluded = match filter.scope(target) {
                PathScope::Excluded => true,
                PathScope::Ancestor => read_cloudsc_placeholder_file(entry.path())
                    .map(|m| m.tag == "file")
                    .unwrap_or(false),
                PathScope::Synced => false,
            };
            if !excluded {
                continue;
            }
            if busy(target) || busy(&rel) {
                report.busy.push(rel);
                continue;
            }
            match fs::remove_file(entry.path()) {
                Ok(()) => {
                    removed_placeholders.push(
                        entry
                            .path()
                            .file_name()
                            .map(|n| n.to_string_lossy().trim_end_matches(".cloudsc").to_string())
                            .unwrap_or_default(),
                    );
                    report.removed.push(rel);
                }
                Err(e) => report.errors.push(format!("{rel}: {e}")),
            }
            continue;
        }

        if filter.file_scope(&rel) != PathScope::Excluded {
            continue;
        }
        if busy(&rel) {
            report.busy.push(rel);
            continue;
        }
        remove_excluded_file(
            state,
            &root,
            &rel,
            entry.path(),
            &mut report,
            &mut kept_tracked,
        );
    }

    // Stale index state outside the synced zone, dropped BEFORE any directory is removed.
    //
    // Folder rows go for every folder that is not Synced: Excluded AND Ancestor (DBSYNC-114
    // C3). The scan never upserts or removes either kind, so a row written while the filter
    // was off would outlive the include for good; once the include is removed the folder is
    // Synced again and a row for a folder missing on disk is a RECURSIVE remote delete.
    for folder in state.db.list_known_folders()? {
        if filter.scope(&folder) != PathScope::Synced && !busy(&folder) {
            state.db.remove_known_folder(&folder)?;
        }
    }
    for row in state.db.list_local_files()? {
        let rel = &row.relative_path;
        if filter.file_scope(rel) != PathScope::Excluded || busy(rel) {
            continue;
        }
        let gone = safe_join(&root, rel)
            .map(|abs| fs::symlink_metadata(abs).is_err())
            .unwrap_or(false);
        // Folded: the index is byte-exact but the disk is not (APFS is case-insensitive and
        // form-insensitive), so a row that differs from the walked path by case or Unicode
        // form is still the kept file and would otherwise outlive the pass.
        if gone || kept_tracked.contains(&fold(rel)) {
            state.db.remove_local_file(rel)?;
        }
    }
    // The remote rows of the excluded zone only need dropping once per filter: nothing writes
    // one while the path is excluded (the sweep and the delta skip it), so after a clean pass
    // for this filter a full listing every tick would find nothing. Re-done when the lists
    // change, and whenever a job kept the previous pass from finishing.
    let signature = filter.signature();
    let cleaned = state
        .db
        .get_app_config(REMOTE_ROWS_CLEANED_KEY)?
        .is_some_and(|s| s == signature);
    if !cleaned {
        let mut complete = true;
        for row in state.db.list_remote_files_under("")? {
            if filter.file_scope(&row.relative_path) != PathScope::Excluded {
                continue;
            }
            if busy(&row.relative_path) {
                complete = false;
                continue;
            }
            state.db.remove_remote_file(&row.relative_path)?;
        }
        if complete {
            state
                .db
                .set_app_config(REMOTE_ROWS_CLEANED_KEY, &signature)?;
        }
    }

    // Empty-only, deepest first; the folder rows of each subtree are already gone.
    excluded_dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    for (_, dir, rel) in &excluded_dirs {
        if busy(rel) {
            report.busy.push(format!("{rel}/"));
            continue;
        }
        untrack_folders_subtree(state, rel)?;
        remove_junk_only_dir_contents(dir);
        match fs::remove_dir(dir) {
            Ok(()) => report.removed.push(format!("{rel}/")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                // Not empty is the expected, safe outcome (a kept file inside); anything else
                // on an empty directory is worth reporting.
                let empty = fs::read_dir(dir)
                    .map(|mut it| it.next().is_none())
                    .unwrap_or(false);
                if empty {
                    report.errors.push(format!("{rel}/: {e}"));
                }
            }
        }
    }

    // A file no longer kept (synced, deleted, handled by the user) is reported again if it is
    // ever kept again.
    let still_kept: HashSet<&str> = report.kept.iter().map(String::as_str).collect();
    state.db.retain_first_time(|k| {
        k.strip_prefix("kept:")
            .is_none_or(|rel| still_kept.contains(rel))
    });

    emit_placeholder_changed(&[], &removed_placeholders);
    Ok(report)
}

/// What identifies the bytes that were verified: size and modification time.
fn file_stamp(abs: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    let m = fs::symlink_metadata(abs).ok()?;
    Some((m.len(), m.modified().ok()))
}

/// Untrack-then-unlink of one excluded file, or keep it. See [`apply_exclusions`].
fn remove_excluded_file(
    state: &AppState,
    root: &Path,
    rel: &str,
    abs: &Path,
    report: &mut ExclusionReport,
    kept_tracked: &mut HashSet<String>,
) {
    remove_excluded_file_with(state, root, rel, abs, report, kept_tracked, || {});
}

/// [`remove_excluded_file`] with a hook that runs right after the file was verified against
/// Dropbox and before it is unlinked: the window in which the user can still save an edit.
/// The hook exists so a test can write into that window; production passes a no-op.
pub(crate) fn remove_excluded_file_with(
    state: &AppState,
    root: &Path,
    rel: &str,
    abs: &Path,
    report: &mut ExclusionReport,
    kept_tracked: &mut HashSet<String>,
    after_verified: impl FnOnce(),
) {
    // Logged once per file per process, not once per tick: a kept file stays kept (and is
    // found again by every scan) until the user deals with it.
    let keep = |report: &mut ExclusionReport, why: &str| {
        if state.db.first_time(&format!("kept:{rel}")) {
            if report.logged_new < KEPT_LOG_CAP {
                tracing::warn!(rel, "kept an excluded file on disk: {why}");
            } else if report.logged_new == KEPT_LOG_CAP {
                tracing::warn!(
                    "more excluded files kept on disk; further ones are not logged one by one"
                );
            }
            report.logged_new += 1;
        }
        report.kept.push(rel.to_string());
    };
    // Never open a CfAPI dehydrated placeholder: the re-hash would download it (DBSYNC-59).
    if crate::path_util::is_dehydrated_placeholder(abs) {
        keep(report, "an online-only placeholder, not a local copy");
        return;
    }
    let row = match state.db.get_local_file(rel) {
        Ok(r) => r,
        Err(e) => {
            report.errors.push(format!("{rel}: {e}"));
            return;
        }
    };
    let stamp_before = file_stamp(abs);
    match is_file_fully_synced(state, root, rel) {
        Ok(true) => {}
        Ok(false) => {
            // Folded and unconditional: the row (if any) may carry another case or Unicode
            // form of this very path, and `row` above only saw the byte-exact one.
            kept_tracked.insert(fold(rel));
            if row.is_some() {
                keep(report, "it has changes that are not on Dropbox");
            } else {
                keep(
                    report,
                    "it is not tracked, so it was never synced from here",
                );
            }
            return;
        }
        Err(e) => {
            // Could not read it to verify it: KEPT, and kept means untracked. A row left
            // behind would turn the file's later disappearance into a remote delete once the
            // path is synced again.
            report.errors.push(format!("{rel}: {e}"));
            kept_tracked.insert(fold(rel));
            keep(report, "it could not be read to verify it");
            return;
        }
    }
    after_verified();
    // Untrack first, so no scan or watcher event can read the unlink as a deletion.
    let Some(row) = row else { return };
    if let Err(e) = state.db.remove_local_file(rel) {
        report.errors.push(format!("{rel}: {e}"));
        return;
    }
    // Saved to between the hash check and now? Then these are not the bytes Dropbox has.
    // Kept, and (like any kept file) left untracked: it is a stranger from here on.
    if stamp_before.is_none() || file_stamp(abs) != stamp_before {
        kept_tracked.insert(fold(rel));
        keep(report, "it changed while it was being checked");
        return;
    }
    match fs::remove_file(abs) {
        Ok(()) => report.removed.push(rel.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => report.removed.push(rel.to_string()),
        Err(e) => {
            // Locked or refused: restore the tracked, fully synced state.
            if let Err(e2) =
                state
                    .db
                    .upsert_local_file(rel, &row.hash, row.size_bytes, row.modified_ts)
            {
                report.errors.push(format!("{rel}: rollback failed: {e2}"));
            }
            report.errors.push(format!("{rel}: {e}"));
        }
    }
}

/// Finder litters folders with `.DS_Store`; a directory holding nothing else is empty for our
/// purposes. Removes those files only when they are ALL there is, so `remove_dir` can succeed.
fn remove_junk_only_dir_contents(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let names: Vec<_> = entries.filter_map(Result::ok).collect();
    if !names.is_empty() && names.iter().all(|e| e.file_name() == ".DS_Store") {
        for e in names {
            let _ = fs::remove_file(e.path());
        }
    }
}

// ---------------------------------------------------------------------------
// DBSYNC-66: folder-delete completeness
// ---------------------------------------------------------------------------
//
// CfAPI/Explorer fires NOTIFY_DELETE for the deleted files and the LEAF folder
// of a deleted tree, but never for empty INTERMEDIATE ancestor folders — those
// are left behind both locally and on Dropbox, along with a stale
// `known_folders` row. `prune_empty_deleted_ancestors` walks up from a just-
// deleted path and prunes any ancestor the delete genuinely emptied out.

/// Max ancestor-chain depth walked by `prune_empty_deleted_ancestors`. A purely
/// defensive backstop — real sync-root trees never come close to this — against
/// an unbounded loop from a malformed/corrupt rel.
const PRUNE_ANCESTOR_DEPTH_CAP: usize = 64;

/// Returns the chain of ancestor folder rels for `deleted_rel`, nearest-first
/// (parent, grandparent, …), stopping before the sync root (`""`). Pure and
/// IO-free so it is unit-tested directly; `deleted_rel` is assumed already
/// `/`-canonical, as every rel path in this codebase is (see `relpath_under`).
///
/// Example: `ancestor_rels("UNET/Ascensos/Asociado/artículos/file.txt")` ==
/// `["UNET/Ascensos/Asociado/artículos", "UNET/Ascensos/Asociado", "UNET/Ascensos", "UNET"]`.
pub(crate) fn ancestor_rels(deleted_rel: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = deleted_rel;
    while let Some((parent, _)) = current.rsplit_once('/') {
        if parent.is_empty() {
            break;
        }
        out.push(parent.to_string());
        current = parent;
    }
    out
}

/// Classification of a `files/list_folder` probe against a candidate ancestor,
/// used by `prune_empty_deleted_ancestors` to decide whether it is safe to
/// prune. Kept as a small enum so the call site is a single 3-way match instead
/// of inlining the status/body parsing there.
enum RemoteFolderProbe {
    /// At least one entry remains on Dropbox — never prune (may still
    /// materialize locally later).
    HasContent,
    /// The folder no longer exists on Dropbox at all — safe to prune locally
    /// and drop the index rows; nothing to delete remotely.
    AlreadyGone,
    /// The folder exists on Dropbox and is empty — safe to `delete_v2` it, then
    /// prune locally and drop the index rows.
    Empty,
}

/// Non-recursive `files/list_folder` probe for `rel`, classified per
/// `RemoteFolderProbe`. Mirrors the existing `list_folder` call in
/// `index_remote_folder_children_as_cloudsc_placeholders_internal`. Manual-QA-
/// only for the network path — no HTTP mock in this repo (existing convention).
fn probe_remote_folder_empty(state: &AppState, rel: &str) -> AppResult<RemoteFolderProbe> {
    let token = get_access_token(state)?;
    let dropbox_path = normalize_dropbox_path(rel)?;
    let response = state
        .http_client
        .post("https://api.dropboxapi.com/2/files/list_folder")
        .bearer_auth(token.as_str())
        .json(&serde_json::json!({
            "path": dropbox_path,
            "recursive": false,
            "include_deleted": false
        }))
        .send()
        .map_err(|e| AppError::Network(format!("list_folder (prune probe) request failed: {e}")))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response
            .text()
            .unwrap_or_else(|_| "<unreadable body>".to_string());
        if body.contains("path/not_found") {
            return Ok(RemoteFolderProbe::AlreadyGone);
        }
        return Err(AppError::Dropbox {
            status: status.as_u16(),
            message: format!("list_folder (prune probe) for {dropbox_path}: {body}"),
        });
    }

    let parsed: DropboxListFolderResponse = response
        .json()
        .map_err(|e| AppError::Other(format!("list_folder (prune probe) parse failed: {e}")))?;

    // Conservative on the (practically impossible) empty-page-but-more-follows
    // shape: treat it as content present rather than prune.
    if parsed.entries.is_empty() && !parsed.has_more {
        Ok(RemoteFolderProbe::Empty)
    } else {
        Ok(RemoteFolderProbe::HasContent)
    }
}

/// DBSYNC-66 folder-delete completeness: after a delete job for `deleted_rel`
/// genuinely succeeds, walk up its ancestor chain pruning any folder that the
/// delete just emptied out — locally, on Dropbox, and from `known_folders` —
/// so deleting a folder tree doesn't leave empty ancestor shells behind on
/// either side (CfAPI only fires NOTIFY_DELETE for files and leaf folders,
/// never intermediate ones).
///
/// SAFETY: a candidate ancestor is pruned only when BOTH (a) its local
/// directory is missing or empty — any remaining local sibling stops the walk
/// there — AND (b) Dropbox itself reports it empty or already gone. Never
/// decided from the local remote-index alone, since it can lag un-materialized
/// cloud-only content. Never walks past the sync root (`rel == ""`).
///
/// Intended to be called from the sequential delete drain (one job at a time),
/// so there is no TOCTOU race on the emptiness check between ancestors — each
/// ancestor only becomes locally empty once its last child's delete job has
/// actually drained. Every remote call here goes straight through
/// `delete_remote_file_internal` (never the async enqueue path), so a prune
/// cannot itself re-trigger the burst/mass-delete circuit breaker.
///
/// Returns the number of ancestors pruned. A failure partway through the walk
/// stops the walk (never partially prunes past an error) but is still returned
/// as an `Err` — callers that must not fail the delete job the prune was
/// triggered by should treat that `Err` as best-effort/log-and-swallow.
pub(crate) fn prune_empty_deleted_ancestors(
    state: &AppState,
    deleted_rel: &str,
) -> AppResult<usize> {
    let Some(folder) = state.db.get_sync_folder()? else {
        return Ok(0);
    };
    let root = Path::new(&folder);
    let mut pruned = 0usize;

    for rel in ancestor_rels(deleted_rel)
        .into_iter()
        .take(PRUNE_ANCESTOR_DEPTH_CAP)
    {
        if rel.is_empty() {
            break; // never touch the sync root
        }

        let abs = match safe_join(root, &rel) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(rel = %rel, error = %e, "folder-delete completeness: unsafe ancestor rel, stopping walk");
                break;
            }
        };

        let locally_present = abs.exists();
        if locally_present {
            let non_empty = match fs::read_dir(&abs) {
                Ok(mut it) => it.next().is_some(),
                // Unreadable dir: treat conservatively as "has content" so we
                // never prune on an inconclusive local read.
                Err(_) => true,
            };
            if non_empty {
                break; // a sibling remains — legitimately populated, stop the walk
            }
        }

        // Locally empty (or already gone) — confirm on Dropbox before touching
        // anything remote; the local index can lag un-materialized cloud content.
        match probe_remote_folder_empty(state, &rel) {
            Ok(RemoteFolderProbe::HasContent) => {
                tracing::debug!(rel = %rel, "folder-delete completeness: ancestor empty locally but has remote content, not pruning");
                break; // may still materialize locally later — leave it alone
            }
            Ok(RemoteFolderProbe::AlreadyGone) => {
                // Nothing to delete remotely — fall through to local/index cleanup.
            }
            Ok(RemoteFolderProbe::Empty) => {
                if let Err(e) = delete_remote_file_internal(state, &rel, None) {
                    tracing::warn!(rel = %rel, error = %e, "folder-delete completeness: remote delete of empty ancestor failed, stopping walk");
                    break;
                }
            }
            Err(e) => {
                tracing::warn!(rel = %rel, error = %e, "folder-delete completeness: remote emptiness probe failed, stopping walk");
                break;
            }
        }

        // Cleanup: the dir must be empty by now (or already gone) — `remove_dir`
        // (never `remove_dir_all`) refuses to remove anything unexpectedly
        // repopulated between the checks above, which stops the walk safely
        // instead of deleting new content.
        if locally_present {
            if let Err(e) = fs::remove_dir(&abs) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(rel = %rel, error = %e, "folder-delete completeness: local empty-dir removal failed, stopping walk");
                    break;
                }
            }
        }
        let _ = state.db.remove_known_folder(&rel);
        let _ = state.db.remove_remote_file(&rel);
        pruned += 1;
        tracing::info!(rel = %rel, "folder-delete completeness: pruned empty ancestor");
    }

    Ok(pruned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_util::relpath_under;

    // The materialized-folder sweep maps each real local directory to its Dropbox
    // list_folder path via `normalize_dropbox_path(relpath_under(root, dir))`. The
    // root must map to "" (Dropbox root), never "/", and nested dirs must use
    // forward slashes regardless of the OS separator.
    #[test]
    fn root_dir_maps_to_empty_dropbox_path() {
        let root = PathBuf::from("/sync/root");
        let rel = relpath_under(&root, &root).expect("relpath");
        assert_eq!(normalize_dropbox_path(&rel).unwrap(), "");
    }

    #[test]
    fn nested_dir_maps_to_leading_slash_forward_path() {
        let root = PathBuf::from("/sync/root");
        let dir = root.join("Cocina").join("Pizza");
        let rel = relpath_under(&root, &dir).expect("relpath");
        // `relpath_under` already yields a '/'-canonical key; `normalize_dropbox_path`
        // only adds the leading '/'. It converts separators on Windows only (DBSYNC-104).
        assert_eq!(normalize_dropbox_path(&rel).unwrap(), "/Cocina/Pizza");
    }

    // ---------------------------------------------------------------------------
    // DBSYNC-66: folder-delete completeness — `ancestor_rels` (pure helper)
    // ---------------------------------------------------------------------------

    #[test]
    fn ancestor_rels_deep_file_lists_every_ancestor_nearest_first() {
        assert_eq!(
            ancestor_rels("UNET/Ascensos/Asociado/artículos/file.txt"),
            vec![
                "UNET/Ascensos/Asociado/artículos".to_string(),
                "UNET/Ascensos/Asociado".to_string(),
                "UNET/Ascensos".to_string(),
                "UNET".to_string(),
            ]
        );
    }

    #[test]
    fn ancestor_rels_deleted_folder_itself_excludes_itself() {
        // Deleting a leaf folder directly: its own rel is never in the chain,
        // only its ancestors.
        assert_eq!(
            ancestor_rels("UNET/Ascensos/Asociado"),
            vec!["UNET/Ascensos".to_string(), "UNET".to_string()]
        );
    }

    #[test]
    fn ancestor_rels_top_level_file_has_no_ancestors() {
        assert_eq!(ancestor_rels("top.txt"), Vec::<String>::new());
    }

    #[test]
    fn ancestor_rels_top_level_folder_has_no_ancestors() {
        assert_eq!(ancestor_rels("UNET"), Vec::<String>::new());
    }

    #[test]
    fn ancestor_rels_empty_input_has_no_ancestors() {
        assert_eq!(ancestor_rels(""), Vec::<String>::new());
    }

    #[test]
    fn ancestor_rels_never_yields_the_sync_root() {
        // No ancestor chain should ever surface "" — callers rely on this to
        // avoid an explicit root check per iteration.
        for rel in ancestor_rels("a/b/c/d.txt") {
            assert!(!rel.is_empty(), "ancestor_rels must never yield \"\"");
        }
    }

    // ---------------------------------------------------------------------------
    // Dehydrate / free up space (DBSYNC-33)
    // ---------------------------------------------------------------------------

    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    fn build_state(sync_folder: &Path) -> AppState {
        std::fs::create_dir_all(sync_folder).expect("create sync folder");
        let dbdir = tempfile::tempdir().expect("db tempdir");
        let db_path = dbdir.path().join("app.db");
        std::mem::forget(dbdir);
        let db = crate::storage::db::Db::new_at(&db_path).expect("db");
        db.set_sync_folder(&sync_folder.to_string_lossy())
            .expect("set folder");
        AppState {
            secure_store: crate::storage::secure_store::SecureStore::new(),
            db: Arc::new(db),
            sync_engine: Arc::new(Mutex::new(crate::sync::engine::SyncEngine::new())),
            token_cache: Arc::new(Mutex::new(None)),
            scheduler_started: Arc::new(Mutex::new(false)),
            oauth_listener: Arc::new(Mutex::new(None)),
            sync_running: Arc::new(AtomicBool::new(false)),
            token_refresh_lock: Arc::new(Mutex::new(())),
            http_client: crate::state::build_http_client(),
        }
    }

    /// DBSYNC-98: without the sync-folder pipeline (macOS) none of its entry points touches the folder or
    /// the index, even with a folder stored and work waiting in it: an aside to recover, a new file to
    /// scan, a synced file to free, a placeholder to open.
    ///
    /// Proof this test can fail: removing any one gate makes its call do the work it does with the
    /// pipeline, which the matching assertion catches (a recovered file, a scanned row, an `Ok` or a
    /// network error instead of the refusal, an `overlay_state.json`).
    #[test]
    fn without_the_pipeline_no_entry_point_touches_the_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        let aside = sync.join(format!("foo.txt{DEHYDRATE_ASIDE_SUFFIX}"));
        std::fs::write(&aside, b"aside").unwrap();
        std::fs::write(sync.join("new.txt"), b"new").unwrap();
        std::fs::write(sync.join("a.txt"), b"hello").unwrap();
        let (h, _, _) = hash_file(&sync.join("a.txt")).unwrap();
        state.db.upsert_local_file("a.txt", &h, 5, 0).unwrap();
        state
            .db
            .upsert_remote_file("a.txt", &h, "rev", 0, None)
            .unwrap();
        std::fs::write(sync.join("b.txt.cloudsc"), b"{}").unwrap();
        let refused = crate::platform::NO_SIDECARS;
        let _pending = crate::fs_watcher::pending_test_guard();
        let _ = crate::fs_watcher::take_pending();
        crate::fs_watcher::remember_dropped(&["moved.txt".to_string()]);

        crate::platform::without_sidecar_pipeline(|| {
            assert_eq!(recover_stray_dehydrate_asides(&state).unwrap(), 0);
            assert_eq!(crate::fs_watcher::arm_watcher(&state).ok(), Some(()));
            assert!(!crate::fs_watcher::is_armed(), "no watcher");
            assert_eq!(
                crate::sync_pipeline::scan_local_changes_only(&state).unwrap(),
                0
            );
            assert_eq!(
                crate::sync_pipeline::scan_local_changes_internal(&state).unwrap(),
                0
            );
            assert_eq!(
                crate::fs_watcher::take_pending(),
                ["moved.txt".to_string()],
                "the watcher's deferred paths are not drained"
            );
            assert_eq!(
                crate::sync_pipeline::process_changed_paths(&state, &["new.txt".to_string()])
                    .unwrap(),
                0
            );
            let absent = tmp.path().join("absent");
            state.db.set_sync_folder(&absent.to_string_lossy()).unwrap();
            assert_eq!(
                index_materialized_folders_as_cloudsc_placeholders_internal(&state).unwrap(),
                0
            );
            assert!(!absent.exists(), "the folder is not created");
            state.db.set_sync_folder(&sync.to_string_lossy()).unwrap();
            assert_eq!(
                index_remote_folder_children_as_cloudsc_placeholders_internal(&state, "", &sync)
                    .unwrap(),
                0
            );
            for result in [
                dehydrate_path_internal(&state, "a.txt"),
                hydrate_cloudsc_placeholder_internal(&state, "b.txt.cloudsc"),
                crate::dropbox_transfer::hydrate_remote_folder_internal(&state, "/f"),
            ] {
                assert!(
                    matches!(&result, Err(AppError::Sync(m)) if m == refused),
                    "{result:?}"
                );
            }
            assert!(list_cloudsc_placeholders(&state, 10).unwrap().is_empty());
            let download = crate::dropbox_transfer::download_remote_file_internal(&state, "/a.txt");
            assert!(
                matches!(&download, Err(AppError::Sync(m)) if m == refused),
                "{download:?}"
            );
            state
                .db
                .enqueue_job("upload", None, Some("new.txt"))
                .unwrap();
            assert!(!crate::sync_pipeline::process_sync_queue_internal(&state).unwrap());
            crate::sync_pipeline::full_sync_cycle(&state);
            let action =
                crate::shell_actions::dispatch_action(&state, "hydrate", &sync.join("a.txt"));
            assert!(
                matches!(&action, Err(AppError::Sync(m)) if m == refused),
                "{action:?}"
            );
            crate::overlay_state::refresh_overlay_state_internal(&state);
        });

        assert!(aside.exists(), "the aside is not recovered");
        assert!(sync.join("a.txt").exists(), "the synced file is not freed");
        assert!(
            state.db.get_local_file("new.txt").unwrap().is_none(),
            "nothing scanned"
        );
        assert!(
            state
                .db
                .list_recent_jobs(10)
                .unwrap()
                .iter()
                .all(|j| j.status == "queued"),
            "no job ran"
        );
        assert!(
            !state.db.data_dir().join("overlay_state.json").exists(),
            "no overlay state on macOS"
        );
    }

    #[test]
    fn dehydrate_synced_file_creates_placeholder_and_frees_local() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        std::fs::write(sync.join("a.txt"), b"hello").unwrap();
        let (h, _, _) = hash_file(&sync.join("a.txt")).unwrap();
        state.db.upsert_local_file("a.txt", &h, 5, 0).unwrap();
        state
            .db
            .upsert_remote_file("a.txt", &h, "rev", 0, None)
            .unwrap();

        let n = dehydrate_path_internal(&state, "a.txt").unwrap();
        assert_eq!(n, 1);
        assert!(!sync.join("a.txt").exists(), "local file should be freed");
        assert!(sync.join("a.txt.cloudsc").exists(), "placeholder written");
        assert!(
            state.db.get_local_file("a.txt").unwrap().is_none(),
            "index row untracked"
        );
    }

    #[test]
    fn dehydrate_refuses_unsynced_file() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        std::fs::write(sync.join("b.txt"), b"local edit").unwrap();
        state
            .db
            .upsert_local_file("b.txt", "LOCALHASH", 10, 0)
            .unwrap();
        // Remote hash differs → the local copy has unsynced changes.
        state
            .db
            .upsert_remote_file("b.txt", "REMOTEHASH", "rev", 0, None)
            .unwrap();

        let err = dehydrate_path_internal(&state, "b.txt").unwrap_err();
        assert!(format!("{err}").contains("not fully synced"), "got: {err}");
        assert!(sync.join("b.txt").exists(), "unsynced file must be kept");
        assert!(!sync.join("b.txt.cloudsc").exists());
        assert!(state.db.get_local_file("b.txt").unwrap().is_some());
    }

    #[test]
    fn dehydrate_refuses_when_disk_differs_from_remote_despite_stale_index() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        // The index CLAIMS synced (local hash == remote hash), but the on-disk
        // bytes were edited after the last index (watcher hasn't caught up). The
        // authoritative re-hash must catch this and refuse — never lose the edit.
        std::fs::write(sync.join("d.txt"), b"edited after the last index update").unwrap();
        state
            .db
            .upsert_local_file("d.txt", "STALE_SYNCED", 5, 0)
            .unwrap();
        state
            .db
            .upsert_remote_file("d.txt", "STALE_SYNCED", "rev", 0, None)
            .unwrap();

        let err = dehydrate_path_internal(&state, "d.txt").unwrap_err();
        assert!(format!("{err}").contains("not fully synced"), "got: {err}");
        assert!(sync.join("d.txt").exists(), "the edited file must be kept");
        assert!(!sync.join("d.txt.cloudsc").exists());
    }

    #[test]
    fn dehydrate_does_not_trigger_remote_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        std::fs::write(sync.join("c.txt"), b"data").unwrap();
        let (h, _, _) = hash_file(&sync.join("c.txt")).unwrap();
        state.db.upsert_local_file("c.txt", &h, 4, 0).unwrap();
        state
            .db
            .upsert_remote_file("c.txt", &h, "rev", 0, None)
            .unwrap();

        dehydrate_path_internal(&state, "c.txt").unwrap();

        // The watcher/scan now re-evaluates the (absent) file. It must NOT enqueue
        // a remote delete (DBSYNC-33 constraint / DBSYNC-45 guard).
        crate::sync_pipeline::process_changed_paths(&state, &["c.txt".to_string()]).unwrap();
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
            "dehydration must never enqueue a remote delete, got {deletes:?}"
        );
    }

    /// Register a real file under the sync root as a fully-synced tracked file.
    fn track_synced_file(state: &AppState, sync: &Path, rel: &str, bytes: &[u8]) {
        let abs = sync.join(rel);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        std::fs::write(&abs, bytes).unwrap();
        let (h, _, _) = hash_file(&abs).unwrap();
        state
            .db
            .upsert_local_file(rel, &h, bytes.len() as i64, 0)
            .unwrap();
        state
            .db
            .upsert_remote_file(rel, &h, "rev", 0, None)
            .unwrap();
    }

    #[test]
    fn dehydrate_folder_collapses_to_single_placeholder_and_frees_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        track_synced_file(&state, &sync, "dir/a.txt", b"aaa");
        track_synced_file(&state, &sync, "dir/sub/b.txt", b"bbb");
        state.db.upsert_known_folder("dir").unwrap();
        state.db.upsert_known_folder("dir/sub").unwrap();

        let n = dehydrate_path_internal(&state, "dir").unwrap();
        assert_eq!(n, 1);
        assert!(
            !sync.join("dir").exists(),
            "the whole local subtree is freed"
        );
        assert!(
            sync.join("dir.cloudsc").exists(),
            "one folder-level placeholder written"
        );
        let meta = read_cloudsc_placeholder_file(&sync.join("dir.cloudsc")).unwrap();
        assert_eq!(meta.tag, "folder", "must be a folder placeholder");
        // Every descendant row untracked (files + subfolders).
        assert!(state.db.get_local_file("dir/a.txt").unwrap().is_none());
        assert!(state.db.get_local_file("dir/sub/b.txt").unwrap().is_none());
        assert!(
            state.db.list_known_folders().unwrap().is_empty(),
            "known folders untracked"
        );
    }

    #[test]
    fn dehydrate_folder_rejects_when_a_child_is_unsynced() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        track_synced_file(&state, &sync, "dir/ok.txt", b"ok");
        // An unsynced sibling (on-disk bytes hash != remote hash).
        std::fs::write(sync.join("dir/edited.txt"), b"local only").unwrap();
        state
            .db
            .upsert_local_file("dir/edited.txt", "LOCAL", 10, 0)
            .unwrap();
        state
            .db
            .upsert_remote_file("dir/edited.txt", "REMOTE", "rev", 0, None)
            .unwrap();

        let err = dehydrate_path_internal(&state, "dir").unwrap_err();
        assert!(format!("{err}").contains("unsynced"), "got: {err}");
        // Nothing touched — reject happens before any mutation.
        assert!(sync.join("dir/ok.txt").exists());
        assert!(sync.join("dir/edited.txt").exists());
        assert!(!sync.join("dir.cloudsc").exists());
        assert!(state.db.get_local_file("dir/ok.txt").unwrap().is_some());
    }

    #[test]
    fn dehydrate_folder_does_not_trigger_remote_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        track_synced_file(&state, &sync, "dir/a.txt", b"aaa");
        track_synced_file(&state, &sync, "dir/sub/b.txt", b"bbb");
        state.db.upsert_known_folder("dir").unwrap();
        state.db.upsert_known_folder("dir/sub").unwrap();

        dehydrate_path_internal(&state, "dir").unwrap();

        // Re-evaluate every now-absent path — files AND subfolders. None may enqueue
        // a remote delete (a leftover subfolder row would cause a RECURSIVE delete).
        crate::sync_pipeline::process_changed_paths(
            &state,
            &[
                "dir".to_string(),
                "dir/sub".to_string(),
                "dir/a.txt".to_string(),
                "dir/sub/b.txt".to_string(),
            ],
        )
        .unwrap();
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
            "folder dehydration must never enqueue a remote delete, got {deletes:?}"
        );
    }

    #[test]
    fn dehydrate_refuses_sync_root() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        std::fs::write(sync.join("keep.txt"), b"x").unwrap();

        let err = dehydrate_path_internal(&state, "").unwrap_err();
        assert!(format!("{err}").contains("sync root"), "got: {err}");
        assert!(sync.join("keep.txt").exists(), "root contents untouched");
    }

    /// When a file can't be deleted (locked / in use), it must stay fully synced
    /// (real, tracked) and the folder degrades to per-file dehydration of the rest
    /// — never a partial collapse. Simulated on Windows by holding an open handle
    /// that denies delete-sharing, so `fs::remove_file` fails with a sharing
    /// violation (`remove_file` clears the read-only attribute, so that wouldn't).
    #[cfg(windows)]
    #[test]
    fn dehydrate_folder_locked_file_stays_synced_and_siblings_go_per_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        track_synced_file(&state, &sync, "dir/free.txt", b"free");
        track_synced_file(&state, &sync, "dir/locked.txt", b"lock");
        state.db.upsert_known_folder("dir").unwrap();

        // FILE_SHARE_READ only (no delete-sharing) → deletion fails while held; a
        // reader (the freshness re-hash) is still allowed.
        let locked = sync.join("dir/locked.txt");
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1)
            .open(&locked)
            .unwrap();

        let n = dehydrate_path_internal(&state, "dir").unwrap();

        // Degraded to per-file: no folder collapse, folder kept.
        assert!(
            !sync.join("dir.cloudsc").exists(),
            "must not collapse to a folder placeholder when a file is locked"
        );
        assert!(sync.join("dir").is_dir(), "folder is kept");
        // The deletable sibling became a placeholder.
        assert_eq!(n, 1, "one deletable sibling dehydrated");
        assert!(!sync.join("dir/free.txt").exists());
        assert!(sync.join("dir/free.txt.cloudsc").exists());
        // The locked file stays REAL and still tracked (synced) — nothing lost.
        assert!(locked.exists(), "locked file is kept");
        assert!(
            state.db.get_local_file("dir/locked.txt").unwrap().is_some(),
            "locked file stays tracked/synced after rollback"
        );

        drop(handle); // release so the tempdir can be cleaned up
    }

    #[test]
    fn dehydrate_folder_with_ignored_file_degrades_to_per_file() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        track_synced_file(&state, &sync, "dir/a.txt", b"aaa");
        state.db.upsert_known_folder("dir").unwrap();
        // An ignored file keeps the folder non-empty → no collapse, but no data loss.
        std::fs::write(sync.join("dir/.DS_Store"), b"junk").unwrap();

        let n = dehydrate_path_internal(&state, "dir").unwrap();

        assert_eq!(n, 1);
        assert!(
            !sync.join("dir.cloudsc").exists(),
            "must not collapse while an ignored file remains"
        );
        assert!(sync.join("dir").is_dir(), "folder kept");
        assert!(
            sync.join("dir/.DS_Store").exists(),
            "ignored file preserved"
        );
        assert!(!sync.join("dir/a.txt").exists());
        assert!(
            sync.join("dir/a.txt.cloudsc").exists(),
            "freed file → per-file placeholder"
        );
    }

    #[test]
    fn dehydrate_folder_collapses_over_existing_cloudsc_children() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        track_synced_file(&state, &sync, "dir/a.txt", b"aaa");
        state.db.upsert_known_folder("dir").unwrap();
        // A previously-dehydrated child placeholder must not block the collapse.
        std::fs::write(sync.join("dir/old.txt.cloudsc"), b"{}").unwrap();

        let n = dehydrate_path_internal(&state, "dir").unwrap();

        assert_eq!(n, 1);
        assert!(
            !sync.join("dir").exists(),
            "subtree freed incl. the .cloudsc child"
        );
        assert!(
            sync.join("dir.cloudsc").exists(),
            "collapsed to one folder placeholder"
        );
        let meta = read_cloudsc_placeholder_file(&sync.join("dir.cloudsc")).unwrap();
        assert_eq!(meta.tag, "folder");
    }

    // ---------------------------------------------------------------------------
    // dehydrate_file_atomic (DBSYNC-64: move-aside + restore-on-failure)
    // ---------------------------------------------------------------------------

    #[test]
    fn dehydrate_file_atomic_failure_restores_original_file() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        let content = b"original content, must survive a failed placeholder create";
        track_synced_file(&state, &sync, "keep.txt", content);
        let abs = sync.join("keep.txt");
        let row = state.db.get_local_file("keep.txt").unwrap().unwrap();

        let err = dehydrate_file_atomic(&state, "keep.txt", &abs, &row, || false).unwrap_err();

        assert!(
            format!("{err}").contains("local file restored"),
            "got: {err}"
        );
        assert!(abs.exists(), "the original file must still exist");
        assert_eq!(
            std::fs::read(&abs).unwrap(),
            content,
            "restored file must have the ORIGINAL content"
        );
        assert!(
            !sync.join("keep.txt.dbsync-dehydrate.tmp").exists(),
            "no aside leftover after restore"
        );
        assert!(
            state.db.get_local_file("keep.txt").unwrap().is_some(),
            "row must be re-tracked after restore"
        );
    }

    #[test]
    fn dehydrate_file_atomic_success_drops_local_copy_and_retracks() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        track_synced_file(&state, &sync, "gone.txt", b"will be dehydrated");
        let abs = sync.join("gone.txt");
        let row = state.db.get_local_file("gone.txt").unwrap().unwrap();

        let ok = dehydrate_file_atomic(&state, "gone.txt", &abs, &row, || {
            // Simulate what the real CfAPI call does: create the placeholder at
            // the now-free `abs` path.
            std::fs::write(&abs, b"placeholder").unwrap();
            true
        })
        .unwrap();

        assert!(ok);
        assert!(
            !sync.join("gone.txt.dbsync-dehydrate.tmp").exists(),
            "aside copy must be dropped on success"
        );
        assert!(
            abs.exists(),
            "the placeholder file (created by the closure) is present"
        );
        assert!(
            state.db.get_local_file("gone.txt").unwrap().is_some(),
            "row must be re-tracked with the original hash on success"
        );
        assert_eq!(
            state.db.get_local_file("gone.txt").unwrap().unwrap().hash,
            row.hash,
            "re-tracked hash must be the ORIGINAL sha256, not the placeholder bytes"
        );
    }

    // ---------------------------------------------------------------------------
    // recover_stray_dehydrate_asides (DBSYNC-64: startup crash-recovery sweep)
    // ---------------------------------------------------------------------------

    #[test]
    fn recover_stray_dehydrate_asides_restores_when_original_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        let content = b"only surviving copy, crash happened before placeholder create";
        std::fs::write(
            sync.join(format!("foo.txt{DEHYDRATE_ASIDE_SUFFIX}")),
            content,
        )
        .unwrap();

        let n = recover_stray_dehydrate_asides(&state).unwrap();

        assert_eq!(n, 1);
        assert!(sync.join("foo.txt").exists(), "original must be recovered");
        assert_eq!(
            std::fs::read(sync.join("foo.txt")).unwrap(),
            content,
            "recovered file must have the aside's content"
        );
        assert!(
            !sync
                .join(format!("foo.txt{DEHYDRATE_ASIDE_SUFFIX}"))
                .exists(),
            "aside must be gone after recovery"
        );
    }

    #[test]
    fn recover_stray_dehydrate_asides_cleans_when_original_present() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        // `bar.txt` stands in for the already-created placeholder; the aside is a
        // redundant copy the success-path cleanup never got to remove.
        std::fs::write(sync.join("bar.txt"), b"placeholder").unwrap();
        std::fs::write(
            sync.join(format!("bar.txt{DEHYDRATE_ASIDE_SUFFIX}")),
            b"stale aside copy",
        )
        .unwrap();

        let n = recover_stray_dehydrate_asides(&state).unwrap();

        assert_eq!(n, 1);
        assert_eq!(
            std::fs::read(sync.join("bar.txt")).unwrap(),
            b"placeholder",
            "the existing original must be left untouched"
        );
        assert!(
            !sync
                .join(format!("bar.txt{DEHYDRATE_ASIDE_SUFFIX}"))
                .exists(),
            "stale aside must be removed"
        );
    }

    #[test]
    fn dehydrate_folder_leaves_sibling_folders_tracked() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("synced");
        let state = build_state(&sync);
        track_synced_file(&state, &sync, "dir/a.txt", b"aaa");
        state.db.upsert_known_folder("dir").unwrap();
        // Siblings whose known-folder rows share a name PREFIX with "dir" must NOT
        // be untracked (a `starts_with` bug would nuke them → recursive remote delete).
        state.db.upsert_known_folder("dir2").unwrap();
        state.db.upsert_known_folder("dirtest/sub").unwrap();

        dehydrate_path_internal(&state, "dir").unwrap();

        let mut folders = state.db.list_known_folders().unwrap();
        folders.sort();
        assert_eq!(
            folders,
            vec!["dir2".to_string(), "dirtest/sub".to_string()],
            "only 'dir' and its descendants may be untracked"
        );
    }
    // ---------------------------------------------------------------------------
    // DBSYNC-103: Unicode-form-insensitive sweep / prune
    // ---------------------------------------------------------------------------

    /// Same name, two Unicode forms: Dropbox returns NFC, APFS keeps what it was given.
    const NAME_NFC: &str = "caf\u{e9}.txt";
    const NAME_NFD: &str = "cafe\u{301}.txt";

    fn listing_entry(tag: &str, path_display: &str) -> DropboxEntry {
        DropboxEntry {
            tag: tag.to_string(),
            path_display: Some(path_display.to_string()),
            path_lower: Some(path_display.to_lowercase()),
            content_hash: None,
            rev: None,
            server_modified: None,
            size: None,
            id: None,
        }
    }

    /// Runs the page-materialization and the prune over an injected listing, exactly as
    /// the network-driven sweep does, and returns `(created, removed)`.
    fn sweep_injected(
        state: &AppState,
        dir: &Path,
        entries: Vec<DropboxEntry>,
    ) -> (usize, Vec<String>) {
        let mut names = SweepNames {
            remote_child_names: HashSet::new(),
            created_names: Vec::new(),
        };
        #[cfg(windows)]
        let created = materialize_listing_entries(state, entries, dir, &[], &[], &mut names, false)
            .expect("materialize");
        #[cfg(not(windows))]
        let created = materialize_listing_entries(state, entries, dir, &[], &[], &mut names)
            .expect("materialize");
        let removed =
            prune_stale_cloudsc_placeholders(dir, &names.remote_child_names).expect("prune");
        (created, removed)
    }

    /// DBSYNC-114: the prune no longer protects a placeholder just because its excluded
    /// name is still in the remote listing; an ancestor folder of an include is still kept.
    #[cfg(not(windows))]
    #[test]
    fn prune_stops_keeping_excluded_placeholders_but_keeps_an_include_ancestor() {
        let sweep = |dir: &Path, state: &AppState, include: &[&str], exclude: &[&str]| {
            let inc: Vec<String> = include.iter().map(|s| s.to_string()).collect();
            let exc: Vec<String> = exclude.iter().map(|s| s.to_string()).collect();
            let mut names = SweepNames {
                remote_child_names: HashSet::new(),
                created_names: Vec::new(),
            };
            let created = materialize_listing_entries(
                state,
                vec![
                    listing_entry("folder", "/Priv"),
                    listing_entry("file", "/Keep.txt"),
                    listing_entry("folder", "/Fotos"),
                    listing_entry("folder", "/Other"),
                ],
                dir,
                &inc,
                &exc,
                &mut names,
            )
            .expect("materialize");
            let removed =
                prune_stale_cloudsc_placeholders(dir, &names.remote_child_names).expect("prune");
            (created, removed)
        };

        let tmp = tempfile::tempdir().expect("tmp");
        let sync = tmp.path().join("sync");
        let state = build_state(&sync);
        for name in ["Priv", "Keep.txt", "Fotos", "Other"] {
            std::fs::write(sync.join(format!("{name}.cloudsc")), b"x").unwrap();
        }
        let (created, removed) = sweep(&sync, &state, &[], &["Priv"]);
        assert_eq!(created, 0);
        assert_eq!(removed, vec!["Priv".to_string()]);
        assert_eq!(
            dir_names(&sync),
            vec!["Fotos.cloudsc", "Keep.txt.cloudsc", "Other.cloudsc"]
        );

        // With an include list: `Fotos` is the way down to `Fotos/2024` (kept); the rest
        // is outside the include (pruned).
        let (_, removed) = sweep(&sync, &state, &["Fotos/2024"], &[]);
        let mut removed = removed;
        removed.sort();
        assert_eq!(removed, vec!["Keep.txt".to_string(), "Other".to_string()]);
        assert_eq!(dir_names(&sync), vec!["Fotos.cloudsc"]);
    }

    fn dir_names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().to_string())
            .collect();
        v.sort();
        v
    }

    /// An NFD placeholder on disk and an NFC remote child are one item: not pruned, and
    /// no NFC twin is created next to it.
    #[cfg(target_os = "macos")]
    #[test]
    fn nfd_placeholder_is_neither_pruned_nor_duplicated_by_an_nfc_remote_child() {
        let tmp = tempfile::tempdir().expect("tmp");
        let sync = tmp.path().join("sync");
        let state = build_state(&sync);
        let placeholder = sync.join(format!("{NAME_NFD}.cloudsc"));
        std::fs::write(&placeholder, b"original-bytes").expect("seed placeholder");

        let (created, removed) = sweep_injected(
            &state,
            &sync,
            vec![listing_entry("file", &format!("/{NAME_NFC}"))],
        );

        assert_eq!(created, 0, "no duplicate placeholder");
        assert!(
            removed.is_empty(),
            "form-only difference is not stale: {removed:?}"
        );
        let names = dir_names(&sync);
        assert_eq!(names.len(), 1, "exactly one entry on disk: {names:?}");
        assert_eq!(
            names[0],
            format!("{NAME_NFD}.cloudsc"),
            "the on-disk name stays the real (NFD) one"
        );
        assert_eq!(
            std::fs::read(&placeholder).expect("read"),
            b"original-bytes"
        );
    }

    /// The same, for a hydrated real file and a real folder under an NFD name.
    #[cfg(target_os = "macos")]
    #[test]
    fn nfd_real_file_or_dir_is_not_shadowed_by_a_placeholder_for_the_nfc_remote_name() {
        let tmp = tempfile::tempdir().expect("tmp");
        let sync = tmp.path().join("sync");
        let state = build_state(&sync);
        std::fs::write(sync.join(NAME_NFD), b"x").expect("seed file");
        std::fs::create_dir(sync.join("do\u{301}s")).expect("seed dir");

        let (created, removed) = sweep_injected(
            &state,
            &sync,
            vec![
                listing_entry("file", &format!("/{NAME_NFC}")),
                listing_entry("folder", "/d\u{f3}s"),
            ],
        );

        assert_eq!(created, 0);
        assert!(removed.is_empty());
        assert_eq!(dir_names(&sync).len(), 2, "no .cloudsc appeared");
    }

    /// Control: a placeholder whose name really differs is still pruned, and a genuinely
    /// new remote child still gets its placeholder (the fold does not over-match).
    #[cfg(target_os = "macos")]
    #[test]
    fn genuinely_different_names_are_still_pruned_and_created() {
        let tmp = tempfile::tempdir().expect("tmp");
        let sync = tmp.path().join("sync");
        let state = build_state(&sync);
        // `cafe.txt` (plain e) is a different name from `café.txt`.
        std::fs::write(sync.join("cafe.txt.cloudsc"), b"stale").expect("seed");

        let (created, removed) = sweep_injected(
            &state,
            &sync,
            vec![listing_entry("file", &format!("/{NAME_NFC}"))],
        );

        assert_eq!(created, 1);
        assert_eq!(removed, vec!["cafe.txt".to_string()]);
        assert!(!sync.join("cafe.txt.cloudsc").exists());
        assert!(sync.join(format!("{NAME_NFC}.cloudsc")).exists());
    }

    /// The remote side is folded too: if a listing ever carries the NFD spelling, an NFC
    /// placeholder on disk is still the same item.
    #[cfg(target_os = "macos")]
    #[test]
    fn nfc_placeholder_survives_a_listing_that_spells_the_name_nfd() {
        let tmp = tempfile::tempdir().expect("tmp");
        let sync = tmp.path().join("sync");
        let state = build_state(&sync);
        std::fs::write(sync.join(format!("{NAME_NFC}.cloudsc")), b"p").expect("seed");

        let (created, removed) = sweep_injected(
            &state,
            &sync,
            vec![listing_entry("file", &format!("/{NAME_NFD}"))],
        );

        assert_eq!(created, 0);
        assert!(removed.is_empty(), "{removed:?}");
        assert_eq!(dir_names(&sync).len(), 1);
    }

    /// Prune alone, also when the remote name is the NFD one and the placeholder the NFC
    /// one (the fold is symmetric).
    #[cfg(target_os = "macos")]
    #[test]
    fn prune_keeps_an_nfc_placeholder_for_an_nfd_remote_child() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path();
        std::fs::write(dir.join(format!("{NAME_NFC}.cloudsc")), b"p").expect("seed");
        let remote: HashSet<String> = [fold(NAME_NFD)].into_iter().collect();

        let removed = prune_stale_cloudsc_placeholders(dir, &remote).expect("prune");

        assert!(removed.is_empty(), "{removed:?}");
        assert_eq!(dir_names(dir).len(), 1);
    }

    /// Off macOS nothing is normalized: an NFD placeholder and an NFC remote child are
    /// still two names, so behaviour is what it was before DBSYNC-103 (the NFD one is
    /// pruned; the NFC one is created). NTFS and ext4 keep both forms distinct.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn off_macos_form_only_difference_is_still_a_different_name() {
        let tmp = tempfile::tempdir().expect("tmp");
        let sync = tmp.path().join("sync");
        let state = build_state(&sync);
        std::fs::write(sync.join(format!("{NAME_NFD}.cloudsc")), b"p").expect("seed");

        let (created, removed) = sweep_injected(
            &state,
            &sync,
            vec![listing_entry("file", &format!("/{NAME_NFC}"))],
        );

        assert_eq!(created, 1);
        assert_eq!(removed, vec![NAME_NFD.to_string()]);
    }

    // -----------------------------------------------------------------------
    // DBSYNC-111: a folder Dropbox no longer has loses its placeholders
    // -----------------------------------------------------------------------

    #[cfg(not(windows))]
    mod gone_folder {
        use super::*;

        const NOT_FOUND: &str = r#"{"error":{".tag":"path","path":{".tag":"not_found"}},"error_summary":"path/not_found/"}"#;

        fn sidecar(dir: &Path, name: &str, remote: &str) {
            let meta = CloudscMeta {
                version: 1,
                tag: "file".to_string(),
                remote_path_display: remote.to_string(),
            };
            write_cloudsc_placeholder_file(&dir.join(format!("{name}.cloudsc")), &meta).unwrap();
        }

        fn sweep(state: &AppState, remote: &str, local: &Path) -> AppResult<usize> {
            handle_list_folder_failure(state, remote, local, 409, NOT_FOUND)
        }

        fn gone_with_two_sidecars(sync: &Path) -> PathBuf {
            let gone = sync.join("Gone");
            sidecar(&gone, "a.txt", "/Gone/a.txt");
            sidecar(&gone, "b.txt", "/Gone/b.txt");
            gone
        }

        #[test]
        fn deleted_placeholder_only_folder_is_removed_with_its_row() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let gone = gone_with_two_sidecars(&sync);
            state.db.upsert_known_folder("Gone").unwrap();

            assert_eq!(sweep(&state, "/Gone", &gone).unwrap(), 0);

            assert!(!gone.exists(), "folder removed");
            assert!(state.db.list_known_folders().unwrap().is_empty());
        }

        #[test]
        fn a_real_file_keeps_its_folder() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let gone = gone_with_two_sidecars(&sync);
            fs::write(gone.join("c.txt"), b"mine").unwrap();
            state.db.upsert_known_folder("Gone").unwrap();

            sweep(&state, "/Gone", &gone).unwrap();

            assert!(!gone.join("a.txt.cloudsc").exists());
            assert!(!gone.join("b.txt.cloudsc").exists());
            assert!(gone.join("c.txt").exists());
            assert_eq!(state.db.list_known_folders().unwrap(), vec!["Gone"]);
        }

        /// DBSYNC-111, gate 3: while a folder move into `New` is queued, `New` is not-found on
        /// Dropbox, and a sidecar whose target IS a direct child of `/New` (gate 1 would remove
        /// it) must still be left alone.
        #[test]
        fn an_active_folder_move_into_the_folder_blocks_the_cleanup() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let new = sync.join("New");
            sidecar(&new, "a", "/New/a");
            state.db.upsert_known_folder("New").unwrap();
            state
                .db
                .enqueue_job("move", Some("Old"), Some("New"))
                .unwrap();
            sweep(&state, "/New", &new).unwrap();
            assert!(new.join("a.cloudsc").exists());
            assert_eq!(state.db.list_known_folders().unwrap(), vec!["New"]);
        }

        /// DBSYNC-111, gate 1: a renamed folder's sidecars still name `/Old`, so the prune of
        /// `/New` (not-found until the move lands) keeps them.
        #[test]
        fn a_renamed_folders_sidecars_survive_the_prune_before_the_move_lands() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let new = sync.join("New");
            sidecar(&new, "a", "/Old/a");
            state.db.upsert_known_folder("New").unwrap();
            sweep(&state, "/New", &new).unwrap();
            assert!(new.join("a.cloudsc").exists());
        }

        #[test]
        fn sidecars_pointing_elsewhere_are_kept() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let copy = sync.join("Copy");
            sidecar(&copy, "a.txt", "/Gone/a.txt");
            state.db.upsert_known_folder("Copy").unwrap();

            sweep(&state, "/Copy", &copy).unwrap();

            assert!(copy.join("a.txt.cloudsc").exists());
            assert_eq!(state.db.list_known_folders().unwrap(), vec!["Copy"]);
        }

        #[test]
        fn a_pending_upload_under_the_folder_blocks_the_cleanup() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let gone = gone_with_two_sidecars(&sync);
            state.db.upsert_known_folder("Gone").unwrap();
            state
                .db
                .enqueue_job("upload", None, Some("Gone/new.txt"))
                .unwrap();

            sweep(&state, "/Gone", &gone).unwrap();

            assert!(gone.join("a.txt.cloudsc").exists());
            assert!(gone.join("b.txt.cloudsc").exists());
            assert_eq!(state.db.list_known_folders().unwrap(), vec!["Gone"]);
        }

        #[test]
        fn a_queued_move_into_the_folder_blocks_the_cleanup() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let gone = gone_with_two_sidecars(&sync);
            state
                .db
                .enqueue_job("move", Some("Old"), Some("Gone"))
                .unwrap();

            sweep(&state, "/Gone", &gone).unwrap();

            assert!(gone.join("a.txt.cloudsc").exists());
        }

        #[test]
        fn a_job_covering_an_ancestor_blocks_the_cleanup() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let sub = sync.join("Parent").join("Gone");
            sidecar(&sub, "a.txt", "/Parent/Gone/a.txt");
            state
                .db
                .enqueue_job("move", Some("Old"), Some("Parent"))
                .unwrap();

            sweep(&state, "/Parent/Gone", &sub).unwrap();

            assert!(sub.join("a.txt.cloudsc").exists());
        }

        #[test]
        fn a_new_empty_local_folder_is_kept() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let fresh = sync.join("Fresh");
            fs::create_dir_all(&fresh).unwrap();
            state.db.upsert_known_folder("Fresh").unwrap();

            sweep(&state, "/Fresh", &fresh).unwrap();

            assert!(fresh.exists());
            assert_eq!(state.db.list_known_folders().unwrap(), vec!["Fresh"]);
        }

        #[test]
        fn nested_placeholder_only_folders_are_removed_contents_first() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let gone = sync.join("Gone");
            sidecar(&gone.join("Sub"), "y.txt", "/Gone/Sub/y.txt");
            sidecar(&gone, "x", "/Gone/x");
            state.db.upsert_known_folder("Gone").unwrap();
            state.db.upsert_known_folder("Gone/Sub").unwrap();

            sweep(&state, "/Gone", &gone).unwrap();

            assert!(!gone.exists());
            assert!(state.db.list_known_folders().unwrap().is_empty());
        }

        #[test]
        fn a_nested_folder_that_is_not_empty_keeps_its_parent() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let gone = sync.join("Gone");
            sidecar(&gone.join("Sub"), "y.txt", "/Gone/Sub/y.txt");
            fs::write(gone.join("Sub").join("real.txt"), b"x").unwrap();
            sidecar(&gone, "x", "/Gone/x");
            state.db.upsert_known_folder("Gone").unwrap();
            state.db.upsert_known_folder("Gone/Sub").unwrap();

            sweep(&state, "/Gone", &gone).unwrap();

            assert!(gone.join("Sub").join("real.txt").exists());
            assert_eq!(
                state.db.list_known_folders().unwrap(),
                vec!["Gone", "Gone/Sub"]
            );
        }

        #[test]
        fn a_folder_left_with_only_ds_store_is_removed() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let gone = gone_with_two_sidecars(&sync);
            fs::write(gone.join(".DS_Store"), b"junk").unwrap();

            sweep(&state, "/Gone", &gone).unwrap();

            assert!(!gone.exists());
        }

        #[test]
        fn an_unreadable_sidecar_is_kept_with_its_folder() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let gone = gone_with_two_sidecars(&sync);
            fs::write(gone.join("junk.cloudsc"), b"\xff\x00 not a sidecar").unwrap();
            state.db.upsert_known_folder("Gone").unwrap();

            sweep(&state, "/Gone", &gone).unwrap();

            assert!(gone.join("junk.cloudsc").exists());
            assert!(!gone.join("a.txt.cloudsc").exists());
            assert_eq!(state.db.list_known_folders().unwrap(), vec!["Gone"]);
        }

        #[test]
        fn other_failures_remove_nothing_and_error() {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s");
            let state = build_state(&sync);
            let gone = gone_with_two_sidecars(&sync);

            let err = handle_list_folder_failure(
                &state,
                "/Gone",
                &gone,
                409,
                r#"{"error_summary":"path/malformed_path/"}"#,
            );
            assert!(err.is_err());
            // Today's lenient match: a non-anchored path/not_found is Ok(0), nothing removed.
            let lenient = handle_list_folder_failure(
                &state,
                "/Gone",
                &gone,
                500,
                r#"{"error_summary":"x/","user_message":"path/not_found"}"#,
            );
            assert_eq!(lenient.unwrap(), 0);
            assert!(gone.join("a.txt.cloudsc").exists());
        }

        #[test]
        fn classifier() {
            assert!(is_list_folder_not_found(409, NOT_FOUND));
            assert!(!is_list_folder_not_found(
                409,
                r#"{"user_message":"path/not_found","error_summary":"other/"}"#
            ));
            assert!(!is_list_folder_not_found(
                409,
                r#"{"error_summary":"path/malformed_path/"}"#
            ));
            assert!(!is_list_folder_not_found(
                409,
                r#"{"error_summary":"path_lookup/not_found/.."}"#
            ));
            assert!(!is_list_folder_not_found(409, "path/not_found"));
            assert!(!is_list_folder_not_found(500, NOT_FOUND));
            assert!(!is_list_folder_not_found(429, NOT_FOUND));
        }
    }
}
