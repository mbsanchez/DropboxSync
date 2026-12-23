use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use reqwest::blocking::{Body, Client};
use tauri::{Emitter, EventTarget};

use crate::auth_session::get_access_token;
use crate::error::{AppError, AppResult};
use crate::models::{
    DropboxListFolderResponse, ListRemoteFolderResponse, MoveV2Response, RemoteEntry,
    SyncConflictEvent, UploadCommitResponse, UploadProgressEvent, UploadSessionStartResponse,
};
use crate::path_util::{
    create_conflicted_copy, hash_file, is_ignored_local_path, key_from_disk, key_from_dropbox,
    normalize_dropbox_path, safe_join, unique_conflicted_name,
};
use crate::state::AppState;
use crate::storage::db::FileIndexRow;

/// Atomically replaces `target` with the contents of `temp`, which must live in
/// the same directory as `target` so the replace is a single filesystem
/// metadata update rather than a cross-volume copy.
#[cfg(windows)]
fn atomic_replace(temp: &Path, target: &Path) -> AppResult<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING};

    let temp_wide: Vec<u16> = temp
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let target_wide: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // SAFETY: `temp_wide` and `target_wide` are valid, NUL-terminated UTF-16
    // buffers (LPCWSTR) owned by this function and kept alive for the
    // duration of the call; `MoveFileExW` only reads them and does not retain
    // the pointers past its return.
    let ok = unsafe {
        MoveFileExW(
            temp_wide.as_ptr(),
            target_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING,
        )
    };

    if ok == 0 {
        return Err(AppError::Io(format!(
            "atomic replace failed ({} -> {}): {}",
            temp.display(),
            target.display(),
            io::Error::last_os_error()
        )));
    }

    Ok(())
}

/// Atomically replaces `target` with the contents of `temp` (same-directory rename).
#[cfg(not(windows))]
fn atomic_replace(temp: &Path, target: &Path) -> AppResult<()> {
    fs::rename(temp, target).map_err(|e| {
        AppError::Io(format!(
            "atomic replace failed ({} -> {}): {e}",
            temp.display(),
            target.display()
        ))
    })
}

/// Walks a `reqwest::Error`'s `source()` chain and joins every message so the
/// real underlying cause (connection reset, timed out, TLS failure, etc.) is
/// surfaced instead of the generic top-level "error sending request for url".
fn describe_reqwest_error(e: &reqwest::Error) -> String {
    let mut msg = e.to_string();
    let mut cause = std::error::Error::source(e);
    while let Some(err) = cause {
        msg.push_str(" | caused by: ");
        msg.push_str(&err.to_string());
        cause = err.source();
    }
    msg
}

/// Retries `f` up to `max_attempts` times when it fails with a *transient*
/// error per [`AppError::is_transient`]: a transport-level failure
/// (`AppError::Network`, set by every `.map_err` around a `.send()` call), a
/// Dropbox rate-limit (`too_many_write_operations` / `too_many_requests` /
/// HTTP 429), or a server-side error (HTTP 5xx) — all of which are worth
/// backing off and retrying rather than failing the whole job outright.
/// Other HTTP status errors (e.g. plain 4xx) are not retried here since those
/// are either handled by session-resume logic or should bubble straight up.
/// Uses a linear backoff (`2s * attempt`) between attempts.
fn retry_transient<T>(
    label: &str,
    max_attempts: u32,
    mut f: impl FnMut() -> AppResult<T>,
) -> AppResult<T> {
    let mut attempt: u32 = 1;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                let transient = e.is_transient();
                if transient && attempt < max_attempts {
                    let wait_secs = 2u64 * attempt as u64;
                    tracing::warn!(
                        label,
                        attempt,
                        max_attempts,
                        wait_secs,
                        error = %e,
                        "transient error, retrying"
                    );
                    std::thread::sleep(Duration::from_secs(wait_secs));
                    attempt += 1;
                    continue;
                }
                return Err(e);
            }
        }
    }
}

/// Downloads `path_display` from Dropbox and writes it to `target` without
/// buffering the whole response body in memory: the body is streamed straight
/// to a same-directory temp file, which is then atomically renamed onto
/// `target` so a crash or interruption mid-download never leaves `target`
/// truncated or corrupted.
/// Download a remote file's full bytes to an arbitrary local `target` path, for
/// CfAPI on-demand hydration (DBSYNC-59): the fetch-data callback streams the
/// bytes back to the platform via `CfExecute`. Reuses the tested whole-file
/// download; deliberately does NOT touch the DB index, the sync-root target path,
/// or the conflict guard (that is `download_remote_file_internal`'s job).
#[cfg(windows)]
pub(crate) fn download_to_path(
    state: &AppState,
    path_display: &str,
    target: &Path,
) -> AppResult<()> {
    let token = get_access_token(state)?;
    fetch_and_write_file(&state.http_client, &token, path_display, target)
}

/// Downloads exactly revision `rev` into `target`, for the File Provider exchange (DBSYNC-95). Like
/// [`download_to_path`] it touches neither the index nor the sync root. `shown_path` is what the
/// progress events and errors name.
#[cfg(target_os = "macos")]
pub(crate) fn download_revision_to_path(
    state: &AppState,
    rev: &str,
    shown_path: &str,
    target: &Path,
) -> AppResult<()> {
    let token = get_access_token(state)?;
    fetch_revision_or_path(
        &state.http_client,
        &token,
        &format!("rev:{rev}"),
        shown_path,
        target,
    )
}

/// One content-endpoint call (`content.dropboxapi.com/2/<endpoint>`) with `body` as the payload, for
/// the File Provider writes (DBSYNC-95). Returns the JSON answer; a non-success status is
/// `AppError::Dropbox` with the body, whose `error_summary` the caller reads.
#[cfg(target_os = "macos")]
pub(crate) fn post_content(
    state: &AppState,
    endpoint: &str,
    arg: &serde_json::Value,
    body: File,
    len: u64,
) -> AppResult<serde_json::Value> {
    let token = get_access_token(state)?;
    let resp = state
        .http_client
        .post(format!("https://content.dropboxapi.com/2/{endpoint}"))
        .bearer_auth(token.as_str())
        .header("Dropbox-API-Arg", arg.to_string())
        .header("Content-Type", "application/octet-stream")
        .body(Body::sized(body, len))
        .timeout(Duration::from_secs(300))
        .send()
        .map_err(|e| {
            AppError::Network(format!("{endpoint} failed: {}", describe_reqwest_error(&e)))
        })?;
    json_or_dropbox_error(resp, endpoint)
}

/// One File Provider write to Dropbox at a time (DBSYNC-95). Finder sends a selection as concurrent
/// calls, and Dropbox answers concurrent writes with 429: measured live, 40 of 50 parallel deletes and
/// 2 of 6 parallel creates.
#[cfg(target_os = "macos")]
static FP_WRITE_LANE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// How long a write waits for the lane before it gives up untried. A write also checks, once it has the
/// lane, that the extension still waits for it (`LiveDropbox::lane`).
#[cfg(target_os = "macos")]
const FP_WRITE_LANE_PATIENCE: Duration = Duration::from_secs(240);

/// Takes the lane, or fails with a retryable error after [`FP_WRITE_LANE_PATIENCE`] without sending
/// anything.
#[cfg(target_os = "macos")]
pub(crate) fn fp_write_lane() -> AppResult<std::sync::MutexGuard<'static, ()>> {
    let started = std::time::Instant::now();
    loop {
        match FP_WRITE_LANE.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        if started.elapsed() >= FP_WRITE_LANE_PATIENCE {
            return Err(AppError::Other(
                "another write held the lane too long".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A File Provider upload above one chunk, through an upload session (DBSYNC-95).
/// `commit` is what `files/upload` would take (path, mode, autorename, strict_conflict), so a conflict
/// answers the same `path/conflict/..` either way. Chunks are retried as the sync folder's are; the
/// `finish` is not, because a retry after a commit that landed would answer a conflict for the file
/// just written. Only `finish` writes to the namespace, so only it takes the lane: a long upload does
/// not hold up deletes and renames while its bytes travel.
#[cfg(target_os = "macos")]
pub(crate) fn post_content_session(
    state: &AppState,
    commit: &serde_json::Value,
    file: File,
    len: u64,
    abandoned: &dyn Fn() -> bool,
) -> AppResult<serde_json::Value> {
    send_session(
        &mut || get_access_token(state),
        &DropboxSession(&state.http_client),
        commit,
        file,
        len,
        UPLOAD_CHUNK_SIZE,
        abandoned,
    )
}

/// The three requests of an upload session. Dropbox in the app; a recorder in tests.
#[cfg(target_os = "macos")]
trait SessionRequests {
    fn start(&self, token: &str) -> AppResult<String>;
    fn append(&self, token: &str, session: &str, offset: u64, chunk: &[u8]) -> AppResult<()>;
    fn finish(
        &self,
        token: &str,
        arg: &serde_json::Value,
        last: Vec<u8>,
    ) -> AppResult<serde_json::Value>;
}

#[cfg(target_os = "macos")]
struct DropboxSession<'a>(&'a Client);

#[cfg(target_os = "macos")]
impl SessionRequests for DropboxSession<'_> {
    fn start(&self, token: &str) -> AppResult<String> {
        start_upload_session(self.0, token)
    }

    fn append(&self, token: &str, session: &str, offset: u64, chunk: &[u8]) -> AppResult<()> {
        append_upload_chunk(self.0, token, session, offset, chunk)
    }

    fn finish(
        &self,
        token: &str,
        arg: &serde_json::Value,
        last: Vec<u8>,
    ) -> AppResult<serde_json::Value> {
        let resp = self
            .0
            .post("https://content.dropboxapi.com/2/files/upload_session/finish")
            .bearer_auth(token)
            .header("Dropbox-API-Arg", arg.to_string())
            .header("Content-Type", "application/octet-stream")
            .body(last)
            .timeout(Duration::from_secs(300))
            .send()
            .map_err(|e| {
                AppError::Network(format!(
                    "upload_session/finish failed: {}",
                    describe_reqwest_error(&e)
                ))
            })?;
        json_or_dropbox_error(resp, "upload_session/finish")
    }
}

/// [`post_content_session`] with its token source and requests passed in. The token is asked for
/// before every request and every retry of one, not once: a session can outlive the access token it started with, and the
/// source (the session cache) refreshes it shortly before it expires (DBSYNC-120).
#[cfg(target_os = "macos")]
fn send_session(
    token: &mut dyn FnMut() -> AppResult<zeroize::Zeroizing<String>>,
    requests: &dyn SessionRequests,
    commit: &serde_json::Value,
    mut file: impl Read,
    len: u64,
    chunk_size: usize,
    abandoned: &dyn Fn() -> bool,
) -> AppResult<serde_json::Value> {
    let gave_up = || AppError::Other("the extension stopped waiting".into());
    // Asked for inside each attempt: one append can run for minutes with its retries, longer than the
    // margin before expiry at which the source refreshes.
    let session = retry_transient("upload_session/start", 4, || {
        requests.start(token()?.as_str())
    })?;
    let (appends, last_offset) = session_plan(len, chunk_size as u64);
    let mut buf = vec![0u8; chunk_size];
    for i in 0..appends {
        if abandoned() {
            return Err(gave_up());
        }
        file.read_exact(&mut buf)?;
        let offset = i * chunk_size as u64;
        retry_transient("upload_session/append_v2", 4, || {
            requests.append(token()?.as_str(), &session, offset, &buf)
        })?;
    }
    let mut last = vec![0u8; (len - last_offset) as usize];
    file.read_exact(&mut last)?;
    let arg = serde_json::json!({
        "cursor": { "session_id": session, "offset": last_offset },
        "commit": commit,
    });
    let _lane = fp_write_lane()?;
    if abandoned() {
        return Err(gave_up());
    }
    // Under the lane, so a refresh here holds up other writes; before it, a long wait for the lane could
    // outlast the margin before expiry.
    requests.finish(token()?.as_str(), &arg, last)
}

/// How a session sends `len` bytes in chunks of `chunk`: the number of full appends, and the offset of
/// the rest, which goes with `finish`. The rest is never empty for a non-empty file: a file of whole
/// chunks keeps its last chunk for `finish`.
#[cfg(target_os = "macos")]
fn session_plan(len: u64, chunk: u64) -> (u64, u64) {
    let appends = len.saturating_sub(1) / chunk;
    (appends, appends * chunk)
}

/// One RPC call (`api.dropboxapi.com/2/<endpoint>`) for the File Provider writes (DBSYNC-95).
#[cfg(target_os = "macos")]
pub(crate) fn post_rpc(
    state: &AppState,
    endpoint: &str,
    arg: &serde_json::Value,
) -> AppResult<serde_json::Value> {
    let token = get_access_token(state)?;
    let resp = state
        .http_client
        .post(format!("https://api.dropboxapi.com/2/{endpoint}"))
        .bearer_auth(token.as_str())
        .json(arg)
        .timeout(Duration::from_secs(120))
        .send()
        .map_err(|e| {
            AppError::Network(format!("{endpoint} failed: {}", describe_reqwest_error(&e)))
        })?;
    json_or_dropbox_error(resp, endpoint)
}

#[cfg(target_os = "macos")]
fn json_or_dropbox_error(
    resp: reqwest::blocking::Response,
    endpoint: &str,
) -> AppResult<serde_json::Value> {
    let status = resp.status();
    if !status.is_success() {
        let body = resp
            .text()
            .unwrap_or_else(|_| "<unreadable body>".to_string());
        return Err(AppError::Dropbox {
            status: status.as_u16(),
            message: format!("{endpoint}: {body}"),
        });
    }
    resp.json::<serde_json::Value>()
        .map_err(|e| AppError::Network(format!("{endpoint} answer unreadable: {e}")))
}

fn fetch_and_write_file(
    client: &Client,
    token: &str,
    path_display: &str,
    target: &Path,
) -> AppResult<()> {
    fetch_revision_or_path(client, token, path_display, path_display, target)
}

/// `source` is what Dropbox is asked for, a path or `rev:<rev>`; `path_display` is what the progress
/// events and errors name.
fn fetch_revision_or_path(
    client: &Client,
    token: &str,
    source: &str,
    path_display: &str,
    target: &Path,
) -> AppResult<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| AppError::Io(format!("failed to create parent directory: {e}")))?;
    }

    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let temp = target.with_file_name(format!(
        "{file_name}.dropboxsync-tmp-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));

    // 300s (not the 120s used for upload-session/single-shot-upload requests):
    // reqwest's blocking `timeout` bounds the *entire* request including
    // streaming the full response body, and this is a single-request
    // whole-file download — a large placeholder hydration could legitimately
    // exceed 120s on a slow link, so 120s would regress large-file hydration.
    // 300s still bounds a true stall. A future ranged/chunked download could
    // tighten this back down.
    let mut download_resp = client
        .post("https://content.dropboxapi.com/2/files/download")
        .bearer_auth(token)
        .header(
            "Dropbox-API-Arg",
            serde_json::json!({ "path": source }).to_string(),
        )
        .timeout(Duration::from_secs(300))
        .send()
        .map_err(|e| {
            AppError::Network(format!(
                "download request failed: {}",
                describe_reqwest_error(&e)
            ))
        })?;

    if !download_resp.status().is_success() {
        let status = download_resp.status();
        let body = download_resp
            .text()
            .unwrap_or_else(|_| "<unreadable body>".to_string());
        return Err(AppError::Dropbox {
            status: status.as_u16(),
            message: format!("download for {path_display}: {body}"),
        });
    }

    // Stream the body to disk in chunks (instead of io::copy) so we can emit
    // throttled `download-progress` events for the sync-progress UI (DBSYNC-34).
    let total = download_resp.content_length().unwrap_or(0);
    let write_result: AppResult<()> = (|| {
        let mut tmp_file = File::create(&temp)
            .map_err(|e| AppError::Io(format!("failed creating temp file: {e}")))?;
        let mut buf = vec![0u8; 64 * 1024];
        let mut transferred: u64 = 0;
        let mut last_emit = std::time::Instant::now();
        let mut last_emit_bytes: u64 = 0;
        emit_download_progress(path_display, 0, total);
        loop {
            let n = download_resp
                .read(&mut buf)
                .map_err(|e| AppError::Io(format!("failed reading download stream: {e}")))?;
            if n == 0 {
                break;
            }
            tmp_file
                .write_all(&buf[..n])
                .map_err(|e| AppError::Io(format!("failed writing local file: {e}")))?;
            transferred += n as u64;
            // Throttle: emit at most every ~256 KiB or ~100ms.
            if transferred - last_emit_bytes >= 256 * 1024
                || last_emit.elapsed() >= Duration::from_millis(100)
            {
                emit_download_progress(path_display, transferred, total);
                last_emit = std::time::Instant::now();
                last_emit_bytes = transferred;
            }
        }
        // Final 100% tick (total may be 0/unknown; report the actual byte count).
        emit_download_progress(path_display, transferred, transferred.max(total));
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }

    if let Err(e) = atomic_replace(&temp, target) {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }

    Ok(())
}

pub(crate) fn list_remote_folder(
    state: &AppState,
    path: String,
) -> AppResult<ListRemoteFolderResponse> {
    let token = get_access_token(state)?;

    let folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;

    // Folded once for the whole listing, not per entry (DBSYNC-114).
    let scope_filter = crate::path_util::PrefixFilter::load(&state.db)?;

    let dropbox_path = normalize_dropbox_path(&path)?;

    let client = &state.http_client;
    let response = client
        .post("https://api.dropboxapi.com/2/files/list_folder")
        .bearer_auth(token.as_str())
        .json(&serde_json::json!({
            "path": dropbox_path,
            "recursive": false,
            "include_deleted": false
        }))
        .send()
        .map_err(|e| {
            AppError::Network(format!(
                "list_folder request failed: {}",
                describe_reqwest_error(&e)
            ))
        })?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response
            .text()
            .unwrap_or_else(|_| "<unreadable body>".to_string());
        return Err(AppError::Dropbox {
            status: status.as_u16(),
            message: format!("list_folder: {body}"),
        });
    }

    let entries_resp: DropboxListFolderResponse = response
        .json()
        .map_err(|e| AppError::Other(format!("list_folder parse failed: {e}")))?;

    let mut entries = Vec::new();
    for entry in entries_resp.entries {
        let Some(path_display) = entry.path_display else {
            continue;
        };
        let relative = key_from_dropbox(&path_display);
        // A poisoned remote entry that tries to traverse out of the sync root is
        // never "synced"; refuse the join and treat it as not present locally.
        let is_synced = safe_join(Path::new(&folder), &relative)
            .map(|p| p.exists())
            .unwrap_or(false);
        let is_excluded = !scope_filter.file_synced(&relative);

        entries.push(RemoteEntry {
            tag: entry.tag,
            path_display,
            size: entry.size,
            is_synced,
            is_excluded,
        });
    }

    Ok(ListRemoteFolderResponse {
        current_path: dropbox_path,
        entries,
    })
}

/// Size threshold above which uploads should switch from a single-shot
/// request to a chunked upload session (wired in a later slice). Dropbox
/// itself caps single-request uploads at 150 MiB.
const UPLOAD_SESSION_THRESHOLD_BYTES: u64 = 150 * 1024 * 1024;

/// Chunk size used when streaming a file through the Dropbox upload-session
/// API (`upload_session/start` + `append_v2` + `finish`). Chosen to bound
/// peak memory usage regardless of file size.
pub(crate) const UPLOAD_CHUNK_SIZE: usize = 8 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UploadStrategy {
    SingleShot,
    Session,
}

/// Pure routing helper: decides which upload strategy a file of `size_bytes`
/// should use.
pub(crate) fn choose_upload_strategy(size_bytes: u64) -> UploadStrategy {
    if size_bytes >= UPLOAD_SESSION_THRESHOLD_BYTES {
        UploadStrategy::Session
    } else {
        UploadStrategy::SingleShot
    }
}

/// Starts a new Dropbox upload session and returns its `session_id`.
fn start_upload_session(client: &Client, token: &str) -> AppResult<String> {
    let resp = client
        .post("https://content.dropboxapi.com/2/files/upload_session/start")
        .bearer_auth(token)
        .header(
            "Dropbox-API-Arg",
            serde_json::json!({ "close": false }).to_string(),
        )
        .header("Content-Type", "application/octet-stream")
        .body(Vec::<u8>::new())
        .timeout(Duration::from_secs(120))
        .send()
        .map_err(|e| {
            AppError::Network(format!(
                "upload_session/start request failed: {}",
                describe_reqwest_error(&e)
            ))
        })?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp
            .text()
            .unwrap_or_else(|_| "<unreadable body>".to_string());
        return Err(AppError::Dropbox {
            status: status.as_u16(),
            message: format!("upload_session/start: {body}"),
        });
    }

    let parsed: UploadSessionStartResponse = resp
        .json()
        .map_err(|e| AppError::Other(format!("upload_session/start parse failed: {e}")))?;

    Ok(parsed.session_id)
}

/// Appends one chunk of data to an in-progress upload session at `offset`.
fn append_upload_chunk(
    client: &Client,
    token: &str,
    session_id: &str,
    offset: u64,
    chunk: &[u8],
) -> AppResult<()> {
    let resp = client
        .post("https://content.dropboxapi.com/2/files/upload_session/append_v2")
        .bearer_auth(token)
        .header(
            "Dropbox-API-Arg",
            serde_json::json!({
                "cursor": { "session_id": session_id, "offset": offset },
                "close": false
            })
            .to_string(),
        )
        .header("Content-Type", "application/octet-stream")
        .body(chunk.to_vec())
        .timeout(Duration::from_secs(120))
        .send()
        .map_err(|e| {
            AppError::Network(format!(
                "upload_session/append_v2 request failed: {}",
                describe_reqwest_error(&e)
            ))
        })?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp
            .text()
            .unwrap_or_else(|_| "<unreadable body>".to_string());
        return Err(AppError::Dropbox {
            status: status.as_u16(),
            message: format!("upload_session/append_v2: {body}"),
        });
    }

    Ok(())
}

/// Finishes an upload session, committing the accumulated bytes plus
/// `last_chunk` to `dropbox_path` (overwrite mode).
fn finish_upload_session(
    client: &Client,
    token: &str,
    session_id: &str,
    offset: u64,
    dropbox_path: &str,
    last_chunk: &[u8],
) -> AppResult<Option<UploadCommitResponse>> {
    let resp = client
        .post("https://content.dropboxapi.com/2/files/upload_session/finish")
        .bearer_auth(token)
        .header(
            "Dropbox-API-Arg",
            serde_json::json!({
                "cursor": { "session_id": session_id, "offset": offset },
                "commit": {
                    "path": dropbox_path,
                    "mode": { ".tag": "overwrite" }
                }
            })
            .to_string(),
        )
        .header("Content-Type", "application/octet-stream")
        .body(last_chunk.to_vec())
        .timeout(Duration::from_secs(120))
        .send()
        .map_err(|e| {
            AppError::Network(format!(
                "upload_session/finish request failed: {}",
                describe_reqwest_error(&e)
            ))
        })?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp
            .text()
            .unwrap_or_else(|_| "<unreadable body>".to_string());
        return Err(AppError::Dropbox {
            status: status.as_u16(),
            message: format!("upload_session/finish: {body}"),
        });
    }

    // The commit response is the file's metadata, carrying the `id`, `rev` and
    // `content_hash` Dropbox just assigned. Returned rather than discarded so the caller can
    // record the remote row — see `upload_local_file_internal`. Best-effort: a parse failure
    // must never fail an upload that has already committed.
    Ok(resp.json::<UploadCommitResponse>().ok())
}

/// Pure boundary check: is the chunk just read (`bytes_read` bytes, starting
/// at `offset`) the last one for a file of `total_len` bytes? Also treats an
/// overshoot (`offset + bytes_read > total_len`) as final, defensively.
fn is_final_chunk(offset: u64, bytes_read: usize, total_len: u64) -> bool {
    offset + bytes_read as u64 >= total_len
}

/// Half of the download-conflict decision: does the **baseline** say these local bytes were
/// never synced? The call site uses [`download_would_destroy_local`], which also
/// short-circuits when the remote already holds exactly what is on disk.
///
/// True when the file exists on disk **and** either:
///
/// - the on-disk hash differs from a real previously-synced baseline — the user edited it
///   since the last sync; or
/// - the baseline is [`crate::storage::db::Db::HASH_NEEDS_RESCAN`] (DBSYNC-56) — there are
///   unuploaded local bytes and no trustworthy record of what they were.
///
/// A `None` baseline is **not** a conflict: nothing was ever recorded, so nothing proves a
/// local modification. That is the opposite of the marker, which is a row that WAS advanced
/// for a real edit — a distinction an earlier version of this change got backwards.
///
/// (This doc block said "true only when we have a previously-synced baseline hash" for three
/// rounds after the marker arm was added, because every correction edited the comments
/// *inside* the match and never looked above the signature.)
fn download_would_conflict(
    target_exists: bool,
    on_disk_hash: &str,
    baseline_hash: Option<&str>,
) -> bool {
    if !target_exists {
        return false;
    }
    match baseline_hash {
        None => false, // never indexed locally — nothing to protect against
        // A row marked for rescan (DBSYNC-56) is CONFLICT, and it is worth being exact
        // about why, because a first version of this got it backwards and would have lost
        // bytes.
        //
        // `None` and the marker look alike — neither gives a usable baseline — but they
        // carry opposite information. `None` means there is no row at all: nothing was ever
        // recorded, so nothing proves a local modification. The marker means a row that WAS
        // advanced for a real local edit whose upload was then cancelled, so these bytes may
        // be content Dropbox has never received. Overwriting them is precisely the loss this
        // ticket exists to prevent.
        //
        // The cost is bounded: `conflict_copy_with_content_exists` at the call site dedupes
        // by content, so this is one copy per distinct on-disk content, not one per download.
        Some(baseline) if baseline == crate::storage::db::Db::HASH_NEEDS_RESCAN => true,
        Some(baseline) => on_disk_hash != baseline,
    }
}

/// Would writing the remote copy over `on_disk_hash` destroy local bytes Dropbox does not
/// have? The whole decision, in one place, so it can be tested (DBSYNC-56).
///
/// [`download_would_conflict`] answers only half of it. This composes that with the check
/// that matters most and is easiest to get wrong: **if the recorded remote hash already
/// equals the on-disk hash, those exact bytes WERE on Dropbox when that row was recorded**
/// — so overwriting them cannot
/// destroy anything — whatever the baseline says, and regardless of which call site we came
/// from or whether the remote row was freshly advanced.
///
/// Past tense on purpose: the row can be stale (the remote moved on, and those bytes now
/// live only in Dropbox's version history) or deliberately retained for a path Dropbox no
/// longer has at all, which `reconcile_remote_absent` now does on purpose for a marked row.
/// The guard holds anyway — it is no weaker than the pre-existing baseline arm, which
/// accepts exactly the same standard — but "are on Dropbox" would be a present-tense
/// invariant the code elsewhere intentionally violates.
///
/// That last part is why the guard is expressed this way rather than as "the sweep just
/// updated the row": `download_remote_file_internal` also runs from `.cloudsc` hydration and
/// from a manual IPC download, where no sweep advanced anything. The identical-bytes
/// argument holds for all three; a freshness argument would hold for only one.
fn download_would_destroy_local(
    remote_hash: Option<&str>,
    on_disk_hash: &str,
    baseline_hash: Option<&str>,
) -> bool {
    if remote_hash == Some(on_disk_hash) {
        return false;
    }
    download_would_conflict(true, on_disk_hash, baseline_hash)
}

/// Does a conflicted-copy sibling of `target` already hold exactly `content_hash`?
///
/// Dedupe guard for the download-conflict path: a `download` job that fails its
/// network fetch is retried (up to `max_attempts`), and each retry re-observes the
/// same unsynced local edit — without this check it would spawn a fresh
/// `(conflicted copy …)` file and a duplicate `sync_conflicts` row every attempt.
/// Matching by CONTENT (not by path/existence) means a genuinely different *later*
/// local edit still produces a new copy, and it survives app restarts since the
/// copies live on disk. Best-effort: any read/hash error is treated as "not found"
/// so it can never suppress a real conflict copy.
fn conflict_copy_with_content_exists(target: &Path, content_hash: &str) -> AppResult<bool> {
    let (Some(parent), Some(stem)) = (target.parent(), target.file_stem()) else {
        return Ok(false);
    };
    let prefix = format!("{} (conflicted copy ", stem.to_string_lossy());
    let entries = match std::fs::read_dir(parent) {
        Ok(e) => e,
        Err(_) => return Ok(false),
    };
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        if let Ok((hash, _size, _mtime)) = hash_file(&entry.path()) {
            if hash == content_hash {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Emits an `upload-progress` event to the main webview, if an `AppHandle` has been set
/// on `state::APP_HANDLE` (see its doc comment). No-ops silently when no handle is set
/// yet, which keeps offline unit tests (which never call `setup()`) window/handle-free.
fn emit_upload_progress(path: &str, transferred: u64, total: u64) {
    emit_transfer_progress("upload-progress", path, transferred, total);
}

/// Emits a `download-progress` event with the same payload shape as
/// `upload-progress`, so the flyout can show live download progress. The caller
/// throttles emits (bytes/time) to avoid flooding the event bus.
fn emit_download_progress(path: &str, transferred: u64, total: u64) {
    emit_transfer_progress("download-progress", path, transferred, total);
}

/// Shared emitter for `upload-progress` / `download-progress` events. No-ops
/// silently when no `AppHandle` is set on `state::APP_HANDLE` yet (keeps offline
/// unit tests, which never call `setup()`, handle-free).
fn emit_transfer_progress(event_name: &'static str, path: &str, transferred: u64, total: u64) {
    let Some(handle) = crate::state::APP_HANDLE.get() else {
        return;
    };

    let event = UploadProgressEvent {
        path: path.to_string(),
        transferred,
        total,
    };

    match handle.emit_to(
        EventTarget::webview_window("main"),
        event_name,
        event.clone(),
    ) {
        Ok(()) => {}
        Err(e) => {
            tracing::error!(error = %e, event = event_name, "emit_to webview_window(main) failed");
            if let Err(e2) = handle.emit(event_name, event) {
                tracing::error!(error = %e2, event = event_name, "emit global progress failed");
            }
        }
    }
}

/// Emits a `sync-conflict` event to the main webview, if an `AppHandle` has been set
/// on `state::APP_HANDLE` (see its doc comment). No-ops silently when no handle is set
/// yet, which keeps offline unit tests (which never call `setup()`) window/handle-free.
fn emit_sync_conflict(path: &str, conflict_path: &str, reason: &str) {
    let Some(handle) = crate::state::APP_HANDLE.get() else {
        return;
    };

    let event = SyncConflictEvent {
        path: path.to_string(),
        conflict_path: conflict_path.to_string(),
        reason: reason.to_string(),
    };

    match handle.emit_to(
        EventTarget::webview_window("main"),
        "sync-conflict",
        event.clone(),
    ) {
        Ok(()) => {}
        Err(e) => {
            tracing::error!(error = %e, "emit_to webview_window(main) failed");
            if let Err(e2) = handle.emit("sync-conflict", event) {
                tracing::error!(error = %e2, "emit global sync-conflict failed");
            }
        }
    }
}

/// Bundles the mutable session-cursor state (`session_id`/`offset`) that
/// `restart_session` needs to overwrite, so the function's parameter count
/// stays within clippy's `too_many_arguments` threshold.
struct SessionCursor<'a> {
    session_id: &'a mut String,
    offset: &'a mut u64,
}

/// Starts a brand-new upload session (with retry), rewinds `file` to the
/// start, and persists the fresh checkpoint (including the file-identity
/// fields — `file_identity` is `(file_len, file_mtime)` — so a later resume
/// attempt can validate against them). Used when the in-progress session is
/// found to be invalid/expired partway through the upload.
fn restart_session(
    state: &AppState,
    job_id: i64,
    client: &Client,
    token: &str,
    file: &mut File,
    cursor: &mut SessionCursor,
    file_identity: (u64, i64),
) -> AppResult<()> {
    let (file_len, file_mtime) = file_identity;
    let sid = retry_transient("upload_session/start", 4, || {
        start_upload_session(client, token)
    })?;
    file.seek(SeekFrom::Start(0))
        .map_err(|e| AppError::Io(format!("failed seeking to restart upload session: {e}")))?;
    *cursor.session_id = sid;
    *cursor.offset = 0;
    state
        .db
        .save_upload_checkpoint(job_id, cursor.session_id, 0, file_len, file_mtime)?;
    Ok(())
}

/// Uploads `file` (of `len` bytes) to `dropbox_path` via the Dropbox chunked
/// upload-session API, reading and sending at most `UPLOAD_CHUNK_SIZE` bytes
/// at a time so peak memory stays bounded regardless of file size.
///
/// The upload is a point-in-time snapshot of `len` bytes: `len` is captured
/// once by the caller. If the file is truncated concurrently, EOF is reached
/// before `offset` hits `len` and the session is finished with whatever bytes
/// were read (never a busy-loop). Concurrent growth beyond `len` is ignored.
///
/// Resumable across app restarts: the session id, byte offset, and file
/// identity (`len` + mtime) are checkpointed in the DB
/// (`sync_jobs.upload_session_id`/`upload_session_offset`/
/// `upload_session_file_len`/`upload_session_file_mtime`) after every
/// successful chunk, keyed by `job_id`. On entry, an existing checkpoint is
/// resumed from ONLY when its stored file length and mtime both match the
/// file currently being uploaded (in addition to the offset fitting within
/// `len`) — this guards against silently appending new bytes onto a stale
/// session if the local file was modified between attempts, which would
/// otherwise commit a corrupt object. Any mismatch starts a brand-new
/// session at offset 0 instead. Each `append_v2`/`finish` call is itself
/// wrapped in `retry_transient` for transient network/rate-limit/server
/// errors; if the session is found to be invalid/expired, it is abandoned
/// and replaced with a fresh one (bounded to one restart per call).
fn upload_via_session(
    state: &AppState,
    token: &str,
    mut file: File,
    len: u64,
    dropbox_path: &str,
    job_id: i64,
) -> AppResult<Option<UploadCommitResponse>> {
    let client = &state.http_client;
    let committed: Option<UploadCommitResponse>;

    let file_mtime = file
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let (mut session_id, mut offset) = match state.db.get_upload_checkpoint(job_id)? {
        Some((sid, off, ck_len, ck_mtime))
            if off <= len && ck_len == len && ck_mtime == file_mtime =>
        {
            file.seek(SeekFrom::Start(off))
                .map_err(|e| AppError::Io(format!("failed seeking to resume upload: {e}")))?;
            (sid, off)
        }
        _ => {
            let sid = retry_transient("upload_session/start", 4, || {
                start_upload_session(client, token)
            })?;
            state
                .db
                .save_upload_checkpoint(job_id, &sid, 0, len, file_mtime)?;
            (sid, 0)
        }
    };

    let mut buf = vec![0u8; UPLOAD_CHUNK_SIZE];
    let mut restarted = false;

    loop {
        let mut n = 0usize;
        while n < buf.len() {
            let read = file
                .read(&mut buf[n..])
                .map_err(|e| AppError::Io(format!("failed reading local file for upload: {e}")))?;
            if read == 0 {
                break;
            }
            n += read;
        }

        // Premature EOF (file shrank since `len` was read): finishing here
        // avoids an infinite loop of empty `append_v2` calls when `offset < len`.
        // When `is_final_chunk` is already true this is a no-op distinction.
        if n == 0 && !is_final_chunk(offset, n, len) {
            let chunk_offset = offset;
            let result = retry_transient("upload_session/finish", 4, || {
                finish_upload_session(client, token, &session_id, chunk_offset, dropbox_path, &[])
            });
            match result {
                Ok(meta) => {
                    state.db.clear_upload_checkpoint(job_id)?;
                    emit_upload_progress(dropbox_path, offset, len);
                    committed = meta;
                    break;
                }
                Err(e) if !restarted && e.is_session_invalid() => {
                    restarted = true;
                    restart_session(
                        state,
                        job_id,
                        client,
                        token,
                        &mut file,
                        &mut SessionCursor {
                            session_id: &mut session_id,
                            offset: &mut offset,
                        },
                        (len, file_mtime),
                    )?;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }

        if is_final_chunk(offset, n, len) {
            let chunk_offset = offset;
            let result = retry_transient("upload_session/finish", 4, || {
                finish_upload_session(
                    client,
                    token,
                    &session_id,
                    chunk_offset,
                    dropbox_path,
                    &buf[..n],
                )
            });
            match result {
                Ok(meta) => {
                    offset += n as u64;
                    state.db.clear_upload_checkpoint(job_id)?;
                    emit_upload_progress(dropbox_path, offset, len);
                    committed = meta;
                    break;
                }
                Err(e) if !restarted && e.is_session_invalid() => {
                    restarted = true;
                    restart_session(
                        state,
                        job_id,
                        client,
                        token,
                        &mut file,
                        &mut SessionCursor {
                            session_id: &mut session_id,
                            offset: &mut offset,
                        },
                        (len, file_mtime),
                    )?;
                    continue;
                }
                Err(e) => return Err(e),
            }
        } else {
            let chunk_offset = offset;
            let result = retry_transient("upload_session/append_v2", 4, || {
                append_upload_chunk(client, token, &session_id, chunk_offset, &buf[..n])
            });
            match result {
                Ok(()) => {
                    offset += n as u64;
                    state.db.save_upload_checkpoint(
                        job_id,
                        &session_id,
                        offset,
                        len,
                        file_mtime,
                    )?;
                    emit_upload_progress(dropbox_path, offset, len);
                }
                Err(e) if !restarted && e.is_session_invalid() => {
                    restarted = true;
                    restart_session(
                        state,
                        job_id,
                        client,
                        token,
                        &mut file,
                        &mut SessionCursor {
                            session_id: &mut session_id,
                            offset: &mut offset,
                        },
                        (len, file_mtime),
                    )?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    Ok(committed)
}

pub(crate) fn upload_local_file_internal(
    state: &AppState,
    relative: &str,
    job_id: i64,
) -> AppResult<()> {
    upload_local_file_with(
        state,
        relative,
        |rel| crate::remote_index::fetch_remote_file_metadata(state, rel),
        |file, len, dropbox_path| send_to_dropbox(state, job_id, file, len, dropbox_path),
    )
}

/// The real upload body with its two network halves injected (DBSYNC-114): `fetch` is the
/// remote lookup (what Dropbox holds at the path right now) and `send` puts the bytes on
/// Dropbox and returns the commit metadata. Everything else -- the vanished-file handling, the
/// clobber guard, the conflicted-copy resolution, the identical-content skip, recording the
/// landed upload -- is production code in both cases, so a test drives the real thing.
///
/// # Invariants this function enforces (DBSYNC-114, selective sync)
///
/// - **I1 Never overwrite remote content the app has not seen.** A path with no local row, or
///   whose first upload has not landed (`unconfirmed_uploads`), is looked up before it is
///   sent; if Dropbox holds different content, the upload does not happen.
/// - **I3 Never delete or overwrite local bytes that never reached Dropbox.** The colliding
///   file is moved (renamed, same inode) to a conflicted copy before the original path is
///   released to Dropbox's version; bytes are never copied and then unlinked.
/// - **I4 No long-lived special state.** There is no refusal. A collision is resolved inside
///   this one drain into two ordinary files (Dropbox's version at the name, the local bytes
///   at the conflicted-copy name, which uploads like any new file), the job ends `done`, and
///   nothing is left armed on the original path.
/// - **I2 / I5** are enforced on the deletion side (`sync_pipeline::process_local_file_deletion`)
///   and in the vanished-file branch below: a delete is only ever sent against a rev of
///   bytes the app uploaded or saw; a delete or rename of a file whose upload is queued or in
///   flight is decided by that upload: when the upload answers, the deletion runs against OUR
///   rev; when the file is gone before the job sends anything, the job only untracks it and
///   never deletes on Dropbox. Trade-off: if an upload landed but its response was lost and
///   the user then deleted the file, the file stays on Dropbox and returns as a placeholder
///   (resurrection, not loss).
pub(crate) fn upload_local_file_with(
    state: &AppState,
    relative: &str,
    fetch: impl Fn(&str) -> AppResult<Option<crate::remote_index::RemoteFileMeta>>,
    send: impl FnOnce(File, u64, &str) -> AppResult<Option<UploadCommitResponse>>,
) -> AppResult<()> {
    if relative.ends_with(".cloudsc") {
        return Ok(());
    }

    let folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;

    let local_path = safe_join(Path::new(&folder), relative)?;
    // Distinguish a genuine absence (NotFound) from a transient stat failure
    // (permission, Windows sharing-violation, an editor's atomic save mid-rename).
    // Only a confirmed NotFound is treated as "gone"; anything else is returned as
    // an error so the job retries — we must NEVER conclude "deleted" from a racy
    // check (DBSYNC-55; mirrors `sync_pipeline::classify_path`).
    match std::fs::symlink_metadata(&local_path) {
        Ok(_) => {} // present — fall through to the upload
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // The source vanished before we could upload it — an editor temp file
            // (`~$doc.docx`) deleted on close, or a file removed right after it was
            // created. Failing the job surfaces as a stuck "Error" the user can't
            // clear, so no-op instead. Forget the row only when there is nothing on
            // Dropbox to reconcile (a temp/ignored path, or a file never uploaded).
            // If it HAD a remote copy, leave the index row and DO NOT enqueue a
            // delete here: the guarded deletion-detection path (classify_path +
            // re-stat) decides whether this was a real deletion to propagate — an
            // unguarded delete from here could wrongly wipe a live remote file
            // during an atomic save.
            tracing::info!(file_path = %relative, "upload cancelled: local file no longer exists");
            if state.db.is_upload_unconfirmed(relative)? {
                // DBSYNC-114 (I2 / I5). The path's first upload never landed as far as the
                // index knows, and the deletion handler left the row for THIS job to settle
                // (it never decides for an upload that is queued, running or failed). This
                // branch only UNTRACKS: it never deletes on Dropbox, whatever Dropbox holds.
                //
                // Why not delete when Dropbox holds bytes identical to the row's: that state
                // is the same whether an earlier attempt of THIS job landed and its answer was
                // lost, or another device put identical bytes there while this job sent
                // nothing. A delete against that rev is wrong in the second case (I2) and
                // nothing here can tell the two apart. The repo rule is that a duplicate is
                // recoverable and a wrong deletion is not.
                //
                // The trade-off, stated exactly (I5): if our upload really landed and only the
                // response was lost, the file the user deleted STAYS on Dropbox and returns
                // to this device as a placeholder at the next sweep (a resurrection, never a
                // loss). That is the price of never deleting a file this client cannot prove
                // it uploaded; a deletion of a file whose upload ANSWERED is propagated
                // (`record_upload_landed` hands over to `process_changed_paths`).
                state.db.remove_local_file(relative)?;
                return Ok(());
            }
            let had_remote = state.db.get_remote_file(relative)?.is_some();
            if !had_remote || is_ignored_local_path(relative) {
                state.db.remove_local_file(relative)?;
            } else {
                // DBSYNC-56. The row is kept — deletion detection needs it — but its hash is
                // marked for rescan, because leaving it intact loses the edit outright.
                //
                // The index row was already optimistically advanced to the new content when
                // the change was detected. If the file comes back BYTE-IDENTICAL (a backup
                // agent or an atomic re-save round-tripping it), index and disk agree on
                // content the remote has never received, and nothing notices: the local scan
                // compares index against disk, and `reconcile_remote_present` only fires when
                // the REMOTE moves. The file stays diverged for as long as nobody touches it
                // on Dropbox again — while the badge reads `synced`, because it is computed
                // from this same row.
                //
                // Bounded retries were considered and rejected: they only cover a time
                // window, and a file returning after the budget lands in exactly this state.
                // Marking the row closes it regardless of timing.
                state.db.mark_local_file_for_rescan(relative)?;
            }
            return Ok(());
        }
        Err(e) => {
            return Err(AppError::Io(format!(
                "failed to stat local file for upload: {e}"
            )));
        }
    }

    // **Never overwrite content this client has never seen.**
    //
    // Every upload sends `"mode": "overwrite"`, and the only guard against clobbering an
    // unknown file was the identical-content check below — which is gated on a local index
    // row. A path with no local row is, by definition, one we have never indexed, so the
    // guard was structurally skipped exactly where it was most needed.
    //
    // That is reachable without timing luck. `correlate_renames` refuses a destination the
    // index knows remotely, but that index is a mirror only as fresh as the last sweep, and
    // `to/conflict` from `move_v2` IS the signal that the mirror was stale. A collaborator
    // creates `Reports/Q3.xlsx`; before the delta lands the user renames a file onto that
    // name; the move is refused; the recovery uploads — and another person's file is gone,
    // with no conflict row, no notification and no log line saying anything was replaced.
    //
    // `settle_owed_source_deletion`'s doc used to claim the hashes would disagree and protect
    // this. They cannot: the upload runs BEFORE the comparison and is what makes them agree.
    //
    // DBSYNC-114: "a path with no local row" is NOT enough on its own. The scan writes the
    // local row at the moment it enqueues a brand-new file's upload (`process_local_file_change`
    // None arm), so by the time this runs the row exists and the guard was skipped for every
    // new file, including the one selective sync promises never to let overwrite Dropbox (a
    // file kept on disk when its folder was excluded, or created inside it, and found again
    // after the un-exclude). The scan now also records the path in `unconfirmed_uploads`,
    // cleared when the upload lands, so the guard stays armed across retries.
    let remote = fetch(relative)?;
    let guarded = upload_guard_applies(state, relative)?;
    if let Some(remote) = &remote {
        if guarded {
            let disk_hash = crate::path_util::hash_file(&local_path)
                .map(|(h, _, _)| h)
                .ok();
            if upload_would_clobber_unknown_content(
                false,
                Some(&remote.content_hash),
                disk_hash.as_deref(),
            ) {
                // Dropbox holds what THIS client sent on an earlier attempt of this first
                // upload (the attempt landed and its response was lost, or the confirm
                // failed) and the file was edited since: the content is ours, not a stranger's,
                // so the edit replaces it normally instead of becoming a false conflict.
                let ours = state.db.unconfirmed_sent_hash(relative)?.as_deref()
                    == Some(remote.content_hash.as_str());
                if !ours {
                    resolve_upload_collision(state, Path::new(&folder), relative, &local_path)?;
                    return Ok(());
                }
                // fall through to the ordinary overwrite upload
            } else {
                // Dropbox already holds exactly these bytes: nothing to send, and the guard
                // has nothing left to do (this also recovers a marker whose clear failed).
                return record_identical_remote(state, relative, remote);
            }
        } else if let Some(local) = state.db.get_local_file(relative)? {
            // Skip the upload when Dropbox already holds identical content. This avoids
            // re-uploading files that originated from Dropbox (e.g. after a sync-state
            // reset re-indexes existing downloads as "new" local files).
            if remote.content_hash == local.hash {
                return record_identical_remote(state, relative, remote);
            }
        }
    }

    if guarded {
        // Remember what is about to be sent, so a lost response is recognised on the retry.
        // The row hash is what the scan saw; if the file raced it the hashes simply differ
        // and the retry resolves as a collision (a conflicted copy, nothing lost).
        if let Some(row) = state.db.get_local_file(relative)? {
            if row.hash != crate::storage::db::Db::HASH_NEEDS_RESCAN {
                state.db.record_upload_attempt(relative, &row.hash)?;
            }
        }
    }

    let file = File::open(&local_path)
        .map_err(|e| AppError::Io(format!("failed opening local file for upload: {e}")))?;
    let len = file
        .metadata()
        .map_err(|e| AppError::Io(format!("failed reading local file metadata: {e}")))?
        .len();

    let dropbox_path = normalize_dropbox_path(relative)?;
    let committed = send(file, len, &dropbox_path)?;

    // The bytes are on Dropbox: the first upload is confirmed and the guard has done its job.
    // One transaction with the remote row; a failure fails the job, and the retry passes the
    // guard because Dropbox then holds exactly the local bytes (never "guarded forever").
    record_upload_landed(state, relative, committed)?;

    // I5: the file was deleted or renamed while this upload was in flight. The deletion
    // handler left the row for this job (it does not decide for an upload that may land),
    // and now that it HAS landed, with our rev recorded, the deletion the user asked for is
    // propagated against that rev instead of waiting for the next periodic scan.
    if matches!(
        std::fs::symlink_metadata(&local_path),
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
    ) {
        if let Err(e) = crate::sync_pipeline::process_changed_paths(state, &[relative.to_string()])
        {
            tracing::warn!(rel = %relative, error = %e, "could not propagate the deletion of a file removed while its upload was in flight; the next scan will");
        }
    }
    Ok(())
}

/// Dropbox already holds the local bytes: record its row and disarm the guard.
///
/// Dropbox paths are case-insensitive, so the lookup that found `remote` may have matched a
/// case variant (`A.txt` locally, `a.txt` on Dropbox). The row of that file already exists
/// under the sweep's spelling; writing a second row under the local spelling would index one
/// Dropbox file twice. An existing row that folds to the same path is updated in place and
/// the local spelling gets only its marker cleared.
fn record_identical_remote(
    state: &AppState,
    relative: &str,
    remote: &crate::remote_index::RemoteFileMeta,
) -> AppResult<()> {
    let existing_key = state.db.find_remote_file_key_folding_to(relative)?;
    let landed = crate::storage::db::LandedUpload {
        content_hash: &remote.content_hash,
        rev: &remote.rev,
        modified_ts: remote.modified_ts,
        dropbox_id: remote.id.as_deref(),
    };
    match existing_key {
        Some(variant) => {
            state.db.upsert_remote_file(
                &variant,
                landed.content_hash,
                landed.rev,
                landed.modified_ts,
                landed.dropbox_id,
            )?;
            state.db.confirm_upload_landed(relative, None)
        }
        None => state.db.confirm_upload_landed(relative, Some(landed)),
    }
}

/// The network half of an upload: single-shot or session, per size.
fn send_to_dropbox(
    state: &AppState,
    job_id: i64,
    file: File,
    len: u64,
    dropbox_path: &str,
) -> AppResult<Option<UploadCommitResponse>> {
    let token = get_access_token(state)?;
    match choose_upload_strategy(len) {
        UploadStrategy::SingleShot => {
            let client = &state.http_client;
            let resp = client
                .post("https://content.dropboxapi.com/2/files/upload")
                .bearer_auth(token.as_str())
                .header(
                    "Dropbox-API-Arg",
                    serde_json::json!({
                        "path": dropbox_path,
                        "mode": { ".tag": "overwrite" }
                    })
                    .to_string(),
                )
                .header("Content-Type", "application/octet-stream")
                .body(Body::sized(file, len))
                // Whole-file single-shot upload (up to UPLOAD_SESSION_THRESHOLD_BYTES = 150 MiB in
                // one request): use 300s like the whole-file download, not the 120s used for bounded
                // upload-session chunks — 120s would abort a legitimate large single-shot upload on a
                // slow link. Files above the threshold take the chunked session path (safe at 120s/chunk).
                .timeout(Duration::from_secs(300))
                .send()
                .map_err(|e| {
                    AppError::Network(format!(
                        "upload request failed: {}",
                        describe_reqwest_error(&e)
                    ))
                })?;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp
                    .text()
                    .unwrap_or_else(|_| "<unreadable body>".to_string());
                return Err(AppError::Dropbox {
                    status: status.as_u16(),
                    message: format!("upload for {dropbox_path}: {body}"),
                });
            }
            Ok(resp.json::<UploadCommitResponse>().ok())
        }
        UploadStrategy::Session => {
            upload_via_session(state, &token, file, len, dropbox_path, job_id)
        }
    }
}

/// DBSYNC-114: does this upload owe the "never overwrite what this client has not seen"
/// check? True for a path with no local index row (a refused move's fallback) and for a path
/// the scan met as a brand-new file whose first upload has not yet landed.
pub(crate) fn upload_guard_applies(state: &AppState, relative: &str) -> AppResult<bool> {
    Ok(state.db.get_local_file(relative)?.is_none() || state.db.is_upload_unconfirmed(relative)?)
}

/// Resolves a collision (a new local file, Dropbox holds different content the app never
/// saw) the way Dropbox itself does: the local bytes move to a conflicted copy next to the
/// file, the original path is released to Dropbox's version, and the conflict is recorded.
/// Returns the copy's key.
///
/// In order, each step safe to repeat or to be interrupted after:
/// 1. The original is RENAMED to a fresh conflicted-copy name (`unique_conflicted_name`, the
///    naming downloads use, which never reuses an existing name). A rename is atomic and
///    moves the very same inode: a byte written a moment ago is in the copy, a writer that
///    still holds the file open keeps writing into the copy, no second copy of a large file
///    is written (no double disk usage, so no ENOSPC retries that would contradict I4), and
///    there is no window in which the bytes exist only at a path that is about to be
///    unlinked (I3). Nothing is re-hashed: there is no copy to verify.
/// 2. The original path is untracked (`remove_local_file`, which also clears the marker). Until
///    then its row is still there, with the marker, and the upload job is `running`, so a scan
///    or watcher event arriving now defers (it never turns the vanished row into a delete).
///    Dropbox's version is deliberately NOT recorded under any local row; the listing sweep
///    brings it down to the name (placeholder or download) like any remote file.
/// 3. The copy is NOT enqueued here: it is a new file, and the watcher / scan pick it up
///    through the same path as any other, including this same guard.
pub(crate) fn resolve_upload_collision(
    state: &AppState,
    folder: &Path,
    relative: &str,
    local_path: &Path,
) -> AppResult<String> {
    let copy = unique_conflicted_name(local_path)?;
    std::fs::rename(local_path, &copy).map_err(|e| {
        AppError::Io(format!(
            "could not move {relative} aside to its conflicted copy: {e}"
        ))
    })?;
    let copy_rel = key_from_disk(folder, &copy)?;
    state.db.remove_local_file(relative)?;

    let reason = format!(
        "a new local file collides with a different file already on Dropbox; the local copy was kept as {copy_rel}"
    );
    state
        .db
        .add_conflict(relative, relative, &reason, Some(&copy_rel), false)?;
    if let Ok(mut engine) = state.sync_engine.lock() {
        engine.record_conflict();
    }
    tracing::warn!(
        path = %relative,
        conflicted_copy = %copy_rel,
        "sync conflict: a new local file collides with different Dropbox content; kept as a conflicted copy, Dropbox untouched"
    );
    emit_sync_conflict(relative, &copy_rel, &reason);
    crate::sharing::notify_conflict(relative);
    Ok(copy_rel)
}

/// Record what Dropbox says it now holds, immediately after an upload commits, and disarm the
/// path's first-upload marker in the same transaction.
///
/// **Found by manual QA, not by a test.** Nothing used to write a `remote_file_index` row on
/// the success path — only the skip-if-identical early return did — so after a real upload
/// there was no remote row until the next full sweep. DBSYNC-99's content-agreement guard
/// requires one, so it correctly refused to correlate, and a rename inside that window fell
/// back to a delete plus a full re-upload and minted a fresh identity. Measured on a live
/// account: the same file renamed twice, delete-plus-upload before a sweep and a clean move
/// after, identity 10 → 11 in the first case and preserved in the second.
///
/// The window is exactly when a user is most likely to rename something — just after creating
/// it. Slice 1 recorded that `files/upload` returns the full metadata including the `id`, and
/// slice 2 deferred using it on the grounds that the sweep fills the row eventually. It does;
/// arriving late is the defect.
///
/// An error is returned, not swallowed (DBSYNC-114): a swallowed failure to clear the marker
/// guarded the path forever. The retry it causes does not re-upload (see
/// `upload_local_file_with`: Dropbox then holds the local bytes).
pub(crate) fn record_upload_landed(
    state: &AppState,
    relative: &str,
    committed: Option<UploadCommitResponse>,
) -> AppResult<()> {
    let Some(entry) = committed else {
        tracing::warn!(rel = %relative, "upload committed but its metadata could not be parsed; the remote row waits for the next sweep");
        return state.db.confirm_upload_landed(relative, None);
    };
    let modified_ts = entry
        .server_modified
        .as_deref()
        .map(crate::remote_index::parse_rfc3339_ts_to_unix)
        .unwrap_or(0);
    let landed = match (entry.content_hash.as_deref(), entry.rev.as_deref()) {
        (Some(content_hash), Some(rev)) => Some(crate::storage::db::LandedUpload {
            content_hash,
            rev,
            modified_ts,
            dropbox_id: entry.id.as_deref(),
        }),
        _ => None,
    };
    state.db.confirm_upload_landed(relative, landed)
}

/// Best-effort form of [`record_upload_landed`] for callers that only want the row written
/// (tests that stand in for a landed upload). The drain uses the fallible form.
#[cfg(test)]
pub(crate) fn record_upload_result(
    state: &AppState,
    relative: &str,
    committed: Option<UploadCommitResponse>,
) {
    if let Err(e) = record_upload_landed(state, relative, committed) {
        tracing::warn!(rel = %relative, error = %e, "upload committed but the remote row could not be recorded");
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DeleteOutcome {
    Deleted,
    /// Dropbox does not have the path. Drop the job **and** the remote index row.
    AlreadyGone,
    /// The `parent_rev` precondition failed because the file was restored or changed on the
    /// server. Drop the job; Dropbox still has the path, so the row is true and stays.
    RevConflict,
    Error,
}

/// What a failed `files/move_v2` response means for the job that issued it (DBSYNC-99).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MoveOutcome {
    Moved,
    /// The move cannot succeed and retrying will not change that. The desired end state is
    /// still reachable, but **only because the caller undoes the index rewrite** — see
    /// [`move_remote_file_internal`]. An earlier version of this doc said the next scan
    /// re-derives the work; it does not, and believing it cost a data-loss defect.
    ///
    /// Two shapes were observed live on 2026-09-11, both HTTP 409, which is why this
    /// classifier reads the body and not the status code:
    /// - `from_lookup/not_found` — the source is gone. Someone else moved or deleted it.
    /// - `to/conflict` — the destination is occupied. `autorename` is off deliberately;
    ///   letting Dropbox pick a different name would silently desynchronise the two sides.
    ///
    /// The rest are from `RelocationError` and cannot be retried into success either, so
    /// they take the fallback immediately rather than burning five attempts first.
    /// `too_many_files` is the one a user will actually hit: `move_v2` is capped at 10,000
    /// files, so a large folder rename lands here.
    ///
    /// Misclassifying costs attempts, not data. Since the index is not written until Dropbox
    /// confirms, a permanent failure that lands in `Error` simply exhausts its retries and
    /// leaves the index describing the pre-rename world — which is still what the server
    /// holds. This list was briefly a data-safety boundary and is now an optimisation.
    ///
    /// Transient conditions stay out of this arm even when they look terminal — see the
    /// list in `classify_move_response`.
    NotApplicable,
    /// Anything else on a failure status.
    Error,
}

/// Classifies a `files/move_v2` response. Pure, so the decision is unit-testable without
/// a network — the same split as [`classify_delete_response`], for the same reason: the
/// live call can only be exercised by manual QA.
///
/// **Matches on `error_summary`, not on the status code.** Both failure shapes above come
/// back as 409, so a classifier keyed on status cannot tell "the source vanished" from
/// "the destination is taken" — nor either from a real error.
pub(crate) fn classify_move_response(status_success: bool, body: &str) -> MoveOutcome {
    if status_success {
        return MoveOutcome::Moved;
    }
    // Permanent means "retrying cannot help", not merely "this attempt failed".
    //
    // `insufficient_quota` and `from_write/conflict` were briefly in this list and are not:
    // quota clears when the user frees space, and a write conflict is a lock or an operation
    // in flight. Routing them here would have undone the index rewrite and left the item to
    // be re-uploaded — an upload that also needs the quota that was missing — while a plain
    // retry would have cost nothing.
    const PERMANENT: [&str; 6] = [
        "from_lookup/not_found",
        "to/conflict",
        "too_many_files",
        "cant_move_shared_folder",
        "cant_nest_shared_folder",
        "duplicated_or_nested_paths",
    ];
    if PERMANENT.iter().any(|marker| body.contains(marker)) {
        return MoveOutcome::NotApplicable;
    }
    MoveOutcome::Error
}

/// Re-derive a refused move as the upload-plus-delete it replaces. **Files only.**
///
/// Extracted so the recovery can be tested: the network call around it is manual-QA-only.
///
/// # The delete is caused by the upload, not merely ordered after it
///
/// An earlier version of this enqueued both jobs and relied on the upload carrying the lower
/// id. That was wrong, and the test written to defend it asserted the enqueue order rather
/// than the property the order was standing in for. `pick_next_due_job` orders by id **among
/// due jobs**; one transient upload failure parks the upload in `retry_wait` with a future
/// `next_retry_at`, removing it from the candidate set entirely, and the delete drains first.
/// The content then exists at neither path for as long as the backoff lasts.
///
/// So the deletion is not enqueued here at all. It rides on the upload row and is enqueued by
/// the upload's success arm — see [`Db::enqueue_upload_then_delete`]. If the upload never
/// succeeds, the source is never deleted: a duplicate on Dropbox, which the next scan can
/// reconcile, instead of a window with no copy anywhere.
///
/// # Directories are refused, not recovered
///
/// A directory records the refusal and returns; no recovery is attempted. Recording it is not
/// optional — declining silently makes the correlator re-propose the pair every scan, and the
/// pair suppresses the very fallback that would carry the rename across. Three of the six
/// permanent `RelocationError` markers are
/// folder-only, `cant_move_shared_folder` among them.
///
/// **How reachable that is, is NOT known, and an earlier version of this comment asserted it
/// confidently and wrongly.** It said renaming a shared folder hits `cant_move_shared_folder`
/// every time. Manual QA against a real account on 2026-09-17 renamed a folder the account
/// owner had shared, and Dropbox performed the move: one `move_v2`, subtree travelled, all
/// three `dropbox_id`s preserved, no refusal. So that marker needs some other condition —
/// being the recipient of a share rather than its owner, or a nested shared folder — and
/// nobody has observed it. None of the six permanent markers has ever been seen live.
///
/// Neither half of the file recovery transfers. `upload_local_file_internal` opens its path as
/// a file, so the upload cannot work; and the delete is recursive on a folder, so it would take
/// the destination's children down with the source. Children that are dehydrated placeholders
/// have no bytes on disk, so that is permanent loss — over the very population of placeholders
/// this ticket's round-7 revert exists to protect.
///
/// The recovery a refused folder move deserves is a per-child re-derivation, which is a
/// different piece of work with its own failure modes. It is tracked in DBSYNC-100.
///
/// # Known residual, deliberately accepted
///
/// If the materialization sweep plants a `.cloudsc` sidecar over the source before the delete
/// drains, `delete_suppressed_by_dehydration` reads it as a dehydration and drops the delete —
/// leaving the source on Dropbox as a duplicate. The content is safe at the destination, so
/// this is a duplicate rather than a loss. Closing it means teaching the sweep about in-flight
/// paths, which is a `.cloudsc` change: round 7 showed that doing it from here re-arms
/// DBSYNC-62's evicted-placeholder recovery on Windows, because every CfAPI placeholder carries
/// a local index row. Tracked in DBSYNC-101.
pub(crate) fn rederive_refused_move(
    state: &AppState,
    from_relative: &str,
    to_relative: &str,
    source_may_still_exist: bool,
) -> AppResult<()> {
    // Read the shape against the SOURCE: nothing has been written, so the index still
    // describes the pre-rename world and `from_relative` is the path that answers reliably.
    //
    // Three questions, not one. A single `known_folders` lookup decides a branch whose wrong
    // answer is expensive: a directory that has lost its folder row — a partial prune, a
    // half-applied subtree move — would fall into the file branch, where
    // `enqueue_upload_then_delete` creates an upload whose `source_path` is a directory
    // (`File::open` on a directory fails, so five attempts burn and the job sticks), the two
    // `remove_*_file` calls are no-ops that strand every child row at the old prefix, and a
    // RECURSIVE deletion of the source is owed to an upload that can never succeed. Index
    // rows under the prefix, or a directory on disk, each answer the question on their own.
    // Ask the filesystem about the path that still EXISTS.
    //
    // `from_relative` is gone from disk by definition — that is why it vanished — so it cannot
    // answer. `to_relative` is on disk right now, and a directory rename produces a directory
    // at the new name. That is the one decisive, non-stale signal available here.
    //
    // An earlier version instead vetoed on "the source has an exact `local_file_index` row,
    // therefore it is a file". The premise is false and the pipeline produces the
    // counterexample: `process_changed_paths` called `upsert_known_folder` for a path that had
    // become a directory **without clearing a pre-existing file row at that path**, so a real
    // folder kept a stale file row until the next full scan and took the file branch — an
    // upload whose `source_path` is a directory, child rows stranded at the old prefix, and a
    // recursive `delete_v2` owed to an upload that can never succeed. That veto also traded
    // the safe default for the unsafe one: in the ambiguous state the directory branch does
    // nothing destructive, and the file branch writes jobs and deletes rows.
    let sync_folder = state.db.get_sync_folder()?;
    let is_dir_on_disk = |rel: &str| -> bool {
        sync_folder
            .as_deref()
            .and_then(|folder| safe_join(Path::new(folder), rel).ok())
            .map(|abs| abs.is_dir())
            .unwrap_or(false)
    };
    let moving_a_directory = is_dir_on_disk(to_relative)
        || is_dir_on_disk(from_relative)
        || state
            .db
            .list_known_folders()?
            .iter()
            .any(|folder| folder == from_relative)
        || {
            let prefix = format!("{from_relative}/");
            state
                .db
                .list_local_files()?
                .iter()
                .any(|row| row.relative_path.starts_with(&prefix))
        };
    if moving_a_directory {
        // Record the refusal, and that is not bookkeeping — it is the whole fix.
        //
        // Declining to recover writes nothing, so the correlator's inputs are byte-for-byte
        // identical next scan and it proposes the same pair again: one live `move_v2` per
        // tick, forever. And the pair is what SUPPRESSES the ordinary delete-plus-upload —
        // `under_moved_dir` skips every path beneath the destination — so the rename never
        // reaches Dropbox and edits under the renamed folder stop being uploaded at all,
        // while the UI reads `synced`. An earlier version of this comment claimed doing
        // nothing was "exactly what `main` does, and `main` loses nothing". It is not:
        // `main` has no directory correlation, so the fallback runs there and converges.
        // DBSYNC-111: for a folder that holds only placeholders the "ordinary delete-plus-
        // upload" is NOT safe: the upload carries nothing, so the recursive delete of the
        // source would be the loss. The pair recorded here is what makes the watcher and the
        // scan untrack that folder and leave Dropbox alone (`pair_placeholder_only_folder`).
        state.db.record_refused_move(from_relative, to_relative)?;
        tracing::warn!(
            from = %from_relative,
            to = %to_relative,
            "remote folder move refused — recorded so the correlator steps aside and the ordinary delete-plus-upload runs; no folder recovery is attempted (DBSYNC-100). A folder holding only placeholders is untracked instead and never deleted (DBSYNC-111)"
        );
        return Ok(());
    }

    let parent_rev = state.db.get_remote_file(from_relative)?.map(|r| r.rev);
    let took_the_debt =
        state
            .db
            .enqueue_upload_then_delete(to_relative, from_relative, parent_rev.as_deref())?;
    if !took_the_debt {
        // An upload for this destination already owes a different source. One upload can
        // settle one source, so this one is not deferred — and its index rows must stay, or
        // it becomes an orphan on Dropbox that nothing deletes and nothing indexes.
        //
        // Keeping the rows is what makes recording the refusal mandatory, and leaving that
        // out reproduced the folder loop at file granularity: the correlator's inputs stay
        // identical, so it re-proposes this exact pair on every scan — a live `move_v2` per
        // tick — and the pair suppresses the fallback through `moved_from`/`moved_to`, while
        // the overlay paints the source `Synced` although it no longer exists on disk.
        // Bounded, because it ends when the other upload lands or exhausts; still the defect
        // the directory branch above exists to prevent.
        state.db.record_refused_move(from_relative, to_relative)?;
        tracing::error!(
            from = %from_relative,
            to = %to_relative,
            "a second refused move onto the same destination: this source is left indexed and on Dropbox rather than silently orphaned, and the pair is recorded so the correlator stops re-proposing it"
        );
        return Ok(());
    }
    // The LOCAL row goes: it is what the next scan would derive its own delete of the source
    // from, unordered with respect to the upload, which is the race this shape exists to
    // remove. It is also what `correlate_renames` needs at the source to re-propose the pair.
    //
    // **The REMOTE row stays, and removing it made the stranded notice unreachable.** It is
    // the app's only record that Dropbox still holds the old name, and
    // `unsettled_source_deletion` requires it — so dropping it here meant the notice could
    // never fire for any refused move ever made. The doc claimed the sweep would re-index the
    // path; it cannot. `reconcile_remote_snapshot_with_breaker`'s present loop, the delete
    // sweep and `reconcile_remote_absent` are all driven by `for local in local_files`, so
    // with no local row nothing ever asks about that path again.
    //
    // Keeping it is safe for the same reason: no deletion is derived from a remote row alone.
    // `reconcile_remote_absent` with a remote row and no local row just drops the remote row
    // and returns 0 — verified, not assumed. And settling the debt clears the notice by
    // itself, because `delete_remote_file_internal` calls `remove_remote_subtree` on success.
    state.db.remove_local_file(from_relative)?;
    // ...unless the refusal itself proves Dropbox does NOT have the source.
    //
    // `from_lookup/not_found` is the first entry in `PERMANENT`, and it means exactly that: a
    // stale index made the correlator propose a move of a path Dropbox no longer holds.
    // Keeping the remote row then leaves a phantom that nothing can clear — every deletion
    // path is driven from the local index, which no longer has it either — and a phantom row
    // permanently refuses any future rename INTO that path, because both correlators guard on
    // `get_remote_file(destination).is_some()`.
    if !source_may_still_exist {
        state.db.remove_remote_file(from_relative)?;
    }
    Ok(())
}

/// Settle the deletion an upload job owes the source of a move Dropbox refused — enqueuing it
/// only once Dropbox is **actually holding the destination's bytes**.
///
/// `Ok(())` from [`upload_local_file_internal`] does not mean the bytes landed. Three of its
/// returns are no-ops that leave nothing new on Dropbox: a `.cloudsc` path, a source that
/// vanished before the upload (an atomic save, a file deleted right after being renamed), and
/// a destination Dropbox already held identical content for. Treating all three as success
/// would delete the source out from under the second one and leave the content nowhere — the
/// same shape as the ordering defect this whole mechanism replaced, reintroduced one layer in.
///
/// So this asks the question directly instead of inferring it, via
/// [`destination_holds_the_bytes`]: Dropbox must hold, at the new name, the bytes the user has
/// there. Nothing weaker licenses removing the old name. (An earlier version of this paragraph
/// said the remote row and the LOCAL row must agree — the exact requirement that made the gate
/// unsatisfiable, left here after the code was fixed. See that function for why the local row
/// is an optimisation and not evidence.)
///
/// **The `to/conflict` case is NOT protected by this comparison, and an earlier version of
/// this doc claimed it was.** It said that if the destination's content differs the hashes
/// disagree and the source stays. They cannot disagree: the upload runs BEFORE this check and
/// is what makes them agree. The protection lives in `upload_local_file_with`, which never
/// overwrites content this client has never indexed (a collision becomes a conflicted copy, so
/// the destination does NOT hold the user's bytes and this debt is declined below) — which is
/// the only place it can live, because the ordinary scan would upload the renamed file even if
/// this recovery enqueued nothing at all.
///
/// **Never fails the job.** An owed deletion that cannot be enqueued leaves a duplicate on
/// Dropbox; a `?` here would leave the job `running`, which `pick_next_due_job` never picks
/// again, and wedge the queue instead.
pub(crate) fn settle_owed_source_deletion(state: &AppState, job_id: i64, destination: &str) {
    let owed = match state.db.peek_deferred_source_delete(job_id) {
        Ok(Some(owed)) => owed,
        Ok(None) => return,
        Err(e) => {
            tracing::error!(job_id, error = %e, "could not read the deferred source deletion for a completed upload");
            return;
        }
    };
    let (source, parent_rev) = owed;

    match destination_holds_the_bytes(state, destination) {
        Ok(true) => match state.db.enqueue_delete_job(&source, parent_rev.as_deref()) {
            // Clear only now, with the delete job in existence. Reading and clearing in one
            // step meant every decline below destroyed the debt on first sight.
            Ok(()) => {
                if let Err(e) = state.db.clear_deferred_source_delete(job_id) {
                    tracing::warn!(job_id, error = %e, "the source deletion was enqueued but its debt could not be cleared");
                }
                tracing::info!(
                    job_id,
                    source = %source,
                    destination = %destination,
                    "upload landed — enqueued the deletion of the move source it replaced"
                );
            }
            Err(e) => tracing::error!(
                job_id,
                source = %source,
                error = %e,
                "upload landed but the move source could not be enqueued for deletion; it stays on Dropbox as a duplicate"
            ),
        },
        Ok(false) if upload_collided_at(state, destination) => {
            // DBSYNC-114. Not a failure: the destination already held a DIFFERENT file this
            // client had never seen, so the upload resolved the collision (the user's bytes
            // now live in a conflicted copy, Dropbox's file is untouched) instead of
            // overwriting it. The source is deliberately not deleted -- a duplicate is
            // recoverable, a wrong deletion is not -- and the debt is settled, not left to
            // surface the "renamed to ... Dropbox holds both names" advisory, which would
            // describe the foreign file as the user's rename. The old name comes back as a
            // placeholder at the next sweep; the conflict row tells the user the rest.
            match state.db.clear_deferred_source_delete(job_id) {
                Ok(()) => tracing::warn!(
                    job_id,
                    source = %source,
                    destination = %destination,
                    "the rename's destination collided with a different file on Dropbox and was kept as a conflicted copy: the move source is NOT deleted and stays on Dropbox"
                ),
                Err(e) => {
                    tracing::warn!(job_id, error = %e, "the destination collided but the owed source deletion could not be cleared")
                }
            }
        }
        Ok(false) => {
            tracing::error!(
                job_id,
                source = %source,
                destination = %destination,
                "upload job finished without putting the destination's bytes on Dropbox — the move source is NOT deleted. Dropbox keeps it as a duplicate of the renamed file"
            );
        }
        Err(e) => {
            tracing::error!(
                job_id,
                source = %source,
                error = %e,
                "could not confirm the destination's bytes are on Dropbox; the move source is left in place"
            );
        }
    }
}

/// Whether the upload of `relative` just resolved a collision at that name (an unresolved
/// conflict row exists for it). A failed read answers `false`: the caller then takes its
/// conservative branch.
fn upload_collided_at(state: &AppState, relative: &str) -> bool {
    state
        .db
        .list_unresolved_conflict_local_paths()
        .map(|paths| paths.iter().any(|p| p == relative))
        .unwrap_or(false)
}

/// Does Dropbox hold, at `relative`, the bytes the user has there?
///
/// **The local index row is not required, and requiring it made this unsatisfiable.** The
/// destination of a refused move has no `local_file_index` row and never gets one before the
/// upload completes: `correlate_renames` pairs only a destination the local index does NOT
/// contain, the scan's third pass skips `moved_to` paths so `process_local_file_change` never
/// runs for it, `rederive_refused_move` removes the *source's* rows rather than creating the
/// destination's, and `record_upload_result` writes `remote_file_index` only. An earlier
/// version demanded that row, so this returned `false` for every refused move ever made and
/// the whole deferred-deletion mechanism was inert in production. Two unit tests passed
/// because each manufactured the row by hand — a state the pipeline does not produce — and a
/// third passed vacuously, asserting no deletion in a setup that had no remote row either.
///
/// So the authority is the file on disk, which is what the upload just read. The index row is
/// used when it happens to exist because hashing is not free, but its absence is not evidence.
///
/// A hash mismatch still withholds, which is what keeps the `to/conflict` case safe: a
/// destination Dropbox already holds under somebody else's content fails the comparison
/// rather than licensing the source's deletion.
pub(crate) fn destination_holds_the_bytes(state: &AppState, relative: &str) -> AppResult<bool> {
    let Some(remote) = state.db.get_remote_file(relative)? else {
        return Ok(false);
    };
    if let Some(local) = state.db.get_local_file(relative)? {
        return Ok(remote.content_hash == local.hash);
    }
    let Some(folder) = state.db.get_sync_folder()? else {
        return Ok(false);
    };
    let absolute = safe_join(Path::new(&folder), relative)?;
    // Never hash cloud-only content: opening a Windows placeholder triggers a download
    // (DBSYNC-59), and a legacy `.cloudsc` sidecar means the bytes are not here either.
    //
    // BOTH halves, matching `delete_suppressed_by_dehydration`, which is the nearest analogue.
    // An earlier version checked only the CfAPI attribute and its comment cited the
    // neighbouring sites as precedent — while being weaker than them. It was also the reason
    // I claimed this could not be tested on macOS, where `is_dehydrated_placeholder` is
    // `#[cfg(windows)]` and constant `false`: the sidecar half is platform-independent, so
    // adding it is what makes the guard both correct and pinnable here.
    if crate::path_util::is_dehydrated_placeholder(&absolute)
        || crate::sync_pipeline::placeholder_exists(Path::new(&folder), relative)
    {
        return Ok(false);
    }
    // Unreadable now — vanished, locked, permissions — is not proof of a match. Withhold: a
    // duplicate on Dropbox is recoverable and a wrong deletion is not.
    match crate::path_util::hash_file(&absolute) {
        Ok((hash, _, _)) => Ok(remote.content_hash == hash),
        Err(e) => {
            tracing::warn!(rel = %relative, error = %e, "could not hash the move destination to confirm the upload landed");
            Ok(false)
        }
    }
}

/// Make the index match a move Dropbox has already performed.
///
/// Separated from the network call so the rewrite is unit-testable — it is the one step that
/// changes durable state, and the network path around it can only be exercised by hand.
///
/// **The shape is read before anything is written.** `known_folders` still describes the
/// pre-rename world at this point, so `from_relative` answers reliably; an earlier design
/// asked about the *destination* after rewriting, and was silently wrong whenever the folder
/// row had moved since. Choosing the wrong branch here is not cosmetic: `move_index_row` on a
/// folder touches nothing, leaving the whole subtree stranded at paths that no longer exist.
pub(crate) fn apply_confirmed_move(
    state: &AppState,
    from_relative: &str,
    to_relative: &str,
) -> AppResult<()> {
    // DBSYNC-111: a folder move that failed was set aside and its source untracked; a retry
    // that then lands is still a folder move, and the destination on disk says so.
    let destination_is_a_directory = state
        .db
        .get_sync_folder()
        .ok()
        .flatten()
        .and_then(|folder| safe_join(Path::new(&folder), to_relative).ok())
        .is_some_and(|abs| abs.is_dir());
    // ...but never for a FILE move whose destination happens to be a directory at landing.
    let moving_a_directory = (destination_is_a_directory
        && state.db.get_local_file(from_relative)?.is_none())
        || state
            .db
            .list_known_folders()?
            .iter()
            .any(|folder| folder == from_relative);

    if moving_a_directory {
        let stranded = state.db.move_index_subtree(from_relative, to_relative)?;
        if stranded > 0 {
            // The remote move already happened, so the index must be made to match. This is
            // now a loud surprise rather than a data-safety decision — nothing is lost by it,
            // because the bytes are already where the index is being pointed.
            tracing::error!(
                from = %from_relative,
                to = %to_relative,
                stranded,
                "moved on Dropbox but the index subtree did not travel whole"
            );
        }
        // DBSYNC-111: the `.cloudsc` sidecars under the folder still name the OLD Dropbox
        // path, which no longer exists. Point them at the new one. Local files only, no
        // network; a failure is logged inside and is not fatal (the move has happened).
        if let (Some(sync_folder), Ok(old_remote), Ok(new_remote)) = (
            state.db.get_sync_folder().ok().flatten(),
            crate::path_util::normalize_dropbox_path(from_relative),
            crate::path_util::normalize_dropbox_path(to_relative),
        ) {
            if let Ok(new_abs) = safe_join(Path::new(&sync_folder), to_relative) {
                let rewritten =
                    crate::cloudsc::rewrite_sidecars_after_move(&new_abs, &old_remote, &new_remote);
                if rewritten > 0 {
                    tracing::info!(from = %from_relative, to = %to_relative, rewritten, "rewrote placeholder sidecars after a confirmed folder move");
                }
            }
        }
    } else {
        state.db.move_index_row(from_relative, to_relative)?;
    }
    // DBSYNC-111: the move landed, so a refusal recorded when it once failed is stale.
    if let Err(e) = state.db.clear_refused_moves_from(from_relative) {
        tracing::warn!(error = %e, "could not clear a stale refused move");
    }
    // DBSYNC-114: a move INTO the excluded zone is the one thing that writes remote index rows
    // there while it is excluded; the exclusion pass drops them only once per filter, so tell
    // it to look again.
    state
        .db
        .set_app_config(crate::cloudsc_ops::REMOTE_ROWS_CLEANED_KEY, "")?;
    Ok(())
}

/// Performs a live `files/move_v2` call and, **only if Dropbox accepted it**, rewrites the
/// index to match. Manual-QA-only for the network path; the response classification is
/// covered by the pure `classify_move_response` tests.
///
/// One request, one outcome — verified against a live account on 2026-09-11. That is the
/// whole benefit over the delete-plus-upload it replaces, which left a window in which the
/// file existed nowhere remotely.
///
/// **The order here is the whole design, and it took three rounds of review to get right.**
/// The index used to be rewritten when the move was *enqueued*, which meant every failure
/// path had to undo it — and each repair for that undo introduced a worse defect than the
/// one it fixed: a refused move deleting the user's file, then a refused folder move deleting
/// the folder from Dropbox and every file locally, then an "abandon" that suppressed the very
/// fallback it deferred to. Six data-loss defects, all downstream of writing down an outcome
/// before it happened.
///
/// Now nothing is written until Dropbox confirms. A failure needs no repair because nothing
/// was changed: the index still describes the pre-rename world, which is still what the
/// server holds, and once the job leaves the active set the ordinary scan re-derives a delete
/// plus an upload — the behaviour a rename had before this ticket. That also demotes
/// `classify_move_response` from a data-safety boundary to an optimisation: misclassifying a
/// permanent failure as retryable now costs five attempts, not a file.
pub(crate) fn move_remote_file_internal(
    state: &AppState,
    from_relative: &str,
    to_relative: &str,
) -> AppResult<()> {
    let token = get_access_token(state)?;
    let from_path = normalize_dropbox_path(from_relative)?;
    let to_path = normalize_dropbox_path(to_relative)?;
    let resp = state
        .http_client
        .post("https://api.dropboxapi.com/2/files/move_v2")
        .bearer_auth(token.as_str())
        .json(&serde_json::json!({
            "from_path": from_path,
            "to_path": to_path,
            // Never autorename. A server-chosen name would leave Dropbox holding a file
            // under a name the local index has never heard of.
            "autorename": false
        }))
        .send()
        .map_err(|e| {
            AppError::Network(format!(
                "move request failed: {}",
                describe_reqwest_error(&e)
            ))
        })?;

    if resp.status().is_success() {
        apply_confirmed_move(state, from_relative, to_relative)?;

        // Refresh the row from the response rather than letting it carry the pre-move
        // `rev`. Dropbox changes `rev` on a move while `content_hash` and `id` stay put —
        // this ticket measured that and then discarded the body that says so, and a stale
        // `rev` is not inert: `process_local_file_deletion` passes it as `delete_parent_rev`,
        // a mismatched parent_rev makes `delete_v2` answer `path_write/conflict`, and
        // `classify_delete_response` maps that to RevConflict — so the job is
        // dropped as a no-op, the local row goes, Dropbox keeps the file, and the next sweep
        // downloads it back. The user's deletion undoes itself. "Rename a file, then think
        // better of it and delete it" is ordinary behaviour, not a corner.
        //
        // Best-effort: the move itself succeeded, and failing the job here would retry a
        // move that is already done.
        match resp.json::<MoveV2Response>() {
            Ok(parsed) => {
                let m = parsed.metadata;
                if let (Some(hash), Some(rev)) = (m.content_hash.as_deref(), m.rev.as_deref()) {
                    let ts = m
                        .server_modified
                        .as_deref()
                        .map(crate::remote_index::parse_rfc3339_ts_to_unix)
                        .unwrap_or(0);
                    if let Err(e) =
                        state
                            .db
                            .upsert_remote_file(to_relative, hash, rev, ts, m.id.as_deref())
                    {
                        tracing::warn!(rel = %to_relative, error = %e, "move succeeded but the remote row could not be refreshed");
                    }
                }
            }
            Err(e) => {
                tracing::warn!(rel = %to_relative, error = %e, "move succeeded but its metadata could not be parsed; the recorded rev is now stale")
            }
        }
        return Ok(());
    }

    let status = resp.status();
    let body = resp
        .text()
        .unwrap_or_else(|_| "<unreadable body>".to_string());
    match classify_move_response(false, &body) {
        MoveOutcome::NotApplicable => {
            // Nothing to UNDO — the index was never touched, which is what makes a failed
            // move incapable of losing data. But the work still has to be re-derived, and
            // leaving that to the next scan is what three review rounds kept failing on:
            // between this moment and that scan, the materialization sweep sees the source
            // as a remote child with no local counterpart and plants a `.cloudsc` sidecar
            // over it. `process_local_file_deletion` then reads that placeholder as a
            // dehydration and drops the delete along with the index row that remembers the
            // path, so the source stays on Dropbox forever and the user gets a duplicate.
            //
            // So re-derive it here, explicitly, instead of hoping a later scan wins the race.
            //
            // **Files only, and the delete is caused by the upload rather than ordered after
            // it** — both of those are load-bearing, and both cost a review round to learn.
            // See `rederive_refused_move`.
            // `from_lookup/not_found` is the one permanent marker that says the SOURCE is
            // not on Dropbox. Every other one is about the destination or the shape of the
            // move, and leaves the source in place.
            let source_may_still_exist = !body.contains("from_lookup/not_found");
            rederive_refused_move(state, from_relative, to_relative, source_may_still_exist)?;
            tracing::warn!(
                from = %from_relative,
                to = %to_relative,
                body = %body,
                "remote move not applicable — see the preceding line for what was re-derived"
            );
            Ok(())
        }
        _ => Err(AppError::Dropbox {
            status: status.as_u16(),
            message: format!("move {from_path} -> {to_path}: {body}"),
        }),
    }
}

/// Would this upload replace content the client has never indexed?
///
/// Pure, so the decision is reachable without a network call — the same split as
/// `classify_delete_response` and `apply_delete_outcome`, for the same reason.
///
/// `true` only when all three hold: we have **no local row** for the path (so we have never
/// seen this file), Dropbox **does** hold something there, and its content differs from what
/// is on disk. An unreadable local file counts as differing: not knowing is not a licence to
/// overwrite.
///
/// A local row means the path is ours and the ordinary identical-content check applies. No
/// remote content means there is nothing to clobber. Equal hashes mean the upload is a no-op.
pub(crate) fn upload_would_clobber_unknown_content(
    local_row_exists: bool,
    remote_content_hash: Option<&str>,
    disk_hash: Option<&str>,
) -> bool {
    if local_row_exists {
        return false;
    }
    match remote_content_hash {
        None => false,
        Some(remote) => disk_hash != Some(remote),
    }
}

/// Whether a failed `files/delete_v2` is a refusal for the log (DBSYNC-122): a 409 this path does not
/// settle as gone. `not_found` and `malformed_path` are settled as gone, so they are not.
fn is_delete_refusal(status: u16, outcome: &DeleteOutcome) -> bool {
    status == 409 && *outcome != DeleteOutcome::AlreadyGone
}

/// Classifies a `files/delete_v2` response.
///
/// **`AlreadyGone` and `RevConflict` are separate outcomes, and conflating them stranded a
/// row forever.** Both mean "drop the job", but they say opposite things about the remote:
///
/// - `AlreadyGone` (`not_found`) — Dropbox does **not** have the path. The remote index row
///   for it is wrong and must go, or it becomes a phantom that nothing can ever remove:
///   every deletion path is driven from the local index, which no longer has the path either.
///   A phantom row permanently refuses any future rename INTO that path, because both
///   correlators guard on `get_remote_file(destination).is_some()`.
/// - `RevConflict` (`path_write/conflict`) — the `parent_rev` precondition failed because the
///   file was restored or changed on the server. Dropbox **does** have it, so the row stays.
/// - `AlreadyGone` (`path_lookup/malformed_path`) — Dropbox rejects the name itself (a `\` on
///   macOS, the observed cause), so it can never have been stored there and cannot exist.
///   Without this arm the delete burned its attempt budget, ended `failed`, and every
///   "Retry failed jobs" revived it.
///   Captured 2026-10-15 (jobs 90, 91, 445), HTTP 409:
///   `{"error":{".tag":"path_lookup","path_lookup":{".tag":"malformed_path","malformed_path":null}},"error_summary":"path_lookup/malformed_path/"}`.
///   Anchored on the `error_summary` key, so the text inside another field never matches.
///   Unlike `AppError::is_unrepresentable_path`, which anchors the upload shape
///   (`path/malformed_path`), this is the lookup shape; the upload shape was never observed
///   from `delete_v2` and is deliberately not matched. Accepted risks; neither loses data, because
///   the failure mode is a file kept, never a file removed:
///   - a name Dropbox once listed but now rejects has its remote row cleared and may be
///     downloaded again;
///   - the arm matches every `malformed_path` lookup, not only the observed `\` cause, so a
///     path this client ever built wrongly for a file Dropbox does have would settle without
///     deleting it, and the file would stay on Dropbox.
///
/// Anything else on a failure status is a real `Error`.
pub(crate) fn classify_delete_response(status_success: bool, body: &str) -> DeleteOutcome {
    if status_success {
        return DeleteOutcome::Deleted;
    }
    if body.contains("path_lookup/not_found") || body.contains("path/not_found") {
        return DeleteOutcome::AlreadyGone;
    }
    if body.contains(r#""error_summary":"path_lookup/malformed_path"#) {
        // Logged here because `apply_delete_outcome` cannot tell this cause from `not_found`.
        tracing::info!("remote delete: Dropbox rejects the name (path_lookup/malformed_path), so it cannot exist there");
        return DeleteOutcome::AlreadyGone;
    }
    // A `parent_rev` that is no longer the file's rev: `path_write/conflict/file/`, captured live on
    // 2026-12-15 (DBSYNC-124, GitHub #243). Anything else, `too_many_write_operations` included (from
    // the API spec, never captured), is an `Error`: a job retries it up to its 5 attempts.
    if body.contains("path_write/conflict") {
        return DeleteOutcome::RevConflict;
    }
    DeleteOutcome::Error
}

/// Applies a non-success `files/delete_v2` outcome to the index, and says whether the job is
/// settled. Split out of the network call for the same reason `classify_delete_response` was:
/// the live path is manual-QA-only, and this is the half that writes durable state.
///
/// The two no-op outcomes are **not** interchangeable, and treating them as one left a phantom
/// row for a path Dropbox does not have — a row nothing could ever clear, because every
/// deletion path is driven from the local index, which no longer had the path either.
pub(crate) fn apply_delete_outcome(
    state: &AppState,
    relative: &str,
    outcome: DeleteOutcome,
) -> AppResult<bool> {
    match outcome {
        // Dropbox does not have it. The job is a no-op, but the remote row is a lie and must
        // go with it, or it permanently refuses any future rename INTO this path — both
        // correlators guard on `get_remote_file(destination).is_some()`.
        DeleteOutcome::AlreadyGone => {
            tracing::info!(rel = %relative, "remote delete skipped: already gone — dropping job and clearing the remote index row");
            state.db.remove_remote_subtree(relative)?;
            Ok(true)
        }
        // The file is back on the server under a different rev, so the row is true. Keep it.
        DeleteOutcome::RevConflict => {
            tracing::info!(rel = %relative, "remote delete skipped: rev-conflict (restored on server) — dropping job, row kept");
            Ok(true)
        }
        DeleteOutcome::Deleted | DeleteOutcome::Error => Ok(false),
    }
}

/// Performs a live `files/delete_v2` call against the Dropbox API; manual-QA-only
/// for the network path (the response-classification logic is covered by the
/// pure `classify_delete_response` tests below).
pub(crate) fn delete_remote_file_internal(
    state: &AppState,
    relative: &str,
    parent_rev: Option<&str>,
) -> AppResult<()> {
    if relative.ends_with(".cloudsc") {
        return Ok(());
    }

    let token = get_access_token(state)?;
    let dropbox_path = normalize_dropbox_path(relative)?;
    let client = &state.http_client;
    let mut body = serde_json::json!({ "path": dropbox_path });
    if let Some(rev) = parent_rev {
        body["parent_rev"] = serde_json::json!(rev);
    }
    let resp = client
        .post("https://api.dropboxapi.com/2/files/delete_v2")
        .bearer_auth(token.as_str())
        .json(&body)
        .send()
        .map_err(|e| {
            AppError::Network(format!(
                "delete request failed: {}",
                describe_reqwest_error(&e)
            ))
        })?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp
            .text()
            .unwrap_or_else(|_| "<unreadable body>".to_string());
        let outcome = classify_delete_response(false, &body);
        if is_delete_refusal(status.as_u16(), &outcome) {
            crate::error::log_delete_refusal("sync folder", &body);
        }
        if apply_delete_outcome(state, relative, outcome)? {
            return Ok(());
        }
        return Err(AppError::Dropbox {
            status: status.as_u16(),
            message: format!("delete for {dropbox_path}: {body}"),
        });
    }

    // DBSYNC-66: the delete genuinely succeeded on Dropbox (a 200 — NOT the
    // skipped/rev-conflict no-op above, which returns early and leaves the row
    // intact because the file is back on the server). Clear the remote-index row
    // for this path AND its whole subtree now so the materialization sweep does
    // not re-create placeholders for the just-deleted content before longpoll
    // catches up — the race that forced users to delete a folder twice. The
    // subtree clear matters for a coalesced folder delete: `delete_v2` on a
    // folder is recursive, so its descendants' remote rows must go too.
    state.db.remove_remote_subtree(relative)?;
    Ok(())
}

/// Removes a local file that was deleted on the remote (remote-wins deletion).
/// Cleans both index tables so the file is not re-detected on the next tick.
pub(crate) fn delete_local_file_internal(state: &AppState, relative: &str) -> AppResult<()> {
    let folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;

    let local_path = safe_join(Path::new(&folder), relative)?;
    if local_path.exists() {
        fs::remove_file(&local_path)
            .map_err(|e| AppError::Io(format!("failed to delete local file {relative}: {e}")))?;
    }

    state.db.remove_local_file(relative)?;
    state.db.remove_remote_file(relative)?;
    Ok(())
}

/// What `verify_and_delete_local_file_core` decided for one deferred `local_delete`.
/// Both arms are terminal — there is no third "retry" outcome here, because a lookup
/// or re-hash failure is never turned into one of these; it is propagated as `Err`
/// instead (see the core's own doc) and handled by the caller's ordinary retry/backoff
/// path.
///
/// `Cancelled` covers two distinct DB-effect shapes — the path still exists (kept
/// as-is, possibly with an upload enqueued for a diverged edit — review F3/P2), or
/// the path is gone but the on-disk file diverged (a conflict is recorded, the
/// remote row dropped, and an upload enqueued — review F1/P3). It is deliberately
/// NOT split into a third variant for the diverged shape: the one caller that reads
/// this value (`process_sync_queue_core`) treats both the same way — neither is a
/// completed delete, so both must log "kept", never "completed" — and splitting the
/// variant would add a branch with no corresponding difference in that caller's
/// behaviour. See the core's own doc for exactly what each `Cancelled`-producing
/// arm does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeferredDeleteOutcome {
    /// The path was genuinely gone on Dropbox — deleted exactly as an ordinary,
    /// undeferred `local_delete` would.
    Deleted,
    /// The delete did not run — the path still exists on Dropbox, or the on-disk
    /// file diverged during the grace window. Either arm can still write to disk
    /// and the index: see the core function's doc for what each one does (a
    /// diverged edit can enqueue an upload in both shapes; the diverged-on-disk
    /// shape also records a conflict and drops the remote index row).
    Cancelled,
}

/// DBSYNC-102 (#180): the network-free core of the execution-time verification a
/// delta-deferred `local_delete` goes through before it is allowed to destroy
/// anything. `lookup` is injected — mirrors how `run_remote_delta` takes an injected
/// page source (`remote_index.rs`) — specifically so a test can drive every branch
/// below with a fake closure instead of the real, live `fetch_remote_file_metadata`.
///
/// `job_id` identifies the `sync_jobs` row currently `running` for `rel` (the one
/// `pick_next_due_job` just flipped before calling in here); it is needed for both
/// the `Cancelled` arm below and the `Ok(None)` arm's own diverged-file branch, to
/// remove that row directly — see below for why.
///
/// Outcomes, matching #180's acceptance criteria plus the review-F1/F3 fixes:
///
/// - `lookup` returns `Ok(Some(meta))` — the path still exists on Dropbox. This slice
///   treats EVERY `Some`, not only one whose `id` matches the stored
///   `remote_file_index.dropbox_id`, as "do not delete": destroying local content for
///   a path Dropbox still reports as present is the exact failure mode DBSYNC-102
///   exists to close, and a narrower reading that only cancelled on an exact id match
///   would reopen it for a replaced-at-the-same-path item with a different id. A
///   differing identity is not nothing — a later sweep still has the stored `rev`
///   to compare against and can raise a conflict or enqueue a download — but it can
///   never, by taking this branch, lose data. The `sync_jobs` row for this deferred
///   delete is DELETED outright here, not marked `done` — the same choice #179 made
///   for `cancel_deferred_local_delete`, for the same reason: `list_recent_jobs` feeds
///   the activity flyout, which renders every `local_delete` row that ends `done` as
///   "Supprimé (retiré du remote)". A `done` row for a file that is still on disk
///   would tell the user it was deleted when it was not; deleting the row instead
///   means nothing is reported for it at all, which is the truth. The caller
///   (`process_sync_queue_core`) handles `Cancelled` in its own arm: it logs the job
///   as kept and calls neither `mark_job_completed` nor `record_job_processed`.
///
///   (review F3): the re-add that justifies keeping the file may not carry the
///   content the on-disk file now holds — the user could have edited it during the
///   grace window, got a conflicted copy from the scan, and the index now (wrongly)
///   claims the original path is in sync. If `local_file_index[rel].hash` disagrees
///   with `remote_file_index[rel].content_hash` at this point, nothing else will
///   ever upload that edit to this path, so an `upload` job is enqueued here for it
///   — the exact call the scanner itself uses for a changed file.
///
///   (review P2): that upload must not run against a REMOTE this client never saw.
///   `meta` can describe a different file entirely (another person's upload landing
///   at this path with a different id) or a collaborator's edit of the SAME id with
///   a different `content_hash` — in both cases the stored `remote_file_index`
///   content_hash is already stale, so comparing the local hash only against it
///   would enqueue an `upload` that overwrites content this client has never seen,
///   using the upload path's overwrite mode. The upload is therefore enqueued only
///   when `meta` still describes the content last synced to this path: the same
///   `dropbox_id` as stored (when one is on file) AND the same `content_hash`.
///   Otherwise this leaves it alone — the sweep's download path has its own
///   conflict guard for a changed remote, which is the right place to resolve it.
/// - `lookup` returns `Ok(None)` — the path reports genuinely gone on Dropbox AS OF
///   THIS CALL. That used to be enough to delete unconditionally, but the check and
///   the unlink are no longer milliseconds apart the way they are inside
///   `reconcile_remote_absent` — the grace window puts up to
///   `DELTA_DELETE_GRACE_SECS` between the delta-time hash comparison and this
///   execution-time one (review F1), during which the file can be edited and that
///   edit can be missed entirely (a watcher batch dropped while `sync_running` is
///   held, or still inside debounce) — so this re-reads the on-disk bytes right
///   here, immediately before deciding to unlink, and only deletes if they are
///   provably unchanged:
///   - the path is already gone from disk → nothing to protect, delete (clears the
///     index rows exactly as `delete_local_file_internal` always has).
///   - the path exists, its local-index hash is not [`crate::storage::db::Db::HASH_NEEDS_RESCAN`],
///     and the freshly-computed on-disk hash matches BOTH the local-index hash AND
///     the stored `remote_file_index.content_hash` → unchanged since
///     `reconcile_remote_absent` made its decision; delete.
///   - the file exists but cannot be read — returns `Err` before any side effect and
///     is retried exactly like a failed lookup. A read failure says nothing about
///     whether the bytes changed, so it must not take the arm below (CTO review F1).
///   - anything else — the hash differs, the row is marked for rescan (its hash
///     cannot be trusted, same reasoning `reconcile_remote_absent` itself uses), or
///     the local or remote index row is missing — do NOT delete. This takes the FOUR
///     `add_conflict`/`remove_remote_file`/`record_conflict`/`notify_conflict`
///     calls `reconcile_remote_absent` takes for a diverged local file as a
///     VERBATIM COPY, not a call into that function: `reconcile_remote_absent`
///     has no way to take this branch without also enqueueing a `local_delete`
///     (see its own doc — the two outcomes are the same `if`/`else`), which here
///     would resurrect the exact unconditional delete this whole function exists
///     to replace. The copy is held byte-identical to `reconcile_remote_absent`'s
///     own arm on purpose, so the two can never silently drift apart; that
///     function itself is untouched by this slice.
///
///     (review P3): `reconcile_remote_absent`'s own version of this arm never
///     enqueues an upload for `rel`, because on `main` it can only be reached with
///     `local.hash != prev.content_hash` already true BEFORE any delete was ever
///     considered — which only happens because an earlier scan already found the
///     edit and enqueued its upload in the same call (`process_local_file_change`'s
///     uncovered arm). That assumption does not hold here: a pending `local_delete`
///     on `rel` makes `covered_by_active_job` true for the whole grace window, so a
///     scan that ran during it routed the edit to a CONFLICTED COPY instead
///     (`process_local_file_change`'s covered arm) and enqueued the upload for THAT
///     copy, never for `rel` itself. Once the four calls above drop the remote row,
///     nothing will ever revisit `rel` again — an edit that was scanned during the
///     grace window would stay local-only forever, while the SAME edit, had it
///     never been scanned, gets uploaded by the very next scan. So this enqueues an
///     upload for `rel` right after the four calls, without the `Ok(Some(_))` arm's
///     P2 gate: there is no stored remote content left to compare against. That does
///     NOT mean the upload cannot overwrite anything — it runs later, from the queue,
///     and something may have appeared at `rel` on Dropbox by then, or the lookup's
///     "gone" may have been one of the 409s `fetch_remote_file_metadata` over-maps to
///     `None`. Its exposure is exactly that of an ordinary scan-detected edit upload on
///     `main`, under the upload path's own guards — no wider. This makes the scanned
///     and unscanned cases converge on the same end state. It never runs because of a
///     read failure: a file that cannot be read returns `Err` from the re-check and
///     never reaches this arm (CTO review F1). It does still run, without any hash
///     having been compared, when the local row is missing, marked for rescan, or the
///     remote row is missing — the same cases `reconcile_remote_absent` refuses to
///     delete on.
///
///     A crash between the conflict calls and the final row removal leaves the job to
///     be recovered and re-run; the re-run finds the remote row already gone, takes
///     this arm again, and records a second conflict row and notification. The upload
///     collapses into the first through `enqueue_job`'s `ON CONFLICT` while it is still
///     active. Accepted: duplicated noise, never a deletion.
///
///     The job row is dropped via `cancel_verified_local_delete` LAST, after the
///     conflict and the upload above (review P5): removing it earlier would mean a
///     DB error partway through those effects loses the upload and leaves the
///     caller's `apply_job_failure` to update a row that is already gone. A delete
///     that would have destroyed an unsynced edit is not the same as the "kept,
///     exists" case above, but it is not a completed delete either.
///
///   This is deliberately NOT a fix for `fetch_remote_file_metadata`'s own
///   `Ok(None)` mapping (a 409 whose body merely contains `"path"`, which also
///   matches `path/restricted_content` — pre-existing, shared, left unchanged): if
///   that signal is wrong and the file is genuinely unchanged, this still deletes
///   it, exactly as before this fix. What F1 closes is the NEWLY-introduced gap —
///   a correct "genuinely gone" answer arriving late enough to race an edit it was
///   never asked about.
/// - `lookup` returns `Err(_)` — the verification itself failed (almost always a
///   network error). Propagated UNCHANGED, with nothing deleted and no DB write at
///   all from this function. The caller's ordinary `apply_job_failure` path then
///   reschedules through the existing retry/backoff exactly as any other job
///   failure would, and `delta_deferred` is untouched by that reschedule (see
///   `SyncJobRow::delta_deferred`'s doc) — so the next attempt re-enters this same
///   verification rather than silently falling through to an unconditional delete.
///
/// Every outcome, including the error, is logged with the path and the outcome;
/// the `Ok(Some(_))` and genuinely-deleted arms additionally log the id Dropbox
/// reported (when there is one), and the diverged arm logs at `warn` rather than
/// `info` since it means an edit almost escaped deletion.
pub(crate) fn verify_and_delete_local_file_core(
    state: &AppState,
    job_id: i64,
    rel: &str,
    lookup: impl FnOnce(&str) -> AppResult<Option<crate::remote_index::RemoteFileMeta>>,
) -> AppResult<DeferredDeleteOutcome> {
    match lookup(rel) {
        Ok(Some(meta)) => {
            tracing::info!(
                path = %rel,
                outcome = "kept",
                id = meta.id.as_deref().unwrap_or("<none>"),
                "DBSYNC-102 (#180): deferred local_delete verified at execution time — \
                 path still exists on Dropbox, cancelling the delete"
            );
            // (review F3): a re-add that cancels the delete is not a guarantee the
            // on-disk bytes match what Dropbox now holds — see this function's doc.
            // (review P2): nor is a cancel a guarantee the REMOTE itself still holds
            // the content this client last synced — only enqueue the upload when
            // `meta` still describes exactly that content (see this function's doc).
            if let (Some(local), Some(remote)) = (
                state.db.get_local_file(rel)?,
                state.db.get_remote_file(rel)?,
            ) {
                let remote_unchanged = match remote.dropbox_id.as_deref() {
                    Some(stored_id) => meta.id.as_deref() == Some(stored_id),
                    None => true,
                } && meta.content_hash == remote.content_hash;
                if remote_unchanged && local.hash != remote.content_hash {
                    state.db.enqueue_job("upload", Some(rel), Some(rel))?;
                    tracing::info!(
                        path = %rel,
                        "DBSYNC-102 (review F3): deferred local_delete cancelled, but the \
                         local copy diverged from the stored remote hash during the grace \
                         window — enqueuing an upload to reconcile it"
                    );
                }
            }
            // (review P5): remove the job row LAST, after every other effect above
            // has succeeded — removing it first would mean a DB error partway
            // through the reads/enqueue above loses the upload and leaves the
            // caller's `apply_job_failure` to update a row that is already gone.
            state.db.cancel_verified_local_delete(job_id)?;
            Ok(DeferredDeleteOutcome::Cancelled)
        }
        Ok(None) => {
            let unchanged = file_unchanged_since_delta_check(state, rel).inspect_err(|err| {
                tracing::info!(
                    path = %rel,
                    outcome = "rescheduled",
                    error = %err,
                    "DBSYNC-102 (CTO review F1): deferred local_delete re-hash failed — \
                     rescheduling through the existing retry/backoff, not deleting"
                );
            })?;
            if unchanged {
                delete_local_file_internal(state, rel)?;
                tracing::info!(
                    path = %rel,
                    outcome = "deleted",
                    id = "<none>",
                    "DBSYNC-102 (#180): deferred local_delete verified at execution time — \
                     path is genuinely gone on Dropbox, deleting"
                );
                Ok(DeferredDeleteOutcome::Deleted)
            } else {
                // (review F1): the on-disk file no longer matches what
                // `reconcile_remote_absent` saw at delta time (or its hash cannot be
                // trusted) — unlinking now would destroy content Dropbox never
                // got to see. These four calls are a VERBATIM COPY of the four
                // `reconcile_remote_absent` takes for a diverged local file, not a
                // call into that function — see this function's doc for why it
                // cannot be called here without also enqueueing a `local_delete`,
                // and why the copy is held byte-identical to it on purpose.
                state.db.add_conflict(
                    rel,
                    rel,
                    "remote deleted while local had unsynced changes",
                    None,
                    true,
                )?;
                state.db.remove_remote_file(rel)?;
                if let Ok(mut engine) = state.sync_engine.lock() {
                    engine.record_conflict();
                }
                crate::sharing::notify_conflict(rel);
                // (review P3): converge this arm on the same end state an
                // unscanned edit would reach — `main`'s conflict arm never enqueues
                // an upload here because it assumes one is already pending (see
                // this function's doc for why that assumption does not hold once a
                // `local_delete` was pending for `rel`). No P2 gate here: there is no
                // stored remote content left to compare against. Its exposure is that
                // of an ordinary edit upload, not none — see this function's doc.
                state.db.enqueue_job("upload", Some(rel), Some(rel))?;
                tracing::warn!(
                    path = %rel,
                    outcome = "diverged",
                    "DBSYNC-102 (review F1/P3): deferred local_delete verification found \
                     the path gone on Dropbox, but the on-disk file changed (or its hash \
                     could not be trusted) during the grace window — refusing to delete, \
                     flagging as a remote-deleted conflict, and enqueuing an upload so \
                     this path converges on the same end state as an edit that was never \
                     scanned during the grace window"
                );
                // (review P5): remove the job row LAST, after every other effect
                // above has succeeded — see the `Ok(Some(_))` arm's comment for why.
                state.db.cancel_verified_local_delete(job_id)?;
                Ok(DeferredDeleteOutcome::Cancelled)
            }
        }
        Err(err) => {
            tracing::info!(
                path = %rel,
                outcome = "rescheduled",
                error = %err,
                "DBSYNC-102 (#180): deferred local_delete verification failed — \
                 rescheduling through the existing retry/backoff, not deleting"
            );
            Err(err)
        }
    }
}

/// DBSYNC-102 (review F1): re-checks, right before a deferred `local_delete`
/// unlinks anything, that the on-disk file is still the exact bytes
/// `reconcile_remote_absent` saw safe to delete back at delta time. Up to
/// `DELTA_DELETE_GRACE_SECS` can have passed between that check and this one, and
/// nothing guarantees a scan ran in between (a watcher batch can be dropped while
/// `sync_running` is held — see `fs_watcher.rs`'s `remember_dropped`).
///
/// Reuses the project's existing file-hashing function (`hash_file`) rather than a
/// new one. Returns `true` only when there is nothing left to protect (the file is
/// already gone) or when the on-disk hash matches BOTH the local-index hash and the
/// stored remote `content_hash`. Returns `false` — meaning "do not delete" — when
/// the hashes disagree, the local row is marked [`crate::storage::db::Db::HASH_NEEDS_RESCAN`]
/// (its hash cannot be trusted, same reasoning `reconcile_remote_absent` itself
/// applies), or the local row is missing entirely. Returns `Err` when the file exists
/// but cannot be read: that is not evidence of an edit, and must retry rather than
/// take the diverged arm (see the match below).
fn file_unchanged_since_delta_check(state: &AppState, rel: &str) -> AppResult<bool> {
    let folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;
    let local_path = safe_join(Path::new(&folder), rel)?;

    if !local_path.exists() {
        // Nothing on disk to protect — a delete with no bytes to lose.
        return Ok(true);
    }

    // DBSYNC-102 (review P1, Windows-only): a dehydrated CfAPI placeholder has its
    // local-index hash set equal to the remote content_hash by `cloudsc_ops.rs`, so
    // a genuine remote delete reaches this point for an online-only file. Hashing
    // it below would open the placeholder and trigger an on-demand download
    // (recall) of content Dropbox no longer has — the same trap the scanner itself
    // guards against (see `is_dehydrated_placeholder`'s call sites in
    // `sync_pipeline.rs`). There are no local bytes to protect, so this is safe to
    // treat as unchanged and let the delete proceed.
    if crate::path_util::is_dehydrated_placeholder(&local_path) {
        return Ok(true);
    }

    let Some(local_row) = state.db.get_local_file(rel)? else {
        // No index row to compare against: cannot prove the file is unchanged.
        return Ok(false);
    };
    if local_row.hash == crate::storage::db::Db::HASH_NEEDS_RESCAN {
        return Ok(false);
    }
    let Some(remote_row) = state.db.get_remote_file(rel)? else {
        return Ok(false);
    };
    match hash_file(&local_path) {
        Ok((on_disk_hash, _size, _mtime)) => {
            Ok(on_disk_hash == remote_row.content_hash && on_disk_hash == local_row.hash)
        }
        // A read failure says nothing about whether the bytes changed — a locked file
        // (a Windows sharing violation from an open document, an antivirus scan) or a
        // momentary permission change reads the same as an edit would if mapped to
        // `false`. And `false` is not neutral here: the caller's diverged arm records a
        // conflict and enqueues an upload, so an UNCHANGED file a collaborator deleted
        // would be recreated on Dropbox once it became readable again (CTO review F1).
        // Treat it like a failed lookup instead: an error, before any side effect, so
        // the job retries with `delta_deferred` intact and an exhausted job is dropped
        // and re-derived by the snapshot sweep.
        Err(e) => Err(AppError::Io(format!(
            "cannot re-hash {rel} before a deferred local_delete ({e})"
        ))),
    }
}

/// Refuses a download whose path is outside the selective-sync scope (DBSYNC-114).
///
/// It used to be `Ok(())`: a download job, a `.cloudsc` hydration and a manual download all
/// "succeeded" as no-ops, which advanced state the user never got the bytes for (H1). An
/// error is the honest answer. Pure DB reads; no token, no network, no filesystem.
pub(crate) fn ensure_download_in_scope(state: &AppState, relative: &str) -> AppResult<()> {
    let filter = crate::path_util::PrefixFilter::load(&state.db)?;
    if filter.file_synced(relative) {
        Ok(())
    } else {
        Err(AppError::Sync(format!(
            "{relative} is excluded by selective sync; it is not downloaded"
        )))
    }
}

/// The local baseline a download is judged against (DBSYNC-114).
///
/// Normally the hash of the local index row. A path whose first upload is still
/// **unconfirmed** is different: its row was written by the scan the moment it enqueued the
/// upload, so row hash == disk hash says "in sync" about bytes that have NEVER reached
/// Dropbox (the sweep may meanwhile record a different Dropbox version as the remote row, which
/// is what makes a remote edit enqueue a download over them). Such a path is reported as
/// [`crate::storage::db::Db::HASH_NEEDS_RESCAN`] to the conflict check: the same answer the
/// existing DBSYNC-56 handling gives for "unuploaded local bytes, no trustworthy record" (it
/// is conflict unless the remote already holds exactly these bytes), so no new conflict
/// semantics are introduced. The index row itself is deliberately NOT rewritten with that
/// marker: the scan treats a marked row as a pending re-hash and would enqueue another upload
/// on every tick. The marker is short-lived (it lasts until the upload lands), so this protects
/// a window, not a state.
pub(crate) fn download_baseline(state: &AppState, relative: &str) -> AppResult<Option<String>> {
    if state.db.is_upload_unconfirmed(relative)? {
        return Ok(Some(crate::storage::db::Db::HASH_NEEDS_RESCAN.to_string()));
    }
    Ok(state.db.get_local_file(relative)?.map(|row| row.hash))
}

/// The remote-wins conflict guard of a download, separated from the network so it is
/// testable: when `target` holds local bytes Dropbox does not have, keep them as a
/// `(conflicted copy ...)` sibling and record the conflict. Returns whether a copy was made.
pub(crate) fn preserve_local_before_download(
    state: &AppState,
    folder: &Path,
    relative: &str,
    target: &Path,
) -> AppResult<bool> {
    if !target.exists() {
        return Ok(false);
    }
    let (on_disk_hash, _size, _mtime) = hash_file(target)?;
    let baseline_hash = download_baseline(state, relative)?;
    let remote_hash = state.db.get_remote_file(relative)?.map(|r| r.content_hash);

    if !download_would_destroy_local(
        remote_hash.as_deref(),
        &on_disk_hash,
        baseline_hash.as_deref(),
    ) || conflict_copy_with_content_exists(target, &on_disk_hash)?
    {
        return Ok(false);
    }
    let conflicted_path = create_conflicted_copy(target)?;
    let conflicted_rel = key_from_disk(folder, &conflicted_path)?;
    let reason = format!(
        "remote download would overwrite unsynced local changes; local copy preserved as {conflicted_rel}"
    );
    state
        .db
        .add_conflict(relative, relative, &reason, Some(&conflicted_rel), false)?;
    if let Ok(mut engine) = state.sync_engine.lock() {
        engine.record_conflict();
    }
    tracing::warn!(
        path = %relative,
        conflicted_copy = %conflicted_rel,
        "sync conflict: local copy preserved before remote overwrite"
    );
    emit_sync_conflict(relative, &conflicted_rel, &reason);
    crate::sharing::notify_conflict(relative);
    Ok(true)
}

/// Records a file just written FROM Dropbox as the local row. The row now describes Dropbox's
/// bytes, so the path owes no first upload: the unconfirmed-upload marker is cleared with it
/// (DBSYNC-114). A marker left behind would turn the next ordinary edit of this file into a conflicted copy.
/// Returns `(hash, size, mtime)` of what is on disk.
pub(crate) fn record_downloaded_file(
    state: &AppState,
    relative: &str,
    target: &Path,
) -> AppResult<(String, i64, i64)> {
    let (hash, size_bytes, modified_ts) = hash_file(target)?;
    state
        .db
        .upsert_local_file(relative, &hash, size_bytes, modified_ts)?;
    state.db.clear_upload_unconfirmed(relative)?;
    Ok((hash, size_bytes, modified_ts))
}

pub(crate) fn download_remote_file_internal(state: &AppState, path_display: &str) -> AppResult<()> {
    // DBSYNC-98: the sync-folder pipeline does not run on macOS (`platform`).
    if !crate::platform::sidecar_pipeline() {
        return Err(AppError::Sync(crate::platform::NO_SIDECARS.to_string()));
    }
    // The scope check comes BEFORE the token: an excluded path must not cost a keychain read
    // or a network call, and must fail the same way whether or not the user is signed in.
    let relative = key_from_dropbox(path_display);
    ensure_download_in_scope(state, &relative)?;
    let token = get_access_token(state)?;
    let folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;

    // Refuse a remote path that would escape the sync root before writing.
    let target = safe_join(Path::new(&folder), &relative)?;

    // Remote-wins conflict guard: preserve unsynced local edits before the atomic
    // overwrite below. (There is an inherent, benign TOCTOU window — an edit made
    // during the subsequent network fetch is not captured here, but the next scan
    // tick re-detects it as a local change. A `None` baseline, only possible for
    // the manual/hydration call sites, is intentionally NOT treated as a conflict:
    // with no last-synced hash there is nothing to prove a local modification.)
    preserve_local_before_download(state, Path::new(&folder), &relative, &target)?;

    fetch_and_write_file(&state.http_client, &token, path_display, &target)?;

    let (hash, _, modified_ts) = record_downloaded_file(state, &relative, &target)?;

    // DBSYNC-45: record remote provenance for the (re-)hydrated file so that a
    // later remote deletion propagates as a local delete. Without this row the
    // deletion branch in `refresh_remote_index` sees `prev_remote = None` and
    // can't tell "remotely deleted" from "never uploaded", so it does nothing.
    // The downloaded content hash IS the Dropbox content_hash (DBSYNC-9), which
    // is exactly what the deletion / should-download checks compare, so the row
    // is correct even if the best-effort metadata fetch (for rev/mtime) fails.
    let (rev, remote_mtime, dropbox_id) =
        match crate::remote_index::fetch_remote_file_metadata(state, &relative) {
            Ok(Some(meta)) => (meta.rev, meta.modified_ts, meta.id),
            _ => (String::new(), modified_ts, None),
        };
    if let Err(e) =
        state
            .db
            .upsert_remote_file(&relative, &hash, &rev, remote_mtime, dropbox_id.as_deref())
    {
        tracing::warn!(file_path = %relative, error = %e, "failed recording remote provenance after hydrate");
    }
    Ok(())
}

pub(crate) fn hydrate_remote_folder_internal(
    state: &AppState,
    folder_path_display: &str,
) -> AppResult<usize> {
    // DBSYNC-98: the sync-folder pipeline does not run on macOS (`platform`).
    if !crate::platform::sidecar_pipeline() {
        return Err(AppError::Sync(crate::platform::NO_SIDECARS.to_string()));
    }
    // DBSYNC-114 H5: a manual download of an excluded folder is refused, before the token.
    // (An Ancestor of an include is allowed through: its included children are the point.)
    let folder_rel = key_from_dropbox(folder_path_display);
    // Loaded once: this filter also gates every file of the walk below.
    let filter = crate::path_util::PrefixFilter::load(&state.db)?;
    if filter.scope(&folder_rel) == crate::path_util::PathScope::Excluded {
        return Err(AppError::Sync(format!(
            "{folder_rel} is excluded by selective sync; it is not downloaded"
        )));
    }
    let token = get_access_token(state)?;
    let folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;

    fs::create_dir_all(&folder)
        .map_err(|e| AppError::Io(format!("failed to create sync folder: {e}")))?;

    let client = &state.http_client;
    let mut downloaded = 0usize;

    let response = client
        .post("https://api.dropboxapi.com/2/files/list_folder")
        .bearer_auth(token.as_str())
        .json(&serde_json::json!({
            "path": folder_path_display,
            "recursive": true,
            "include_deleted": false
        }))
        .send()
        .map_err(|e| {
            AppError::Network(format!(
                "list_folder request failed: {}",
                describe_reqwest_error(&e)
            ))
        })?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response
            .text()
            .unwrap_or_else(|_| "<unreadable body>".to_string());
        return Err(AppError::Dropbox {
            status: status.as_u16(),
            message: format!("list_folder for {folder_path_display}: {body}"),
        });
    }

    let mut entries_resp: DropboxListFolderResponse = response
        .json()
        .map_err(|e| AppError::Other(format!("list_folder parse failed: {e}")))?;

    loop {
        for entry in &entries_resp.entries {
            if entry.tag != "file" {
                continue;
            }
            let Some(path_display) = &entry.path_display else {
                continue;
            };
            let relative = key_from_dropbox(path_display);
            if !filter.file_synced(&relative) {
                continue;
            }

            // Skip (don't abort the whole sweep on) a single traversing entry.
            let target = match safe_join(Path::new(&folder), &relative) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(path = %relative, error = %e, "skipping unsafe remote path");
                    continue;
                }
            };
            // DBSYNC-114: local bytes that have never reached Dropbox are not ours to
            // overwrite, and this walk (unlike the single-file path) has no conflict copy.
            if target.exists() && state.db.is_upload_unconfirmed(&relative)? {
                tracing::warn!(path = %relative, "not downloading over a local file whose first upload is unconfirmed");
                continue;
            }
            fetch_and_write_file(client, &token, path_display, &target)?;

            record_downloaded_file(state, &relative, &target)?;
            downloaded += 1;
        }

        if !entries_resp.has_more {
            break;
        }

        entries_resp = client
            .post("https://api.dropboxapi.com/2/files/list_folder/continue")
            .bearer_auth(token.as_str())
            .json(&serde_json::json!({ "cursor": entries_resp.cursor.clone() }))
            .send()
            .map_err(|e| {
                AppError::Network(format!(
                    "list_folder/continue request failed: {}",
                    describe_reqwest_error(&e)
                ))
            })?
            .error_for_status()
            .map_err(|e| AppError::Dropbox {
                status: e.status().map(|s| s.as_u16()).unwrap_or(0),
                message: format!("list_folder/continue: {e}"),
            })?
            .json()
            .map_err(|e| AppError::Other(format!("list_folder/continue parse failed: {e}")))?;
    }

    Ok(downloaded)
}

#[allow(dead_code)]
pub(crate) fn pull_remote_snapshot_internal(state: &AppState) -> AppResult<usize> {
    let token = match get_access_token(state) {
        Ok(token) => token,
        Err(_) => return Ok(0),
    };
    let folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| AppError::Sync("sync folder not configured".to_string()))?;
    fs::create_dir_all(&folder)
        .map_err(|e| AppError::Io(format!("failed to create sync folder: {e}")))?;

    let client = &state.http_client;
    let mut downloaded = 0usize;
    let known_map: HashMap<String, FileIndexRow> = state
        .db
        .list_local_files()?
        .into_iter()
        .map(|f| (f.relative_path.clone(), f))
        .collect();

    let list_folder_resp = client
        .post("https://api.dropboxapi.com/2/files/list_folder")
        .bearer_auth(token.as_str())
        .json(&serde_json::json!({
            "path": "",
            "recursive": true,
            "include_deleted": false
        }))
        .send()
        .map_err(|e| {
            AppError::Network(format!(
                "list_folder request failed: {}",
                describe_reqwest_error(&e)
            ))
        })?;
    if !list_folder_resp.status().is_success() {
        let status = list_folder_resp.status();
        let body = list_folder_resp
            .text()
            .unwrap_or_else(|_| "<unreadable body>".to_string());
        return Err(AppError::Dropbox {
            status: status.as_u16(),
            message: format!("list_folder: {body}"),
        });
    }
    let mut response: DropboxListFolderResponse = list_folder_resp
        .json()
        .map_err(|e| AppError::Other(format!("list_folder parse failed: {e}")))?;

    loop {
        for entry in &response.entries {
            if entry.tag != "file" {
                continue;
            }
            let Some(path_display) = &entry.path_display else {
                continue;
            };

            let relative = key_from_dropbox(path_display);
            let target = match safe_join(Path::new(&folder), &relative) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(path = %relative, error = %e, "skipping unsafe remote path");
                    continue;
                }
            };

            if known_map.contains_key(&relative) && target.exists() {
                continue;
            }

            fetch_and_write_file(client, &token, path_display, &target)?;
            record_downloaded_file(state, &relative, &target)?;
            downloaded += 1;
        }

        if !response.has_more {
            break;
        }

        let continue_resp = client
            .post("https://api.dropboxapi.com/2/files/list_folder/continue")
            .bearer_auth(token.as_str())
            .json(&serde_json::json!({ "cursor": response.cursor.clone() }))
            .send()
            .map_err(|e| {
                AppError::Network(format!(
                    "list_folder/continue request failed: {}",
                    describe_reqwest_error(&e)
                ))
            })?;
        if !continue_resp.status().is_success() {
            let status = continue_resp.status();
            let body = continue_resp
                .text()
                .unwrap_or_else(|_| "<unreadable body>".to_string());
            return Err(AppError::Dropbox {
                status: status.as_u16(),
                message: format!("list_folder/continue: {body}"),
            });
        }
        response = continue_resp
            .json()
            .map_err(|e| AppError::Other(format!("list_folder/continue parse failed: {e}")))?;
    }

    Ok(downloaded)
}

/// Test-only: keeps one extra `tracing` dispatcher alive for the whole test process.
///
/// `tracing-core` computes a callsite's cached `Interest` once, on its FIRST hit. While
/// at most one dispatcher is live it consults only the hitting thread's default — so a
/// test thread with no subscriber (any ordinary test running in parallel with a
/// `captured_tracing_output` one) can register a shared `tracing::info!` callsite as
/// `never` while another thread's scoped subscriber is the only live dispatcher, and
/// that subscriber then never sees the event (an entirely empty capture). With two live
/// dispatchers, callsite registration consults every one of them. Call this before
/// installing a scoped subscriber.
#[cfg(test)]
pub(crate) fn keep_tracing_dispatch_registry_multi() {
    static KEEPALIVE: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    KEEPALIVE.get_or_init(|| {
        tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_writer(std::io::sink)
                .with_max_level(tracing::Level::TRACE)
                .finish(),
        )
    });
}

#[cfg(all(test, target_os = "macos"))]
mod session_plan_tests {
    use super::{send_session, session_plan, SessionRequests};
    use crate::error::AppResult;
    use std::cell::RefCell;

    /// Records each request with the token it carried.
    #[derive(Default)]
    struct Recorder(RefCell<Vec<String>>);

    impl SessionRequests for Recorder {
        fn start(&self, token: &str) -> AppResult<String> {
            self.0.borrow_mut().push(format!("start {token}"));
            Ok("s1".into())
        }

        fn append(&self, token: &str, session: &str, offset: u64, chunk: &[u8]) -> AppResult<()> {
            self.0.borrow_mut().push(format!(
                "append {token} {session} {offset} {}",
                String::from_utf8_lossy(chunk)
            ));
            Ok(())
        }

        fn finish(
            &self,
            token: &str,
            arg: &serde_json::Value,
            last: Vec<u8>,
        ) -> AppResult<serde_json::Value> {
            self.0.borrow_mut().push(format!(
                "finish {token} {} {}",
                arg["cursor"]["offset"],
                String::from_utf8_lossy(&last)
            ));
            Ok(serde_json::json!({}))
        }
    }

    /// A retried append can run for minutes (a 120 s timeout per attempt, plus the waits), past the
    /// margin at which the source refreshes, so each attempt asks for the token again (DBSYNC-120).
    ///
    /// Proof this test can fail: asking for the token once per append, outside the retry, sends the
    /// retry with `t2`.
    #[test]
    fn a_retried_append_carries_a_fresh_token() {
        struct FlakyOnce(Recorder, std::cell::Cell<bool>);
        impl SessionRequests for FlakyOnce {
            fn start(&self, token: &str) -> AppResult<String> {
                self.0.start(token)
            }
            fn append(
                &self,
                token: &str,
                session: &str,
                offset: u64,
                chunk: &[u8],
            ) -> AppResult<()> {
                self.0.append(token, session, offset, chunk)?;
                if self.1.replace(false) {
                    return Err(crate::error::AppError::Network("timed out".into()));
                }
                Ok(())
            }
            fn finish(
                &self,
                token: &str,
                arg: &serde_json::Value,
                last: Vec<u8>,
            ) -> AppResult<serde_json::Value> {
                self.0.finish(token, arg, last)
            }
        }
        let mut issued = 0;
        let mut token = || -> AppResult<zeroize::Zeroizing<String>> {
            issued += 1;
            Ok(zeroize::Zeroizing::new(format!("t{issued}")))
        };
        let requests = FlakyOnce(Recorder::default(), std::cell::Cell::new(true));

        send_session(
            &mut token,
            &requests,
            &serde_json::json!({ "path": "/a" }),
            &b"aaaacc"[..],
            6,
            4,
            &|| false,
        )
        .unwrap();

        assert_eq!(
            requests.0 .0.into_inner(),
            [
                "start t1",
                "append t2 s1 0 aaaa",
                "append t3 s1 0 aaaa",
                "finish t4 4 cc"
            ]
        );
    }

    /// An upload can outlive the access token it started with; each request asks the source for the
    /// current one, so a refreshed token is used from the next request on (DBSYNC-120).
    ///
    /// Proof this test can fail: reading the token once before `start` sends `t1` everywhere.
    #[test]
    fn every_request_of_a_session_carries_the_current_token() {
        let mut issued = 0;
        let mut token = || -> AppResult<zeroize::Zeroizing<String>> {
            issued += 1;
            Ok(zeroize::Zeroizing::new(format!("t{issued}")))
        };
        let requests = Recorder::default();

        send_session(
            &mut token,
            &requests,
            &serde_json::json!({ "path": "/a" }),
            &b"aaaabbbbcc"[..],
            10,
            4,
            &|| false,
        )
        .unwrap();

        assert_eq!(
            requests.0.into_inner(),
            [
                "start t1",
                "append t2 s1 0 aaaa",
                "append t3 s1 4 bbbb",
                "finish t4 8 cc",
            ]
        );
    }

    /// Every byte is sent once: the appends cover `0..offset`, `finish` carries the rest, never empty.
    ///
    /// Proof this test can fail: `len / chunk` appends sends a file of whole chunks with an empty
    /// `finish` and one append too many.
    #[test]
    fn a_session_sends_every_byte_once_and_finishes_with_the_rest() {
        const C: u64 = 8;
        for (len, appends, rest) in [(1, 0, 1), (8, 0, 8), (9, 1, 1), (16, 1, 8), (17, 2, 1)] {
            let (n, offset) = session_plan(len, C);
            assert_eq!((n, len - offset), (appends, rest), "len {len}");
            assert_eq!(offset, n * C);
        }
        let big = 200 * 1024 * 1024 + 3;
        let (n, offset) = session_plan(big, 8 * 1024 * 1024);
        assert_eq!(n, 25);
        assert_eq!(big - offset, 3);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        atomic_replace, choose_upload_strategy, classify_delete_response, classify_move_response,
        conflict_copy_with_content_exists, download_would_conflict, download_would_destroy_local,
        emit_sync_conflict, emit_upload_progress, is_delete_refusal, is_final_chunk,
        retry_transient, upload_would_clobber_unknown_content, verify_and_delete_local_file_core,
        DeferredDeleteOutcome, DeleteOutcome, MoveOutcome, UploadStrategy, UPLOAD_CHUNK_SIZE,
        UPLOAD_SESSION_THRESHOLD_BYTES,
    };
    use crate::error::{AppError, AppResult};
    use crate::path_util::hash_file;
    use crate::remote_index::RemoteFileMeta;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// An `AppState` on an isolated temp DB with `sync_folder` set. The NotFound branch
    /// under test returns before `get_access_token`, so these tests make no network call.
    fn build_state(root: &std::path::Path) -> crate::state::AppState {
        let sync_folder = root.join("synced");
        std::fs::create_dir_all(&sync_folder).expect("create sync folder");
        let db_path = root.join("db").join("app.db");
        std::fs::create_dir_all(db_path.parent().unwrap()).expect("create db dir");
        let db = crate::storage::db::Db::new_at(&db_path).expect("db init");
        db.set_sync_folder(&sync_folder.to_string_lossy())
            .expect("set sync folder");
        crate::state::AppState {
            secure_store: crate::storage::secure_store::SecureStore::new(),
            db: std::sync::Arc::new(db),
            sync_engine: std::sync::Arc::new(std::sync::Mutex::new(
                crate::sync::engine::SyncEngine::new(),
            )),
            token_cache: std::sync::Arc::new(std::sync::Mutex::new(None)),
            scheduler_started: std::sync::Arc::new(std::sync::Mutex::new(false)),
            oauth_listener: std::sync::Arc::new(std::sync::Mutex::new(None)),
            sync_running: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            token_refresh_lock: std::sync::Arc::new(std::sync::Mutex::new(())),
            http_client: crate::state::build_http_client(),
        }
    }

    /// DBSYNC-56, the branch itself: a synced file that vanishes mid-upload keeps its row,
    /// and that row is marked so the next scan cannot walk past it.
    #[test]
    fn vanished_file_with_a_remote_copy_keeps_its_row_and_marks_it_for_rescan() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        // Synced at H1 remotely; the index was already optimistically advanced to H2 when
        // the edit was detected. The file is NOT on disk — this is the unlink window.
        state
            .db
            .upsert_remote_file("report.docx", "H1", "rev1", 0, None)
            .expect("seed remote");
        state
            .db
            .upsert_local_file("report.docx", "H2", 42, 7)
            .expect("seed local");

        super::upload_local_file_internal(&state, "report.docx", 1).expect("must not error");

        let row = state
            .db
            .get_local_file("report.docx")
            .expect("query")
            .expect("the row must SURVIVE - deletion detection needs it");
        assert_eq!(row.hash, crate::storage::db::Db::HASH_NEEDS_RESCAN);
        // Size and mtime are carried through: only the hash is invalidated.
        assert_eq!(row.size_bytes, 42);
        assert_eq!(row.modified_ts, 7);
    }

    /// Negative control. A vanished path with nothing on Dropbox is forgotten, exactly as
    /// before — an editor temp file must not linger in the index carrying a marker that
    /// makes every future scan re-detect a file that does not exist.
    #[test]
    fn vanished_file_with_no_remote_copy_is_still_forgotten() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state
            .db
            .upsert_local_file("~$draft.docx", "H2", 42, 7)
            .expect("seed local");

        super::upload_local_file_internal(&state, "~$draft.docx", 1).expect("must not error");

        assert!(
            state
                .db
                .get_local_file("~$draft.docx")
                .expect("query")
                .is_none(),
            "a path with no remote copy has nothing to recover and must be dropped"
        );
    }

    // `fetch_and_write_file` performs live HTTP calls against the Dropbox API
    // and is intentionally left to manual QA (large-file download against a
    // real account, verifying flat memory usage and crash-safety).

    // The streamed single-shot upload body (`Body::sized` over an open file
    // handle) in `upload_local_file_internal` is likewise manual-QA-only: it
    // needs a live Dropbox account to exercise, and this test module only
    // covers the pure `choose_upload_strategy` routing helper below.

    // `start_upload_session`, `append_upload_chunk`, `finish_upload_session`
    // and `upload_via_session` all perform live HTTP calls against the
    // Dropbox API and are manual-QA-only (real >150 MB file, verifying
    // bounded memory usage and that a retry starts a fresh session). This
    // module covers the pure `is_final_chunk` boundary-math helper instead.

    #[test]
    fn choose_upload_strategy_single_shot_for_small_sizes() {
        assert_eq!(choose_upload_strategy(0), UploadStrategy::SingleShot);
        assert_eq!(choose_upload_strategy(1), UploadStrategy::SingleShot);
        assert_eq!(
            choose_upload_strategy(UPLOAD_SESSION_THRESHOLD_BYTES - 1),
            UploadStrategy::SingleShot
        );
    }

    #[test]
    fn choose_upload_strategy_session_at_and_above_threshold() {
        assert_eq!(
            choose_upload_strategy(UPLOAD_SESSION_THRESHOLD_BYTES),
            UploadStrategy::Session
        );
        assert_eq!(
            choose_upload_strategy(UPLOAD_SESSION_THRESHOLD_BYTES + 1),
            UploadStrategy::Session
        );
        assert_eq!(
            choose_upload_strategy(10 * 1024 * 1024 * 1024),
            UploadStrategy::Session
        );
    }

    #[test]
    fn is_final_chunk_empty_file_is_final() {
        assert!(is_final_chunk(0, 0, 0));
    }

    #[test]
    fn is_final_chunk_mid_file_is_not_final() {
        let chunk = UPLOAD_CHUNK_SIZE as u64;
        // First chunk read in full, more than one chunk remains.
        assert!(!is_final_chunk(0, UPLOAD_CHUNK_SIZE, 3 * chunk));
    }

    #[test]
    fn is_final_chunk_not_final_when_bytes_remain_after_exact_chunk() {
        let chunk = UPLOAD_CHUNK_SIZE as u64;
        // offset + read lands exactly on a chunk boundary, but a further
        // chunk still remains beyond it (3-chunk file, second chunk read).
        assert!(!is_final_chunk(chunk, UPLOAD_CHUNK_SIZE, 3 * chunk));
    }

    #[test]
    fn is_final_chunk_final_when_offset_plus_read_equals_total() {
        let chunk = UPLOAD_CHUNK_SIZE as u64;
        assert!(is_final_chunk(chunk, UPLOAD_CHUNK_SIZE, 2 * chunk));
    }

    #[test]
    fn is_final_chunk_final_with_one_byte_remainder() {
        // Total length is one byte more than an exact multiple of the chunk
        // size, so the last read is a 1-byte chunk.
        let chunk = UPLOAD_CHUNK_SIZE as u64;
        assert!(is_final_chunk(chunk, 1, chunk + 1));
    }

    #[test]
    fn is_final_chunk_treats_overshoot_as_final_defensively() {
        assert!(is_final_chunk(10, 5, 12));
    }

    #[test]
    fn premature_eof_guard_condition_detects_shrunk_file() {
        // The session loop's premature-EOF guard fires when a read returns 0
        // bytes (`n == 0`) while `offset < len` (file shrank mid-upload). This
        // is what prevents the infinite empty-`append_v2` loop (DBSYNC-11 M1).
        let (offset, n, len) = (16u64, 0usize, 24u64); // read 0 with 8 bytes still "expected"
        assert!(n == 0 && !is_final_chunk(offset, n, len));
        // At/after the expected end, a 0-byte read is a normal terminal finish,
        // not the premature-EOF path.
        assert!(is_final_chunk(24, 0, 24));
    }

    // `delete_remote_file_internal` performs a live HTTP call against the
    // Dropbox API and is manual-QA-only; this module covers the pure
    // `classify_delete_response` response-classification helper instead.

    #[test]
    fn classify_delete_response_success_is_deleted() {
        assert_eq!(classify_delete_response(true, ""), DeleteOutcome::Deleted);
    }

    #[test]
    fn classify_delete_response_not_found_variants_are_noop() {
        assert_eq!(
            classify_delete_response(
                false,
                r#"{"error_summary":"path_lookup/not_found/..","error":{".tag":"path_lookup"}}"#
            ),
            DeleteOutcome::AlreadyGone
        );
        assert_eq!(
            classify_delete_response(
                false,
                r#"{"error_summary":"path/not_found/..","error":{".tag":"path"}}"#
            ),
            DeleteOutcome::AlreadyGone
        );
    }

    /// The guard that stops an upload destroying another person's file.
    ///
    /// Every upload sends `mode: overwrite`, and the identical-content check is gated on a
    /// local index row — so a path we have never indexed skipped it entirely. Reached through
    /// the `to/conflict` recovery, which uploads to a destination that by construction has no
    /// local row.
    #[test]
    fn an_upload_over_unknown_remote_content_is_refused() {
        // The dangerous case: never seen it, Dropbox has something, and it is not ours.
        assert!(
            upload_would_clobber_unknown_content(false, Some("THEIRS"), Some("OURS")),
            "this is a collaborator's file and mode is overwrite"
        );

        // Unreadable locally is not a licence: not knowing is not agreement.
        assert!(
            upload_would_clobber_unknown_content(false, Some("THEIRS"), None),
            "an unreadable local file must not license overwriting unknown content"
        );

        // A local row means the path is ours; the ordinary identical-content check applies.
        assert!(
            !upload_would_clobber_unknown_content(true, Some("THEIRS"), Some("OURS")),
            "a tracked path is not unknown content, whatever the hashes say"
        );

        // Nothing on Dropbox: nothing to clobber.
        assert!(!upload_would_clobber_unknown_content(
            false,
            None,
            Some("OURS")
        ));

        // Same bytes: the upload is a no-op, not a clobber.
        assert!(!upload_would_clobber_unknown_content(
            false,
            Some("SAME"),
            Some("SAME")
        ));
    }

    /// `AlreadyGone` clears the remote row; `RevConflict` keeps it. Conflating them left a
    /// phantom row for a path Dropbox does not have, and nothing could ever remove it.
    #[test]
    fn the_two_delete_noop_outcomes_are_not_the_same_outcome() {
        assert_ne!(
            classify_delete_response(false, r#"{"error_summary":"path_lookup/not_found/.."}"#),
            classify_delete_response(false, STALE_REV_DELETE_BODY),
            "both drop the job, but they say opposite things about whether Dropbox has the \
             path — and only one of them licenses clearing the index row"
        );
    }

    /// Verbatim from a live `files/delete_v2` of 2026-12-15 (GitHub #243): a file changed on Dropbox,
    /// deleted with a `parent_rev` that was no longer its rev.
    const STALE_REV_DELETE_BODY: &str = r#"{"error":{".tag":"path_write","path_write":{".tag":"conflict","conflict":{".tag":"file"}}},"error_summary":"path_write/conflict/file/"}"#;

    /// Verbatim from a live `files/delete_v2` of 2026-12-15 (GitHub #243): a folder sent with a
    /// `parent_rev`. Reached when the path is a folder on Dropbox that the index still holds as a file.
    /// The folder stays on Dropbox.
    const FOLDER_PARENT_REV_DELETE_BODY: &str = r#"{"error":{".tag":"path_lookup","path_lookup":{".tag":"not_file"}},"error_summary":"path_lookup/not_file/"}"#;

    #[test]
    fn classify_delete_response_path_write_conflict_is_noop() {
        assert_eq!(
            classify_delete_response(false, STALE_REV_DELETE_BODY),
            DeleteOutcome::RevConflict
        );
    }

    /// `not_file` says the path is there: settling it as gone would clear the row of a folder Dropbox
    /// still has. Proof this test can fail: settling every `path_lookup/` 409 as gone.
    #[test]
    fn classify_delete_response_not_file_is_not_already_gone() {
        assert_ne!(
            classify_delete_response(false, FOLDER_PARENT_REV_DELETE_BODY),
            DeleteOutcome::AlreadyGone
        );
    }

    #[test]
    fn classify_delete_response_unrelated_error_is_error() {
        let no_write_permission = r#"{"error_summary":"path_write/no_write_permission/..","error":{".tag":"path_write","path_write":{".tag":"no_write_permission"}}}"#;
        assert_eq!(
            classify_delete_response(false, no_write_permission),
            DeleteOutcome::Error
        );

        let insufficient_space = r#"{"error_summary":"path_write/insufficient_space/..","error":{".tag":"path_write","path_write":{".tag":"insufficient_space"}}}"#;
        assert_eq!(
            classify_delete_response(false, insufficient_space),
            DeleteOutcome::Error
        );
    }

    #[test]
    fn classify_delete_response_empty_body_is_error() {
        assert_eq!(classify_delete_response(false, ""), DeleteOutcome::Error);
    }

    /// Verbatim from the live `files/delete_v2` calls of 2026-10-15 (jobs 90, 91, 445).
    const MALFORMED_PATH_DELETE_BODY: &str = r#"{"error":{".tag":"path_lookup","path_lookup":{".tag":"malformed_path","malformed_path":null}},"error_summary":"path_lookup/malformed_path/"}"#;

    #[test]
    fn classify_delete_response_malformed_path_is_already_gone() {
        assert_eq!(
            classify_delete_response(false, MALFORMED_PATH_DELETE_BODY),
            DeleteOutcome::AlreadyGone,
            "a name Dropbox rejects cannot exist there, so the delete is a no-op"
        );
    }

    #[test]
    fn classify_delete_response_malformed_path_match_is_anchored() {
        let transient = r#"{"error_summary":"too_many_write_operations/..","error":{".tag":"too_many_write_operations"}}"#;
        let write_denied_mentioning_it = r#"{"error_summary":"path_write/no_write_permission/..","user_message":"path_lookup/malformed_path"}"#;
        // The upload shape: a different error, not this endpoint's lookup failure.
        let upload_shape = r#"{"error":{".tag":"path","reason":{".tag":"malformed_path","malformed_path":null}},"error_summary":"path/malformed_path/"}"#;
        for body in [
            transient,
            "Internal Server Error",
            write_denied_mentioning_it,
            upload_shape,
        ] {
            assert_eq!(
                classify_delete_response(false, body),
                DeleteOutcome::Error,
                "must stay a real error: {body}"
            );
        }
    }

    /// The captured body, through the classifier and into the index: the remote row and its
    /// subtree go, and the job settles. A path with no row settles too, with no error.
    #[test]
    fn a_malformed_path_delete_settles_and_clears_the_remote_rows() {
        use super::apply_delete_outcome;

        let tmp = tempfile::tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state
            .db
            .upsert_remote_file("qa116_y.txt", "H", "rev", 0, None)
            .unwrap();
        state
            .db
            .upsert_remote_file("qa116_y.txt/child.txt", "H", "rev", 0, None)
            .unwrap();

        let outcome = classify_delete_response(false, MALFORMED_PATH_DELETE_BODY);
        assert!(apply_delete_outcome(&state, "qa116_y.txt", outcome).unwrap());
        assert!(state.db.get_remote_file("qa116_y.txt").unwrap().is_none());
        assert!(state
            .db
            .get_remote_file("qa116_y.txt/child.txt")
            .unwrap()
            .is_none());

        // No remote row at all: still settled, nothing to clear. A plain key, because a `\`
        // key trips `debug_assert_canonical_key` on Windows, where CI runs these tests.
        let outcome = classify_delete_response(false, MALFORMED_PATH_DELETE_BODY);
        assert!(apply_delete_outcome(&state, "qa116_none.txt", outcome).unwrap());
    }

    /// The real key shape on macOS, where `\` is an ordinary name character: the subtree clear
    /// compares with `=` and `substr`, which are binary. The neighbour differs only in case, so
    /// a `LIKE`-based clear (case-insensitive in SQLite) would take it too. Not built on
    /// Windows, where a `\` key trips `debug_assert_canonical_key`.
    #[cfg(not(windows))]
    #[test]
    fn a_malformed_path_delete_clears_only_its_own_backslash_key() {
        use super::apply_delete_outcome;

        let tmp = tempfile::tempdir().expect("tempdir");
        let state = build_state(tmp.path());
        state
            .db
            .upsert_remote_file(r"qa116\y.txt", "H", "rev", 0, None)
            .unwrap();
        state
            .db
            .upsert_remote_file(r"QA116\Y.TXT", "H", "rev", 0, None)
            .unwrap();

        let outcome = classify_delete_response(false, MALFORMED_PATH_DELETE_BODY);
        assert!(apply_delete_outcome(&state, r"qa116\y.txt", outcome).unwrap());
        assert!(state.db.get_remote_file(r"qa116\y.txt").unwrap().is_none());
        assert!(
            state.db.get_remote_file(r"QA116\Y.TXT").unwrap().is_some(),
            "a key differing only in case must survive"
        );
    }

    /// DBSYNC-99. The two failure bodies are verbatim from a live `files/move_v2` probe on
    /// 2026-09-11 — the endpoint is called nowhere else in this codebase, so a classifier
    /// written against invented bodies would have been a guess dressed as a decision.
    #[test]
    fn classify_move_reads_the_body_because_both_failures_are_409() {
        assert_eq!(classify_move_response(true, ""), MoveOutcome::Moved);

        // HTTP 409 — the source is gone.
        let source_gone = r#"{"error":{".tag":"from_lookup","from_lookup":{".tag":"not_found"}},"error_summary":"from_lookup/not_found/"}"#;
        assert_eq!(
            classify_move_response(false, source_gone),
            MoveOutcome::NotApplicable
        );

        // HTTP 409 — the destination is occupied. Same status, different meaning; a
        // classifier keyed on the status code could not tell these apart, which is the
        // lesson `classify_delete_response` already learned for `delete_v2`.
        let destination_taken = r#"{"error":{".tag":"to","to":{".tag":"conflict","conflict":{".tag":"file"}}},"error_summary":"to/conflict/file/"}"#;
        assert_eq!(
            classify_move_response(false, destination_taken),
            MoveOutcome::NotApplicable
        );

        // A real failure must stay a real failure, or a move job would be dropped for a
        // reason that retrying would have fixed.
        let rate_limited = r#"{"error_summary":"too_many_write_operations/"}"#;
        assert_eq!(
            classify_move_response(false, rate_limited),
            MoveOutcome::Error
        );
        assert_eq!(classify_move_response(false, ""), MoveOutcome::Error);
    }

    #[test]
    fn atomic_replace_overwrites_existing_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let temp = dir.path().join("file.tmp");
        let target = dir.path().join("file.txt");

        std::fs::write(&temp, b"new").expect("write temp");
        std::fs::write(&target, b"old").expect("write target");

        atomic_replace(&temp, &target).expect("atomic_replace");

        assert_eq!(std::fs::read(&target).expect("read target"), b"new");
        assert!(!temp.exists(), "temp file should no longer exist");
    }

    #[test]
    fn atomic_replace_creates_when_target_absent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let temp = dir.path().join("file.tmp");
        let target = dir.path().join("file.txt");

        std::fs::write(&temp, b"contents").expect("write temp");
        assert!(!target.exists());

        atomic_replace(&temp, &target).expect("atomic_replace");

        assert_eq!(std::fs::read(&target).expect("read target"), b"contents");
        assert!(!temp.exists(), "temp file should no longer exist");
    }

    #[test]
    fn emit_upload_progress_is_a_no_op_without_app_handle() {
        // `state::APP_HANDLE` is unset in this offline test binary (`setup()` never
        // runs), so this must not panic and must not attempt to emit anything.
        emit_upload_progress("x/y.txt", 10, 20);
    }

    #[test]
    fn emit_sync_conflict_is_a_no_op_without_app_handle() {
        // `state::APP_HANDLE` is unset in this offline test binary (`setup()` never
        // runs), so this must not panic and must not attempt to emit anything.
        emit_sync_conflict("a", "b", "c");
    }

    #[test]
    fn retry_transient_retries_transport_errors_then_succeeds() {
        // Only fails once (single ~2s backoff sleep) to keep the test fast while
        // still exercising the retry-then-succeed path.
        let calls = AtomicUsize::new(0);
        let result: AppResult<&str> = retry_transient("test", 4, || {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n < 2 {
                Err(AppError::Network(format!(
                    "upload_session/append_v2 request failed: simulated transport error {n}"
                )))
            } else {
                Ok("done")
            }
        });

        assert!(matches!(result, Ok("done")));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn retry_transient_does_not_retry_status_errors() {
        let calls = AtomicUsize::new(0);
        let result: AppResult<()> = retry_transient("test", 4, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(AppError::Dropbox {
                status: 400,
                message: "upload_session/append_v2: Bad Request; body: {}".to_string(),
            })
        });

        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn retry_transient_gives_up_after_max_attempts() {
        // max_attempts=2 keeps this to a single ~2s backoff sleep before giving up.
        let calls = AtomicUsize::new(0);
        let result: AppResult<()> = retry_transient("test", 2, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(AppError::Network(
                "upload_session/append_v2 request failed: still broken".to_string(),
            ))
        });

        assert!(matches!(result, Err(AppError::Network(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn retry_transient_retries_rate_limit_status_errors() {
        // A 429 (rate limit) must be retried with backoff, unlike a plain 4xx.
        let calls = AtomicUsize::new(0);
        let result: AppResult<&str> = retry_transient("test", 2, || {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n < 2 {
                Err(AppError::Dropbox {
                    status: 429,
                    message: "upload_session/append_v2: Too Many Requests; body: {}".to_string(),
                })
            } else {
                Ok("done")
            }
        });

        assert!(matches!(result, Ok("done")));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn retry_transient_does_not_retry_plain_400() {
        let calls = AtomicUsize::new(0);
        let result: AppResult<()> = retry_transient("test", 4, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(AppError::Dropbox {
                status: 400,
                message: "upload_session/append_v2: Bad Request; body: {}".to_string(),
            })
        });

        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn download_would_conflict_false_when_target_absent() {
        assert!(!download_would_conflict(false, "on-disk-hash", None));
        assert!(!download_would_conflict(
            false,
            "on-disk-hash",
            Some("baseline-hash")
        ));
    }

    #[test]
    fn download_would_conflict_false_when_baseline_none() {
        assert!(!download_would_conflict(true, "on-disk-hash", None));
    }

    /// DBSYNC-56, and the assertion is deliberately the opposite of what a first version of
    /// this change shipped. That version returned `false` here, reasoning that the marker
    /// is "the same epistemic state as `None`". It is not.
    ///
    /// `None` means there is no row at all — nothing was ever recorded, so nothing proves a
    /// local modification. The marker means a row that WAS advanced for a real local edit
    /// whose upload was cancelled: these bytes may be content Dropbox has never received.
    /// Returning `false` let an incoming download overwrite exactly that content, with no
    /// conflicted copy and nothing logged — the same silent loss this ticket exists to fix,
    /// re-created by its own fix.
    #[test]
    fn download_would_conflict_true_when_baseline_is_the_rescan_marker() {
        assert!(download_would_conflict(
            true,
            "on-disk-hash",
            Some(crate::storage::db::Db::HASH_NEEDS_RESCAN)
        ));
    }

    /// The composed guard, which is what the call site actually asks (DBSYNC-56). Review
    /// caught that the previous version of this change tested only the helper: two separate
    /// mutations to the composition — forcing it off, and inverting it — both left the suite
    /// green. The most safety-critical line in the change had no coverage at all.
    #[test]
    fn download_would_destroy_local_protects_a_marked_row_from_different_remote_content() {
        const MARKER: &str = crate::storage::db::Db::HASH_NEEDS_RESCAN;
        // The DBSYNC-56 case: unuploaded local bytes, remote holds something else.
        assert!(download_would_destroy_local(
            Some("H3"),
            "on-disk",
            Some(MARKER)
        ));
    }

    #[test]
    fn download_would_destroy_local_allows_an_overwrite_with_identical_bytes() {
        const MARKER: &str = crate::storage::db::Db::HASH_NEEDS_RESCAN;
        // Remote already holds exactly what is on disk: nothing can be destroyed, so this
        // must NOT take the conflict path even with the marker set. Without it, the marker
        // would copy content that matches the remote exactly.
        assert!(!download_would_destroy_local(
            Some("same"),
            "same",
            Some(MARKER)
        ));
        // Same reasoning with an ordinary diverged baseline.
        assert!(!download_would_destroy_local(
            Some("same"),
            "same",
            Some("old-baseline")
        ));
    }

    #[test]
    fn download_would_destroy_local_falls_back_to_the_baseline_when_the_remote_is_unknown() {
        // No remote row (hydration / manual download call sites): the identical-bytes
        // shortcut cannot apply, so the baseline decides exactly as before.
        assert!(download_would_destroy_local(None, "on-disk", Some("old")));
        assert!(!download_would_destroy_local(
            None,
            "on-disk",
            Some("on-disk")
        ));
        assert!(!download_would_destroy_local(None, "on-disk", None));
    }

    #[test]
    fn download_would_conflict_false_when_hash_matches_baseline() {
        assert!(!download_would_conflict(
            true,
            "same-hash",
            Some("same-hash")
        ));
    }

    #[test]
    fn download_would_conflict_true_when_hash_diverges() {
        assert!(download_would_conflict(
            true,
            "local-hash",
            Some("baseline-hash")
        ));
    }

    #[test]
    fn conflict_copy_dedup_matches_by_content_not_existence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("report.txt");
        std::fs::write(&target, b"local edit").expect("write target");
        let (on_disk_hash, _s, _m) = hash_file(&target).expect("hash target");

        // No conflicted-copy sibling yet.
        assert!(!conflict_copy_with_content_exists(&target, &on_disk_hash).unwrap());

        // A sibling with DIFFERENT content does not count as a dedup match.
        std::fs::write(
            dir.path()
                .join("report (conflicted copy 20260101000000).txt"),
            b"some other content",
        )
        .expect("write other copy");
        assert!(!conflict_copy_with_content_exists(&target, &on_disk_hash).unwrap());

        // A sibling holding the SAME content as the target dedupes (retry case).
        std::fs::write(
            dir.path()
                .join("report (conflicted copy 20260101000005).txt"),
            b"local edit",
        )
        .expect("write matching copy");
        assert!(conflict_copy_with_content_exists(&target, &on_disk_hash).unwrap());
    }

    #[test]
    fn is_session_invalid_error_detects_known_markers() {
        assert!(AppError::Dropbox {
            status: 409,
            message: "upload_session/append_v2: {\"error\": {\".tag\": \"lookup_failed\"}}"
                .to_string()
        }
        .is_session_invalid());
        assert!(AppError::Dropbox {
            status: 409,
            message: "upload_session/finish: {\"error_summary\": \"incorrect_offset\"}".to_string()
        }
        .is_session_invalid());
        assert!(AppError::Dropbox {
            status: 409,
            message: "upload_session/finish: {\"error_summary\": \"not_closed\"}".to_string()
        }
        .is_session_invalid());
        assert!(!AppError::Network(
            "upload_session/append_v2 request failed: connection reset".to_string()
        )
        .is_session_invalid());
        assert!(!AppError::Dropbox {
            status: 400,
            message: "upload_session/append_v2: Bad Request; body: {}".to_string()
        }
        .is_session_invalid());
        // A bare 409 that is actually write-lock contention (not a dead session)
        // must NOT be treated as session-invalid.
        assert!(!AppError::Dropbox {
            status: 409,
            message:
                "upload_session/finish: {\"error_summary\": \"too_many_write_operations/...\"}"
                    .to_string()
        }
        .is_session_invalid());
    }

    // ---------------------------------------------------------------------------
    // DBSYNC-102 #180 — execution-time verification before a deferred `local_delete`
    // runs. Every test below drives `verify_and_delete_local_file_core` directly with
    // a fake `lookup` closure; none may reach `fetch_remote_file_metadata`'s
    // production call path, `get_access_token`, or any live network/keychain.
    // ---------------------------------------------------------------------------

    /// Builds a `local_delete` job already `running` for `rel` — the exact state
    /// `process_sync_queue_internal` hands the job in, since `pick_next_due_job` flips
    /// a picked row to `running` before dispatch even starts. Goes through the real
    /// `enqueue_job` / `defer_delta_local_delete` / `pick_next_due_job` pipeline
    /// instead of a hand-written row, so the job id/status/`delta_deferred` all come
    /// from production code, not from an assumption about their shape.
    fn running_deferred_job(state: &crate::state::AppState, rel: &str) -> i64 {
        state
            .db
            .enqueue_job("local_delete", Some(rel), Some(rel))
            .expect("enqueue");
        let past = (chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339();
        assert!(
            state.db.defer_delta_local_delete(rel, &past).unwrap(),
            "defer must match the just-enqueued row"
        );
        let job = state
            .db
            .pick_next_due_job()
            .unwrap()
            .expect("the deferred job must now be due");
        assert_eq!(job.target_path.as_deref(), Some(rel));
        assert!(job.delta_deferred, "precondition: must be a deferred job");
        // `pick_next_due_job`'s returned row carries the PRE-pick status by design (see
        // its own doc) — it already flipped the DB row to `running` as a side effect,
        // which is what matters here. Confirm that against a fresh read instead of the
        // stale field on `job`.
        let persisted_status = state
            .db
            .list_recent_jobs(10)
            .unwrap()
            .into_iter()
            .find(|j| j.id == job.id)
            .expect("row")
            .status;
        assert_eq!(
            persisted_status, "running",
            "precondition: pick_next_due_job must already have flipped the row"
        );
        job.id
    }

    fn fake_meta(id: Option<&str>) -> RemoteFileMeta {
        RemoteFileMeta {
            content_hash: "H".to_string(),
            rev: "rev2".to_string(),
            modified_ts: 0,
            id: id.map(str::to_string),
        }
    }

    /// Seeds both index rows and a real file on disk for `rel`, so a test can assert
    /// on the filesystem itself, not only on the DB rows.
    /// DBSYNC-102 (review F1): the local-index/remote-index hash MUST be the real
    /// on-disk hash of the seeded content, not an opaque placeholder — the
    /// execution-time verification core now re-hashes the file for real before a
    /// genuinely-gone delete is allowed to proceed (`file_unchanged_since_delta_check`),
    /// so a fixture whose recorded hash does not match its own bytes would make
    /// every "genuinely gone, unchanged" test look diverged instead.
    fn seed_hydrated_file(
        state: &crate::state::AppState,
        rel: &str,
        stored_id: Option<&str>,
    ) -> std::path::PathBuf {
        let folder = state.db.get_sync_folder().unwrap().unwrap();
        let path = std::path::Path::new(&folder).join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"hello").unwrap();
        let (hash, size, mtime) = hash_file(&path).unwrap();
        state
            .db
            .upsert_remote_file(rel, &hash, "rev1", 0, stored_id)
            .unwrap();
        state.db.upsert_local_file(rel, &hash, size, mtime).unwrap();
        path
    }

    /// **Exists, same id → kept.** Both index rows and the file on disk survive; the
    /// job's row is gone entirely rather than left `done` (see the core's doc for why:
    /// the activity flyout renders every `done` `local_delete` as a completed
    /// deletion).
    #[test]
    fn verify_before_delete_exists_same_id_keeps_everything_and_drops_the_job_row() {
        let tmp = tempfile::tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/child.txt";
        let path = seed_hydrated_file(&state, rel, Some("id:CHILD"));
        let job_id = running_deferred_job(&state, rel);

        let outcome = verify_and_delete_local_file_core(&state, job_id, rel, |_| {
            Ok(Some(fake_meta(Some("id:CHILD"))))
        })
        .expect("lookup succeeded");

        assert_eq!(outcome, DeferredDeleteOutcome::Cancelled);
        assert!(
            path.exists(),
            "the file must survive — Dropbox still has it"
        );
        assert!(
            state.db.get_local_file(rel).unwrap().is_some(),
            "the local index row must survive"
        );
        assert!(
            state.db.get_remote_file(rel).unwrap().is_some(),
            "the remote index row must survive"
        );
        assert!(
            state
                .db
                .list_recent_jobs(10)
                .unwrap()
                .into_iter()
                .all(|j| j.id != job_id),
            "the kept job's row must be gone entirely, never left as a completed delete"
        );
    }

    /// **Exists, a DIFFERENT id → kept, same as above.** D2's wording only names
    /// same-id/hash and genuinely-gone; this slice treats EVERY `Ok(Some(_))` as
    /// "do not delete" — see the core's doc comment for why a narrower reading would
    /// reopen the exact failure mode this ticket exists to close.
    #[test]
    fn verify_before_delete_exists_different_id_also_keeps_everything() {
        let tmp = tempfile::tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/mismatch.txt";
        let path = seed_hydrated_file(&state, rel, Some("id:OLD"));
        let job_id = running_deferred_job(&state, rel);

        let outcome = verify_and_delete_local_file_core(&state, job_id, rel, |_| {
            Ok(Some(fake_meta(Some("id:SOMETHING-ELSE"))))
        })
        .expect("lookup succeeded");

        assert_eq!(
            outcome,
            DeferredDeleteOutcome::Cancelled,
            "a differing identity must still cancel, not fall through to deleting"
        );
        assert!(path.exists(), "the file must survive");
        assert!(state.db.get_local_file(rel).unwrap().is_some());
        assert!(state.db.get_remote_file(rel).unwrap().is_some());
        assert!(
            state
                .db
                .list_recent_jobs(10)
                .unwrap()
                .into_iter()
                .all(|j| j.id != job_id),
            "the job row must be gone, never left as a completed delete"
        );
    }

    /// **DBSYNC-102 (review F3), the execution-time half**: a kept delete (the
    /// path still exists on Dropbox) does not prove the on-disk copy matches it —
    /// the local index can already hold an edit's hash (written by a scan that ran
    /// during the grace window) while the remote index still holds the pre-edit
    /// one. Before F3, nothing else would ever enqueue the upload that reconciles
    /// that edit.
    #[test]
    fn verify_before_delete_exists_but_diverged_enqueues_an_upload_for_the_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/diverged.txt";
        let path = seed_hydrated_file(&state, rel, Some("id:DOC"));
        // Simulate a scan that already recorded an edit's hash in the local index
        // while the remote index still holds the pre-edit hash.
        state
            .db
            .upsert_local_file(rel, "EDITED_HASH", 99, 0)
            .unwrap();
        let job_id = running_deferred_job(&state, rel);

        // (review P2): `meta` must describe the SAME remote content already stored
        // — same id, same content_hash — or the upload gate below would (correctly)
        // refuse to enqueue; see the separate "remote changed" tests for that case.
        let stored = state.db.get_remote_file(rel).unwrap().unwrap();
        let outcome = verify_and_delete_local_file_core(&state, job_id, rel, |_| {
            Ok(Some(RemoteFileMeta {
                content_hash: stored.content_hash.clone(),
                rev: "rev2".to_string(),
                modified_ts: 0,
                id: Some("id:DOC".to_string()),
            }))
        })
        .expect("lookup succeeded");

        assert_eq!(outcome, DeferredDeleteOutcome::Cancelled);
        assert!(path.exists());
        let upload = state
            .db
            .list_recent_jobs(10)
            .unwrap()
            .into_iter()
            .find(|j| j.job_type == "upload" && j.target_path.as_deref() == Some(rel));
        assert!(
            upload.is_some(),
            "F3 DEMONSTRATED-BY-REGRESSION: a cancel must enqueue an upload for a \
             diverged local copy, or the edit is never reconciled"
        );
    }

    /// **DBSYNC-102 (review P2)**: the SAME id re-appears, but a collaborator's
    /// edit changed its content (a different `content_hash`) while the delete was
    /// deferred. `F3`'s original guard compared local only against the STORED
    /// remote hash and would enqueue an overwriting `upload` against content this
    /// client never saw. The upload must not be enqueued; the collaborator's edit
    /// is left for the sweep's download path to reconcile instead.
    #[test]
    fn verify_before_delete_same_id_but_remote_content_changed_does_not_overwrite_a_collaborators_edit(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/collab.txt";
        let path = seed_hydrated_file(&state, rel, Some("id:DOC"));
        // A local edit made during the grace window, routed to the local index
        // directly (mirrors a scan having already run).
        state
            .db
            .upsert_local_file(rel, "EDITED_HASH", 99, 0)
            .unwrap();
        let job_id = running_deferred_job(&state, rel);

        // Same id, but a DIFFERENT content_hash: a collaborator edited the file on
        // Dropbox during the grace window.
        let outcome = verify_and_delete_local_file_core(&state, job_id, rel, |_| {
            Ok(Some(RemoteFileMeta {
                content_hash: "COLLABORATOR_EDIT_HASH".to_string(),
                rev: "rev2".to_string(),
                modified_ts: 0,
                id: Some("id:DOC".to_string()),
            }))
        })
        .expect("lookup succeeded");

        assert_eq!(outcome, DeferredDeleteOutcome::Cancelled);
        assert!(path.exists(), "the local edit must survive");
        assert!(
            state
                .db
                .list_recent_jobs(10)
                .unwrap()
                .into_iter()
                .all(|j| j.job_type != "upload"),
            "P2 DEMONSTRATED-BY-REGRESSION: a changed remote must not produce an \
             upload that would overwrite a collaborator's edit this client never saw"
        );
    }

    /// **DBSYNC-102 (review P2)**: a DIFFERENT id re-appears at `rel` (another
    /// person's file replaced it at the same path) while the local copy also
    /// diverged. The upload must not be enqueued against an entirely different
    /// remote file.
    #[test]
    fn verify_before_delete_different_id_with_diverged_local_does_not_overwrite_a_different_file() {
        let tmp = tempfile::tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/replaced.txt";
        let path = seed_hydrated_file(&state, rel, Some("id:OLD"));
        state
            .db
            .upsert_local_file(rel, "EDITED_HASH", 99, 0)
            .unwrap();
        let job_id = running_deferred_job(&state, rel);

        let outcome = verify_and_delete_local_file_core(&state, job_id, rel, |_| {
            Ok(Some(fake_meta(Some("id:SOMETHING-ELSE"))))
        })
        .expect("lookup succeeded");

        assert_eq!(outcome, DeferredDeleteOutcome::Cancelled);
        assert!(path.exists(), "the local edit must survive");
        assert!(
            state
                .db
                .list_recent_jobs(10)
                .unwrap()
                .into_iter()
                .all(|j| j.job_type != "upload"),
            "P2 DEMONSTRATED-BY-REGRESSION: a different remote identity must not \
             produce an upload that would overwrite a different file"
        );
    }

    /// **Genuinely gone → deleted exactly as an ordinary `local_delete` would.**
    #[test]
    fn verify_before_delete_genuinely_gone_deletes_exactly_as_today() {
        let tmp = tempfile::tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/gone.txt";
        let path = seed_hydrated_file(&state, rel, Some("id:GONE"));
        let job_id = running_deferred_job(&state, rel);

        let outcome = verify_and_delete_local_file_core(&state, job_id, rel, |_| Ok(None))
            .expect("lookup succeeded");

        assert_eq!(outcome, DeferredDeleteOutcome::Deleted);
        assert!(!path.exists(), "the file must actually be removed");
        assert!(
            state.db.get_local_file(rel).unwrap().is_none(),
            "the local index row must be cleared"
        );
        assert!(
            state.db.get_remote_file(rel).unwrap().is_none(),
            "the remote index row must be cleared"
        );
    }

    /// **Lookup error → nothing deleted, and the error is propagated unchanged.**
    /// `process_sync_queue_internal`'s ordinary `apply_job_failure` path (exercised
    /// directly in `sync_pipeline.rs`'s own test for this slice, since that function
    /// is private to that module) then reschedules through the existing
    /// retry/backoff, with `delta_deferred` untouched by the reschedule.
    #[test]
    fn verify_before_delete_lookup_error_deletes_nothing_and_propagates() {
        let tmp = tempfile::tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/flaky.txt";
        let path = seed_hydrated_file(&state, rel, Some("id:FLAKY"));
        let job_id = running_deferred_job(&state, rel);

        let result = verify_and_delete_local_file_core(&state, job_id, rel, |_| {
            Err(AppError::Network(
                "get_metadata request failed: connection reset".to_string(),
            ))
        });

        assert!(
            result.is_err(),
            "the lookup error must propagate, not be swallowed"
        );
        assert!(
            path.exists(),
            "nothing on disk may be touched on a failed verification"
        );
        assert!(
            state.db.get_local_file(rel).unwrap().is_some(),
            "the local index row must survive a failed verification"
        );
        assert!(
            state.db.get_remote_file(rel).unwrap().is_some(),
            "the remote index row must survive a failed verification"
        );
        // The core itself makes no DB write for the job row on this path — the row
        // is exactly as `running_deferred_job` left it, for the caller's ordinary
        // failure handling to act on.
        let job = state
            .db
            .list_recent_jobs(10)
            .unwrap()
            .into_iter()
            .find(|j| j.id == job_id)
            .expect("the job row must still exist");
        assert_eq!(job.status, "running");
        assert!(job.delta_deferred);
    }

    /// **An ordinary, undeferred `local_delete` never calls the lookup at all.** This
    /// pins the core function's OWN unconditional behaviour (it always calls `lookup`
    /// — there is no branch inside it that skips the call), so the guarantee that an
    /// ordinary `local_delete` never reaches verification has to come from the
    /// DISPATCH, not from this function. See `sync_pipeline::dispatch_local_delete`'s
    /// own tests for that half of the proof — this module cannot see
    /// `job.delta_deferred` at all, by design: that decision belongs entirely to the
    /// caller, which is exactly what makes it testable in isolation there.
    #[test]
    fn verify_before_delete_core_always_calls_its_injected_lookup() {
        let tmp = tempfile::tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/always.txt";
        seed_hydrated_file(&state, rel, Some("id:ALWAYS"));
        let job_id = running_deferred_job(&state, rel);

        let mut called = false;
        let _ = verify_and_delete_local_file_core(&state, job_id, rel, |_| {
            called = true;
            Ok(None)
        });
        assert!(
            called,
            "the core itself has no conditional path around the lookup — routing \
             around it is the dispatch's job, tested separately"
        );
    }

    // ---------------------------------------------------------------------------
    // DBSYNC-102 (review F7): pin the core's own `outcome = "..."` log field for
    // each of its three terminal outcomes, not just the behaviour. A `captured_*`
    // helper, mirroring `remote_index.rs`'s own (private to that module's tests).
    // ---------------------------------------------------------------------------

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

    /// DBSYNC-122: a delete 409 is logged by its `error_summary`, so the shapes Dropbox really sends show
    /// up, and never by its path. Proof this test can fail: logging the body instead names the file;
    /// dropping the summary field loses the shape.
    #[test]
    fn a_delete_refusal_is_logged_by_its_summary_and_never_by_its_path() {
        let body = r#"delete for /Private/secret.txt: {"error": {".tag": "too_many_write_operations"}, "error_summary": "too_many_write_operations/"}"#;

        let log = captured_tracing_output(|| crate::error::log_delete_refusal("sync folder", body));

        assert!(log.contains("delete refused by Dropbox (409)"), "{log}");
        assert!(
            log.contains("summary=\"too_many_write_operations/\""),
            "{log}"
        );
        assert!(log.contains("source=\"sync folder\""), "{log}");
        assert!(
            !log.contains("secret"),
            "the path stays out of the log: {log}"
        );
    }

    /// DBSYNC-122: what the sync folder settles as gone is not logged as a refusal; any other 409 is.
    /// Bodies as `delete_remote_file_internal` classifies them.
    ///
    /// Proof this test can fail: logging every 409, or no 409.
    #[test]
    fn only_a_delete_the_sync_folder_does_not_settle_is_a_refusal() {
        let refusal = |body: &str| is_delete_refusal(409, &classify_delete_response(false, body));
        assert!(!refusal(r#"{"error_summary":"path_lookup/not_found/"}"#));
        assert!(!refusal(
            r#"{"error_summary":"path_lookup/malformed_path/"}"#
        ));
        assert!(refusal(STALE_REV_DELETE_BODY));
        assert!(refusal(FOLDER_PARENT_REV_DELETE_BODY));
        assert!(refusal(r#"{"error_summary":"too_many_write_operations/"}"#));
        assert!(!is_delete_refusal(
            500,
            &classify_delete_response(false, r#"{"error_summary":"too_many_write_operations/"}"#)
        ));
    }

    #[test]
    fn verify_before_delete_logs_outcome_deleted_for_a_genuinely_gone_file() {
        let tmp = tempfile::tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/gone2.txt";
        seed_hydrated_file(&state, rel, Some("id:GONE2"));
        let job_id = running_deferred_job(&state, rel);

        let log = captured_tracing_output(|| {
            verify_and_delete_local_file_core(&state, job_id, rel, |_| Ok(None)).unwrap();
        });
        let line = log
            .lines()
            .find(|l| l.contains("verified at execution time"))
            .unwrap_or_else(|| panic!("no verification line in: {log}"));
        assert!(
            line.contains("outcome=\"deleted\"") || line.contains("outcome=deleted"),
            "must log outcome=deleted; got: {line}"
        );
    }

    #[test]
    fn verify_before_delete_logs_outcome_rescheduled_on_a_lookup_error() {
        let tmp = tempfile::tempdir().unwrap();
        let state = build_state(tmp.path());
        let rel = "shared/flaky2.txt";
        seed_hydrated_file(&state, rel, Some("id:FLAKY2"));
        let job_id = running_deferred_job(&state, rel);

        let log = captured_tracing_output(|| {
            let _ = verify_and_delete_local_file_core(&state, job_id, rel, |_| {
                Err(AppError::Network("offline".into()))
            });
        });
        let line = log
            .lines()
            .find(|l| l.contains("verification failed"))
            .unwrap_or_else(|| panic!("no verification-failed line in: {log}"));
        assert!(
            line.contains("outcome=\"rescheduled\"") || line.contains("outcome=rescheduled"),
            "must log outcome=rescheduled; got: {line}"
        );
    }
}
