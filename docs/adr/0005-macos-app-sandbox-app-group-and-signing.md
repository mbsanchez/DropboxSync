# ADR-0005: macOS App Sandbox, Hardened Runtime, a shared App Group, and environment-driven signing

## Status

**Accepted** (2026-08-19, DBSYNC-76; amended by DBSYNC-97).

**Moved here 2026-12-24 (DBSYNC-123)** from the README of the Finder Sync extension, which was removed. The
rules are unchanged; the text now describes the File Provider extension, the only appex in the macOS bundle.
Builds on [ADR-0003](0003-macos-file-provider.md) and
[ADR-0004](0004-host-is-the-single-dropbox-client.md). Written in English, per the repository policy.

## Context

The macOS app is distributed with Developer ID, not through the App Store. It is a host app plus one app
extension, and the two are separate processes that share data: the extension reads the host's projection of the
Dropbox tree in `app.db` and exchanges files with the host (ADR-0004).

Developer ID distribution needs Hardened Runtime and notarization, not App Sandbox. That says nothing about
whether macOS will *register* an extension. Without `com.apple.security.app-sandbox`, macOS silently refused to
register this app's first extension (Finder Sync): it never appeared in System Settings, `pluginkit` listed no
entry for it and Finder never loaded it. There was no error anywhere: not in Console, not from `codesign`, not
from `pluginkit`. Adding the entitlement made registration work immediately. Every File Provider extension on a
reference Mac is sandboxed (Dropbox's replicated appex, OneDrive's).

A sandboxed extension cannot read the host's real `~/Library/Application Support`.

## Decision

### Sandbox, Hardened Runtime and the App Group

The extension **is sandboxed** and Hardened Runtime stays on. It has no network entitlement (ADR-0004). The host
and the extension both carry `com.apple.security.application-groups = [<TEAM_ID>.com.dropboxsyncdesktop]`. On
macOS the host's whole data directory (`app.db`, logs, the exchange directory) is
`<group container>/Library/Application Support/DropboxSyncDesktop/`, where the group container is
`~/Library/Group Containers/<TEAM_ID>.com.dropboxsyncdesktop/`. The container is outside both sandboxes, so
neither needs a temporary exception. The group is shared, not a copy: `db::app_data_dir()` resolves into the
container.

**Why an App Group, and why it is team-prefixed.** The first way to let a sandboxed extension read the host's
data (DBSYNC-76) was a read-only `temporary-exception.files.home-relative-path.read-only` entitlement plus
`getpwuid(getuid())` to bypass the container redirection of Foundation's home APIs. It worked, but the exception
is not accepted on the Mac App Store and it left the extension depending on a path outside its sandbox.
DBSYNC-97 replaced it. A group id that starts with the signing team (`<TEAM_ID>.`) has needed no provisioning
profile and no registration with Apple so far: Dropbox ships a notarized appex that way. DBSYNC-97 checked it on
the host and the Finder Sync appex, which has since been removed: `codesign` showed the entitlement on both
binaries with no profile, notarization accepted that combination and the container materialized at runtime with
no profile and no permission dialog (DBSYNC-97 Slice 3, #229 / PR #230, QA on the maintainer's Mac). Those
observations were made before the File Provider appex existed.

### The team ID is not kept in the tree

A team ID is not a secret: it is stamped into every signed binary. The literal one was removed from this public
repository as a maintainer's choice (hygiene, and so that forks build with their own team). Older commits
contain it; history is not rewritten. The entitlements files in git hold the token `__APP_GROUP_ID__`.
`scripts/render-entitlements.mjs` substitutes `<APPLE_TEAM_ID>.com.dropboxsyncdesktop` into gitignored copies at
build time (the host's goes through `tauri-before-build.mjs`, the extension's through `build-appex.sh`). With no
`APPLE_TEAM_ID`, or with `APPLE_SIGNING_IDENTITY` unset, empty or `-` (ad-hoc), the whole `application-groups`
key is dropped rather than signed bare. The same renderer serves both, so the host and the appex always agree.

### A working macOS build needs a team and a real identity

It needs both `APPLE_TEAM_ID` and a real `APPLE_SIGNING_IDENTITY`. `tauri.conf.json` keeps
`signingIdentity: "-"`, so an ad-hoc `dev:mac` or `bundle:dev` with only `APPLE_TEAM_ID` exported renders no
group and warns.

Foundation returns a container URL even for a group the process is not entitled to (and using it can raise the
"access data from other apps" prompt), so the host does not trust that URL: `app_group::container_path()` first
reads the process's own signed `com.apple.security.application-groups` entitlement and returns `None` unless it
contains the build's group. A host without the group (every ad-hoc or team-less `bundle:dev`) therefore never
touches the container and fails at startup with an error naming `APPLE_TEAM_ID`, because it never falls back to
a directory the extension cannot read. At startup the app logs which groups its signature carries and whether
the expected one was found ("App Group entitlement check").

The extension makes no such entitlement check. It takes the group id from `DBSyncAppGroupID` in its
`Info.plist`; with no id, or no container URL, every read fails as `ReadFailure.noContainer`. Getting a URL does
not prove the process is entitled to the group.

Export `APPLE_TEAM_ID` and `APPLE_SIGNING_IDENTITY` (see *Signing* below), or put `APPLE_TEAM_ID` in the
gitignored `apps/desktop/.env`.

### The release workflow checks the result

It refuses an invalid team before building. Between build and notarization, and again on the finished artifacts,
`scripts/check-bundle-appexes.sh` requires `Contents/PlugIns` to hold the File Provider appex and nothing else
(CI runs it on the `bundle:dev` app too). Before notarizing it also runs `scripts/check-app-groups.mjs`: the host and every nested appex must
carry exactly `<TeamIdentifier>.com.dropboxsyncdesktop`, and each appex `Info.plist` `DBSyncAppGroupID` must
equal the group in its own entitlements.

### The entitlements path is content-addressed

`build-appex.sh` renders the entitlements and copies them to
`build/entitlements-<first 16 hex of sha256>/DropboxSyncFileProvider.entitlements`. `xcodebuild` records the
entitlements file's modification time and fails the next build with "Entitlements file ... was modified during
the build" if the same path is rewritten (for example when the team changes). A new content yields a new path,
and an unchanged one is never rewritten.

### Entitlements are a property of the shipped artifact

They are not a property of the sources, and the two can diverge: `xcodebuild` injects
`com.apple.security.get-task-allow` unless told not to, which is why `build-appex.sh` disables that injection on
every path, signed or ad-hoc. Check the product, never the project file:

```bash
codesign -d --entitlements - build/DropboxSyncFileProvider.appex
```

A signed build must print the sandbox key and the application group, and no build may print `get-task-allow`:
notarization refuses that outright. If it appears, the appex was built by something other than that script (a
plain `xcodebuild`, or Xcode.app) and must not be shipped.

### Signing: environment-driven, never committed

Nothing in the repository names a real identity. Two committed values look like they might, and both are
deliberate fallbacks rather than pins:

- `tauri.conf.json` keeps `bundle.macOS.signingIdentity: "-"` (ad-hoc). **`APPLE_SIGNING_IDENTITY` wins over
  it**: tauri-cli reads the environment variable first and falls back to the config key only when it is unset
  (`interface/rust.rs`, verified in 2.10.1). The `"-"` must stay: `tauri-bundler` skips its entire signing block
  when no identity resolves, so removing it would leave unsigned builds with no signature and no `CodeResources`
  seal over `Contents/PlugIns/*.appex`.
- `project.pbxproj` keeps `DEVELOPMENT_TEAM = ""`. `build-appex.sh` passes the team to `xcodebuild` as a
  command-line override, which takes precedence, so a committed team id would buy nothing. **Do not set the Team
  under Signing & Capabilities in Xcode**: the GUI writes `DEVELOPMENT_TEAM` into the committed project file.

For a signed build, export both; the same team must be used for the app and the extension:

```bash
export APPLE_SIGNING_IDENTITY="Developer ID Application: Your Name (<TEAM_ID>)"   # host app, read by tauri build
export APPLE_TEAM_ID=<TEAM_ID>                                                    # appex build + notarization
npm run build:file-provider   # appex only
npm run tauri build           # host and appex
```

Three things about `build-appex.sh` that are easy to get wrong:

1. **A team alone is not enough: it breaks the build.** The project uses `CODE_SIGN_STYLE = Automatic`, and
   automatic signing resolves a *development* certificate for a build action. With a team set and no **Mac
   Development** certificate in the keychain (which a Developer ID-only account never has), xcodebuild fails
   with `No signing certificate "Mac Development" found`. The script therefore switches to
   `CODE_SIGN_STYLE=Manual` and names `CODE_SIGN_IDENTITY` explicitly whenever a team is present. Override it
   with `APPEX_CODE_SIGN_IDENTITY` if you need something other than `Developer ID Application`.
2. **`xcodebuild build` injects `com.apple.security.get-task-allow`** by default
   (`CODE_SIGN_INJECT_BASE_ENTITLEMENTS`). That is a debugging entitlement: notarization refuses it outright,
   and it defeats part of Hardened Runtime. The script sets it to `NO`.
3. **Xcode signs with `--timestamp=none`**, while notarization requires a secure TSA timestamp on every nested
   bundle. The script passes `OTHER_CODE_SIGN_FLAGS=--timestamp`.

Points 2 and 3 are not optional polish, because **this signature is final**: Tauri does not re-sign the appex.
`copy_custom_files_to_bundle()` (`tauri-bundler` 2.8.1, `bundle/macos/app.rs`) places it into
`Contents/PlugIns/` without adding it to the bundler's `sign_paths`, and the `codesign` invocation itself (which
lives in `tauri-macos-sign` 2.3.3, not in the bundler) carries no `--deep`. Whatever is wrong here reaches Apple
unchanged. Worse, once an identity resolves *and* notarization credentials are present, the bundler submits
automatically, so a bad signature goes to Apple without anyone asking for it.

With neither variable exported the appex is ad-hoc signed (`Signature=adhoc`, `TeamIdentifier=not set`), which
is correct for development and for CI, and cannot be notarized.

## Consequences

- A build without a team or a real identity compiles but cannot run: the host has no data directory.
- The signing flags live in one build script; `scripts/appex-scripts.test.mjs` fails if it loses one of them.
- A second appex would need its own signing, the same group and a change to `scripts/check-bundle-appexes.sh`.

## Rejected: no App Sandbox

The original decision (DBSYNC-72, 2026-08-19) held that the extension should carry no entitlements at all,
because App Sandbox is mandatory only for the App Store. That is correct about *distribution* and irrelevant to
*registration*, which is what actually broke. It also claimed to be "verified rather than assumed" on the
strength of a test run outside a container, which could not fail because it never exercised the sandboxed case.
