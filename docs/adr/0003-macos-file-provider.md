# ADR-0003: macOS placeholders — File Provider vs the `.cloudsc` sidecar

## Status

**Accepted** (2026-09-02, by the maintainer). Supersedes ADR-0002 **on the macOS placeholder
path only**; ADR-0002's Windows CfAPI and hydration-on-demand decisions stand.

**Amended 2026-11-01 (DBSYNC-95):** the process model, identity, enumeration, version and conflict
mappings, and the rollout switch are recorded in
[ADR-0004](0004-host-is-the-single-dropbox-client.md). The App Group and notarization are now proven
(#229 / PR #230) for the host and the Finder Sync appex, and Finder Sync stops monitoring on macOS at the cutover.

**Amended 2026-12-24 (DBSYNC-123):** the Finder Sync appex is removed, and File Provider is the only appex in
the macOS bundle. The sandbox, App Group and signing rules its README held are now in
[ADR-0005](0005-macos-app-sandbox-app-group-and-signing.md). Mentions of Finder Sync below record what was
true when they were written.

Written in English, unlike ADR-0001 and ADR-0002. The repository policy is English for
commits and code comments; the two earlier ADRs predate that being applied consistently.
Flagged rather than decided silently — say so if they should be Spanish instead.

## Context

ADR-0002 chose visible `.cloudsc` sidecar files to represent not-yet-downloaded content on
macOS, where Windows uses native CfAPI placeholders. It never recorded *why* macOS could not
have an equivalent, because nobody had asked. The answer is that it can: macOS has
`NSFileProviderReplicatedExtension` at the `com.apple.fileprovider-nonui` extension point.

The premise cost real work. Of 23 tickets opened in the 30 days to 2026-08-30, **11 were badge,
overlay or placeholder defects** — the maintenance rent on the sidecar model. On 2026-08-19 the
maintainer knowingly accepted throwaway `.cloudsc` badge work rather than block on this
decision; every defect fixed in that subsystem since has been fixed without knowing whether the
subsystem has a future.

DBSYNC-79 was opened to answer that. Its findings follow. Each states how it was verified,
because this ticket produced six false claims — none in code, all in assertions about it — and
the recurring cause was a check that passes identically whether the thing works or not.

## Evidence

**File Provider and Finder Sync are complementary, not alternatives.** Both reference clients
on the maintainer's Mac ship one of each — Dropbox (`DropboxFileProvider.appex` +
`garcon.appex`) and OneDrive. *Verified with `PlistBuddy` on the installed bundles.* The Finder
Sync work from DBSYNC-72 and DBSYNC-76 survives either outcome.
*(Amended 2026-12-24, DBSYNC-123: the appex did not survive, because it monitored nothing after the cutover and
was removed (ADR-0004, *Merge ordering*); its sandbox, App Group and signing rules carry on in
[ADR-0005](0005-macos-app-sandbox-app-group-and-signing.md). "Complementary" describes the reference clients:
on macOS 26, shipping our File Provider appex kept our Finder Sync appex disabled.)*

**Our distribution model works.** Both reference providers are signed `Developer ID Application`
with hardened runtime, not App Store. Our own spike appex built, signed as
the maintainer's Developer ID Application identity, bundled into the app, and the release
workflow's verification passed over it. *Verified by building the app from a clean state and
listing `Contents/PlugIns/`.*

**A read-only File Provider cannot exist.** `createItem`, `modifyItem` and `deleteItem` sit
before `@optional` in the SDK header; the build fails with "does not conform" until all three
are implemented. The system owns the filesystem and pushes local mutations at the provider.
*Verified by the compiler.* This is the single most important finding: adoption is a **rewrite
of the macOS path**, not a backend added beside the existing one.

**Identity is the dominant cost.** `NSFileProviderItemIdentifier` must be stable across renames
and moves. **We capture no identifier of any kind** — the deserialization struct `DropboxEntry`
has exactly six fields (`.tag`, `path_display`, `content_hash`, `rev`, `server_modified`, `size`)
and it is the only parse point for Dropbox metadata. *Verified at the struct.*

> **Premise, flagged when written and answered on 2026-09-11.** The plan assumed Dropbox supplies
> a stable `id:` on every entry, and at the time **that had never been observed here** — only that
> `DropboxEntry` carries no `deny_unknown_fields`, so serde silently drops undeclared fields, which
> established merely that *if* an id arrived it was discarded. It has since been observed directly
> against a live account: every entry carries one, on files and folders, and it survives both
> rename and move. See *Not verified* for the observations. The flag is kept rather than deleted
> because the gap between "probably true" and "measured" is what this ADR was built to respect.

**Five tables carry identity, not three** *(DBSYNC-96, correcting this ADR's original claim of
"all three index tables")*. `local_file_index`, `remote_file_index` and `known_folders` are the
obvious ones; `sync_conflicts` stores three paths per row and `sync_jobs` addresses its target by
path. Rename a file with an open conflict, or with a job queued against it, and the record points
at nothing.

**A rename already costs a full delete plus a full re-upload — today, on both platforms.**
*Confirmed by test in DBSYNC-96, with each test proven able to fail under two independent
mutations.* The watcher keeps only `e.path`, the schema's CHECK constraint admits no `move` or
`rename` job type, and the index row is dropped rather than moved — so sync state is lost as well
as bytes re-sent. A directory rename costs one delete per tracked descendant plus the folder row.

That last finding changes what this decision is worth: **stable identity is not only File Provider
enablement.** See *Sizing and recommendation* below.

**The platform seam already exists.** `cloud_filter.rs` carries `#![cfg(windows)]`, so the module
compiles to nothing on macOS, and all four call sites of its `placeholders_active` switch are
`#[cfg(windows)]`. `cloudsc_ops.rs` carries 22 `cfg(windows)` plus 2 `cfg(not(windows))`. A macOS
arm cannot alter Windows behaviour. *Verified by reading; an earlier claim to the opposite was a
false inference from a grep that matched `target_os` but not `cfg(windows)`.*

**Adoption does not retire `.cloudsc`.** Per `placeholders_active`'s own doc comment the sidecar
serves three consumers: macOS, Windows without package identity, and Windows where sync-root
registration or the hydration connection failed. Adoption removes the first. The other two
remain, so the 121 production references do not go away. *(Re-derived by DBSYNC-96: 121 exactly,
plus 44 in tests, 29 on Windows-specific paths and 89 generic placeholder references.)*

**The App Group is implemented and proven (DBSYNC-97, #229 / PR #230).** Dropbox ships a **notarized** Developer ID File
Provider appex declaring an App Group with **no embedded provisioning profile**, and its group
container exists on this machine; OneDrive's embeds profiles. Both ship. *Verified with `find`,
`codesign`, `stapler validate` and `spctl`.* DBSYNC-97 declares `<TEAM_ID>.com.dropboxsyncdesktop` on the host and the Finder Sync appex, with no
profile. Note that a successful `codesign` proves nothing here — it embeds any entitlement, including
invented ones, without validating them. The QA result on PR #230 (manual validation on the maintainer's
Mac, macOS 26, a build signed with the maintainer's Developer ID) states what was then observed:

- `notarytool` status `Accepted` with no issues, stapled; `spctl --assess` gives `accepted, source=Notarized
  Developer ID`; `codesign --verify --deep --strict` passes. The App Group entitlement passed notarization
  with no provisioning profile.
- Host and appex both carry the group; `check-app-groups.mjs` on the real bundle printed `app-groups: OK`.
- `containermanagerd` created the container on first launch, and the maintainer saw no permission dialog.
- Badges rendered from the container, and a disproving check (renaming the container's `overlay_state.json`)
  made them disappear.

This covers the host and the Finder Sync appex only. It says nothing about a File Provider appex, a second
appex in the bundle, or a File Provider domain; those are the first things DBSYNC-95 slice 1 has to prove.

The literal team ID is no longer kept in this repository's tree; the build takes it from `APPLE_TEAM_ID`.
Team ID: see [ADR-0005](0005-macos-app-sandbox-app-group-and-signing.md). *(Repointed 2026-12-24, DBSYNC-123.)*

**Timing.** The only tag, `v0.1.0-rc1`, is an unpublished draft. There are no users to migrate
today, and there will be after the first real release.

## What adoption buys and costs

**Buys:** cloud-only files appear under their real name instead of `Ascensos.cloudsc`; Finder's
own *Make Available Offline* / *Store Online Only* menu, with no UI to write; badges for
cloud-only files become intrinsic instead of the defect they have always been; and the badge /
overlay / placeholder ticket stream on macOS largely stops.

**Costs:** the macOS sync root moves to `~/Library/CloudStorage/<Provider>` and **stops being
user-chosen** — Windows keeps an arbitrary folder, so the product diverges per platform. A stable
item identity must be introduced through the whole index. The macOS materialization path is
rewritten rather than extended. The App Group migration DBSYNC-72 postponed was implemented in DBSYNC-97.

## Decision

**Adopt File Provider as the direction for the macOS placeholder path — but size the identity
work before writing any of it.**

Two parts, and the order matters:

1. **The direction is settled.** macOS moves from `.cloudsc` sidecars to
   `NSFileProviderReplicatedExtension`. The premise that macOS had no CfAPI equivalent is now
   documented as false, and this file is where that is recorded.
2. **Nothing is built until stable item identity is sized.** `NSFileProviderItemIdentifier` must
   survive renames and moves; **five** tables key on `relative_path`; Dropbox's stable `id:` is
   never captured. That gap reaches the core of the index and is the one thing capable of turning
   this from a rewrite into a rewrite plus a migration. It gets its own ticket, and its answer can
   still send this decision back here for amendment.

   **Done — DBSYNC-96.** The sizing and the recommendation are below; this condition is satisfied.

**The accepted cost:** on macOS the sync root moves to `~/Library/CloudStorage/<Provider>` and
stops being user-chosen. Windows keeps an arbitrary folder, so the product deliberately diverges
per platform. This was weighed and accepted rather than discovered later: the window is cheap
precisely because `v0.1.0-rc1` is an unpublished draft and there are no users to migrate.

**What this decision does not license.** No File Provider extension of ours has ever executed
(see *Not verified*). The App Group is proven by DBSYNC-97 (#229). The first implementation ticket
(DBSYNC-95 slice 1) carries the burden of proving the domain mounts and that notarization passes with two
appexes — not this ADR, and not the deleted spike. The process model is in
[ADR-0004](0004-host-is-the-single-dropbox-client.md).

## Sizing and recommendation (DBSYNC-96)

### What the identity change costs

| Work | Size |
| --- | --- |
| Capture Dropbox's `id:` — one field on `DropboxEntry` | trivial; the id is in the response, on files and folders, and survives rename and move (verified 2026-09-11, DBSYNC-99) |
| `dropbox_id` column on five tables + migration | small; the `add_column_if_missing` pattern exists |
| 9 identifier-addressed storage methods beside the 9 path-addressed ones | small; 9 of `db.rs`'s 47 |
| 14 single-parameter engine call sites | medium |
| **6 sites where identity lives in a collection** | **the structural cost** |
| A local identity space for items Dropbox has never seen | medium, and design-shaped |
| Back-fill | small; `seed_remote_delta_cursor` already re-snapshots, and there are no users |

**The collections are the real number.** `remote_by_path: &HashMap<String, RemoteFileMeta>` is the
whole remote index keyed by path; converting it is a key-type change that propagates to every
consumer and every iteration, and it outweighs the fourteen single-parameter sites combined.

**This is addition, not replacement**, for two independent reasons: `remove_remote_subtree` and
the `path_util.rs` shape predicates — ignore globs, editor temp files, include/exclude prefixes,
traversal safety — cannot be expressed by an identifier and stay path-based permanently, on both
platforms. An identifier cannot answer "does this match `*.tmp`".

**The local identity space was not in the original framing.** `local_file_index` and
`remote_file_index` are separate tables; a file created locally has no remote row until its upload
succeeds, and that window is unbounded if uploads keep failing. File Provider will ask about those
items. So identifiers cannot be a thin mirror of Dropbox's id.

### Recommendation: proceed

Three reasons, in order of weight:

1. **The value case is no longer macOS-only.** The rename defect is live on Windows too, confirmed
   by test. This work stops being a platform port and becomes a defect fix that File Provider
   happens to require.
2. **The storage cost is smaller than this ADR feared** — 9 of 47 methods, and the path-addressed
   API survives intact beside the new one.
3. **The window is cheap and closing.** No published release means no back-fill problem; that ends
   at the first publish.

### The amendment threshold, and an honest note about it

**Amend this ADR if Dropbox's `id:` turns out to be absent or unstable** — for files or folders.
`known_folders` needs identity as much as files do, and folder metadata is a different response
shape. Nothing else found so far is capable of flipping the direction: the collection work is heavy
but bounded, and the local identity space is design work rather than a migration.

**This threshold was tested on 2026-09-11 and not met.** The id is present on both files and
folders and survives rename and move, so the escape hatch stays shut. The paragraph stays as
written: a threshold deleted the moment it is cleared teaches the next reader nothing about what
this decision was willing to be wrong about.

**Note the awkwardness it carried until then:** the threshold and the flagged premise above were
the same fact, so the decision rested its escape hatch on the one question it had not answered.
That was tolerable only because answering it was cheap — one API call — and because the first
implementation ticket could not get far without doing so. That is exactly how it was closed.

**That threshold was written after the numbers were known, not before.** DBSYNC-96's plan required
the opposite, and the same agent produced both the findings and the threshold, so there was no
moment at which it could be set blind. Recorded rather than dressed up — a reader should discount
it accordingly.

Everything this ADR does not know is listed in one place: **Not verified**, at the end.

## Consequences

**ADR-0002 is superseded on the macOS placeholder path only.** Its Windows CfAPI and
hydration-on-demand decisions stand untouched.

**The interim `.cloudsc` badge work is sunset.** Defects in the macOS sidecar badge path attract
no further investment. Of the 23 tickets opened in the 30 days to 2026-08-30, 11 were in that
subsystem; that spend stops being justified the moment this decision is recorded, which is the
whole reason DBSYNC-79 was worth doing before the next one.

**`.cloudsc` is not deleted, and the code is not retired.** It still serves Windows without
package identity and Windows where sync-root registration or the hydration connection failed.
The 121 production references stay; what changes is that macOS stops being one of its consumers.

**Finder Sync stays until the cutover, then stops monitoring on macOS.** *(Amended 2026-11-01.)* File
Provider shows sync state natively, so at the cutover slice the Finder Sync extension stops monitoring on
macOS. Deleting the appex is a separate ticket, not part of DBSYNC-95. Until the cutover nothing changes:
the work from DBSYNC-72 and DBSYNC-76 keeps running beside the switched-off File Provider path.
*(Amended 2026-12-24, DBSYNC-123: the cutover happened and the appex has since been deleted.)*

**The folder relocation copies nothing.** The macOS sync root moves to the new domain and the
content re-downloads from Dropbox; there is no migration code, no copy step and no data to keep
in two places at once. Decided deliberately rather than by omission — a re-download costs
bandwidth once, while a copy-and-verify path would be permanent code guarding a one-off event.
It also exercises the first-run install path for real, which nothing else currently does.

**Follow-up work**, in dependency order: stable item identity (blocking, and capable of sending
this decision back for amendment); then the macOS provider arm, and the
folder relocation with its onboarding consequences.

## Not verified

**The single place this ADR records what it does not know.** There were briefly two such sections,
which is how a premise came to be asserted in one part of this document and doubted in another;
merged deliberately, so that finding one list means finding the whole list.

### ~~The identity premise~~ — answered 2026-09-11 (DBSYNC-99 slice 1)

**This was the one open question that could have amended this decision. It is now closed, and the
answer is yes.** Observed against a live account, not inferred from documentation — neither
Dropbox's nor Apple's HTTP docs could be cited, as both render as JavaScript applications and
yield navigation and footer only.

A recursive `files/list_folder` returned **76 entries, and every one carried an `id`** — 63 of 63
files and 13 of 13 folders. The shape is `"id": "id:eTyPGjL6NDAAAAAAAAAAAg"`.

Stability was established by doing it, on a throwaway file and folder since deleted:

| Observation | `id` before → after |
| --- | --- |
| Rename a file (`a.txt` → `b.txt`) | unchanged |
| Move a file to another folder | unchanged |
| Rename a folder | unchanged |
| Move a folder into another folder | unchanged |

Two findings beyond the question asked:

- **`files/upload` returns the full metadata including the `id`.** The response body is discarded
  today on both upload paths, so an identifier is available at upload time for the cost of parsing
  what is already being received — no follow-up `get_metadata` is needed to adopt it.
- **`rev` changes on a move**, while `content_hash` and `id` do not. Anything comparing `rev` will
  read a move as a modification; `id` is the only field that holds still.

The consequence for this ADR: the sizing below no longer carries a conditional, and the escape
hatch it reserved is not exercised. **The decision stands as recorded.**

### Apple's identifier stability requirement

Whether identifiers must survive provider restarts and domain re-registration. The SDK header
states no requirement; its only guidance is that identifiers *"should not contain sensitive
information, as it may be recorded in system logs"* — which independently rules out path-derived
identifiers, since they would leak user paths into the unified log. Mitigated but unanswered: ids
must be persisted either way.

### The extension has never run

The spike was never registered as a domain: **no File Provider extension of ours has executed.**
Untested are the domain mounting under `~/Library/CloudStorage/` and notarization of a bundle with two
appexes. Notarization with the App Group entitlement and the group container at runtime were proven by
#229 / PR #230 for the host and the Finder Sync appex. Registration requires
`NSFileProviderManager.add(domain:)` from the host app — feasible, since `objc2` is already a
dependency and `finder_extension.rs` uses `msg_send!`, but not written.
