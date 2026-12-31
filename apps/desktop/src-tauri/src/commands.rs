use std::fs;
use std::sync::atomic::Ordering;
use std::time::Duration as StdDuration;

use chrono::Utc;
use tauri::{AppHandle, Manager};

use crate::auth::oauth::start_oauth;
use crate::auth::oauth_complete::complete_oauth_internal;
use crate::auth_session::{
    current_tray_status_label, has_stored_credentials, revoke_dropbox_token_best_effort,
    update_tray_tooltip, verify_dropbox_token_internal,
};
use crate::cloudsc_ops::{
    hydrate_cloudsc_placeholder_internal,
    index_materialized_folders_as_cloudsc_placeholders_internal,
};
use crate::dropbox_transfer::{download_remote_file_internal, hydrate_remote_folder_internal};
use crate::error::AppResult;
use crate::models::*;
use crate::oauth_listener::{start_oauth_callback_listener, stop_oauth_listener};
use crate::path_util::{parse_ignore_globs_csv, set_user_ignore_globs};
use crate::state::AppState;
use crate::sync::engine::SyncStatus;
use crate::sync_pipeline::{
    mass_delete_pause_active, process_sync_queue_internal, refresh_queue_depth_internal,
    run_sync_tick_internal, scan_local_changes_internal,
};

#[tauri::command]
pub fn get_selective_sync_filters(
    state: tauri::State<AppState>,
) -> Result<SelectiveSyncFilters, String> {
    let include_csv = state.db.get_include_prefixes_csv()?.unwrap_or_default();
    let exclude_csv = state.db.get_exclude_prefixes_csv()?.unwrap_or_default();
    Ok(SelectiveSyncFilters {
        include_csv,
        exclude_csv,
    })
}

#[tauri::command]
pub fn set_selective_sync_filters(
    state: tauri::State<AppState>,
    include_csv: String,
    exclude_csv: String,
) -> Result<(), String> {
    state.db.set_include_prefixes_csv(&include_csv)?;
    state.db.set_exclude_prefixes_csv(&exclude_csv)?;
    // DBSYNC-95: the File Provider domain hides what selective sync excludes, so the stored flag is
    // re-evaluated now, in one transaction, without a snapshot. A no-op with the switch off. A failure
    // is logged, not returned: the filters themselves are saved, and the flags catch up at the next
    // Save or snapshot.
    #[cfg(target_os = "macos")]
    match state.db.project_reapply_filter() {
        Ok(commit) if commit.rows > 0 => crate::file_provider::signal_working_set(),
        Ok(_) => {}
        Err(e) => {
            tracing::error!(error = %e, "File Provider: could not reapply the selective sync filter")
        }
    }
    // DBSYNC-114: apply the change now instead of at the next scheduled tick. Only with a
    // sync folder (there is nothing to apply without one), through the same single-flight
    // gate as the manual sync, so it never races a cycle in flight; if one IS running, the
    // pass reaches the local half of the next cycle. The outcome is not an error of Save.
    if state.db.get_sync_folder()?.is_some() {
        let _ = request_sync_cycle(state.inner());
    }
    Ok(())
}

/// Starts one full sync cycle on a worker thread unless one is already running. The single
/// place that owns the `sync_running` compare-exchange for a user-requested cycle, shared by
/// `trigger_sync_tick` and Save (`set_selective_sync_filters`).
pub(crate) fn request_sync_cycle(state: &AppState) -> TriggerSyncResponse {
    // DBSYNC-98: macOS has no cycle to run; taking the gate for nothing would only make the longpoll
    // wait for it.
    if !crate::platform::sidecar_pipeline() {
        return TriggerSyncResponse {
            accepted: false,
            reason: TriggerSyncReason::NothingToSync,
        };
    }
    if state
        .sync_running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return TriggerSyncResponse {
            accepted: false,
            reason: TriggerSyncReason::AlreadyRunning,
        };
    }

    // Reflect the sync start in the tray tooltip immediately (DBSYNC-48).
    crate::auth_session::refresh_tray_tooltip(state);
    let app_state = state.clone();
    std::thread::spawn(move || {
        crate::sync_pipeline::full_sync_cycle(&app_state);
        app_state.sync_running.store(false, Ordering::Release);
        crate::auth_session::refresh_tray_tooltip(&app_state);
    });

    TriggerSyncResponse {
        accepted: true,
        reason: TriggerSyncReason::Started,
    }
}

#[tauri::command]
pub fn get_ignore_globs(state: tauri::State<AppState>) -> Result<IgnoreGlobs, String> {
    let csv = state.db.get_ignore_globs_csv()?.unwrap_or_default();
    Ok(IgnoreGlobs { csv })
}

#[tauri::command]
pub fn set_ignore_globs(state: tauri::State<AppState>, csv: String) -> Result<(), String> {
    state.db.set_ignore_globs_csv(&csv)?;
    set_user_ignore_globs(parse_ignore_globs_csv(Some(csv)));
    Ok(())
}

#[tauri::command]
pub fn start_oauth_flow(
    app: AppHandle,
    state: tauri::State<AppState>,
) -> Result<OauthStartResponse, String> {
    let (auth_url, oauth_state, verifier) = start_oauth()?;
    {
        let mut engine = state
            .sync_engine
            .lock()
            .map_err(|_| "sync engine lock poisoned".to_string())?;
        engine.set_oauth_context(oauth_state.clone(), verifier);
    }
    start_oauth_callback_listener(app, state.inner().clone(), state.oauth_listener.clone())?;

    Ok(OauthStartResponse {
        auth_url,
        state: oauth_state,
    })
}

#[tauri::command]
pub async fn complete_oauth_flow(
    app_state: tauri::State<'_, AppState>,
    code: String,
    state: String,
) -> Result<(), String> {
    complete_oauth_internal(app_state.inner(), code, state)
        .await
        .map_err(String::from)
}

#[tauri::command]
pub fn cancel_oauth_flow(state: tauri::State<AppState>) -> Result<(), String> {
    stop_oauth_listener(&state.oauth_listener)?;
    let mut engine = state
        .sync_engine
        .lock()
        .map_err(|_| "sync engine lock poisoned".to_string())?;
    engine.clear_oauth_pending();
    Ok(())
}

#[tauri::command]
pub fn set_sync_folder(state: tauri::State<AppState>, folder: String) -> Result<(), String> {
    // DBSYNC-98: macOS keeps no sync folder, and a stored one would be read by nothing but older code.
    if !crate::platform::sidecar_pipeline() {
        return Err(crate::platform::NO_SIDECARS.to_string());
    }
    fs::create_dir_all(&folder).map_err(|e| format!("failed to create sync folder: {e}"))?;
    let prev = state.db.get_sync_folder()?.unwrap_or_default();
    state.db.set_sync_folder(&folder)?;
    if prev != folder {
        state.db.reset_sync_state()?;
        // DBSYNC-95: the reset emptied the projection and expired its anchors; tell the system.
        #[cfg(target_os = "macos")]
        crate::file_provider::signal_if_active(&state.db);
    }
    {
        let mut engine = state
            .sync_engine
            .lock()
            .map_err(|_| "sync engine lock poisoned".to_string())?;
        engine.set_tracked_path(folder);
    }
    // Re-arm the filesystem watcher for the (possibly new) sync folder
    // (DBSYNC-29); arm_watcher drops any previous watcher so the old root is no
    // longer watched. Best-effort — the periodic fallback still runs.
    if let Err(e) = crate::fs_watcher::arm_watcher(state.inner()) {
        tracing::warn!(error = %e, "failed to re-arm filesystem watcher after folder change");
    }
    Ok(())
}

/// Onboarding's *Start* on macOS (DBSYNC-98): puts Dropbox in Finder, after the user was told the files
/// download again, and answers the folder macOS shows them in. Not on other platforms.
#[tauri::command]
pub async fn start_file_provider(app: AppHandle) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        let state = app.state::<AppState>().inner().clone();
        tauri::async_runtime::spawn_blocking(move || {
            objc2::rc::autoreleasepool(|_| crate::file_provider::enable(&state))
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Err("File Provider is macOS only".to_string())
    }
}

#[tauri::command]
pub fn pick_sync_folder_dialog() -> Result<Option<String>, String> {
    let picked = rfd::FileDialog::new().pick_folder();
    Ok(picked.map(|p| p.to_string_lossy().to_string()))
}

/// Asks the user to confirm an action, in a native dialog: true for OK.
///
/// `window.confirm` cannot ask on macOS. wry (0.54) implements none of the webview's JavaScript panels,
/// so it answers false at once without showing anything, and every confirmation the UI asked for was
/// declined in silence: measured live, "Confirm & resume" never reached the host.
#[tauri::command]
pub fn confirm_dialog(title: String, message: String) -> bool {
    // DBSYNC-127: one click on "Confirm & resume" showed this dialog twice. Logged on open and on return,
    // with the thread, so the log tells two calls from one call that showed two windows.
    let thread = std::thread::current();
    let thread = thread.name().unwrap_or("unnamed");
    tracing::info!(title = %title, thread, "confirm dialog: shown");
    let answer = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Warning)
        .set_title(&title)
        .set_description(&message)
        .set_buttons(rfd::MessageButtons::OkCancel)
        .show();
    let ok = matches!(answer, rfd::MessageDialogResult::Ok);
    tracing::info!(title = %title, thread, ok, "confirm dialog: answered");
    ok
}

/// Disconnects Dropbox and returns the app to a pre-onboarding state (DBSYNC-36). The steps are
/// [`disconnect_with`]; this passes the real session and Finder steps.
#[tauri::command]
pub fn disconnect_dropbox(state: tauri::State<AppState>) -> Result<(), String> {
    let state = state.inner();
    disconnect_with(state, forget_session, || {
        // DBSYNC-98: leaving the account removes the domain; onboarding's *Start* adds it again.
        #[cfg(target_os = "macos")]
        crate::file_provider::disable(state.db.clone()).map_err(|e| {
            format!("Dropbox could not be removed from Finder, so you are still signed in: {e}")
        })?;
        Ok(())
    })
}

/// Sign-out in the order that leaves a state the user can retry from (DBSYNC-128).
///
/// The local steps that can fail run while the user is still signed in, and the session is dropped
/// only after them:
///
/// 1. `reset_sync_state`, one transaction. If it fails it rolls back: nothing changed, the user is
///    still signed in and Dropbox is still in Finder. A reset that keeps failing (a full disk, a
///    broken database) therefore blocks sign-out, revoke included, until it succeeds: the price of
///    never leaving Dropbox in Finder with no session.
/// 2. `leave_finder` (macOS: [`crate::file_provider::disable`]). It fails only when the breadcrumb
///    cannot be deleted, and the breadcrumb is what keeps the domain. The index is already reset,
///    but the user is still signed in with Dropbox in Finder, and the projection reseeds.
/// 3. `forget_session`: revoke, then the in-memory cache, then the keychain. Revoke comes first
///    because it needs a still-valid token.
/// 4. The sync folder and the engine's tracked path. By now the breadcrumb is gone, so if these
///    fail the next launch still removes the domain.
///
/// The token stays valid from step 1 to the revoke in step 3, so the remote loop can find no cursor
/// in that window and seed one again, and that cursor outlives sign-out. It is never used: the
/// remote loop needs a session, and signing in blanks the cursor (`complete_oauth_internal`).
///
/// The reverse order (session first) made a failed reset return with no session and the breadcrumb
/// still set: every launch added the domain back and onboarding never offered *Start* again.
pub(crate) fn disconnect_with(
    state: &AppState,
    forget_session: impl FnOnce(&AppState),
    leave_finder: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    state.db.reset_sync_state().map_err(|e| {
        format!("Sign-out could not reset the local sync data, so you are still signed in: {e}")
    })?;
    leave_finder()?;
    forget_session(state);
    state.db.clear_sync_folder()?;

    let mut engine = state
        .sync_engine
        .lock()
        .map_err(|_| "sync engine lock poisoned".to_string())?;
    engine.clear_tracked_path();
    Ok(())
}

/// The session half of sign-out: the token is revoked with Dropbox BEFORE any local credential is
/// cleared (revoke needs a still-valid token), then the in-memory cache, then the keyring.
///
/// The cache→keyring window is not atomic: a concurrent sync tick could reload the cache from the
/// still-present keyring in between. That self-heals: the reloaded token is already revoked, so its
/// next use 401s and `force_refresh` finds an empty keyring and fails clean. A keyring clear failure
/// is logged and does not abort sign-out, since a leftover, already-revoked keyring entry is a
/// smaller problem than a sign-out that stops halfway.
fn forget_session(state: &AppState) {
    revoke_dropbox_token_best_effort(state);

    if let Ok(mut cache) = state.token_cache.lock() {
        *cache = None;
    }

    if let Err(e) = state.secure_store.clear_session() {
        tracing::warn!(error = %e, "failed to fully clear dropbox session from keyring");
    }
}

/// Same logic as [`get_startup_requirements`] for use from Rust (e.g. window visibility).
pub(crate) fn compute_startup_requirements(
    state: &AppState,
) -> AppResult<StartupRequirementsResponse> {
    let (sync_folder_ok, sync_folder, file_provider) = where_files_live(state)?;
    let finder_extension = file_provider_finder_state(file_provider);

    // In-memory session (e.g. just completed OAuth): trust it for onboarding without a network probe.
    // Keychain reads can lag on some platforms; do not require `has_stored_credentials` here.
    if let Ok(cache) = state.token_cache.lock() {
        if cache.is_some() {
            return Ok(StartupRequirementsResponse {
                auth_ok: true,
                sync_folder_ok,
                sync_folder,
                finder_extension,
                file_provider,
            });
        }
    }

    let has_creds = has_stored_credentials(state);
    let auth_ok = if !has_creds {
        false
    } else {
        match verify_dropbox_token_internal(state) {
            Ok(v) => v,
            Err(e) => !e.is_hard_auth(),
        }
    };

    Ok(StartupRequirementsResponse {
        auth_ok,
        sync_folder_ok,
        sync_folder,
        finder_extension,
        file_provider,
    })
}

/// Whether the files have somewhere to live, where, and whether that is the File Provider domain. With
/// the sync-folder pipeline: the sync folder. Without it (macOS, DBSYNC-98): whether the user started
/// File Provider, and the folder macOS shows it in.
fn where_files_live(state: &AppState) -> AppResult<(bool, Option<String>, bool)> {
    #[cfg(target_os = "macos")]
    if !crate::platform::sidecar_pipeline() {
        return Ok((
            crate::file_provider::in_finder(&state.db),
            crate::file_provider::visible_root(&state.db),
            true,
        ));
    }
    let sync_folder = state.db.get_sync_folder()?;
    let ok = sync_folder
        .as_ref()
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    Ok((ok, sync_folder, false))
}

/// Reads where the app is running from and picks what to tell the UI about Finder integration.
fn file_provider_finder_state(
    file_provider: bool,
) -> crate::finder_extension::FinderExtensionState {
    let exe_path = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    finder_state(file_provider, &exe_path)
}

/// Beside File Provider only a translocated app is worth a word: it runs from a temporary copy, and the
/// File Provider README says the extension is not found from there (not verified on a live run here).
/// With the sync-folder pipeline there is nothing to say.
fn finder_state(
    file_provider: bool,
    exe_path: &str,
) -> crate::finder_extension::FinderExtensionState {
    use crate::finder_extension::{is_translocated_path, FinderExtensionState};
    if file_provider && is_translocated_path(exe_path) {
        FinderExtensionState::Translocated
    } else {
        FinderExtensionState::NotApplicable
    }
}

/// When `true`, the main window should be visible (Connect Dropbox / folder setup). When `false`, the
/// app can stay tray-only (e.g. `.cloudsc` open or background sync without flashing an empty UI).
pub(crate) fn should_show_main_window_for_onboarding(state: &AppState) -> bool {
    match compute_startup_requirements(state) {
        Ok(r) => !r.auth_ok || !r.sync_folder_ok,
        Err(_) => true,
    }
}

#[tauri::command]
pub fn get_startup_requirements(
    state: tauri::State<AppState>,
) -> Result<StartupRequirementsResponse, String> {
    compute_startup_requirements(state.inner()).map_err(String::from)
}

#[tauri::command]
pub fn start_background_scheduler(
    state: tauri::State<AppState>,
    app: AppHandle,
) -> Result<bool, String> {
    {
        let mut started = state
            .scheduler_started
            .lock()
            .map_err(|_| "scheduler lock poisoned".to_string())?;
        if *started {
            return Ok(false);
        }
        *started = true;
    }

    let app_state = state.inner().clone();
    std::thread::spawn(move || loop {
        update_tray_tooltip(&app, &current_tray_status_label(&app_state));
        let ready = app_state
            .db
            .get_sync_folder()
            .ok()
            .flatten()
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        if ready
            && app_state
                .sync_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            // Show "Syncing" for the duration of this tick (DBSYNC-48); the
            // tooltip is refreshed back to Idle/Error after the store below.
            update_tray_tooltip(&app, &current_tray_status_label(&app_state));
            // Ordering (tick before discovery) is load-bearing — see the doc
            // comment on `full_sync_cycle` (DBSYNC-66).
            crate::sync_pipeline::full_sync_cycle(&app_state);
            app_state.sync_running.store(false, Ordering::Release);
            update_tray_tooltip(&app, &current_tray_status_label(&app_state));
        }
        // Safety-net full scan. The filesystem watcher (DBSYNC-29) is now the
        // primary, near-instant trigger, so this only needs to reconcile missed
        // events + run the remote-index pass — every 5 min instead of 60s.
        std::thread::sleep(StdDuration::from_secs(300));
    });

    Ok(true)
}

#[tauri::command]
pub fn hide_main_window(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("main") {
        window.hide().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub fn show_main_window(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("main") {
        window.show().map_err(|e| e.to_string())?;
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
    Ok(())
}

/// Label of the `setup` window in `tauri.conf.json`. The one place the label is spelled.
pub const SETUP_WINDOW_LABEL: &str = "setup";

/// Picks the `setup` entry out of the configured windows, by label (never by position:
/// `main` is `windows[0]`).
pub fn setup_window_config(
    windows: &[tauri::utils::config::WindowConfig],
) -> Option<&tauri::utils::config::WindowConfig> {
    windows.iter().find(|w| w.label == SETUP_WINDOW_LABEL)
}

/// Returns the `setup` window, building it from its `tauri.conf.json` entry when it was
/// closed (close destroys the window on purpose, see `run_events.rs`), then shows,
/// unminimizes and focuses it. A freshly built window is hidden (`visible: false`), so
/// `show()` is what makes it appear.
///
/// On Windows, building a window deadlocks inside synchronous commands and event
/// handlers (WebView2); call this from an `async` command or a separate thread.
pub fn show_or_create_setup_window(app: &AppHandle) -> tauri::Result<()> {
    // Tauri checks the label and registers the new window in separate steps, so two
    // triggers at once (tray + flyout gear) could both build one. Serialise them.
    static SETUP_WINDOW_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = SETUP_WINDOW_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let window = match app.get_webview_window(SETUP_WINDOW_LABEL) {
        Some(window) => window,
        None => {
            let Some(cfg) = setup_window_config(&app.config().app.windows) else {
                tracing::error!(
                    label = SETUP_WINDOW_LABEL,
                    "no window config with this label; cannot recreate the Settings window"
                );
                return Err(tauri::Error::WindowNotFound);
            };
            tauri::WebviewWindowBuilder::from_config(app, cfg)
                .and_then(tauri::WebviewWindowBuilder::build)
                .inspect_err(
                    |e| tracing::error!(error = %e, "failed to recreate the Settings window"),
                )?
        }
    };
    window
        .show()
        .inspect_err(|e| tracing::error!(error = %e, "failed to show the Settings window"))?;
    let _ = window.unminimize();
    let _ = window.set_focus();
    Ok(())
}

/// Shows the `setup` window (re-auth, folder/filter settings), recreating it if it was
/// closed. Unlike `main` — a tray-click-only flyout toggled from `lib.rs` — `setup` is a
/// normal window the frontend can request explicitly, e.g. from the flyout's "Settings"
/// action. `async` so window creation runs off the main thread (see above).
#[tauri::command]
pub async fn show_setup_window(app: AppHandle) -> Result<(), String> {
    show_or_create_setup_window(&app).map_err(|e| e.to_string())
}

/// Opens the most recent tracing log file (`dropbox-sync.<date>.log`, from
/// DBSYNC-18) in the OS text editor — Notepad on Windows, the default text
/// editor on macOS, `xdg-open` on Linux. Falls back to opening the data dir if
/// no log file exists yet.
///
/// Note (DBSYNC-47): this opens a **snapshot** — Notepad and most default text
/// editors do not live-tail, so the view will not grow while open. Re-invoke to
/// see new entries, or point a tailing viewer at the file. The file itself is
/// written continuously (see `logging.rs`); sync activity is logged at INFO.
#[tauri::command]
pub fn open_logs() -> Result<(), String> {
    let dir = crate::storage::db::app_data_dir().map_err(|e| e.to_string())?;
    let mut newest: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("dropbox-sync") && name.ends_with("log") {
                let mtime = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                if newest.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                    newest = Some((mtime, entry.path()));
                }
            }
        }
    }
    let target = newest.map(|(_, p)| p).unwrap_or(dir);
    open_in_editor(&target)
}

/// Opens the configured sync-root folder in the OS file manager (Explorer /
/// Finder / xdg-open). Used by the flyout's "Dossiers" action. On macOS, the File Provider domain's
/// folder (DBSYNC-98).
#[tauri::command]
pub fn open_sync_folder(state: tauri::State<AppState>) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    if !crate::platform::sidecar_pipeline() {
        let root = crate::file_provider::visible_root(&state.db)
            .ok_or_else(|| "Dropbox is not in Finder yet".to_string())?;
        return open_in_file_manager(std::path::Path::new(&root));
    }
    let folder = state
        .db
        .get_sync_folder()?
        .ok_or_else(|| "sync folder not configured".to_string())?;
    open_in_file_manager(std::path::Path::new(&folder))
}

fn open_in_editor(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("notepad")
            .arg(path)
            .spawn()
            .map_err(|e| format!("failed to open logs: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-t")
            .arg(path)
            .spawn()
            .map_err(|e| format!("failed to open logs: {e}"))?;
        Ok(())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("failed to open logs: {e}"))?;
        Ok(())
    }
}

fn open_in_file_manager(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(path)
            .spawn()
            .map_err(|e| format!("failed to open folder: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("failed to open folder: {e}"))?;
        Ok(())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("failed to open folder: {e}"))?;
        Ok(())
    }
}

#[tauri::command]
pub fn get_sync_status(state: tauri::State<AppState>) -> Result<SyncStatus, String> {
    refresh_queue_depth_internal(state.inner())?;
    let engine = state
        .sync_engine
        .lock()
        .map_err(|_| "sync engine lock poisoned".to_string())?;
    Ok(engine.current_status(state.sync_running.load(Ordering::Acquire)))
}

#[tauri::command]
pub fn get_sync_dashboard(state: tauri::State<AppState>) -> Result<SyncDashboard, String> {
    refresh_queue_depth_internal(state.inner())?;
    let jobs = state.db.list_recent_jobs(25)?;
    let conflicts = state.db.list_recent_conflicts(10)?;

    let status = state
        .sync_engine
        .lock()
        .map_err(|_| "sync engine lock poisoned".to_string())?
        .current_status(state.sync_running.load(Ordering::Acquire));

    let mass_delete_paused = mass_delete_pause_active(state.inner())?;
    let mass_delete_restorable = crate::sync_pipeline::finder_question_on_screen(state.inner())?;
    let mass_delete_answered = crate::sync_pipeline::mass_delete_answer_pending(state.inner())?;

    Ok(SyncDashboard {
        status,
        jobs,
        conflicts,
        mass_delete_paused,
        mass_delete_restorable,
        mass_delete_answered,
        // A cosmetic field: a failed read must not fail the whole dashboard.
        cutover_notice: state
            .db
            .get_app_config(crate::storage::db::CUTOVER_NOTICE_KEY)
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "could not read the cutover notice");
                None
            }),
    })
}

/// Drops the cutover's notice about local changes that never reached Dropbox (DBSYNC-121).
#[tauri::command]
pub fn dismiss_cutover_notice(state: tauri::State<AppState>) -> Result<(), String> {
    state
        .db
        .delete_app_config(crate::storage::db::CUTOVER_NOTICE_KEY)?;
    state
        .db
        .delete_app_config(crate::storage::db::CUTOVER_NOTIFIED_KEY)?;
    Ok(())
}

/// Reset all permanently-failed jobs back to `queued` so the next tick retries them.
#[tauri::command]
pub fn retry_failed_jobs(state: tauri::State<AppState>) -> Result<usize, String> {
    let requeued = state.db.requeue_failed_jobs()?;
    refresh_queue_depth_internal(state.inner())?;
    Ok(requeued)
}

/// Resolve a sync conflict with the user's choice (DBSYNC-35): `keep_local`,
/// `use_remote`, or `keep_both`. See `resolve_conflict_internal` for the per-scenario
/// semantics and data-safety guarantees.
#[tauri::command]
pub fn resolve_conflict(
    state: tauri::State<AppState>,
    id: i64,
    action: String,
) -> Result<(), String> {
    let action = crate::sync_pipeline::ConflictAction::parse(&action)?;
    crate::sync_pipeline::resolve_conflict_internal(state.inner(), id, action)?;
    Ok(())
}

/// User override for the mass-deletion circuit breaker (DBSYNC-64): authorize the
/// NEXT scan to propagate the deletions it blocked. One-shot — the flag is consumed
/// by the next scan pass. Only call this after the user has reviewed the blocked
/// deletion and confirmed it is an intentional bulk delete.
#[tauri::command]
pub fn confirm_pending_deletions(
    state: tauri::State<AppState>,
    finder: Option<bool>,
) -> Result<(), String> {
    // `finder`: the banner showed the Finder question. Absent, it showed the sync folder's.
    tracing::info!(?finder, "mass deletion: confirmed in the app");
    crate::sync_pipeline::answer_mass_deletion(state.inner(), true, finder.unwrap_or(false))?;
    Ok(())
}

/// DBSYNC-95: the user refused the deletions made in Finder that the breaker holds. The system is told
/// each was rejected, and restores the files.
#[tauri::command]
pub fn reject_pending_deletions(state: tauri::State<AppState>) -> Result<(), String> {
    tracing::info!("mass deletion: refused in the app");
    crate::sync_pipeline::answer_mass_deletion(state.inner(), false, true)?;
    Ok(())
}

#[tauri::command]
pub fn scan_local_changes(state: tauri::State<AppState>) -> Result<usize, String> {
    scan_local_changes_internal(state.inner()).map_err(String::from)
}

#[tauri::command]
pub fn process_sync_queue(state: tauri::State<AppState>) -> Result<bool, String> {
    process_sync_queue_internal(state.inner()).map_err(String::from)
}

#[tauri::command]
pub fn sync_tick(state: tauri::State<AppState>) -> Result<SyncTickResult, String> {
    // Delegate to the shared implementation so this IPC entry point drains the
    // queue in batches too (DBSYNC-10), instead of only one job per call.
    run_sync_tick_internal(state.inner()).map_err(String::from)
}

#[tauri::command]
pub fn trigger_sync_tick(state: tauri::State<AppState>) -> Result<TriggerSyncResponse, String> {
    Ok(request_sync_cycle(state.inner()))
}

#[tauri::command]
pub fn list_remote_folder(
    state: tauri::State<AppState>,
    path: String,
) -> Result<ListRemoteFolderResponse, String> {
    crate::dropbox_transfer::list_remote_folder(state.inner(), path).map_err(Into::into)
}

#[tauri::command]
pub fn index_remote_root_placeholders(state: tauri::State<AppState>) -> Result<usize, String> {
    // Now recurses into every materialized (real) folder, not just the root, so
    // new remote content in already-hydrated folders is discovered too.
    index_materialized_folders_as_cloudsc_placeholders_internal(state.inner()).map_err(String::from)
}

#[tauri::command]
pub fn list_cloudsc_placeholders(
    state: tauri::State<AppState>,
    limit: usize,
) -> Result<Vec<CloudscPlaceholderInfo>, String> {
    crate::cloudsc_ops::list_cloudsc_placeholders(state.inner(), limit).map_err(String::from)
}

#[tauri::command]
pub fn trigger_hydrate_cloudsc_placeholder(
    state: tauri::State<AppState>,
    placeholder_local_rel_path: String,
) -> Result<TriggerActionResponse, String> {
    if state
        .sync_running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(TriggerActionResponse { accepted: false });
    }

    // Reflect the sync start in the tray tooltip immediately (DBSYNC-48).
    crate::auth_session::refresh_tray_tooltip(state.inner());
    let app_state = state.inner().clone();
    std::thread::spawn(move || {
        let result = hydrate_cloudsc_placeholder_internal(&app_state, &placeholder_local_rel_path);
        if let Err(err) = result {
            if let Ok(mut engine) = app_state.sync_engine.lock() {
                engine.set_last_error(format!("hydrate failed: {err}"));
            }
        } else if let Ok(mut engine) = app_state.sync_engine.lock() {
            engine.clear_last_error();
        }
        if let Ok(mut engine) = app_state.sync_engine.lock() {
            engine.set_last_scan_at(Utc::now().to_rfc3339());
        }
        app_state.sync_running.store(false, Ordering::Release);
        crate::auth_session::refresh_tray_tooltip(&app_state);
    });

    Ok(TriggerActionResponse { accepted: true })
}

#[tauri::command]
pub fn trigger_download_remote_file(
    state: tauri::State<AppState>,
    path_display: String,
) -> Result<TriggerActionResponse, String> {
    if state
        .sync_running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(TriggerActionResponse { accepted: false });
    }

    // Reflect the sync start in the tray tooltip immediately (DBSYNC-48).
    crate::auth_session::refresh_tray_tooltip(state.inner());
    let app_state = state.inner().clone();
    std::thread::spawn(move || {
        let result = download_remote_file_internal(&app_state, &path_display);
        if let Err(err) = result {
            if let Ok(mut engine) = app_state.sync_engine.lock() {
                engine.set_last_error(format!("download failed: {err}"));
            }
        }
        if let Ok(mut engine) = app_state.sync_engine.lock() {
            engine.set_last_scan_at(Utc::now().to_rfc3339());
        }
        app_state.sync_running.store(false, Ordering::Release);
        crate::auth_session::refresh_tray_tooltip(&app_state);
    });

    Ok(TriggerActionResponse { accepted: true })
}

#[tauri::command]
pub fn trigger_hydrate_remote_folder(
    state: tauri::State<AppState>,
    folder_path_display: String,
) -> Result<TriggerActionResponse, String> {
    if state
        .sync_running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(TriggerActionResponse { accepted: false });
    }

    // Reflect the sync start in the tray tooltip immediately (DBSYNC-48).
    crate::auth_session::refresh_tray_tooltip(state.inner());
    let app_state = state.inner().clone();
    std::thread::spawn(move || {
        let result = hydrate_remote_folder_internal(&app_state, &folder_path_display);
        if let Err(err) = result {
            if let Ok(mut engine) = app_state.sync_engine.lock() {
                engine.set_last_error(format!("hydrate failed: {err}"));
            }
        } else if let Ok(mut engine) = app_state.sync_engine.lock() {
            engine.set_last_error("".to_string());
        }
        if let Ok(mut engine) = app_state.sync_engine.lock() {
            engine.set_last_scan_at(Utc::now().to_rfc3339());
        }
        app_state.sync_running.store(false, Ordering::Release);
        crate::auth_session::refresh_tray_tooltip(&app_state);
    });

    Ok(TriggerActionResponse { accepted: true })
}

/// DBSYNC-36 S4: whether the app is registered to start at login. WinRT
/// `StartupTaskState` is the sole source of truth (no local mirror) — this
/// queries live and only succeeds with package identity (DBSYNC-58).
#[cfg(windows)]
#[tauri::command]
pub fn get_startup_at_login() -> Result<bool, String> {
    crate::windows_startup::get_startup_enabled()
}

#[cfg(target_os = "macos")]
#[tauri::command]
pub fn get_startup_at_login(state: tauri::State<'_, AppState>) -> Result<bool, String> {
    crate::login_item::is_enabled(state.db.projection_active())
}

#[cfg(not(any(windows, target_os = "macos")))]
#[tauri::command]
pub fn get_startup_at_login() -> Result<bool, String> {
    Err("startup-at-login is only supported on Windows and macOS".into())
}

/// DBSYNC-36 S4: enable/disable starting at login. Returns the resulting
/// enabled state per WinRT (may differ from the request, e.g. if the user or
/// policy disabled it).
#[cfg(windows)]
#[tauri::command]
pub fn set_startup_at_login(enabled: bool) -> Result<bool, String> {
    crate::windows_startup::set_startup_enabled(enabled)
}

#[cfg(target_os = "macos")]
#[tauri::command]
pub fn set_startup_at_login(
    state: tauri::State<'_, AppState>,
    enabled: bool,
) -> Result<bool, String> {
    crate::login_item::set_enabled(state.db.projection_active(), enabled)
}

#[cfg(not(any(windows, target_os = "macos")))]
#[tauri::command]
pub fn set_startup_at_login(_enabled: bool) -> Result<bool, String> {
    Err("startup-at-login is only supported on Windows and macOS".into())
}

// Not on Windows: the `tauri` `test` feature is a non-Windows dev-dependency (see Cargo.toml).
#[cfg(all(test, not(windows)))]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY};
    use tauri::webview::InvokeRequest;
    use tauri::{Manager, WebviewWindowBuilder};

    use crate::state::AppState;

    /// A mock app whose only state is an `AppState` over a fresh DB. The tempdir is returned
    /// so the caller holds it for the whole test (no leak). No sync folder is configured and
    /// the two commands under test touch only `app_config`, so nothing is spawned.
    fn mock_app() -> (
        tauri::App<tauri::test::MockRuntime>,
        Arc<crate::storage::db::Db>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(crate::storage::db::Db::new_at(&dir.path().join("app.db")).expect("db"));
        let state = AppState {
            secure_store: crate::storage::secure_store::SecureStore::new(),
            db: db.clone(),
            sync_engine: Arc::new(Mutex::new(crate::sync::engine::SyncEngine::new())),
            token_cache: Arc::new(Mutex::new(None)),
            scheduler_started: Arc::new(Mutex::new(false)),
            oauth_listener: Arc::new(Mutex::new(None)),
            sync_running: Arc::new(AtomicBool::new(false)),
            token_refresh_lock: Arc::new(Mutex::new(())),
            http_client: crate::state::build_http_client(),
        };
        let app = mock_builder()
            .manage(state)
            .invoke_handler(tauri::generate_handler![
                super::get_selective_sync_filters,
                super::set_selective_sync_filters,
                super::disconnect_dropbox
            ])
            .build(mock_context(noop_assets()))
            .expect("mock app");
        (app, db, dir)
    }

    /// DBSYNC-98: without the sync-folder pipeline (macOS) onboarding asks whether Dropbox is in Finder
    /// and ignores a stored folder, and "Sync now" has nothing to start. With it, the folder decides.
    ///
    /// Proof this test can fail: dropping the gate in `where_files_live` reports the stray folder;
    /// dropping the one in `request_sync_cycle` takes the sync gate.
    #[cfg(target_os = "macos")]
    #[test]
    fn without_the_pipeline_the_files_live_in_finder_and_nothing_cycles() {
        let (app, db, _dir) = mock_app();
        let state = app.state::<AppState>();
        db.set_sync_folder("/Users/me/DropboxSync").unwrap();
        let home = _dir.path().join("home");
        let root = home.join("Library/CloudStorage/DropboxSyncDesktop-DropboxSync");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.to_string_lossy().into_owned();

        crate::platform::without_sidecar_pipeline(|| {
            assert_eq!(
                super::where_files_live(&state).unwrap(),
                (false, None, true)
            );
            crate::file_provider::mark_started(&db).unwrap();
            db.set_app_config(crate::file_provider::VISIBLE_ROOT_KEY, &root)
                .unwrap();
            assert_eq!(
                super::where_files_live(&state).unwrap(),
                (true, Some(root.clone()), true)
            );
            let response = super::request_sync_cycle(&state);
            assert!(!response.accepted);
            assert!(matches!(
                response.reason,
                crate::models::TriggerSyncReason::NothingToSync
            ));
            assert!(!state
                .sync_running
                .load(std::sync::atomic::Ordering::Acquire));
        });
        assert_eq!(
            super::where_files_live(&state).unwrap(),
            (true, Some("/Users/me/DropboxSync".to_string()), false)
        );
    }

    fn invoke(
        app: &tauri::App<tauri::test::MockRuntime>,
        cmd: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, serde_json::Value> {
        let webview = app.get_webview_window("ipc-test").unwrap_or_else(|| {
            WebviewWindowBuilder::new(app, "ipc-test", Default::default())
                .build()
                .expect("webview")
        });
        get_ipc_response(
            &webview,
            InvokeRequest {
                cmd: cmd.into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: "http://tauri.localhost".parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        )
        .map(|b| b.deserialize::<serde_json::Value>().expect("json body"))
    }

    #[test]
    fn selective_sync_filters_ipc_takes_camel_case_and_rejects_snake_case() {
        let (app, db, _dir) = mock_app();

        let ok = invoke(
            &app,
            "set_selective_sync_filters",
            serde_json::json!({"includeCsv": "A", "excludeCsv": "B"}),
        );
        assert!(ok.is_ok(), "camelCase must be accepted: {ok:?}");
        assert_eq!(db.get_include_prefixes_csv().unwrap().as_deref(), Some("A"));
        assert_eq!(db.get_exclude_prefixes_csv().unwrap().as_deref(), Some("B"));

        // The bug this slice fixes: the old frontend sent snake_case keys.
        let bad = invoke(
            &app,
            "set_selective_sync_filters",
            serde_json::json!({"include_csv": "X", "exclude_csv": "Y"}),
        );
        assert!(bad.is_err(), "snake_case must be rejected: {bad:?}");
        assert_eq!(db.get_include_prefixes_csv().unwrap().as_deref(), Some("A"));
        assert_eq!(db.get_exclude_prefixes_csv().unwrap().as_deref(), Some("B"));

        let got =
            invoke(&app, "get_selective_sync_filters", serde_json::json!({})).expect("get ok");
        assert_eq!(
            got,
            serde_json::json!({"includeCsv": "A", "excludeCsv": "B"})
        );
    }

    /// DBSYNC-95: saving the filter re-evaluates the File Provider projection's hidden flag, through
    /// the real command; with the switch off the same save writes nothing to it.
    ///
    /// Proof this test can fail: removing the `project_reapply_filter` call from
    /// `set_selective_sync_filters` leaves the folder live.
    #[cfg(target_os = "macos")]
    #[test]
    fn saving_the_filter_flips_the_projections_hidden_flag_only_when_the_switch_is_on() {
        use crate::storage::db::projection::{ProjectedEntry, STATE_HIDDEN, STATE_LIVE};
        let folder = |path: &str, id: &str| {
            ProjectedEntry::from_entry(&crate::models::DropboxEntry {
                tag: "folder".into(),
                path_display: Some(path.into()),
                path_lower: Some(path.to_lowercase()),
                content_hash: None,
                rev: None,
                server_modified: None,
                size: None,
                id: Some(id.into()),
            })
            .expect("folder")
        };
        let save = |app: &tauri::App<tauri::test::MockRuntime>| {
            invoke(
                app,
                "set_selective_sync_filters",
                serde_json::json!({"includeCsv": "", "excludeCsv": "Docs"}),
            )
            .expect("save")
        };

        let (app, db, _dir) = mock_app();
        db.set_projection_enabled(true);
        db.project_snapshot(&[folder("/Docs", "id:d"), folder("/Photos", "id:p")])
            .expect("snapshot");
        save(&app);
        assert_eq!(
            db.projection_states_by_path(),
            vec![
                ("/docs".into(), STATE_HIDDEN),
                ("/photos".into(), STATE_LIVE)
            ]
        );

        let (off_app, off_db, _off_dir) = mock_app();
        let before = off_db.projection_state().expect("state");
        save(&off_app);
        assert_eq!(off_db.projection_state().expect("state"), before);
    }

    /// DBSYNC-128: a signed-in user with Dropbox in Finder, reached through the same calls the app
    /// makes: *Start* sets the breadcrumb and turns the projection on, the domain's folder is
    /// recorded, a seed populates the projection and stores the delta cursor, the index holds a
    /// file and a folder, and the session is cached.
    #[cfg(target_os = "macos")]
    fn signed_in_with_dropbox_in_finder(db: &crate::storage::db::Db, state: &AppState) {
        crate::file_provider::mark_started(db).unwrap();
        db.set_app_config(
            crate::file_provider::VISIBLE_ROOT_KEY,
            "/Users/me/Library/CloudStorage/x",
        )
        .unwrap();
        let listing = crate::models::DropboxEntry {
            tag: "file".into(),
            path_display: Some("/a.txt".into()),
            path_lower: Some("/a.txt".into()),
            content_hash: Some("H".into()),
            rev: Some("r1".into()),
            server_modified: Some("2026-12-30T10:00:00Z".into()),
            size: Some(1),
            id: Some("id:a".into()),
        };
        let projected = crate::storage::db::projection::ProjectedEntry::from_entry(&listing)
            .into_iter()
            .collect();
        crate::remote_index::finish_seed(
            state,
            &std::collections::HashMap::new(),
            "cursor-1",
            Some(projected),
        )
        .unwrap();
        assert!(
            db.projection_holds_anything().unwrap(),
            "the seed populated the projection"
        );
        db.upsert_local_file("a.txt", "H", 1, 0).unwrap();
        // A row trigger fires per deleted row: the reset lever below needs a folder to abort on.
        db.upsert_known_folder("sub").unwrap();
        *state.token_cache.lock().unwrap() = Some(crate::storage::secure_store::TokenSession {
            access_token: zeroize::Zeroizing::new("token".into()),
            refresh_token: None,
            expires_at: None,
        });
    }

    /// Installs a trigger through a second connection: `Db` keeps its own private, and SQLite
    /// re-reads the schema on the next statement of every connection.
    #[cfg(target_os = "macos")]
    fn install_trigger(dir: &tempfile::TempDir, sql: &str) {
        rusqlite::Connection::open(dir.path().join("app.db"))
            .unwrap()
            .execute_batch(sql)
            .expect("install the lever");
    }

    /// The real `disconnect_dropbox`, over IPC. Its session step reaches the keychain, which panics
    /// under test, so a failure test that gets past the local steps fails loudly instead of passing.
    #[cfg(target_os = "macos")]
    fn sign_out(app: &tauri::App<tauri::test::MockRuntime>) -> String {
        invoke(app, "disconnect_dropbox", serde_json::json!({}))
            .expect_err("sign-out must fail here")
            .as_str()
            .expect("the error is a string")
            .to_string()
    }

    /// The user is still signed in, with Dropbox in Finder.
    #[cfg(target_os = "macos")]
    fn assert_still_signed_in(db: &crate::storage::db::Db, state: &AppState) {
        assert!(
            state.token_cache.lock().unwrap().is_some(),
            "the session is still cached"
        );
        assert!(
            crate::file_provider::started(db),
            "the breadcrumb keeps Dropbox in Finder"
        );
        assert!(crate::file_provider::visible_root(db).is_some());
    }

    /// DBSYNC-128: a reset that fails leaves the user signed in with everything as it was, and says
    /// so.
    ///
    /// The lever aborts the deletion of `known_folders` only once `local_file_index` is already empty
    /// (the pattern of `reset_sync_state_rolls_back_when_a_deletion_fails_partway`), so the failure
    /// happens partway through the reset and what survives proves the rollback.
    ///
    /// Proof it can fail: moving the reset after `forget_session`, or ignoring its error, reaches the
    /// keychain; dropping the message mapping loses "still signed in".
    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_reset_leaves_the_user_signed_in_with_dropbox_in_finder() {
        let (app, db, dir) = mock_app();
        let state = app.state::<AppState>();
        signed_in_with_dropbox_in_finder(&db, &state);
        install_trigger(
            &dir,
            "CREATE TRIGGER fail_reset BEFORE DELETE ON known_folders BEGIN \
               SELECT RAISE(ABORT, 'reset fails partway') \
               WHERE (SELECT COUNT(*) FROM local_file_index) = 0; \
             END",
        );

        let error = sign_out(&app);

        assert!(error.contains("reset fails partway"), "{error}");
        assert!(error.contains("still signed in"), "{error}");
        assert_still_signed_in(&db, &state);
        assert_eq!(
            db.list_local_files().unwrap().len(),
            1,
            "the reset rolled back"
        );
        assert!(
            db.projection_holds_anything().unwrap(),
            "so did the projection"
        );
        assert_eq!(
            db.get_app_config(crate::remote_index::REMOTE_DELTA_CURSOR_KEY)
                .unwrap()
                .as_deref(),
            Some("cursor-1")
        );
    }

    /// DBSYNC-128: when the breadcrumb cannot be deleted Dropbox stays in Finder, so the session must
    /// stay too, and the error says so. Goes through the real command, so the `disable` call and its
    /// message are covered, not only `disconnect_with`.
    ///
    /// Proof it can fail: dropping the session before the Finder step, or ignoring `disable`'s error
    /// in `disconnect_dropbox`, reaches the keychain.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_finder_step_leaves_the_user_signed_in() {
        let (app, db, dir) = mock_app();
        let state = app.state::<AppState>();
        signed_in_with_dropbox_in_finder(&db, &state);
        install_trigger(
            &dir,
            &format!(
                "CREATE TRIGGER keep_breadcrumb BEFORE DELETE ON app_config \
                 WHEN OLD.key = '{}' BEGIN SELECT RAISE(ABORT, 'breadcrumb stays'); END",
                crate::file_provider::BREADCRUMB_KEY
            ),
        );

        let error = sign_out(&app);

        assert!(error.contains("breadcrumb stays"), "{error}");
        assert!(error.contains("still signed in"), "{error}");
        assert_still_signed_in(&db, &state);
    }

    /// DBSYNC-128: a sign-out that succeeds drops the session once and leaves nothing that would keep
    /// Dropbox in Finder or stop onboarding from offering *Start*.
    ///
    /// Goes through `disconnect_with` with stand-ins, because the real session step reaches the
    /// keychain and the real `disable` spawns the domain removal onto a thread.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_complete_sign_out_leaves_finder_and_the_session() {
        let (app, db, _dir) = mock_app();
        let state = app.state::<AppState>();
        signed_in_with_dropbox_in_finder(&db, &state);
        let mut forgot = 0;

        super::disconnect_with(
            &state,
            |s| {
                forgot += 1;
                *s.token_cache.lock().unwrap() = None;
            },
            || crate::file_provider::mark_left(&db),
        )
        .expect("sign-out");

        assert_eq!(forgot, 1);
        assert!(state.token_cache.lock().unwrap().is_none());
        assert!(!crate::file_provider::started(&db));
        assert!(
            !crate::file_provider::in_finder(&db),
            "onboarding offers *Start* again"
        );
        assert!(db.list_local_files().unwrap().is_empty());
        assert!(!db.projection_holds_anything().unwrap());
        assert_eq!(
            db.get_app_config(crate::remote_index::REMOTE_DELTA_CURSOR_KEY)
                .unwrap(),
            None,
            "the reset removed the cursor"
        );
    }
}

/// DBSYNC-128 on every platform, Windows included: `commands::tests` needs the tauri `test` feature,
/// whose test binary does not start on Windows, but `disconnect_with` needs no Tauri at all.
#[cfg(test)]
mod sign_out_tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use crate::state::AppState;
    use crate::storage::db::Db;

    /// A signed-in user with a sync folder, an index, a delta cursor and a cached session.
    fn signed_in(dir: &tempfile::TempDir) -> AppState {
        let db = Arc::new(Db::new_at(&dir.path().join("app.db")).expect("db"));
        db.set_sync_folder("/Users/me/DropboxSync").unwrap();
        db.upsert_local_file("a.txt", "H", 1, 0).unwrap();
        db.upsert_known_folder("sub").unwrap();
        db.set_app_config(crate::remote_index::REMOTE_DELTA_CURSOR_KEY, "cursor-1")
            .unwrap();
        AppState {
            secure_store: crate::storage::secure_store::SecureStore::new(),
            db,
            sync_engine: Arc::new(Mutex::new(crate::sync::engine::SyncEngine::new())),
            token_cache: Arc::new(Mutex::new(Some(
                crate::storage::secure_store::TokenSession {
                    access_token: zeroize::Zeroizing::new("token".into()),
                    refresh_token: None,
                    expires_at: None,
                },
            ))),
            scheduler_started: Arc::new(Mutex::new(false)),
            oauth_listener: Arc::new(Mutex::new(None)),
            sync_running: Arc::new(AtomicBool::new(false)),
            token_refresh_lock: Arc::new(Mutex::new(())),
            http_client: crate::state::build_http_client(),
        }
    }

    /// A reset that fails partway leaves the user signed in with the folder and index as they were,
    /// and says so. The lever is the one in `commands::tests`: it aborts the `known_folders` delete
    /// only once `local_file_index` is already empty, installed through a second connection.
    ///
    /// Proof it can fail: moving the reset after `forget_session`, or ignoring its error, calls the
    /// session step; dropping the message mapping loses "still signed in".
    #[test]
    fn a_failed_reset_keeps_the_session_folder_and_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = signed_in(&dir);
        rusqlite::Connection::open(dir.path().join("app.db"))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_reset BEFORE DELETE ON known_folders BEGIN \
                   SELECT RAISE(ABORT, 'reset fails partway') \
                   WHERE (SELECT COUNT(*) FROM local_file_index) = 0; \
                 END",
            )
            .expect("install the lever");
        let mut forgot = false;

        let error = super::disconnect_with(&state, |_| forgot = true, || Ok(()))
            .expect_err("the reset fails");

        assert!(error.contains("reset fails partway"), "{error}");
        assert!(error.contains("still signed in"), "{error}");
        assert!(
            !forgot,
            "the session must not be dropped when the reset failed"
        );
        assert!(state.token_cache.lock().unwrap().is_some());
        assert_eq!(
            state.db.get_sync_folder().unwrap().as_deref(),
            Some("/Users/me/DropboxSync")
        );
        assert_eq!(
            state.db.list_local_files().unwrap().len(),
            1,
            "the reset rolled back"
        );
        assert_eq!(
            state
                .db
                .get_app_config(crate::remote_index::REMOTE_DELTA_CURSOR_KEY)
                .unwrap()
                .as_deref(),
            Some("cursor-1")
        );
    }
}

#[cfg(test)]
mod finder_state_tests {
    use super::finder_state;
    use crate::finder_extension::FinderExtensionState;

    const TRANSLOCATED: &str =
        "/private/var/folders/x/T/AppTranslocation/1/d/DropboxSyncDesktop.app/Contents/MacOS/app";
    const INSTALLED: &str = "/Applications/DropboxSyncDesktop.app/Contents/MacOS/app";

    #[test]
    fn file_provider_from_a_translocated_path_says_translocated() {
        assert_eq!(
            finder_state(true, TRANSLOCATED),
            FinderExtensionState::Translocated
        );
    }

    #[test]
    fn file_provider_from_an_installed_path_says_nothing() {
        assert_eq!(
            finder_state(true, INSTALLED),
            FinderExtensionState::NotApplicable
        );
    }

    #[test]
    fn the_sync_folder_pipeline_says_nothing_even_when_translocated() {
        assert_eq!(
            finder_state(false, TRANSLOCATED),
            FinderExtensionState::NotApplicable
        );
    }
}
