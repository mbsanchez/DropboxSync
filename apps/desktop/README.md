# Dropbox Sync Desktop

Desktop client built with Tauri + React + Rust for Dropbox synchronization, with:

- OAuth2 (PKCE + refresh token persistence in keychain)
- Local index + remote index + queued sync jobs
- Tray-first UX
- `.cloudsc` placeholder support
- macOS File Provider extension (`.appex`)
- Native shell overlay scaffolding:
  - Windows Explorer overlay contract docs

## Project structure

- `src/`: React UI (Vite)
- `src-tauri/src/`: Rust backend (sync engine, Dropbox API, storage, commands)
- `src-tauri/src/overlay_state.rs`: computes `overlay_state.json` for native overlays (not on macOS)
- `native/macos/FileProviderExtension/`: File Provider extension project + build script
- `native/windows/shell-overlay/`: Windows overlay implementation notes
- `scripts/tauri-before-build.mjs`: pre-bundle hook for frontend + File Provider extension

## Requirements

- Node.js 18+
- Rust toolchain
- On macOS:
  - Xcode Command Line Tools for standard Rust/Tauri builds
  - Full Xcode for File Provider extension (`.appex`) builds

## Install

From repo root:

```bash
npm install
```

Or from this workspace:

```bash
cd apps/desktop
npm install
```

## Environment variables (`.env`)

Create `apps/desktop/.env` from the example:

```bash
cp .env.example .env
```

Required:

- `DROPBOX_APP_KEY`

How to create `DROPBOX_APP_KEY`:

1. Open [Dropbox App Console](https://www.dropbox.com/developers/apps) and click **Create app**.
2. Choose **Scoped access** and **Full Dropbox** (or **App folder**, depending on your product scope).
3. Name the app and create it.
4. In **Settings**, copy the **App key** value.
5. Paste it into `apps/desktop/.env` as `DROPBOX_APP_KEY=...`.
6. In the same app settings, add this exact OAuth redirect URI:
   - `http://localhost:53682/callback`
7. Ensure required scopes are enabled (minimum: account info + files metadata/content according to your sync features), then save.

Optional (defaults to localhost callback):

- `DROPBOX_REDIRECT_URI=http://localhost:53682/callback`

Notes:

- `npm run tauri` and `npm run bundle:dev` automatically load `.env`.
- Values are embedded at compile time for the Rust binary (`option_env!`), so after changing `.env`, rebuild the app.

## Development

From repo root:

```bash
npm --workspace apps/desktop run tauri dev
```

Or from `apps/desktop`:

```bash
npm run tauri dev
```

## Build

### App bundle (desktop)

From repo root:

```bash
npm --workspace apps/desktop run bundle:dev
```

From `apps/desktop`:

```bash
npm run bundle:dev
```

`beforeBuildCommand` runs `npm run tauri:before-build`, which does:

1. `npm run build` (frontend)
2. on macOS only: renders the host entitlements, then `npm run build:file-provider`

### File Provider extension only (macOS)

```bash
npm run build:file-provider
```

Output:

- `native/macos/FileProviderExtension/build/DropboxSyncFileProvider.appex`

Optional:

```bash
CONFIGURATION=Debug npm run build:file-provider
APPLE_TEAM_ID=<TEAM_ID> npm run build:file-provider
```

See `native/macos/FileProviderExtension/README.md`.

## Native overlay integration

### Shared overlay state contract

The Rust backend writes:

- Windows: `%LOCALAPPDATA%\\DropboxSyncDesktop\\overlay_state.json`

macOS writes no `overlay_state.json` (DBSYNC-98): Finder shows sync state natively through File Provider.

Schema summary:

- `version`
- `updated_at`
- `sync_folder`
- `paths: { "<relative_path>": "synced|out_of_sync|syncing" }`

### macOS Finder

- `bundle.macOS.files` in `src-tauri/tauri.conf.json` copies the built `.appex` into:
  - `DropboxSyncDesktop.app/Contents/PlugIns/DropboxSyncFileProvider.appex`

A working macOS build needs `APPLE_TEAM_ID` (it names the App Group) and the signing identity (`APPLE_SIGNING_IDENTITY`). Put `APPLE_TEAM_ID` in `apps/desktop/.env` (gitignored; see `.env.example`) or export it. Without it, or in an unsigned or ad-hoc build (`tauri dev`, `bundle:dev` without an identity) whose entitlements lack the group, the app fails at startup because it cannot resolve its data directory (it checks its own signature first and never touches the container). Team ID and signing rules: see [ADR-0005](../../docs/adr/0005-macos-app-sandbox-app-group-and-signing.md). The data directory (`app.db`, logs, the File Provider exchange directory) is `<group container>/Library/Application Support/DropboxSyncDesktop/`, where the group container is `~/Library/Group Containers/<TEAM_ID>.com.dropboxsyncdesktop/`.

### Windows Explorer

- See `native/windows/shell-overlay/README.md`
- COM overlay DLL implementation and installer registration are still pending

### Windows `.cloudsc` association (open / hydrate)

- `bundle.fileAssociations` in `src-tauri/tauri.conf.json` is applied when you build an **NSIS** or **MSI** installer (`tauri build` with those targets). A release `.exe` only (e.g. `npm run bundle:win` with `--no-bundle`) does **not** register file types; install the generated installer to get “Open with” / default app for `.cloudsc`.
- **Portable testing (no installer):** on each launch the app registers a **per-user** association under `HKCU\Software\Classes` pointing `.cloudsc` at the **current** executable (ProgID `DropboxSyncDesktop.CloudscPortable.1`). That lets double-click work without NSIS. Set `DROPBOXSYNC_SKIP_WINDOWS_FILE_ASSOC=1` to disable this. If Windows still opens another handler by default, use **Open with → Choose another app** once.
- On **Windows and Linux**, the shell passes the file path on the process command line (there is no `RunEvent::Opened` like on macOS/iOS). The app reads those args on startup and uses `tauri-plugin-single-instance` when a second launch occurs while the app is already running.

## Authentication behavior

- Full token session (`access_token`, `refresh_token`, `expires_at`) is persisted in keychain.
- Access tokens are refreshed automatically when near expiry.
- UI should only force login on hard auth failures (for example invalid/expired refresh grant), not transient network/service errors.

## Troubleshooting

- **`beforeBuildCommand` fails on the File Provider build**:
  - Ensure full Xcode is installed and selected:
    - `sudo xcode-select -s /Applications/Xcode.app/Contents/Developer`
- **The Dropbox folder does not appear in Finder**:
  - See *If the domain does not mount* in `native/macos/FileProviderExtension/README.md`
- **macOS signing issues**:
  - Ad-hoc signing is not enough for production-like extension behavior
  - Use a valid signing identity and consistent team for app + extension

## Helpful scripts (`apps/desktop/package.json`)

- `npm run dev`
- `npm run build`
- `npm run tauri`
- `npm run bundle:dev`
- `npm run dev:mac` (macOS: build app bundle and open it)
- `npm run bundle:win` / `npm run dev:win` (Windows: release `.exe` only, no NSIS/MSI installer; `dev:win` also launches it)
- `npm run tauri:before-build`
- `npm run build:file-provider`
