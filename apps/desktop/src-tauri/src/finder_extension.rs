//! Whether macOS is running the app from a place where Finder integration may not work.
//!
//! The one condition detected is **App Translocation** (DBSYNC-88): a quarantined app runs from a
//! randomised read-only copy. The File Provider README says the extension is not found from such a copy;
//! this is not verified on a live run here. On macOS the UI asks the user to move the app. The module and type keep their names from the Finder Sync extension they reported on until
//! DBSYNC-123, because the serialized `finderExtension` field is the contract with the UI.

use serde::Serialize;

/// What the UI should say about Finder integration.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum FinderExtensionState {
    /// The app is running under **App Translocation** (DBSYNC-88): from a randomised read-only copy
    /// rather than the installed app. Moving the app is a one-gesture fix.
    Translocated,
    /// Nothing to say. Always the answer off macOS.
    NotApplicable,
}

/// Whether `exe_path` is an executable macOS relocated into a translocation mount.
///
/// A pure predicate on the path so it is unit-testable. The condition it encodes was measured,
/// not assumed — the instrumented build on the affected Mac logged this executable path while
/// the app insisted its (since removed) Finder Sync extension was off:
///
/// ```text
/// /private/var/folders/x3/…/T/AppTranslocation/71877875-…/d/DropboxSyncDesktop.app/Contents/MacOS/dropbox_sync_desktop
/// ```
///
/// `Security.framework` exposes `SecTranslocateIsTranslocatedURL`, which would be the documented
/// route. It is a C API needing CFURL bridging for one boolean, and the path marker is stable,
/// observable and already in the logs. Recorded as the alternative in case this ever proves
/// insufficient — not dismissed for convenience.
pub(crate) fn is_translocated_path(exe_path: &str) -> bool {
    exe_path.contains("/AppTranslocation/")
}

#[cfg(test)]
mod tests {
    use super::FinderExtensionState;

    /// Pins the wire format against `FinderExtensionState` in `apps/desktop/src/types.ts`.
    ///
    /// Nothing else checks this seam. The frontend compares these values as string literals,
    /// so renaming a variant here — or changing the serde casing — would make every comparison
    /// silently false: no banner, no error, no failing build, in either language. That is the
    /// same shape of defect as the one this ticket exists for, so it gets a test rather than a
    /// convention.
    #[test]
    fn serialized_names_match_the_typescript_union() {
        let wire = |s: FinderExtensionState| serde_json::to_string(&s).unwrap();
        assert_eq!(wire(FinderExtensionState::Translocated), "\"translocated\"");
        assert_eq!(
            wire(FinderExtensionState::NotApplicable),
            "\"notApplicable\""
        );
    }

    /// The exact path the instrumented build logged on the machine that reproduced DBSYNC-88.
    /// Pinned verbatim: this is the observation the whole fix rests on, and a predicate that
    /// stopped matching it would leave a translocated user with no explanation.
    #[test]
    fn the_measured_translocated_path_is_detected() {
        assert!(super::is_translocated_path(
            "/private/var/folders/x3/q_hpnkb90ml773pg2cc4lvd80000gn/T/AppTranslocation/\
             71877875-BD67-4094-8873-AED79F8EF913/d/DropboxSyncDesktop.app/Contents/MacOS/\
             dropbox_sync_desktop"
        ));
    }

    /// Ordinary install locations must NOT be mistaken for translocation. Without this the fix
    /// could pass as "no banner ever", which is the failure mode the ticket calls out.
    #[test]
    fn normal_install_locations_are_not_translocated() {
        for path in [
            "/Applications/DropboxSyncDesktop.app/Contents/MacOS/dropbox_sync_desktop",
            "/Users/someone/Applications/DropboxSyncDesktop.app/Contents/MacOS/dropbox_sync_desktop",
            "/Users/someone/Work/DropboxSync/apps/desktop/src-tauri/target/release/dropbox_sync_desktop",
            // A folder a user happened to name after the mechanism is still not a translocation
            // mount: the marker is a path COMPONENT, and this one is not.
            "/Users/someone/AppTranslocationNotes/DropboxSyncDesktop.app/Contents/MacOS/app",
        ] {
            assert!(!super::is_translocated_path(path), "misdetected: {path}");
        }
    }
}
