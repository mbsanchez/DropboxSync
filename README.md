# DropboxSync

Cross-platform Dropbox sync desktop project (Tauri + Rust), organized as an npm workspace monorepo.

## Main app

- Desktop client: `apps/desktop`
- Full setup and usage guide: `apps/desktop/README.md`

## Quick start

From repository root:

```bash
npm install
npm run dev
```

Other useful commands (use `dev:mac` on macOS and `dev:win` on Windows):

```bash
npm run dev:mac
npm run dev:win
npm run build
npm run test
```

On Windows, `dev:win` compiles the release `.exe` without generating an installer (NSIS/MSI) and starts that executable.

## Workspace layout

- `apps/desktop`: Tauri + React desktop application
- `packages/*`: shared workspace packages

## License

MIT — see `LICENSE`.

## Releasing (macOS)

Pushing a tag matching `v*` runs `.github/workflows/release.yml`: build → sign → notarize →
staple → verify → a draft GitHub release here or, with the family update channel configured (see
below), a release in the private updates repository instead. `workflow_dispatch` runs the same
job without minting a tag, and uploads the artifacts instead of publishing them.

It automates the path that DBSYNC-72 Slice 4 proved by hand first, and it verifies its own
output with the checks a user's Mac performs on arrival — `codesign --deep --strict`,
`stapler validate`, and `spctl --assess`. A build that would be rejected on someone else's
machine fails the pipeline instead of shipping.

### Repository secrets it needs

Names only. Never commit a value, and never echo one into a job log.

| Secret | What it is |
|---|---|
| `APPLE_CERTIFICATE` | base64 of a `.p12` export of the Developer ID Application certificate |
| `APPLE_CERTIFICATE_PASSWORD` | the password used when exporting that `.p12` |
| `APPLE_SIGNING_IDENTITY` | `Developer ID Application: NAME (TEAMID)` |
| `APPLE_TEAM_ID` | the 10-character team id — a repository **variable**, not a secret |
| `APPLE_API_KEY_P8` | base64 of `AuthKey_XXXXXXXXXX.p8` from App Store Connect |
| `APPLE_API_KEY_ID` | the key id — the `XXXXXXXXXX` in that filename |
| `APPLE_API_ISSUER` | App Store Connect issuer id (a UUID) |
| `DROPBOX_APP_KEY` | the real app key |
| `DROPBOX_REDIRECT_URI` | the real redirect URI |

Notarization uses an App Store Connect **API key** rather than an Apple ID plus an
app-specific password: an app-specific password is account-wide, while an API key is scoped
and can be revoked on its own.

The last two are easy to overlook and expensive to get wrong. `auth/oauth.rs` reads both
through `option_env!`, so a release built with `ci.yml`'s `dummy` placeholder compiles,
signs and notarizes perfectly — and then cannot authenticate against Dropbox at all.

### Family update channel (optional, DBSYNC-39)

This repository publishes no public release: everyone builds the app with their own Dropbox
secrets. A build made for a family can update itself from a **separate private repository**
that holds its update archives, its installers and `latest.json`. Without the settings below the
app has no updater, and a tag leaves a draft release here with the `.zip` and the `.dmg`. With
them, a tag creates nothing in this repository: that build carries the read token, so it is
published only to the private one. Every tag build, configured or not, must be `v<semver>` and
carries that version (see below).

| Name | Kind | What it is |
|---|---|---|
| `UPDATES_REPO` | variable | `owner/name` of the private updates repository |
| `UPDATER_ENDPOINT` | variable | `https://raw.githubusercontent.com/<owner>/<repo>/main/latest.json` |
| `UPDATER_PUBKEY` | variable | the public key printed by `tauri signer generate` |
| `UPDATER_GITHUB_TOKEN` | secret | fine-grained token, **read-only** Contents on that repository only, **no expiration**; baked into the app |
| `UPDATES_REPO_TOKEN` | secret | fine-grained token, read/write Contents on that repository; used only to publish |
| `TAURI_SIGNING_PRIVATE_KEY` | secret | the private key from `tauri signer generate` |
| `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | secret | its password |

- **Never lose the private key.** Its public half is inside every installed copy; with a new
  key, no installed copy accepts an update again and each Mac must be reinstalled by hand.
- **The read-only token is extractable from the app.** It must grant nothing beyond reading
  that one repository, which holds only builds the family already has.
- **The read-only token must not expire.** Every installed copy holds it; once it stops working
  no copy sees another update, and each Mac must be reinstalled by hand. The publish step refuses
  to release when that token can no longer read the channel or download the new archive.
- The endpoint and the repository name are not secret (without the token the channel answers
  404). They appear in this repository's public Actions log; the tokens and the key do not.
- Tags must be SemVer, with the pre-release number dotted: `v0.1.0-beta.3`, not
  `v0.1.0-beta3` (otherwise `beta10` sorts below `beta9` and is never offered). The job refuses
  an undotted one.
- A tag build takes its version from the tag, and its run number becomes the build number of the
  app and of the File Provider extension. A channel release at the `Cargo.toml` version itself is
  refused: the app does not check for updates at that version (see the next point).
- The update archive is made from the stapled app, checked, signed, verified against
  `UPDATER_PUBKEY`, attached to a release in the updates repository, and `latest.json` is written
  last. The step refuses to publish when any `UPDATER_*` value is missing, when `UPDATER_ENDPOINT`
  is not `latest.json` on `main` of `UPDATES_REPO`, or when the tag is older than the version
  `latest.json` already offers.
- Re-running a tag publishes it again under a new archive name; the earlier archive stays, so a
  Mac that read the earlier `latest.json` still downloads what it was offered. All pushed-tag runs
  share one concurrency group and GitHub cancels a pending run when another queues behind it: push
  release tags one at a time.
- Only a pushed tag publishes: to the family channel when it is configured, with the `UPDATER_*`
  values baked in, and otherwise to a draft release here. A manual run, even on a tag, builds
  without them and leaves only a downloadable artifact, which carries no token.
- **The family installer** is the `.dmg` on the newest release of the updates repository, next to
  its update archive; downloading it needs a GitHub account with read access to that repository. It
  is built from the stapled app, notarized and stapled, read back with the read-only token before
  `latest.json` changes, and named per run like the archive
  (`DropboxSyncDesktop-<version>-<run id>-<attempt>.dmg`). After a re-run a release can hold more
  than one: take the highest `<run id>-<attempt>` **from a run that succeeded**. A run that cannot
  read its installer back fails and tries to remove it; if its log says it could not, delete that
  file by hand. An installed copy then updates itself. **The installer contains the read-only
  token: never share it outside the family**, and never attach it to a release of this repository.
- **Family builds come from tag runs.** A local build with the `UPDATER_*` values in
  `apps/desktop/.env` compiles (one or two of them fails the build on purpose), but at the
  `Cargo.toml` version it never checks: `0.1.0` outranks every `0.1.0-beta.N`, so it would never
  be offered anything. To make one by hand, give it a release version:
  `npm --workspace apps/desktop run tauri -- build --config '{"version":"0.1.0-beta.3"}'`.
  `npm run dev` never checks either: only an installed `.app` does.
