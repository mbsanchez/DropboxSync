# ADR-0004: The host app is the single Dropbox client; the File Provider extension never talks to Dropbox

## Status

**Accepted** (2026-11-01, by the maintainer, in the DBSYNC-95 spec, GitHub issue #231). Builds on
[ADR-0003](0003-macos-file-provider.md), which decided to adopt File Provider on macOS and left the process
model open. This ADR fixes it. Written in English, per the repository policy.

**Amended 2026-12-24 (DBSYNC-123):** the Finder Sync appex is removed. The sandbox, App Group and signing rules
are in [ADR-0005](0005-macos-app-sandbox-app-group-and-signing.md). Mentions of Finder Sync below record what
was true when they were written.

## Context

ADR-0003 settled the direction: macOS moves from `.cloudsc` sidecars to an
`NSFileProviderReplicatedExtension` (extension point `com.apple.fileprovider-nonui`). It did not say where the
Dropbox logic lives. A File Provider extension is a separate, sandboxed process that the system starts and stops
on its own schedule, and the host app already owns everything that talks to Dropbox: the OAuth token, the
longpoll, the remote index, the `sync_jobs` engine, the retry classification, the mass-deletion guard and the
conflict resolver. The question is whether the extension reaches Dropbox itself or goes through the host.

Two facts frame it. The host and the Finder Sync appex already share the App Group
`<TEAM_ID>.com.dropboxsyncdesktop` (DBSYNC-97, proven by #229 / PR #230), so a shared container exists. And a
File Provider extension must implement `createItem`, `modifyItem` and `deleteItem` (ADR-0003), so it cannot be
read-only; every local mutation is pushed at it.

## Decision

**The host app is the single Dropbox client.** It holds the token, runs the longpoll, the remote index and the
`sync_jobs` engine, is the only writer of the index, and signals the working-set enumerator after every index
change.

**The extension has no network entitlement and no keychain access.** It works through four things only:

1. **A read-only projection** of the index, read from `app.db` in the App Group container.
2. **A request queue**: files in the container, under `fp-exchange/requests/`, where the extension records what
   the system asked of it. The host executes the requests. (Amended 2026-11-07, slice 3: this was a table in
   `app.db`. That would have made the extension a second SQLite writer, against the read-only connection the
   rest of this ADR relies on, and files need no schema and wait on no write lock.)
3. **Staging**: file contents move between the two processes through a directory in the container.
4. **A Darwin notification** that wakes the host when a request is queued. The host also scans the queue every
   2 s and at startup, so a lost notification, or one posted while it was starting, delays a request and
   does not lose it.
5. **A lock**: the host holds an exclusive `flock` on `fp-exchange/host.lock` for its whole life. The kernel
   drops it when the process dies, however it dies, so the extension tells a host that is down from one that
   is slow, without a heartbeat and without hanging.

**Rejected alternatives**

- **Linking the Rust core into the extension.** The extension would need the token, so the keychain, so a
  keychain access group shared with the host. Keychain prompts come from unstable code identities, and the
  project has already paid for that. It would also need a network entitlement, a second copy of the sync state
  machine, and two writers on one SQLite file, with the extension's lifetime controlled by the system. Rejected
  for security (a second process holding the token), for correctness (two engines), and for build cost
  (splitting the crate).
- **XPC between the extension and the host.** It gives a typed channel, but it needs a registered service
  name, a connection lifecycle to manage on both sides, and a host that must be running for every call,
  including plain metadata reads. The database already gives the extension cheap, offline reads and the
  request files already give durable writes. XPC would add a protocol to version and no capability the queue
  lacks. Rejected as unneeded. It can be revisited if the queue's latency proves to be a problem.

### Identity

- Every item, including remote-only files and folders, gets an **opaque local identifier**, used as the
  `NSFileProviderItemIdentifier`.
- `dropbox_id` (DBSYNC-99) is only the lookup key towards Dropbox. It is not the item identifier, because items
  created locally have no Dropbox id until their upload succeeds (ADR-0003, *the local identity space*).
- Identifiers are never derived from paths: Apple's header warns that identifiers may be recorded in system
  logs, so a path-derived one would leak user paths.

### Enumeration

- Folder enumerators list their children from the projection.
- The working set uses **one global, database-owned, monotonic change sequence** as its sync anchor.
- "Anchor expired" is returned **only where the list under *Every place anchors expire* says**: a snapshot (the
  Dropbox cursor was empty or reset, or the projection is being reseeded), a clear, and the tombstone cap. A delta
  never expires one. Expiry makes the system do an expensive scan of every item it knows, so each of those places
  is deliberate.

### Versions

- The **content version** is derived from `content_hash`.
- The **metadata version** is derived from `rev` plus the name and the parent.
- `rev` is never used for content: it changes on a move while `content_hash` does not (ADR-0003, DBSYNC-99).

### Conflicts

- When a modification's base version is stale, **both versions are kept** as a conflicted copy, through the
  existing resolver and `sync_conflicts`.
- A delete that races a remote edit is refused (`deletionRejected`), and the system restores the file with
  Dropbox's version.
- No lingering "refused" state is ever left behind: every collision resolves into ordinary state.

### When the host is not running

A request that needs the host fails at once with `serverUnreachable`: the extension finds the host's lock free,
before it queues anything and at every poll while it waits. The system shows an error and backs off until
signalled, so the host calls `signalErrorResolved:` when it starts, when a projection finishes populating, and
30 s after the last answer that Dropbox is unreachable or the session needs the user. To keep that case rare, the host opens at login on macOS through an **`SMAppService` login item**. `SMAppService` and
`contentPolicy` (behind *Make Available Offline*) both need macOS 13, which is why the minimum system version
rises to 13.0. The target stays arm64 only.

### Rollout switch (until the cutover)

Until the cutover (slice 6, DBSYNC-98), domain registration sat behind the per-user defaults key
`FileProviderEnabled`, so the branch could keep the sidecar path while the domain was built. The cutover
removed the key: nothing reads it any more. (See *Merge ordering* below: the switch kept the domain off, but it
did not keep Finder Sync enabled.)

### Starting and leaving (the cutover)

On macOS the domain is how the files reach Finder, and nothing else runs (*What stays and what is gated at the
cutover*). The user starts it once, in onboarding, after connecting Dropbox: a step tells them the files appear
in Finder under Locations and that **everything downloads again from Dropbox**, and its *Start* adds the domain
and then shows the folder macOS gives it (`getUserVisibleURL` of the root container, kept as
`fp_visible_root`). It is never added before the user has read that, except on an install that already had it
behind the switch (below). Onboarding counts as done only once macOS has said where the folder is, so a *Start*
whose add or location failed keeps showing, with its error.

- An `app_config` breadcrumb records that the user started it. It is written **before** the domain is added, so a
  crash between the two adds the domain at the next launch, and cleared **before** the domain is removed, so a
  failed removal is retried by the next launch. Each launch makes the system match it:

  | Breadcrumb | Domain registered | Action |
  | --- | --- | --- |
  | present | any | add the domain (idempotent) |
  | absent | yes | remove it, keeping unsynced changes: a disconnect whose removal failed |
  | absent | no | nothing |

- **Disconnecting Dropbox removes the domain** (`PreserveDirtyUserData`): the system deletes what was downloaded
  and keeps what was changed and never synced. Connecting again goes through *Start* again.
- **A Mac that used the sync folder** forgets it at the first launch of a cutover build, with what the folder
  pipeline knew (`forget_sync_folder_reporting`, which also lists and keeps a notice about the local changes it drops, DBSYNC-121). The domain's state stays: the projection, the pins and the delta
  cursor. The folder stays on disk untouched; nothing is copied or migrated (ADR-0003, *The folder relocation
  copies nothing*).
- Launch, *Start* and a disconnect's removal take one lock and read the breadcrumb under it, so a removal still
  running from a disconnect cannot land after a reconnect's *Start*.
- An install that already had the domain behind the switch keeps it: the switch wrote the same breadcrumb.
- The File Provider appex is bundled in every macOS build and does nothing until the domain is added.

### Merge ordering: DBSYNC-95 and DBSYNC-98 land together

**Decided by the maintainer on 2026-11-01, after the slice 1 live run (#233).** On macOS 26, merely shipping
the File Provider appex in the bundle keeps the Finder Sync appex disabled (`-` in `pluginkit`), with or
without a domain registered, and the two toggles in System Settings are coupled. The same pattern shows in
the official Dropbox app on that Mac. The rollout switch above therefore does **not** keep `main` unchanged
for Finder Sync: it only keeps the domain off.

Consequently **nothing from DBSYNC-95 reaches `main` before the DBSYNC-98 cutover**, which retires Finder
Sync anyway. The two tickets are merged to `main` together (PR #240 records the same). Until then the work
lives on `feature/DBSYNC-95-file-provider-extension`.

### What Dropbox actually sends (captured live, 2026-11-01, #234)

Slice 2 designs the projection around the raw `list_folder/continue` entries, logged by the app's own
`remote delta: raw entry` line while the maintainer made the changes on dropbox.com. Four facts follow, and
each one changed the design. Fact 2 was corrected by a second capture on 2026-11-06:

1. **A `deleted` entry carries a path and nothing else.** No id, no rev. A delete is therefore resolved
   through the item's *current* path (the projection keeps a `path_lower` index); only upserts are keyed by
   `dropbox_id`.
2. **A folder rename arrives deletes first, and not always in one batch.** The old child path and the old
   folder path are deleted, then the folder is re-added at its new path with the **same id**, then every
   descendant with its same id. Applied entry by entry in that order (see *Contract model* below), this is
   a move: the re-add finds the tombstone of the same id and updates it in place, so the ids survive and the
   rows end live. A two-entry rename came in one invocation. A folder of 204 entries came in two: 204 deletes
   with `has_more=false`, then, 2.9 s later, 204 re-adds. DBSYNC-102 had already measured the same split on a
   share and an un-share (3.45 s and 3.43 s). See *A rename split in two* below.
3. **A move changes the file's `rev` while its content stays the same.** Confirmed on the wire, so the
   content version is derived from `content_hash` only (see *Versions*).
4. **Deleting a folder with content lists the child deletes explicitly**; an empty folder is one entry.
   Whether that holds for a large or deep tree is *not* observed, so a delete also tombstones everything
   beneath its path prefix as a fallback. A renamed folder's descendants **are** all re-listed: the 204-entry
   rename listed every file and subfolder, two levels deep.

### A rename split in two

Between the two invocations the projection correctly says the rows are deleted: `has_more=false` means
nothing announces the second half. Publishing that gap would make Finder drop the folder and bring it back,
and from slice 3 on it could cost downloaded content or a pending change.

So the host holds the **signal**, not the data. A delta that leaves a previously live row non-live delays the
working-set signal by 10 s, moved later by each further such delta and never past 60 s from the first. A
delta that removes nothing does not shorten a hold in progress, and a rename inside one batch holds nothing.
Ten seconds is about three times the longest gap measured; the price is that a real remote delete reaches
Finder ten seconds late.

This narrows the window and does not close it: the data is already gone from the projection during the hold,
so an enumeration the system starts itself, `item(for:)` or `fetchContents` all read the gap. Slices 3 and 4
must assume an item can be reported deleted and return with the same identifier seconds later. The answer in
that gap matters: `noSuchItem` tells the system the item was deleted and to attempt deleting it from disk, so
once items have content (slice 3) a rename in progress must not answer it for a row that may come back.

### The projection (slice 2a)

The host maintains three additive tables in `app.db`, behind the same switch (macOS only, written only when
the switch is on):

- `fp_identity` holds the opaque `item_id` (minted from the same `item_id_seq` as `local_file_index`, so the
  two cannot collide) and the Dropbox id; rows are never deleted.
- `fp_item` holds the tree: a stored parent id (0 is the domain root), name, `path_lower`, kind, size, mtime,
  `content_hash`, `rev`, both versions, a `downloaded` flag, a state (live, hidden by selective sync,
  deleted, orphan) and a `changed_seq`.
- `fp_state` holds the anchor ingredients: `generation` (minted once), `seq`, `min_valid_seq`, `populated`.

The change sequence is global and monotonic; every observable row change takes the next value through one
`stamp` function. Stamping happens once, at the end of a batch, and only for a row whose final state differs
from its state before the batch, so a replayed delta ends in the same state and bumps nothing.
Selective-sync exclusions (DBSYNC-114) are hidden through the state flag, flipped in one transaction when the
filter is saved (the filter is read inside that transaction, so a concurrent Save cannot leave stale flags).
The versions are 67-byte digests: content from `content_hash`, metadata from name, parent and `rev`.

**Every place anchors expire.** An anchor `v1.<generation>.<seq>` expires when its generation differs, its
`seq` is below `min_valid_seq`, or it is above the database's `seq`. `min_valid_seq` moves in exactly three
places, and `generation` in none (it is minted once, when the database is first migrated, so a database that
is deleted and recreated expires every anchor an earlier one handed out):

1. **A snapshot** (the Dropbox cursor was empty or was reset, or the projection was empty and is being
   reseeded): `min_valid_seq` becomes the new `seq`, and the old tombstones are dropped.
2. **A clear**: logout or a new sync folder (`reset_sync_state`), the switch going off at startup, and the
   projection giving up on a failing delta or a failing snapshot (below). `min_valid_seq` becomes the new
   `seq` and the rows are deleted. Identities are kept.
3. **The tombstone cap.** Tombstones are what lets an anchor older than a deletion learn of it. With one
   global `min_valid_seq` every valid anchor may need every tombstone stamped after it, so none can be
   dropped for free. Past 50 000 tombstones the oldest are dropped and `min_valid_seq` is raised to the
   newest one dropped. An anchor `S` needs a tombstone stamped `t` only if `S < t`; after the raise every
   valid `S` is at least the largest dropped `t`, so no valid anchor needs a deletion that is gone. The cost
   is that anchors older than that expire and the system re-enumerates (as after any expiry); it is paid
   only by an account that deletes more than 50 000 items between two snapshots.

Nothing else moves it: not a delta, not a filter change, not a download flag.

**Contract model: each item changes only through its own entry.** The projection applies a batch the way
Dropbox describes `list_folder`: the entries one by one, in order (pages in order, entries in order within a
page, across the pages that `run_remote_delta` accumulates), inside the one IMMEDIATE transaction of the batch.

*Where this comes from, stated plainly.* The contract text (entries in order; a `deleted` entry names only a
path; a file or folder entry replaces what is at its path) is Dropbox's classic `/delta` rules. **It is not
in the current v2 documentation we could read** (the "detecting changes" page does not state it), so it is an
assumption inherited from `/delta`. It has been checked against the #234 capture, and only for the shapes
captured: a nested create, a folder rename, a file move, an empty folder delete and the delete of a folder
with content. Nothing beyond those shapes is verified.

An earlier design resolved a batch as a whole, and a later one carried a moved folder's descendants and
revived the ones a delete had swept up, as hedges for the unverified case where Dropbox does not re-list a
renamed folder's descendants. Review rounds showed that those hedges create phantoms and lose items that were
listed explicitly, so they were removed: there is no carry, no revival and no inference.

1. **`deleted P`.** The non-deleted row at `P` and every non-deleted row under `P/` become tombstones.
2. **`file|folder P` with id `I`.**
   - *A different non-deleted item `R` at `P`* is replaced. A **file** newcomer tombstones `R`, and its
     subtree when `R` is a folder (a file has no children). A **folder** newcomer over a file tombstones the
     file. A **folder** over a **folder** tombstones only `R` and **keeps its children**: the non-deleted
     children of `R` are re-parented to `I` (a parent change, stamped if observable); the deeper levels keep
     their own parents.
   - *An id the projection knows* is updated in place, in whatever state (live, hidden, orphan, deleted):
     path, name, parent, metadata, versions and state. Nothing else moves; its children keep their parent id
     and their paths until their own entries arrive.
   - *An unknown id* gets an identity from `item_id_seq` and a new row.
3. **After the last entry**, orphans whose parent folder now exists are healed, following selective sync, and
   rows left under a folder that became an orphan are demoted with it. Both repeat until nothing moves, so a
   chain of orphans heals in one batch. A heal never touches a tombstone.
4. **Stamps.** A new row is stamped as it is inserted. A row that existed takes one sequence value after the
   batch if its final state differs from the one it began with, and none otherwise. A row an entry restates
   writes nothing at all (these guards were worth 10 to 100 times in time).

*The two orders of a rename, for children that are not re-listed.* With the **deletes first** (what the
capture showed) `deleted /a` tombstones the subtree, the re-add restores the folder by its id, and a child that
is not re-listed stays deleted. With the **deletes last** the folder and the re-listed children move through
their own upserts, and a child that is not re-listed keeps its parent id and its old path, so the trailing
`deleted /a` sweeps whatever still sits at the old paths; anything re-listed has already moved.

*Orphans, the rule for 2b.* A folder at state ORPHAN is **not** a parent: a child of an orphan folder is itself
an orphan, so a live or hidden row never has an orphan parent. An orphan has `parent_item = -1` and is never
listed.

*The snapshot* is total and infers nothing: every listed entry is placed by its id alone, every id not listed
is swept, and only then are the parent and orphan state of every remaining row resolved again (a parent found
while placing may be a row the sweep removed). The result does not depend on the order of the listing, and
after a snapshot no listed id is a tombstone (checked).

Covered by tests that build their state through `run_remote_delta` and `finish_seed`, with entries shaped like
the capture (deletes without id or rev): the captured orders, replay (a second application changes nothing and
signals nothing), the two rename orders, file-over-folder and folder-over-folder, orphan chains and listing-order
independence of the snapshot. **What the model trusts:** the order, and that a renamed folder's descendants are
re-listed.

**Live check for 2b (open).** Rename a folder of about 200 files on dropbox.com and capture whether every
descendant is re-listed. If not, the unlisted ones are left as the contract leaves them and this section must
be revisited with the capture in hand.

**Paths are folded.** `path_lower` is stored and queried as `path_util::fold` of what Dropbox sent (NFC, then
lowercase), the comparison form for remote-versus-remote matches (DBSYNC-103). An NFD delete finds the NFC row
it names.

**The projection never pins normal sync.** A projection failure fails the delta (the cursor stays, the batch
replays, a replay changes nothing) up to five times in a row, about 75 seconds with the long-poll loop's
error backoff. The fifth gives up: the projection is cleared and marked unpopulated, an ERROR is logged, and
the cursor advances. A cursor beside an unpopulated projection counts as no cursor, so the next iteration
seeds a snapshot, but not before a backoff (1 minute, doubling to 30 minutes) while the failures continue. The
backoff is kept in wall-clock time, because a monotonic clock does not advance while the Mac sleeps; a deadline
further away than the longest backoff means the clock was set back and counts as due. A snapshot that fails is
handled the same way and does not hold the cursor back. So does a reseed whose *listing* fails while a cursor is
stored: the stored cursor is used for that iteration and the next reseed is backed off, so a failing listing
cannot pin normal sync. With no stored cursor the error is returned, as before. With the switch off none of this
applies.

**A projection reseed is a full seed.** The Dropbox cursor is single: the same cursor drives the local remote
index and the projection. A reseed of the projection therefore runs the normal seed, `seed_remote_delta_cursor`:
it lists the whole account, reconciles the local index when a sync folder is set (through the same
mass-deletion breaker as the periodic sweep), writes the projection snapshot, and *replaces the stored cursor*
with the one that listing returned. On macOS with the projection on there is normally no sync folder, so the
reconcile has nothing to do; but if one is set, a projection reseed is also a reseed of its index. There is no
separate cursor for the projection.

The extension (slice 2b) only reads these tables, through a read-only connection, and the host tells the
system to re-enumerate the working set after each commit with a fire-and-forget signal.

### Download on open (slice 3)

`fetchContents` checks the row and the lock, renames a request into `fp-exchange/requests/`, posts the
notification and polls. The host takes the request, reads the row, downloads `rev:<rev>` into
`fp-exchange/staging/`, checks the bytes against the row's `content_hash` and renames a result into
`fp-exchange/results/`. The extension then compares the result's `content_version` with the row as it stands
and hands the file over; a row that moved on meanwhile answers a transient error, and the system asks again.

- **Answers:** Dropbox unreachable is `serverUnreachable`, a session that needs the user is `notAuthenticated`,
  a file Dropbox will not hand out (`unsupported_file`, which a Paper document gets) is
  `NSFileReadNoPermissionError`, and anything else is a transient error. Dropbox's "not found" is transient
  too: a real delete reaches the system through the change feed.
- **A file Dropbox will not hand out** is refused without a message from the system, so when Finder asked
  (`isFileViewerRequest`) the host opens its page on dropbox.com instead, at most once per file per 10 s.
  Spotlight and Quick Look get the refusal and nothing else.
- **`noSuchItem`** answers only an identifier with no row. A row that is not live answers a transient error, in
  `item(for:)`, `fetchContents` and folder enumeration, because it may come back (*A rename split in two*). The
  system should stop asking about a real delete once the feed has told it.
- **`NSFileProviderItem.isDownloaded`** is ignored by a replicated extension, so `fp_item.downloaded` stays
  unset here.
- **Cleanup:** the system clones and unlinks what it is handed. A fetch abandoned after the host took it
  leaves a marker, and the host drops the bytes when the download ends: the download itself is not aborted.
  The host sweeps exchange files older than an hour, which a crash leaves behind, and removes the directory
  at startup with the switch off.

### Writes (slice 4)

`createItem`, `modifyItem` and `deleteItem` go through the same queue; the extension clones new bytes into
`fp-exchange/staging/<id>.up`. The host calls Dropbox, waits for its answer and writes the row from the
metadata Dropbox returns, through the delta writer, so the echo of the change in the feed finds it already
there. Nothing is queued on the host: a failure answers the system, which retries.

- **Paths** are built from the chain of names up to the root, not from `path_lower`, so a write under a folder
  renamed here uses the new name. The rows under a folder renamed or moved here take its new `path_lower` at once,
  so deletes and sweeps that match by path find them before the echo arrives.
- **Edits** upload with `mode: update` on the row's `rev`. A stale base, or Dropbox refusing the `rev`, sends
  the edit up beside Dropbox's version as `name (conflicted copy <UTC stamp>).ext`, records it in
  `sync_conflicts` and makes the system fetch Dropbox's version again. An edit to a file deleted on Dropbox in
  the meantime ended the same way when measured live: the edit came back as a conflicted copy.
- **Deletes** carry `parent_rev`; a file edited on Dropbox since is refused with `deletionRejected`. So is a
  folder holding anything selective sync hides or that waits as an orphan: Dropbox deletes a folder whole,
  and that content was never in Finder (the sync folder refuses the same, DBSYNC-114). A delete the system
  does not mark recursive is refused with `directoryNotEmpty` when the projection holds children.
- **A folder that changed since Finder caught up** (DBSYNC-122). A folder has no content version, and
  `delete_v2` deletes it whole, so every delete carries `seen`: the last anchor the system handed back to the
  working set's `enumerateChanges`. A folder enumerator's anchor does not count, because it covers only that
  folder's listing.
  - *Inferred, not documented.* The header says only that the system resumes from the latest anchor it was
    given. This rule reads that as "applied, so shown in Finder", and does not trust an anchor that was merely
    served. Also inferred: that a working-set listing served in pages shows every row at or below the anchor
    it ends on. A row changed between a page read and the anchor read is not in any page.
  - *Kept across relaunches.* The extension keeps the anchor in its own defaults, per domain. The system
    stops an idle extension routinely and keeps its own anchor across that. The extension keeps the last
    anchor handed back, not the highest: the last one is where the system resumes, and a lower anchor only
    refuses more.
  - *The rule.* The host refuses (`deletionRejected`) when the live folder, or any row under it at any
    visibility, has a `remote_seq` above `seen` (below), or when `seen` is of another generation (a projection
    database since recreated), or when `seen` is past the database's head (a database put back from a
    copy, since the extension keeps its anchor).
  - *Finder's own writes.* The check reads `fp_item.remote_seq`, not `changed_seq`. `remote_seq` is the
    last stamp a row took from any writer other than the extension's own.
    - The own writers are: a create, rename, move or edit answered with the item; a delete's tombstone; a
      pin. They restamp rows without a signal, so the anchor stays below them. Each row they restamp keeps
      the `remote_seq` it had, and a row they create starts at 0.
    - The one exception is an orphan healed by an own write: a folder created where Dropbox had left
      children with no parent row. Those children go live with the `remote_seq` they had. Dropbox can have
      such children only when it has already deleted the folder (otherwise the create collides), so the
      delete takes nothing extra.
    - So Finder's own change does not count. A change from Dropbox that the same write restamped still
      counts: a child added on Dropbox and then restamped by a pin of its folder, or by a move into a
      pinned folder.
    - A conflicted copy is recorded as a change from Dropbox, because the system was never handed it.
    - Stored in the database, so it survives a restart. `fp_state.remote_through` records the last value a
      writer of this build took. At startup, every row stamped above it counts as changed at its stamp:
      all rows of a database from before the column, and every row an older build stamped while it ran on
      this database in between.
    - The echo of an own write that Dropbox reports differently is a change from Dropbox: for example, a
      file moved with its folder takes a new `rev`. That delta signals, so it falls under *confirmed one
      call late*.
    - So is an echo that reaches the projection before the write records its answer: the delta writer
      stamps the row first. It costs the same one extra refusal.
  - *Order against the breaker.* The check runs before the mass-deletion breaker, so a folder refused there
    neither asks the user nor counts toward the next burst. It runs again once the delete is admitted, for a
    change that landed while the user answered. A refusal at that point has already been counted.
  - *On a refusal.* The host signals the working set, through the same gate and removal hold as every other
    signal. The system catches up and shows the folder as Dropbox has it, and a later delete goes through.
  - *What is not checked.* A file ignores `seen`. So does a folder already deleted or hidden, which is
    answered as before. A request without `seen` deletes as before: an extension that has never confirmed an
    anchor, or an older one.
  - *Confirmed one call late.* The anchor handed back is the one the previous call ended on, so a change
    delivered by the latest call is confirmed only by the next one. A delete in between is refused once, its
    signal makes that next call happen, and a delete after it goes through. A change not delivered yet can
    take two refusals: one call delivers it, the next confirms it, and the removal hold can delay both. The
    extension does not signal on its own to shorten this, because such a signal would bypass the hold that
    keeps a split rename from reaching Finder.
  - *Not covered.* All of these are recoverable from Dropbox's deleted files:
    - a change Dropbox made that the projection has not received yet (long-poll lag);
    - a change landing between the check and `delete_v2`;
    - a delete before the extension has ever confirmed an anchor;
    - a domain removed and added again under the same identifier, which starts from the anchor the
      extension kept, while the system imports again. That is no looser than no anchor at all;
    - a child whose `path_lower` has not followed a folder renamed in Finder yet (that update is a
      separate write, logged when it fails). The check finds children by path.
- **Deleted on Dropbox meanwhile.** An edit or a move of an item that Dropbox deleted answers `noSuchItem`
  for the item (the header's rule: the system deletes it from disk, or re-creates it when it holds an
  edit); a create in, or a move into, a folder that Dropbox deleted answers `noSuchItem` for that folder. While a removal is still held back from the system it answers a transient error instead,
  because the row may be the first half of a split rename and come back with its id.
- **Sent again.** A create whose item is already a live child with the same bytes (or, for a folder, a
  folder), and an edit refused as stale whose bytes are already Dropbox's, answer that item without
  calling Dropbox: the system sends a write again when the extension stopped waiting, and the first one may
  have landed. Before the delta catches up, a refused upload reads Dropbox's metadata to tell its own landed
  edit from someone else's; when that read fails, the edit is retried rather than kept as a copy. A child whose delete is still held or waiting does not count, so a file put back under its
  name is a new item. Before a write is sent, and between the chunks of a session, the host checks that the
  extension still waits for it; one it stopped waiting for is not sent.
- **Not sent.** A create, or a move, that selective sync would hide is refused with `cannotSynchronize`, since it would
  reach Dropbox and never show. Packages (`.rtfd`, `.pages`) are refused with `featureUnsupported`: they are
  directories the host would have to send as one file.
- **One write at a time.** Finder sends a selection as concurrent calls, and Dropbox answered concurrent
  writes with 429 (40 of 50 parallel deletes, 2 of 6 parallel creates). A file larger than one 8 MiB chunk
  goes up in an upload session, and only its `finish` waits for the lane, so a long upload does not hold up
  other writes while its bytes travel. A write that waits for the lane longer than 240 s gives up without
  sending anything. The extension gives up after 600 s of awake time without a sign of life, meaning a change
  of `staging/<id>.alive`, not 600 s after the request: while it works on a write the host touches that mark
  every minute, so an upload slower than 600 s is not abandoned and restarted
  from its first byte on every retry (CTO review of #240). Each step
  is still bounded (request timeouts, the lane's 240 s), so the touches end, and every step first checks
  the extension's cancel marker, so nothing is written after it stopped waiting. Untested against a real
  slow link.
- **A conflicted copy is announced.** It is an item the system was never handed (the answer is Dropbox's
  version), and its own delta restates a row already written, so the host signals the working set itself.
- **A delete with no live row** is done only when the row is a tombstone outside a removal hold, or when
  the populated projection has never heard of the item. While the projection is rebuilt, or a removal may
  come back as a rename, the system is asked again. Writes are refused (asked again) when Dropbox is not
  in Finder.
- **The mass-deletion breaker** (DBSYNC-64) holds a Finder selection that it calls a mass deletion until the
  user confirms or restores it in the app. Each call waits until no delete has arrived for 1.5 s, so every
  call sees the whole burst; refused, each answers `deletionRejected` and the system restores the files. The
  system keeps at most 32 deletes in flight and sends the next only as one returns (measured: a 300-file
  selection arrived as 32, then one per answered call), so the breaker never sees a large selection whole.
  A burst that fills all 32 slots is therefore held whatever the threshold says: judged on the threshold
  alone, the first 32 of a 300-file selection went to Dropbox in an account of 440 files, and with 2,000
  files or more the one-by-one stream that follows (about 1.5 deletes a second through the write lane)
  could never reach 200 within the window, so a whole folder would have gone unasked. The cost: deleting 32
  files or more in Finder always asks, and the banner gives the count so far, since the rest has not arrived.
  An answer covers the operation: the calls waiting, the rest of the selection however long, and items the
  system sends again (a call that gave up waiting, even if the answer came after it gave up, and a confirmed
  delete Dropbox did not take), which carry their answer whatever comes between. A call that gave up counts
  as the selection's own delete only while the selection is still arriving: one that comes back later
  still takes its answer, but does not reopen it for what follows. The rest of the selection
  takes the answer within 5 s of the item before it or of a confirmed delete returning, or, for a
  confirmation, while a delete it let through is still on its way to Dropbox, for up to 30 s from the later
  of the two, since the system sends the next item only as one returns. The write lane sends the deletes one at a
  time, so with 32 waiting a call lasts 16 s at the median and up to 3 min, and the calls return about 0.75
  s apart but now and then seconds apart: a 3000-file selection was asked about again after 27 minutes, most
  likely on one gap over 5 s (DBSYNC-127). The cost: a deletion of something else made within 30 s while
  the tail is in flight takes the confirmation, as one within 5 s always did, and its items keep it when
  the system sends them again. A refusal sends nothing and is carried by the 5 s gap alone; a retry carries
  its own answer and keeps no other open. Once the stream stopped, any later delete is a new question,
  including the same files deleted again after a restore: the system does not retry a
  `deletionRejected`. A burst under 32 is judged together with the
  small bursts let through in the last 60 s, so small selections made one after another are asked about
  once they add up; those let through before the question have gone. A confirmation empties the window. A
  burst is judged before another can start, so a delete that arrives as a mass deletion settles cannot let
  it through unasked; an answer nobody was waiting for (every call gave up) settles its own burst before
  the next delete is looked at. The cost of the stream is that a delete of something else made while the
  rest of an answered selection is still arriving takes that answer. The answer is one key, last click
  wins; the click names the question it answers, and counts only if that question is still on screen (the
  sync folder's comes first); it is cleared when a question opens and dropped with the question at
  startup, because the burst it was about lived in memory.
- **Move to Trash** (Cmd+Delete) needs `allowsTrashing`. The domain sets `supportsSyncingTrash` to NO, so
  Finder moves a downloaded file to the user's Trash and sends `deleteItem`, and offers to delete one that is
  not downloaded. The setter exists from macOS 15; before it the items do not offer trashing, and only Delete
  Immediately works.
- **Cached capabilities.** The system keeps an item's capabilities until the item reaches it with another
  version. `ItemFormat` is part of every anchor and every metadata version, so a build that changes what an
  item reports bumps it, every older anchor expires into a rescan, and the rescan replaces each item. Slice
  3's read-only items kept Finder refusing deletes until this existed.
- **Reimport** (`mayAlreadyExist`): a folder, or a file with no content on disk, that matches a live child of
  the same name is answered with that row; an unmatched file with no content is refused, which removes the
  empty placeholder; anything else is an ordinary create.
- **Change order.** `enumerateChanges` reports updates before deletes. The other order would delete a child
  that moves out of a folder deleted in the same batch; this one can make the system rename one of two items
  that swap a path in one batch, which loses nothing.

### Offline (slice 5)

- **No system pin.** A third-party domain gets no *Keep Downloaded* of its own: the item fields the system can
  change do not include the content policy (`NSFileProviderItemFields`), and the Dropbox client offers *Make
  Available Offline* and *Make Online-Only* as its own actions (`NSExtensionFileProviderActions` in its appex).
  This domain does the same, named *DropboxSync: …* because Finder lists a provider's actions loose, with
  the app's icon and no submenu.
- **The pin is the host's.** The extension stays a reader: each item is one `pin` or `unpin` exchange
  request, and the host writes `fp_pin` and signals. A pinned item reports
  `contentPolicy = .downloadEagerlyAndKeepDownloaded`, which a folder passes to what is under it. When a pin
  changes, the item and every live row under it take a sequence value, because what is under a pinned
  folder reports that too: `userInfo.inherited`, an `i.` in its metadata version, and neither action, since
  it is offline through the folder and the system would refuse to evict it. A folder moved into or out of a
  pinned folder has the live rows under it stamped by the write that moves it (delta or snapshot); a move
  that stays on the same side stamps only the folder. A multiple
  selection reaches the action whole, so items under a pinned folder are skipped there as well. A pinned
  item carries a `p.`.
  Other items keep their format-3 version and need no rescan. Unpinning a folder takes every pin under it,
  so it can be evicted whole.
- **Where pins go.** A pin goes with its row when the row goes: a snapshot that drops the item, or a pruned
  tombstone. A clear keeps them: identities survive it, and the clears that are not the user's (the switch
  turned back on, a failed snapshot or a failing delta recovering) are followed by a reseed of the same
  items, whose sweep then drops the pins of those that did not come back. `reset_sync_state` drops every
  pin: leaving the account, and changing the sync folder, which runs it too. An extension that runs before the host has created `fp_pin` (a new
  bundle, an old host still running) reads everything as unpinned.
- **Pinning downloads by reading.** Measured on battery (26 %, unplugged): the system took the pinned item
  and logged `scheduling background download <reason:content policy>`, and `requestDownloadForItem` logged
  the same with `reason:direct request`; `dasd` then held `com.apple.fileproviderd.background-download`
  under its *Battery Level Policy*, so the files stayed in the cloud. A plain read of the same file
  downloaded it in 2 s. So a pin carries the domain's visible folder (`getUserVisibleURL`), and the host
  reads one byte of every live file at or under the item there. One queue serves every pin, with two
  readers, so these reads alone leave half of the extension's four download slots for a file the user
  opens (on power the system also downloads pinned items itself, which this does not bound); a read whose
  pin is gone by its turn (Make Online-Only came first) is skipped. The readers are threads of their own:
  a read blocks until `fetchContents` is served through the exchange, which runs each request on its own
  thread. The host reads only in a real directory (not a symlink) directly under `~/Library/CloudStorage`,
  whatever the request says; without one the pin still takes and the files download when the system's
  scheduler allows.
- **Later content is read too.** After each delta commit the host reads the pinned files that commit
  stamped (a new revision, a file added or moved under a pinned folder), through the same queue, at the
  domain folder the last pin named (kept in `app_config`, checked again before use). Without a pin that
  named a folder, nothing is read and the system's policy downloads them when its scheduler allows.
  Measured on battery (16 %): a new 175 MB revision of a pinned, downloaded file was read 5 s after its
  delta and downloaded in full. A file added under the pinned folder failed `NotFound` 0.1 ms after the
  commit, before the system had created it, so a read of a file a delta brought waits for it, ten times a
  second apart; a pin's own reads do not wait.
- **Unpinning evicts.** *Make Online-Only* unpins and calls `evictItem`, asked again for up to 5 s while the
  system still holds the pinned policy (`nonEvictable`). It is offered on anything pinned or downloaded, and
  on folders, that is not under a pinned folder, so it also replaces *Remove Download*.
- **The system's Download Now and Remove Download are hidden** (`NSExtensionFileProviderAllowsContextualMenuDownloadEntry`,
  `NSExtensionFileProviderAllowsUserControlledEviction`): next to the two actions they read as the same
  thing. Opening a file still downloads it, and the extension's own eviction is unaffected.
- **What is downloaded is the system's.** A replicated extension's `isDownloaded` is ignored and Finder shows
  the system's own state, so the host records only the pin; `fp_item.downloaded` stays unused.

### What stays and what is gated at the cutover

Gated off on macOS, kept for Windows: the filesystem watcher, the local scan and the rename heuristics, the
placeholder-folder logic (DBSYNC-111), sidecar materialization and the `hydrate_cloudsc` producers. Reused: the
remote delta, the longpoll and the job engine, the retry classification and the mass-deletion guard, moves,
deletes and the conflict resolver, and the download and upload paths adapted to staging. On macOS `sync_folder`
stays unset, and the gating is explicit rather than implied by the unset value. Windows does not change.

How (slice 6): `platform::sidecar_pipeline()` is false in a macOS build, and the pipeline's entry points ask it
first: the watcher, the scan, the job executor (`process_sync_queue_internal`), the delta's half that feeds the
folder (`apply_delta_entries`), the seed's reconcile of the local index and its `known_folders` backfill, the
remote refresh behind the periodic scan, the placeholder indexing and listing, `.cloudsc` opens, hydrate,
dehydrate and the manual download, the shell actions and the Finder Sync overlay state. Tests turn it off and
check each of them with a folder stored and work waiting in it, except the `.cloudsc` open handler, which needs
a running app. The longpoll runs for the projection there and for the sync folder elsewhere, never for both;
`set_sync_folder` refuses, and *Sync now* answers that there is nothing to run. The `.cloudsc` file association moved to `tauri.windows.conf.json` and
`tauri.linux.conf.json`, so a macOS bundle declares none, and the Finder Sync extension sets an empty
`directoryURLs` and reads nothing. *(Amended 2026-12-24, DBSYNC-123: the appex has been removed.)*

## Consequences

- One Dropbox client means one set of retry, conflict and mass-delete rules, and one writer of the index. The
  cost is that the extension is only as available as the host: the login item and the retryable error exist
  for that.
- The extension is small and offline: it can be reviewed as "reads a database, writes a request file, copies
  files in the container". It cannot leak a token because it never has one.
- Requests hold an item id and results a version and a class, so no name or path sits in the exchange. The
  file names are random, and only the staged bytes are user content.
- The database schema becomes an interface between two processes, so migrations are additive and the extension
  reads through a read-only connection. WAL and `-shm` under the sandbox need checking when the read path is
  built (slice 2).
- The Finder Sync extension stops monitoring on macOS at the cutover; deleting the appex is a separate ticket
  (ADR-0003, amended). *(Amended 2026-12-24: DBSYNC-123 removed it. The sandbox, App Group and signing rules
  are in [ADR-0005](0005-macos-app-sandbox-app-group-and-signing.md).)*
- `.cloudsc` code is not deleted; Windows still uses it.

## Not verified

- **Measured by slice 1 (#233):** a domain mounts from our host, notarization accepts a bundle with two
  appexes, and the `objc2` + `block2` calls to `NSFileProviderManager` (`addDomain`, `removeDomain`,
  `getDomains`) work at run time. The finding that the File Provider appex disables Finder Sync on macOS 26
  is recorded above.
- **The working-set signal** (`getDomains`, then `managerForDomain:`, then
  `signalEnumeratorForContainerItemIdentifier:` with the framework's working-set constant) is written
  against the SDK headers and has not run live; a wrong selector is a crash, not a compile error.
- **Whether a sandboxed extension can read the host's SQLite file under WAL** through the group container.
  Slice 2b checks it, with the host running and with it quit.
- **Measured by slice 3 (#235), signed but not notarized:** the Darwin notification and the `flock` both cross
  the sandbox; a 379 KB file opened through the queue in under 2 s; with the app quit an open failed in 0.56 s,
  and it worked after relaunching.
- **A file whose transfer takes longer than the download's 300 s timeout** fails as a transient error, and
  keeps failing on every retry. The bound is inherited from the existing download path.
- **Measured for Paper documents (#235):** the feed lists one like any file, with a size and a
  `content_hash`; its download answers `409 unsupported_file/`; the system shows nothing for the refusal; and
  `https://www.dropbox.com/preview/<path>` opens the document, with the parent folder in lower case, by
  redirecting to its link. A `/home?preview=` URL does not: it lands on the home page.
- **The login item** (`SMAppService`) registers in this app. Starting at a real login has not been observed.
- **Measured by slice 4 (#236), signed but not notarized:** creates, edits, renames, moves and deletes of
  files and folders; a 200 MB upload through a session, with Dropbox's `content_hash` matching the file; a
  stale edit and an edit racing a remote delete both ending as conflicted copies; a delete racing a remote
  edit restored; 50-file selections restored, then confirmed with a single question; Move to Trash on a
  downloaded and on a dataless file, on macOS 26; how the system sends a 300-file selection (32 at once,
  then one per answered call).
- **Not observed:** a modification arriving after the feed has already removed its row (the host answers
  `noSuchItem` and the header says the system then re-creates an edited item); a reimport
  (`mayAlreadyExist`); the order of updates and deletes when one item replaces another at a path; a
  non-recursive folder delete; a package; Put Back from the Trash.
- **Known gaps, left to the delta's echo:** the subtree path rewrite after a folder moved here applies to
  whatever sits under the old path when it runs, and does not recompute selective-sync state; and paths
  this host lowercases itself (the hide check, a delete's tombstone) use Rust's `to_lowercase`, which
  differs from Dropbox's `path_lower` for a few characters.
- **Deep or large folder deletes and renames** (fact 4 above): the prefix fallback exists because the
  listing of every descendant is unproven. The contract text itself comes from the classic `/delta` rules and
  was only checked against the shapes captured in #234.
