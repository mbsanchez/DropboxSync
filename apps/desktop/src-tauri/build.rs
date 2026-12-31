fn main() {
    // `file_provider.rs` looks up `NSFileProviderManager` / `NSFileProviderDomain`, which live in
    // FileProvider.framework. Without this the classes are not registered and `AnyClass::get` returns
    // None, a silent failure rather than a link error (DBSYNC-95).
    #[cfg(target_os = "macos")]
    println!("cargo:rustc-link-lib=framework=FileProvider");
    // ServiceManagement.framework: `SMAppService`, the login item (DBSYNC-95). The same silent `None`.
    #[cfg(target_os = "macos")]
    println!("cargo:rustc-link-lib=framework=ServiceManagement");

    // `app_group.rs` bakes the App Group id in with `option_env!("APPLE_TEAM_ID")` (DBSYNC-97). Cargo
    // already tracks `option_env!` for the crate being compiled, so this line is belt and braces: it
    // also re-runs this build script, and keeps the dependency visible in one place.
    println!("cargo:rerun-if-env-changed=APPLE_TEAM_ID");
    // DBSYNC-39: the family update channel, baked in by `updater.rs` through `option_env!`.
    println!("cargo:rerun-if-env-changed=UPDATER_ENDPOINT");
    println!("cargo:rerun-if-env-changed=UPDATER_GITHUB_TOKEN");
    println!("cargo:rerun-if-env-changed=UPDATER_PUBKEY");

    tauri_build::build()
}
