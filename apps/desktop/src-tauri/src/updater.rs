//! The family update channel (DBSYNC-39). macOS only.
//!
//! The code repository publishes nothing: everyone builds the app with their own Dropbox secrets.
//! A build made for the maintainer's family can carry an updater. It reads a **private** GitHub
//! repository that holds only update artifacts and `latest.json`, with a read-only token sent as
//! the `Authorization` header. The token can be pulled out of the binary; it grants read access to
//! binaries the holder already has, and nothing else.
//!
//! The updater exists only in a build made with all three of `UPDATER_ENDPOINT`,
//! `UPDATER_GITHUB_TOKEN` and `UPDATER_PUBKEY` set. With none of them, it is never registered: no
//! request, no menu item. With one or two of them, the build fails (the assertion below), so a
//! typo cannot ship an app that silently never updates.
//!
//! Nothing here is reachable from the webview: no capability grants the plugin's commands, and the
//! endpoint and token never leave Rust.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use tauri::http::header::AUTHORIZATION;
use tauri::http::HeaderValue;
use tauri::menu::{Menu, MenuItem};
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_updater::{Updater, UpdaterExt};
use zeroize::Zeroizing;

/// The tray menu item that installs an offered update.
pub(crate) const INSTALL_MENU_ID: &str = "install_update";

/// How often a running app looks again, after the check at launch.
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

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

const _: () = assert!(
    !matches!(completeness(ENDPOINT, TOKEN, PUBKEY), Completeness::Partial),
    "UPDATER_ENDPOINT, UPDATER_GITHUB_TOKEN and UPDATER_PUBKEY must be set together or not at all (DBSYNC-39)"
);

/// The channel a family build talks to. Deliberately not `Debug`: it holds the token.
pub(crate) struct UpdaterConfig {
    endpoint: url::Url,
    token: Zeroizing<String>,
    pubkey: String,
}

impl UpdaterConfig {
    /// The values baked into this build, or `None` for a build without an updater.
    pub(crate) fn from_build() -> Option<Self> {
        Self::from_parts(ENDPOINT, TOKEN, PUBKEY)
    }

    fn from_parts(
        endpoint: Option<&str>,
        token: Option<&str>,
        pubkey: Option<&str>,
    ) -> Option<Self> {
        if completeness(endpoint, token, pubkey) != Completeness::Complete {
            return None;
        }
        let (endpoint, token, pubkey) = (endpoint?, token?, pubkey?);
        // The plugin refuses plain http in release builds anyway; failing here says why. The
        // endpoint is logged by neither branch: it is not secret, but it names the channel.
        let endpoint = match url::Url::parse(endpoint) {
            Ok(url) if url.scheme() == "https" => url,
            _ => {
                tracing::error!("updater: UPDATER_ENDPOINT is not an https URL; updates are off");
                return None;
            }
        };
        Some(Self {
            endpoint,
            token: Zeroizing::new(token.to_string()),
            pubkey: pubkey.to_string(),
        })
    }

    /// The `plugins.updater` block the plugin reads at registration. It refuses to start without
    /// one (its `pubkey` is required), so a family build puts it in the Tauri context at launch,
    /// from the same build-time value, instead of committing it to `tauri.conf.json`.
    pub(crate) fn plugin_config(&self) -> serde_json::Value {
        serde_json::json!({ "pubkey": self.pubkey })
    }
}

/// No check from a translocated copy: it runs from a read-only mount, so the replacement would fail
/// or ask for an administrator password for nothing.
fn may_check(exe_path: &str) -> bool {
    !crate::finder_extension::is_translocated_path(exe_path)
}

/// No install while a sync cycle runs. On macOS no cycle runs at all (`platform::sidecar_pipeline`):
/// Finder's writes go through the File Provider, which keeps any change the host did not answer and
/// asks again (`file_provider_writes`), so relaunching the host mid-write loses nothing.
fn may_install(sync_running: bool) -> bool {
    !sync_running
}

struct UpdaterState {
    config: UpdaterConfig,
    menu: Menu<Wry>,
    /// The tray item, once an update has been offered.
    item: Mutex<Option<MenuItem<Wry>>>,
    /// The version last offered, so each version is announced once.
    offered: Mutex<Option<String>>,
    installing: AtomicBool,
}

/// Starts checking, at launch and every [`CHECK_EVERY`], when this is a family build. A found update
/// adds an item to `menu`.
pub(crate) fn start(app: &AppHandle, menu: &Menu<Wry>) {
    let Some(config) = UpdaterConfig::from_build() else {
        return;
    };
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !may_check(&exe) {
        tracing::info!("updater: not checking, the app runs from a translocated copy");
        return;
    }
    app.manage(UpdaterState {
        config,
        menu: menu.clone(),
        item: Mutex::new(None),
        offered: Mutex::new(None),
        installing: AtomicBool::new(false),
    });
    let app = app.clone();
    std::thread::spawn(move || loop {
        tauri::async_runtime::block_on(check_and_offer(&app));
        std::thread::sleep(CHECK_EVERY);
    });
}

/// The plugin's updater for this channel. The token goes only in a header marked sensitive, never in
/// a URL: the plugin's errors print URLs, and they reach the file log.
fn build_updater(app: &AppHandle, config: &UpdaterConfig) -> Result<Updater, String> {
    let bearer = Zeroizing::new(format!("Bearer {}", config.token.as_str()));
    let mut auth = HeaderValue::from_str(&bearer)
        .map_err(|_| "UPDATER_GITHUB_TOKEN is not a valid header value".to_string())?;
    auth.set_sensitive(true);
    app.updater_builder()
        .endpoints(vec![config.endpoint.clone()])
        .and_then(|b| b.header(AUTHORIZATION, auth))
        .and_then(|b| b.build())
        .map_err(|e| e.to_string())
}

async fn check_and_offer(app: &AppHandle) {
    let state = app.state::<UpdaterState>();
    let updater = match build_updater(app, &state.config) {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!(error = %e, "updater: could not set up the check");
            return;
        }
    };
    match updater.check().await {
        Ok(Some(update)) => offer(app, &state, &update.version),
        Ok(None) => tracing::info!(current = %app.package_info().version, "updater: up to date"),
        Err(e) => tracing::warn!(error = %e, "updater: check failed"),
    }
}

fn offer(app: &AppHandle, state: &UpdaterState, version: &str) {
    {
        let mut offered = state.offered.lock().unwrap_or_else(|p| p.into_inner());
        if offered.as_deref() == Some(version) {
            return;
        }
        *offered = Some(version.to_string());
    }
    tracing::info!(version, "updater: update available");
    let text = format!("Install update {version} and restart");
    let mut item = state.item.lock().unwrap_or_else(|p| p.into_inner());
    match item.as_ref() {
        Some(existing) => {
            if let Err(e) = existing.set_text(&text) {
                tracing::warn!(error = %e, "updater: could not update the menu item");
            }
        }
        None => match MenuItem::with_id(app, INSTALL_MENU_ID, &text, true, None::<&str>) {
            Ok(new_item) => match state.menu.insert(&new_item, 0) {
                Ok(()) => *item = Some(new_item),
                Err(e) => tracing::warn!(error = %e, "updater: could not add the menu item"),
            },
            Err(e) => tracing::warn!(error = %e, "updater: could not create the menu item"),
        },
    }
    crate::sharing::notify(
        "DropboxSync update available",
        &format!("Version {version} is ready. Choose “{text}” in the menu bar icon."),
    );
}

/// The tray item: install the offered update and relaunch. Off the menu-event thread.
pub(crate) fn install_from_menu(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let Some(state) = app.try_state::<UpdaterState>() else {
            return;
        };
        let sync_running = app
            .try_state::<crate::state::AppState>()
            .map(|s| s.sync_running.load(Ordering::Acquire))
            .unwrap_or(false);
        if !may_install(sync_running) {
            crate::sharing::notify(
                "DropboxSync update",
                "A sync is running. Choose the update again when it finishes.",
            );
            return;
        }
        if state.installing.swap(true, Ordering::AcqRel) {
            return;
        }
        match tauri::async_runtime::block_on(download_and_install(&app, &state.config)) {
            Ok(true) => {
                tracing::info!("updater: installed, relaunching");
                app.restart();
            }
            Ok(false) => {
                tracing::info!("updater: the offered update is no longer available");
                state.installing.store(false, Ordering::Release);
            }
            Err(e) => {
                tracing::warn!(error = %e, "updater: install failed");
                crate::sharing::notify(
                    "DropboxSync update failed",
                    "The update could not be installed. DropboxSync keeps running this version.",
                );
                state.installing.store(false, Ordering::Release);
            }
        }
    });
}

async fn download_and_install(app: &AppHandle, config: &UpdaterConfig) -> Result<bool, String> {
    let updater = build_updater(app, config)?;
    let Some(update) = updater.check().await.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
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

    #[test]
    fn none_set_is_an_ordinary_build() {
        assert_eq!(completeness(None, None, None), Completeness::Absent);
        assert_eq!(
            completeness(Some(""), Some(""), Some("")),
            Completeness::Absent
        );
    }

    #[test]
    fn all_set_is_a_family_build() {
        assert_eq!(
            completeness(Some(URL), Some("t"), Some("k")),
            Completeness::Complete
        );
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
        }
    }

    #[test]
    fn a_complete_https_build_has_a_channel() {
        let cfg = UpdaterConfig::from_parts(Some(URL), Some("token"), Some("key")).expect("config");
        assert_eq!(cfg.endpoint.as_str(), URL);
        assert_eq!(cfg.token.as_str(), "token");
    }

    #[test]
    fn no_channel_without_all_three_or_over_plain_http() {
        assert!(UpdaterConfig::from_parts(None, None, None).is_none());
        assert!(UpdaterConfig::from_parts(Some(URL), None, Some("key")).is_none());
        assert!(UpdaterConfig::from_parts(
            Some("http://example.com/latest.json"),
            Some("t"),
            Some("k")
        )
        .is_none());
        assert!(UpdaterConfig::from_parts(Some("not a url"), Some("t"), Some("k")).is_none());
    }

    /// The plugin reads `plugins.updater` at registration and fails without a `pubkey`; the block
    /// injected at launch is what makes it start.
    #[test]
    fn the_injected_block_is_what_the_plugin_accepts() {
        let cfg = UpdaterConfig::from_parts(Some(URL), Some("t"), Some("the-key")).expect("config");
        let parsed: tauri_plugin_updater::Config =
            serde_json::from_value(cfg.plugin_config()).expect("plugin accepts the block");
        assert_eq!(parsed.pubkey, "the-key");
        assert!(
            serde_json::from_value::<tauri_plugin_updater::Config>(serde_json::Value::Null)
                .is_err()
        );
    }

    #[test]
    fn a_translocated_copy_does_not_check() {
        assert!(!may_check(
            "/private/var/folders/x3/T/AppTranslocation/7187/d/DropboxSyncDesktop.app/Contents/MacOS/dropbox_sync_desktop"
        ));
        assert!(may_check(
            "/Applications/DropboxSyncDesktop.app/Contents/MacOS/dropbox_sync_desktop"
        ));
    }

    /// `lib.rs` matches this id as a literal, because its menu handler is compiled on every
    /// platform and this module only on macOS.
    #[test]
    fn the_menu_handler_matches_this_id() {
        assert_eq!(INSTALL_MENU_ID, "install_update");
    }

    #[test]
    fn no_install_while_a_sync_runs() {
        assert!(!may_install(true));
        assert!(may_install(false));
    }
}
