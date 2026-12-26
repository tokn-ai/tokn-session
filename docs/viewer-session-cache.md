# Viewer session cache

The viewer loads history on demand and keeps eight resident sessions at most.
The selected session in each viewer window/browser tab is protected by a
renewable lease. Other explicitly opened sessions are evicted least recently
used first, after background preloads. File activity never updates user-access
recency. A session unload cancels its subscription and releases its history.

Each view reports up to 128 sidebar candidates, scoped to its current filters
and the selected session's full project directory. Debounced source changes can
preload at most two candidates into spare cache space. Preloading neither
selects the session nor acknowledges unread messages. It cannot evict an
explicitly opened session to gain admission. Candidates outside the current
scope are dropped. A new preload can replace a background session only after
its initial load completes and it has been idle for 30 seconds. A session also
waits 30 seconds between preload attempts after eviction or failure. Activity
updates this idle timer without changing user-access recency; three streaming
candidates therefore cannot continuously evict and reload one another. Explicit
opening bypasses the preload cooldown. The cache also considers an estimated 64 MiB memory target;
currently selected sessions may exceed it. These are internal policy constants,
not user settings or a strict process-RSS limit.

## History windows

The opening window targets the last three visible prompts through the latest
record, including the current unfinished turn and usage.
The reader includes adjacent turn-start records and widens the boundary when
tool/compaction dependencies require older context. Hidden provider messages do
not count as user prompts. Histories with no user prompts use a 300-event tail,
aligned to complete source records and their required context.

Codex stops at a complete execution once it has three prompts, 4 MiB of
decoded source or 2,048 records. Several prompts can share an execution.
Long stretches of work can produce pages without prompts. These targets
allow a single large execution or an earlier dependency to stay intact.
A separate backward probe checks up to 32 MiB of preceding rows for the
last model and usage snapshots. It skips normalization of those rows and
stops at oversized records. Without an execution boundary or when a
subagent needs its parent trigger, the reader can still need the full file.

On a cache miss, selecting a session starts the read before React renders
the loading state. The request waits for the update listener. Only the
committed selection can publish its page. Concurrent updates wait for the
baseline, and a gap during publication schedules one follow-up read.
Changing sessions or levels retires the old subscription.

The live display returns to the newest three prompts when a seventh
arrives. The promptless equivalent is 300 events after 600. Long stretches
of Codex work between prompts also roll at execution boundaries. The
journal marks a new page after 4 MiB of encoded records or 2,048 records
and retains the current and previous pages for display. A tool dependency
or an outstanding question can keep additional context in the live display.
The subscription for each tab can also hold a reading window of two adjacent
pages. A scroll toward either edge moves one page. The page in common keeps
the visible row at its previous offset. The old page on the far side can be
released, including expanded work, details and inspection resources. Buttons
remain available for either direction and Jump to latest restores live follow.
If a scroll reaches the edge during a refresh, the Viewer remembers the
direction and uses the new cursor after the update. A layout change alone
does not page. Scrolling down at the live edge resumes following even
when the content is too short to move.
The host continues to deliver live status and question updates to a tab
reading older history.

For Codex and Pi the selected reader can keep the live end subscribed while
reading history. A separate subscription holds the previous window for an
immediate reversal. An intentional scroll near an edge may start one more
read in that direction. Crossing the edge adopts the prepared window and
its subscription. Incoming replies update the inbox without moving the
reading line. If several new turns move the live end, normal downward
paging still visits the intervening turns. Jump to latest can go straight
to the live subscription.

Each of these three optional windows has a 4 MiB estimated payload limit.
All mode, larger payloads, expired subscriptions and changed source
generations use the normal page request. Switching sessions or levels
releases the extra subscriptions. This limit covers retained display
data and excludes DOM nodes, the host reader and in-flight transfers.

Switching away releases the live timeline subscription. The viewer retains
its display and revision. The host keeps up to eight released display projections
within the timeline cache's 64 MiB budget, separate from the source reader cache.
Reopening paints the saved display immediately. One request then returns the
changes since that revision or a fresh snapshot if the baseline is unavailable.

The live reader writes normalized records to an anonymous temporary journal
with offsets, fingerprints, turn boundaries and dependency positions in
memory. Subscribers with the same native data needs share this reader.
Paging in the Viewer never prepends to it. A Codex page before the live
journal has its own temporary journal. Overlapping views share immutable
records, and the last owner releases that page and its file. Going back to an
evicted page reads only the missing range from the provider. A temporary
SQLite index with a 64 KiB page-cache target keeps numeric source boundaries
and absolute event positions for visited pages. It has no transcript text.
The live journal and its indexes still account for records appended since
opening the reader. Other providers can journal the entire source at open.

Each reader reserves a slot during initialization. Subscribers to that
reader share one initializer. Unrelated sessions do not wait on that
initializer's I/O. Dropping an embedded subscription releases its handler;
the last subscriber cancels the reader. Cancellation is cooperative around
provider decoding and between journal records. Reads combine up to 128 adjacent
records or 256 KiB per batch. A single larger record travels alone. SQLite
readers compute a row digest only when their native checkpoint reports
a possible change.

For embedded Codex windows, the initial and earlier ranges go into the
journal in batches of up to 64 rows, flushing once source data reaches
256 KiB. A retry or failed validation discards the staged range. The
first matching reader receives a single batch of compact observations
directly. A concurrent edit invalidates this transfer and the reader uses
the new committed journal.

With native inspection enabled, the embedded Codex journal keeps a
record's original envelope only if it produced events and every sibling
permits inspection. A duplicate with no events still occupies a record
position. Its unused native body can exceed the entire record limit, so
the Viewer drops that body before journal encoding. For large paginated
tool results duplicated by canonical items, the decoder borrows inline
image URLs while validating the row. This also applies to event-only live
appends and the activity index. The reader releases line buffers larger
than 1 MiB as soon as the row is complete. Legacy records, malformed outputs
and calls associated with questions or goals still take the full path.
Raw subscriptions can request complete native records, including duplicates.

The display keeps fields needed by the timeline and grouping, including
shell exit status, cancellation and the presence of encrypted reasoning.
Inspector restores full observations from the exact journal revision
that supplied the display, even after a file replacement. It checks all
siblings before returning native data. Individual requests read one record
at a time. All can reuse decoded records within one request when the
journal fits both 4,096 rows and 16 MiB of encoded data. Larger journals
use one read batch at a time. Neither path retains a decoded detail cache
after the request.

Generation-scoped event keys use stable source positions. Lazy Codex ranges
start at an opaque positive anchor. Moving the window preserves the keys
of overlapping cards, details and translations. Codex reading slots use
segment, byte position and observation index so the reading line can survive
a host restart. The reader verifies source and lineage guards before it
publishes a page.
The follower stays live on the committed window if the earlier request fails.
If a raw reader needs a wider rebuild, it checks the overlapping IDs in
journal batches and restores changed event counts only after every ID
matches. The live reader keeps no second list of per-record digests.
A replacement changes the generation and clears affected caches. The explicit
`has_earlier` flag controls loading; positive positions do not imply missing history. A separate
presentation slot can restore trajectory disclosure after a replacement; it
must never identify cached content. Inspector/native requests remain tied to
the same displayed snapshot. Malformed or interrupted updates cannot replace
the last committed window.

## Modes and limits

Automatic mode uses the embedded service. External mode uses protocol 4
for the providers advertised by the selected endpoint. Both use `follow`
for the live edge and `read_window` for history. The active follower owns
the source generation. Browsing an earlier range never changes its scope.
An explicit CLI report can scan the full history independently.

Selected indexed sessions have a separate wakeup from sidebar discovery.
JSONL readers watch the selected file. SQLite readers on macOS, Linux,
Android and Windows watch the database directory and accept only the database
and WAL names, so checkpointing and recreating the WAL keep working. On macOS,
Kqueue watches the directory itself for name changes and attaches to each
new WAL for subsequent writes. It never opens SQLite's main database or
shared-memory file. Reader locks in SHM do not trigger reads. Other
backends watch an existing WAL.
Bursts wait for 16 ms of quiet, capped at 80 ms. The regular version check
still covers missed notifications and unavailable watchers.

The memory target estimates retained serialized payloads and their live copies.
It excludes runtime overhead, normalizer state, compact indexes and temporary
parsing allocations. Three turns can themselves be large. Session lists and
retained client windows have independent 128 MiB payload budgets. Embedded
Codex windows charge the compact records passed to the engine, including
live appends and shared suffixes. Public readers charge complete records.
The full journal has its own disk and index limits. Readers that
buffer a whole source retain a separate 128 MiB materialization budget.

Codex source length is unrestricted by these payload budgets. Sequential
activity projections stream plain/compressed records; lazy reads select recent
turns and bound the materialized range or append batch. Individual Codex records
are bounded at 128 MiB, with a 120-second operation deadline. Compressed backward
reads borrow from a shared 512 MiB temporary-disk pool. For large archives the
decoder and writer overlap using two recycled 512 KiB buffers. A live window
can reuse an anonymous decoded file until its source changes or it reaches the start.
The pool evicts idle files under pressure. Tool and question correlation caches
have their own retained-byte budgets.

Disk journals share a process-wide 2 GiB disk budget, 64 MiB conservative index
estimate, and one million records. Records are independently bounded for the
8 MiB transport frame. Snapshot clones share storage reservations; failed writes
truncate staged data before releasing credit, and the last owner releases the
journal. A quota error preserves the last committed history. These budgets are
resource controls, not a maximum lifetime session size.

Retained source revisions share observations and logical items with the
preceding revision. Readers commit a complete batch of replacements and
appends atomically. The source journal keeps at most 128 compatible edits
and 4 MiB in its overlay. The shared index budget accounts for the encoded
edits until the last reader drops them. Structural changes rebuild the journal.
See [source delivery](relay.md#local-snapshotfollow-service).

Initial reads and some source rewrites may transiently normalize the entire
selected source. Codex/Pi normalizers keep
their append cursors, while mutable SQLite providers still scan a consistent
row snapshot to detect edits. WorkBuddy/DSH still normalize changed grouped
sources before reconciling them. A hard process-memory cap would need further
provider streaming and disk-backed retention of explicitly loaded pages.

OpenCode/ZCode retain compact row fingerprints and shared normalization
checkpoints. The reader groups parts by message and orders them in memory,
keeping large tool payloads out of SQLite's temporary sort. Unchanged rows
reference the previous disk journal. The reader decodes new or changed rows
and reprocesses dependent rows until normalization state converges. Unrelated
WAL writes still scan and hash the session rows.

Views renew every 30 seconds and expire after 90 seconds without a heartbeat.
Monotonic lease revisions prevent a delayed update from reversing a release.
Multiple views can protect the same session; switching machines releases the
old machine's lease using its original transport. No view lease changes unread
state.

Frontend replicas and semantic delivery levels are described in [session updates](viewer-session-updates.md).
