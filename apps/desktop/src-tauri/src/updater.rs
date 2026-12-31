//! The family update channel (DBSYNC-39). macOS only.
//!
//! The code repository publishes nothing: everyone builds the app with their own Dropbox secrets.
//! A build made for the maintainer's family can carry an updater. It reads a **private** GitHub
//! repository that holds only update archives and `latest.json`, with a read-only token sent as the
//! `Authorization` header. The token can be pulled out of the binary, where it sits as plain text;
//! it grants read access to builds the holder already has, and nothing else.
//!
//! The updater exists only in a build made with all three of `UPDATER_ENDPOINT`,
//! `UPDATER_GITHUB_TOKEN` and `UPDATER_PUBKEY` set. With none of them it is never registered: no
//! request, no menu item. The build fails when only some are set, when the endpoint is not
//! `https://`, or when a value holds whitespace (the assertion below). A pubkey that does not decode
//! is refused at launch, with an error in the log.
//!
//! It also runs only in a build that carries a release version, i.e. one built from a tag
//! (`release.yml` passes the tag's version). A build at the crate's own version (`0.1.0`) would rank
//! above every `0.1.0-beta.N` and never be offered anything, so it does not check at all.
//!
//! Nothing here is reachable from the webview: no capability grants the plugin's commands, and the
//! endpoint and token never leave Rust.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use tauri::http::header::AUTHORIZATION;
use tauri::http::HeaderValue;
use tauri::menu::{Menu, MenuItem};
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_updater::{Updater, UpdaterExt};

/// After a successful check.
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// After a failed one (no network at login, a stalled connection).
const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);
/// How often the wait looks at the wall clock. `thread::sleep` does not advance while the Mac
/// sleeps, so a long sleep alone would stretch 6 h of use into days.
const WAKE_EVERY: Duration = Duration::from_secs(5 * 60);
/// A check, and a download, that take longer than these are abandoned and retried later. The
/// plugin and reqwest have no timeout by default, so a stalled connection would block forever.
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

const ENDPOINT: Option<&str> = option_env!("UPDATER_ENDPOINT");
const TOKEN: Option<&str> = option_env!("UPDATER_GITHUB_TOKEN");
const PUBKEY: Option<&str> = option_env!("UPDATER_PUBKEY");

/// Whether the three build-time values were given together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Completeness {
    /// None set: an ordinary build, with no updater.
    Absent,
    /// All set: a family build.
    Complete,
    /// Some set: refused at compile time.
    Partial,
}

/// An empty value counts as unset: `.env` files leave `NAME=` lines behind.
const fn is_set(value: Option<&str>) -> bool {
    match value {
        Some(v) => !v.is_empty(),
        None => false,
    }
}

const fn completeness(
    endpoint: Option<&str>,
    token: Option<&str>,
    pubkey: Option<&str>,
) -> Completeness {
    match (is_set(endpoint), is_set(token), is_set(pubkey)) {
        (false, false, false) => Completeness::Absent,
        (true, true, true) => Completeness::Complete,
        _ => Completeness::Partial,
    }
}

const fn has_whitespace(value: Option<&str>) -> bool {
    let bytes = match value {
        Some(v) => v.as_bytes(),
        None => return false,
    };
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            return true;
        }
        i += 1;
    }
    false
}

const fn starts_with_https(value: Option<&str>) -> bool {
    let bytes = match value {
        Some(v) => v.as_bytes(),
        None => return false,
    };
    let prefix = b"https://";
    if bytes.len() <= prefix.len() {
        return false;
    }
    let mut i = 0;
    while i < prefix.len() {
        if bytes[i] != prefix[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Why a build's values are refused, or `None` when they are usable (or absent).
const fn build_problem(
    endpoint: Option<&str>,
    token: Option<&str>,
    pubkey: Option<&str>,
) -> Option<&'static str> {
    match completeness(endpoint, token, pubkey) {
        Completeness::Absent => None,
        Completeness::Partial => Some("set together or not at all"),
        Completeness::Complete => {
            if has_whitespace(endpoint) || has_whitespace(token) || has_whitespace(pubkey) {
                Some("free of whitespace")
            } else if !starts_with_https(endpoint) {
                Some("an https:// endpoint")
            } else {
                None
            }
        }
    }
}

const _: () = assert!(
    build_problem(ENDPOINT, TOKEN, PUBKEY).is_none(),
    "UPDATER_ENDPOINT, UPDATER_GITHUB_TOKEN and UPDATER_PUBKEY must be set together or not at all, \
     without whitespace, with an https:// endpoint (DBSYNC-39)"
);

/// Whether `pubkey` is what `tauri signer generate` prints: base64 of a minisign public key file,
/// whose second line is base64 of `Ed` + an 8-byte key id + a 32-byte key. A wrong value would
/// otherwise surface only after a full download, as a signature failure on every update.
fn pubkey_is_valid(pubkey: &str) -> bool {
    let b64 = base64::engine::general_purpose::STANDARD;
    let Ok(file) = b64.decode(pubkey) else {
        return false;
    };
    let Ok(text) = String::from_utf8(file) else {
        return false;
    };
    let mut lines = text.lines();
    let (Some(comment), Some(key)) = (lines.next(), lines.next()) else {
        return false;
    };
    comment.starts_with("untrusted comment:")
        && b64
            .decode(key.trim())
            .is_ok_and(|k| k.len() == 42 && k.starts_with(b"Ed"))
}

/// The channel a family build talks to. Deliberately not `Debug`: it holds the token.
pub(crate) struct UpdaterConfig {
    endpoint: url::Url,
    token: &'static str,
    pubkey: &'static str,
}

impl UpdaterConfig {
    /// The values baked into this build, or `None` for a build without an updater.
    pub(crate) fn from_build() -> Option<Self> {
        Self::from_parts(ENDPOINT, TOKEN, PUBKEY)
    }

    fn from_parts(
        endpoint: Option<&'static str>,
        token: Option<&'static str>,
        pubkey: Option<&'static str>,
    ) -> Option<Self> {
        if completeness(endpoint, token, pubkey) != Completeness::Complete {
            return None;
        }
        let (endpoint, token, pubkey) = (endpoint?, token?, pubkey?);
        // The endpoint is not secret (without the token it answers 404, and the release job prints
        // it), but an error naming it would add nothing the build log does not already say.
        let endpoint = match url::Url::parse(endpoint) {
            Ok(url) if url.scheme() == "https" => url,
            _ => {
                tracing::error!("updater: UPDATER_ENDPOINT is not an https URL; updates are off");
                return None;
            }
        };
        if !pubkey_is_valid(pubkey) {
            tracing::error!(
                "updater: UPDATER_PUBKEY is not a `tauri signer generate` public key; updates are off"
            );
            return None;
        }
        Some(Self {
            endpoint,
            token,
            pubkey,
        })
    }

    /// The `plugins.updater` block the plugin reads at registration. It refuses to start without
    /// one (its `pubkey` is required), so a family build puts it in the Tauri context at launch,
    /// from the same build-time value, instead of committing it to `tauri.conf.json`.
    pub(crate) fn plugin_config(&self) -> serde_json::Value {
        serde_json::json!({ "pubkey": self.pubkey })
    }
}

/// Only an installed bundle checks. A translocated copy runs from a read-only mount, so the
/// replacement would fail or ask for a password for nothing. A bare binary (`npm run dev`, a
/// `target/` build) has no bundle: the plugin would treat the binary's own directory as the app
/// and replace it.
fn may_check(exe_path: &str) -> bool {
    exe_path.contains(".app/Contents/MacOS/")
        && !crate::finder_extension::is_translocated_path(exe_path)
}

/// A build at the crate's version was not given a release version: see the module doc.
fn has_release_version(app_version: &str, crate_version: &str) -> bool {
    app_version != crate_version
}

/// Takes the sync gate for the install (see [`run_install`]). `false` when a sync holds it.
fn claim_sync_gate(sync_running: &AtomicBool) -> bool {
    sync_running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

/// How long to wait before the next check.
fn wait_after(check_succeeded: bool) -> Duration {
    if check_succeeded {
        CHECK_EVERY
    } else {
        RETRY_AFTER
    }
}

struct UpdaterState {
    config: UpdaterConfig,
    menu: Menu<Wry>,
    /// The tray item and the version it offers, once an update has been offered.
    offer: Mutex<Option<(String, MenuItem<Wry>)>>,
    installing: AtomicBool,
}

/// Starts checking, at launch and then every [`CHECK_EVERY`], when this is a family build. A found
/// update adds an item to `menu`.
pub(crate) fn start(app: &AppHandle, menu: &Menu<Wry>) {
    let Some(config) = UpdaterConfig::from_build() else {
        return;
    };
    let version = app.package_info().version.to_string();
    if !has_release_version(&version, env!("CARGO_PKG_VERSION")) {
        tracing::warn!(
            version,
            "updater: this build has no release version (it was not built from a tag); updates are off"
        );
        return;
    }
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !may_check(&exe) {
        tracing::info!(
            "updater: not checking, the app is not an installed bundle or is translocated"
        );
        return;
    }
    app.manage(UpdaterState {
        config,
        menu: menu.clone(),
        offer: Mutex::new(None),
        installing: AtomicBool::new(false),
    });
    let app = app.clone();
    std::thread::spawn(move || loop {
        let ok = tauri::async_runtime::block_on(check_and_offer(&app));
        let due = SystemTime::now() + wait_after(ok);
        while SystemTime::now() < due {
            std::thread::sleep(WAKE_EVERY);
        }
    });
}

/// The plugin's updater for this channel. The token goes only in a header marked sensitive, never
/// in a URL: the plugin's errors print URLs, and they reach the file log.
fn build_updater(app: &AppHandle, config: &UpdaterConfig) -> Result<Updater, String> {
    let mut auth = HeaderValue::from_str(&format!("Bearer {}", config.token))
        .map_err(|_| "UPDATER_GITHUB_TOKEN is not a valid header value".to_string())?;
    auth.set_sensitive(true);
    app.updater_builder()
        .timeout(CHECK_TIMEOUT)
        .endpoints(vec![config.endpoint.clone()])
        .and_then(|b| b.header(AUTHORIZATION, auth))
        .and_then(|b| b.build())
        .map_err(|e| e.to_string())
}

/// One check. `true` when the channel answered, whatever it said.
async fn check_and_offer(app: &AppHandle) -> bool {
    let state = app.state::<UpdaterState>();
    let updater = match build_updater(app, &state.config) {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!(error = %e, "updater: could not set up the check");
            return false;
        }
    };
    match updater.check().await {
        Ok(Some(update)) => {
            offer(app, &state, &update.version);
            true
        }
        Ok(None) => {
            tracing::info!(current = %app.package_info().version, "updater: up to date");
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, "updater: check failed");
            false
        }
    }
}

fn offer(app: &AppHandle, state: &UpdaterState, version: &str) {
    let mut offer = state.offer.lock().unwrap_or_else(|p| p.into_inner());
    if offer.as_ref().is_some_and(|(v, _)| v == version) {
        return;
    }
    let text = format!("Install update {version} and restart");
    let item = match offer.take() {
        Some((_, existing)) => existing.set_text(&text).map(|()| existing),
        None => MenuItem::with_id(
            app,
            crate::INSTALL_UPDATE_MENU_ID,
            &text,
            true,
            None::<&str>,
        )
        .and_then(|item| state.menu.insert(&item, 0).map(|()| item)),
    };
    match item {
        // Recorded only once the item is there, so a failed insert is offered again next time
        // instead of announcing an item that does not exist.
        Ok(item) => *offer = Some((version.to_string(), item)),
        Err(e) => {
            tracing::warn!(error = %e, "updater: could not offer the update in the menu");
            return;
        }
    }
    tracing::info!(version, "updater: update available");
    crate::sharing::notify(
        "DropboxSync update available",
        &format!("Version {version} is ready. Choose “{text}” in the menu bar icon."),
    );
}

/// The sync gate and the `installing` flag, held for one install. Dropping it clears both, so an
/// install that fails, returns early or panics (the plugin unwraps on our thread) never leaves sync
/// stopped for the rest of the process. [`InstallClaim::keep`] is for the relaunch only.
struct InstallClaim<'a> {
    gate: &'a AtomicBool,
    installing: &'a AtomicBool,
}

impl InstallClaim<'_> {
    /// Keeps both held: the process is about to end, and the new one starts with them clear.
    fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for InstallClaim<'_> {
    fn drop(&mut self) {
        self.gate.store(false, Ordering::Release);
        self.installing.store(false, Ordering::Release);
    }
}

/// What one press of the tray item came to.
#[derive(Debug, PartialEq, Eq)]
enum InstallOutcome {
    /// An install is already running; this press does nothing.
    AlreadyInstalling,
    /// A sync holds the gate; nothing was downloaded.
    SyncBusy,
    /// Installed. The gate is still held, and the caller relaunches.
    Installed,
    /// The channel no longer offers an update.
    Gone,
    Failed(String),
}

/// Runs `install` with the sync gate held, so no delta starts while the app downloads and is then
/// cut by the relaunch (`remote_longpoll::apply_and_drain` takes this gate on macOS too, and backs
/// off while it is held). The gate stays held only on [`InstallOutcome::Installed`].
fn run_install(
    sync_running: &AtomicBool,
    installing: &AtomicBool,
    install: impl FnOnce() -> Result<bool, String>,
) -> InstallOutcome {
    if installing.swap(true, Ordering::AcqRel) {
        return InstallOutcome::AlreadyInstalling;
    }
    if !claim_sync_gate(sync_running) {
        installing.store(false, Ordering::Release);
        return InstallOutcome::SyncBusy;
    }
    let claim = InstallClaim {
        gate: sync_running,
        installing,
    };
    match install() {
        Ok(true) => {
            claim.keep();
            InstallOutcome::Installed
        }
        Ok(false) => InstallOutcome::Gone,
        Err(e) => InstallOutcome::Failed(e),
    }
}

/// The tray item: install the offered update and relaunch. Off the menu-event thread.
pub(crate) fn install_from_menu(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let (Some(state), Some(app_state)) = (
            app.try_state::<UpdaterState>(),
            app.try_state::<crate::state::AppState>(),
        ) else {
            return;
        };
        let outcome = run_install(&app_state.sync_running, &state.installing, || {
            tauri::async_runtime::block_on(download_and_install(&app, &state.config))
        });
        match outcome {
            InstallOutcome::AlreadyInstalling => {}
            InstallOutcome::SyncBusy => crate::sharing::notify(
                "DropboxSync update",
                "Dropbox is syncing a change. Choose the update again in a moment.",
            ),
            InstallOutcome::Installed => {
                tracing::info!("updater: installed, relaunching");
                app.restart();
            }
            InstallOutcome::Gone => {
                tracing::info!("updater: the offered update is no longer available");
                if let Some((_, item)) =
                    state.offer.lock().unwrap_or_else(|p| p.into_inner()).take()
                {
                    if let Err(e) = state.menu.remove(&item) {
                        tracing::warn!(error = %e, "updater: could not remove the menu item");
                    }
                }
            }
            InstallOutcome::Failed(e) => {
                tracing::warn!(error = %e, "updater: install failed");
                crate::sharing::notify(
                    "DropboxSync update failed",
                    "The update could not be installed. DropboxSync keeps running this version.",
                );
            }
        }
    });
}

async fn download_and_install(app: &AppHandle, config: &UpdaterConfig) -> Result<bool, String> {
    let updater = build_updater(app, config)?;
    let Some(mut update) = updater.check().await.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    update.timeout = Some(DOWNLOAD_TIMEOUT);
    tracing::info!(version = %update.version, "updater: downloading and installing");
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://raw.githubusercontent.com/owner/updates/main/latest.json";
    /// A throwaway `tauri signer generate` public key (its private half was never kept).
    const PUBKEY_OK: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDVGQjAzRTRGRENCQzU3ClJXUlh2TnhQUHJCZkFNVCs0TS9MK1VmZkk2OEoxUkVNMFhpQjRENUoybndRMnhlMGxWTm5HYTFWCg==";

    #[test]
    fn none_set_is_an_ordinary_build() {
        assert_eq!(completeness(None, None, None), Completeness::Absent);
        assert_eq!(
            completeness(Some(""), Some(""), Some("")),
            Completeness::Absent
        );
        assert_eq!(build_problem(None, None, None), None);
    }

    #[test]
    fn all_set_is_a_family_build() {
        assert_eq!(
            completeness(Some(URL), Some("t"), Some("k")),
            Completeness::Complete
        );
        assert_eq!(build_problem(Some(URL), Some("t"), Some("k")), None);
    }

    #[test]
    fn any_one_or_two_set_is_refused() {
        let v = Some("x");
        for (a, b, c) in [
            (v, None, None),
            (None, v, None),
            (None, None, v),
            (v, v, None),
            (v, None, v),
            (None, v, v),
            (v, v, Some("")),
        ] {
            assert_eq!(
                completeness(a, b, c),
                Completeness::Partial,
                "{a:?} {b:?} {c:?}"
            );
            assert!(build_problem(a, b, c).is_some());
        }
    }

    #[test]
    fn whitespace_or_a_non_https_endpoint_fails_the_build() {
        assert!(build_problem(Some(URL), Some("tok\n"), Some("k")).is_some());
        assert!(build_problem(Some(URL), Some("t"), Some("k k")).is_some());
        assert!(build_problem(Some(" https://x/a"), Some("t"), Some("k")).is_some());
        assert!(build_problem(Some("http://x/latest.json"), Some("t"), Some("k")).is_some());
        assert!(build_problem(Some("https://"), Some("t"), Some("k")).is_some());
    }

    #[test]
    fn a_complete_build_with_a_real_pubkey_has_a_channel() {
        let cfg =
            UpdaterConfig::from_parts(Some(URL), Some("token"), Some(PUBKEY_OK)).expect("config");
        assert_eq!(cfg.endpoint.as_str(), URL);
        assert_eq!(cfg.token, "token");
    }

    #[test]
    fn no_channel_without_all_three_or_with_a_bad_value() {
        assert!(UpdaterConfig::from_parts(None, None, None).is_none());
        assert!(UpdaterConfig::from_parts(Some(URL), None, Some(PUBKEY_OK)).is_none());
        assert!(UpdaterConfig::from_parts(Some("https://"), Some("t"), Some(PUBKEY_OK)).is_none());
        assert!(UpdaterConfig::from_parts(Some(URL), Some("t"), Some("not-a-key")).is_none());
    }

    #[test]
    fn only_a_minisign_public_key_is_accepted() {
        assert!(pubkey_is_valid(PUBKEY_OK));
        let b64 = base64::engine::general_purpose::STANDARD;
        // The raw .pub file instead of its base64, as a hand-edited .env might hold.
        let raw = String::from_utf8(b64.decode(PUBKEY_OK).unwrap()).unwrap();
        assert!(!pubkey_is_valid(&raw));
        // Base64 of something that is not a key file.
        assert!(!pubkey_is_valid(
            &b64.encode("untrusted comment: x\nnot-base64!\n")
        ));
        assert!(!pubkey_is_valid(&b64.encode("hello")));
    }

    /// The plugin reads `plugins.updater` at registration and fails without a `pubkey`; the block
    /// injected at launch is what makes it start.
    #[test]
    fn the_injected_block_is_what_the_plugin_accepts() {
        let cfg = UpdaterConfig::from_parts(Some(URL), Some("t"), Some(PUBKEY_OK)).expect("config");
        let parsed: tauri_plugin_updater::Config =
            serde_json::from_value(cfg.plugin_config()).expect("plugin accepts the block");
        assert_eq!(parsed.pubkey, PUBKEY_OK);
        assert!(
            serde_json::from_value::<tauri_plugin_updater::Config>(serde_json::Value::Null)
                .is_err()
        );
    }

    #[test]
    fn only_an_installed_bundle_checks() {
        assert!(may_check(
            "/Applications/DropboxSyncDesktop.app/Contents/MacOS/dropbox_sync_desktop"
        ));
        assert!(!may_check(
            "/private/var/folders/x3/T/AppTranslocation/7187/d/DropboxSyncDesktop.app/Contents/MacOS/dropbox_sync_desktop"
        ));
        assert!(!may_check(
            "/Users/me/DropboxSync/apps/desktop/src-tauri/target/debug/dropbox_sync_desktop"
        ));
    }

    #[test]
    fn a_build_at_the_crate_version_does_not_check() {
        assert!(!has_release_version("0.1.0", "0.1.0"));
        assert!(has_release_version("0.1.0-beta.3", "0.1.0"));
    }

    #[test]
    fn the_install_holds_the_sync_gate() {
        let gate = AtomicBool::new(false);
        assert!(claim_sync_gate(&gate));
        assert!(
            gate.load(Ordering::Acquire),
            "the gate is held by the install"
        );
        assert!(!claim_sync_gate(&gate), "a held gate is not taken twice");
    }

    fn flags() -> (AtomicBool, AtomicBool) {
        (AtomicBool::new(false), AtomicBool::new(false))
    }

    #[test]
    fn an_installed_update_keeps_the_gate_until_the_relaunch() {
        let (gate, installing) = flags();
        let outcome = run_install(&gate, &installing, || {
            assert!(
                gate.load(Ordering::Acquire),
                "the download runs with the gate held"
            );
            Ok(true)
        });
        assert_eq!(outcome, InstallOutcome::Installed);
        assert!(
            gate.load(Ordering::Acquire),
            "no delta may start before the relaunch"
        );
        assert!(installing.load(Ordering::Acquire));
    }

    #[test]
    fn an_install_that_does_not_relaunch_gives_the_gate_back() {
        for (result, expected) in [
            (Ok(false), InstallOutcome::Gone),
            (
                Err("boom".to_string()),
                InstallOutcome::Failed("boom".to_string()),
            ),
        ] {
            let (gate, installing) = flags();
            let outcome = run_install(&gate, &installing, || {
                assert!(
                    gate.load(Ordering::Acquire),
                    "the download runs with the gate held"
                );
                result
            });
            assert_eq!(outcome, expected);
            assert!(!gate.load(Ordering::Acquire), "sync resumes");
            assert!(
                !installing.load(Ordering::Acquire),
                "the item can be chosen again"
            );
        }
    }

    #[test]
    fn a_panicking_install_gives_the_gate_back() {
        let (gate, installing) = flags();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_install(&gate, &installing, || panic!("the plugin unwrapped"))
        }));
        assert!(panicked.is_err());
        assert!(
            !gate.load(Ordering::Acquire),
            "sync is not stopped for good"
        );
        assert!(!installing.load(Ordering::Acquire));
    }

    #[test]
    fn a_running_sync_stops_the_install_before_any_download() {
        let (gate, installing) = flags();
        gate.store(true, Ordering::Release);
        let outcome = run_install(&gate, &installing, || panic!("must not download"));
        assert_eq!(outcome, InstallOutcome::SyncBusy);
        assert!(gate.load(Ordering::Acquire), "the sync keeps its gate");
        assert!(!installing.load(Ordering::Acquire));
    }

    #[test]
    fn a_second_press_during_an_install_does_nothing() {
        let (gate, installing) = flags();
        installing.store(true, Ordering::Release);
        let outcome = run_install(&gate, &installing, || panic!("must not download"));
        assert_eq!(outcome, InstallOutcome::AlreadyInstalling);
        assert!(!gate.load(Ordering::Acquire), "the gate was not taken");
        assert!(
            installing.load(Ordering::Acquire),
            "the running install keeps its flag"
        );
    }

    #[test]
    fn a_failed_check_is_retried_sooner() {
        assert_eq!(wait_after(true), CHECK_EVERY);
        assert_eq!(wait_after(false), RETRY_AFTER);
        assert!(RETRY_AFTER < CHECK_EVERY);
    }
}
