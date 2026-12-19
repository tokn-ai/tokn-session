# Viewer read performance

## Session engine

These synthetic fixtures isolate parts of the host on one machine. They
exclude live agent execution, network latency, React and painting. Each range
spans the medians from two runs of the same debug build. The previous code
column shows one earlier median per fixture. Machine load varied across runs.

| Component | Fixture | Previous code | Current code |
| --- | ---: | ---: | ---: |
| Stage a file append | 1,004 sessions | 3.98 ms | 0.60–1.00 ms |
| Stage a file append | 5,004 sessions | 18.63 ms | 0.59–6.94 ms |
| Complete the pending body | 1,004 sessions | 15.34 ms | 0.25–0.33 ms |
| Complete the pending body | 5,004 sessions | 94.14 ms | 0.24–0.69 ms |
| Publish a background update | 1,004 sessions | 28.48 ms | 1.09–1.58 ms |
| Publish a background update | 5,004 sessions | 139.86 ms | 1.15–1.88 ms |
| Compute work card clocks | 100 segments | 1.57 ms | 0.17–0.49 ms |
| Compute work card clocks | 500 segments | 77.74 ms | 1.36–2.27 ms |

The indexing fixture uses an in-memory SQLite index, a temporary file and a
scripted repository. Each of seven appends stages just that file and completes
one body. A partial index selects pending sessions. The completion lookup
checks only the current session and possible former locations. SQLite maintains
progress counters in the write transaction.

The publication benchmark times a separate step after indexing. Previously
the host read every session for a provider to find the affected family.
Now each of five trials reads three rows for the child and its two ancestors.
The fixture also prints a wider fanout comparison. Broad membership changes,
reparenting and recovery still require a wider query.

The clock fixture times five passes over prebuilt work groups in one active
turn. A sparse lifecycle index avoids repeatedly scanning to the turn start.

| Operation at Steps | Fixture | Full projection | Incremental projection |
| --- | ---: | ---: | ---: |
| Append one prompt | 100 retained turns | 13.98–21.86 ms | 0.45–0.86 ms |
| Append one prompt | 1,000 retained turns | 166.74–346.88 ms | 0.59–0.79 ms |
| Replace the final reply text | 100 tool calls | 3.23–7.81 ms | 0.23–0.30 ms |
| Replace the final reply text | 1,000 tool calls | 31.46–75.74 ms | 0.36–0.39 ms |

These comparisons alternate full and incremental projection in one binary
over seven trials. The engine already holds the updated observations. Timing
includes building the timeline, encoding update values, diffing and recording
the subscription baseline. Appending the prompt visits four observations in
both sizes. An independent text edit revisits only the reply. A clock change,
late result, unresolved question or uncertain dependency can require more work.

| Journal operation | Repeated encoding | Single encoding |
| --- | ---: | ---: |
| Load 160 records totaling 10 MiB | 1.53–3.36 s | 0.38–1.21 s |
| Append ten 64 KiB records | 89.99–205.94 ms | 25.77–42.86 ms |

The journal fixture compares two paths in the current binary over three
trials. The first recreates the previous byte counting, encoding and digest
work. The second uses the journal bytes for size accounting. Both start with
normalized records and include temporary file writes.

Run the component benchmarks serially with

```sh
cargo test -p tokn-viewer-core --lib benchmark_ -- --ignored --nocapture --test-threads=1
```

## Viewer update cost

The Viewer benchmark changes the last reply in an already displayed Steps
conversation. One reader receives a complete snapshot with freshly decoded
objects. The other receives the changed reply and its invalidation key.
The numbers below span the medians from two runs on the same machine. Each
run alternates the two paths for two warmups and nine measured trials.

| Retained replies | Replacement snapshot | One changed reply |
| ---: | ---: | ---: |
| 1,000 | 7.48–8.01 ms | 0.048–0.056 ms |
| 10,000 | 50.36–99.59 ms | 0.075–0.084 ms |

Timing starts with decoded objects in Node and includes validation, updating
the display array, committing resource changes and reading the sidebar preview.
It excludes transport, JSON decoding, React rendering and painting. The test
checks that the first row retains its identity, the last row and preview show
the revision, and only the changed key is invalidated on a delta.

Matching snapshot orders keep their position indexes. A snapshot still
visits every supplied row and removes absent ones. A delta only validates
the changed rows and order edits. Replacing a visible row still copies the
array of display references. A changed group can also require checking its
members.

Run from the repository root with

```sh
pnpm -C apps/viewer run bench:session
```

## Rust row storage

The host and SDK allocate optional card data only for rows that carry it.
On a 64-bit ARM build, `std::mem::size_of` reported the following inline
sizes during development.

| Type | Inline payload slots | Separate optional payloads |
| --- | ---: | ---: |
| Viewer `EventSummary` | 2,504 bytes | 512 bytes |
| SDK `SessionItem` | 2,976 bytes | 88 bytes |

The SDK row contains a pointer to its summary, detail, event or notification.
For example, an ordinary message with a summary occupies 88 + 512 bytes
before text, collection buffers, shared ownership and allocator overhead.
An agent activity can still carry two session summaries. These figures
describe object layout and exclude process-level memory use.

## Earlier measurements

The following profiles predate the shared session engine. They describe the
workloads that led to the current design. Use the component benchmarks above
for measurements of the current paths.

### Investigation

A five-second macOS stack sample of the running debug viewer on 2026-09-20
showed index refreshes, SQLite row decoding, and metadata/key construction
on active worker stacks. One process CPU reading was about 130%. The local
index contained roughly 4,600 sessions. This reading includes a live workload;
it is not an idle baseline or a release-build measurement.

Two paths amplified small changes:

- A changed-file notification loaded all indexed sessions, built full session maps,
  and opened the file's header before recognizing a duplicate revision.
  Periodic scans of other providers also decoded unrelated Codex rows.
- A linked Codex rollout rediscovered its lineage, read and normalized all
  retained history, then serialized old and new records to compare them after
  each append. Local cache hits rediscovered the same lineage too.

Relay emits a hint per normalized record. Those hints previously bypassed the
filesystem watcher's batching, multiplying the indexing work while streaming.

### Indexing and follow behavior at the time

The durable index owns discovery and bounded presentation metadata. Known file
updates query only their source and sole present session, check the file
revision before opening the header, and use an indexed duplicate-identity
lookup. Membership or identity uncertainty still requests a full provider scan.
Full provider scans retain that provider's tombstones for relocation but do
not decode other providers. Revision/generation preconditions still protect
concurrent writers.

Relay hints share a 200 ms quiet window with a one-second maximum batch age.
Explicit retry, recovery, and scheduled deadlines retain priority. This batches
index work; it does not delay the authoritative snapshot reader's live feed.

`CodexHistoryReader` owns the resolved physical history, normalizer, byte
cursor, incomplete final row, and ordinal state. Cold reads verify inherited
cutoffs. Successful warm reads return an append delta; resets return a complete
replacement. The viewer retains historical record allocations and serializes
only new records. Errors discard the reader's tentative state while the viewer
keeps its last published snapshot, so retries cannot skip a rejected batch.
An inherited parent can keep appending beyond the saved cutoff without
rebuilding the child; the reader checks the unchanged bounded prefix guards.

Local snapshot cache hits stat their already resolved files. They do not scan
directories or parse headers. Changed or missing dependencies force a fresh
read. A cached lineage stays bound to those physical files until invalidation;
new competing candidates are detected on the next discovery.

### Append-only contract

Native Codex JSONL growth is treated as append-only within one physical file.
Replacement, truncation, same-size edits, changed history configuration, and
changed header/tail guards invalidate the reader. Inherited references remain
bounded by their saved exclusive byte and ordinal cutoffs. Partial final rows
are buffered until a newline arrives.

The reader compares the complete owning metadata header and a bounded tail
guard without reparsing history. These guards catch common rewrite-and-grow
cases, but cannot prove that arbitrary middle bytes were not edited while the
file grew. Detecting every such edit requires rereading the prefix or a stronger
provider revision protocol. This tradeoff is explicit rather than claiming
metadata alone proves immutability.

Append-only source records also do not imply immutable rendered cards. Tool
results, compaction pairs, and turn completion can revise earlier projections.
Any future projection cache must preserve those dependencies.

### Initial measurements

Reproducible manual debug benchmarks use temporary fixtures and do not write
provider sessions. The catalog comparison ran the same fixture on merged
commit `110c509` and the updated code. Linked history compares ten complete
reloads with ten warm reader polls in the same executable.
The catalog fixture uses an in-memory SQLite index; real disk commits add I/O
latency beyond the measured lookup and metadata work.

| Workload | Before | After |
| --- | ---: | ---: |
| 5,001 sessions; 200 duplicate file hints | 6.75 s | 14 ms |
| 5,001 sessions; 100 actual file appends | 3.19 s | 24 ms |
| About 1 MiB inherited history; 10 appends | 137 ms | 0.97 ms |
| About 10 MiB inherited history; 10 appends | 1.34 s | 2.16 ms |

The catalog benchmark reduced header reads from 300 to 100. Warm history
appends parsed exactly ten rows, read about 2 KiB of new body data, and performed
zero lineage discoveries at both sizes. Header/tail guard bytes are counted
separately. Unchanged polls parse no rows. These component timings do not imply
the same proportional reduction in whole-app CPU.

Run the manual benchmarks with:

```sh
cargo test -p tokn-viewer-core targeted_catalog_benchmark --lib -- --ignored --nocapture
cargo test -p tokn-session-codex benchmark_linked_history_appends --test history -- --ignored --nocapture
```

Use separate target directories when comparing separate source checkouts.
Normal regression tests assert operation counts, state continuity, and reset
behavior; they do not impose machine-dependent timing thresholds.

### Follow-up profiling after session windows

Two five-second samples on 2026-09-21, 102 seconds apart, both caught a
worker in initial history journaling and another in a complete catalog scan.
The running binary contained the LRU code. About 58% of the journal worker's
samples were in fingerprint serialization/hashing; the rest were principally
journal encoding/writes. Codex metadata SQLite reads and repeated sidebar
relation/key construction also appeared. The Relay child was mostly sleeping.
These are wall-stack samples: SQLite read waits are not CPU measurements, and
they do not establish which notification triggered the full scan.

The follow-up changes address repeated work at its source:

- Three writing candidates cannot rotate through the two background slots on
  every change. Loading/active preloads retain their slots; idle replacement
  and per-session retry cooldowns use 30 seconds. Explicit access is immediate.
- Normalized payloads are encoded once for journal writes and byte charging.
  Append-only Codex/Pi readers no longer hash records they never compare;
  mutable providers hash the same encoded payload that is written.
- Embedded subscriptions own their server handlers. Initial loads share one
  reservation per session without holding the global session lock during I/O.
  The last subscriber cancels work; provider decodes check cancellation around
  their blocking operation, while journaling also checks between records.
- Sidebar requests coalesce index notifications into one trailing refresh,
  including during pagination. Query changes still start immediately.
- Routine source hints skip rebuilding candidate sets when no view expired.

A manual debug benchmark alternates the previous triple-encoding algorithm
and the updated path three times in one executable, using the same disk
journal and index work. Median timings for 160 records with 64 KiB responses:

| Journal workload | Previous encoding | Updated encoding |
| --- | ---: | ---: |
| 10 MiB initial load | 1.625 s | 342 ms |
| Ten 64 KiB appends | 106 ms | 19.7 ms |

This measures journal construction, not provider decoding, catalog scans, or
whole-app CPU. The live development viewer restarted during implementation,
so these results are not a controlled before/after process-CPU comparison.
Run it with:

```sh
cargo test -p tokn-viewer-core benchmark_journal_initial_load_and_appends --lib -- --ignored --nocapture
```

### Compact background publication

Two live macOS stack samples on 2026-10-18 caught the debug viewer repeatedly
reconciling compact metadata for all remembered sessions during ordinary chat
updates. The index held 14,555 rows. One shared-reconciliation worker appeared
in 2,652/3,651 and 5,231/6,369 wall sample units, principally in whole-provider
metadata reads, session-key construction, and JSON/SHA-256 fingerprints. These
are stack exposure counts, not CPU percentages.

Known-file staging set the sidebar's `catalog_refresh_required` flag, which also
triggered full compact recovery. The default All scope expanded that recovery
to every startup fingerprint. Sidebar refresh and compact recovery now have
separate signals: ordinary header staging does no compact work, and completed
bodies publish only their changed sessions and canonical ancestors. Membership,
relationship, relocation, and shared-index recovery retain full reconciliation.
Notifications derive present inventory, attention, messages, and tombstones from
one provider row snapshot instead of decoding provider metadata twice.

A synthetic debug benchmark compares the former All-fanout policy with targeted
publication in the same executable. Both arms use the updated one-snapshot
projector, identical cached fingerprints, and one append to a temporary source;
fixture setup and body indexing are excluded. Five trials alternate arm order:

| Indexed sessions | Former All fanout, median | Targeted publication, median |
| --- | ---: | ---: |
| 1,004 | 222 ms | 24.8 ms |
| 5,004 | 1,215 ms | 134 ms |

That version checked three fingerprints (child, parent, grandparent) and
loaded one provider-wide metadata snapshot per body notification batch. The
[session engine measurements](#session-engine) above cover the subsequent
change to read just the connected family. Reparenting and removal still use
a wider query.

```sh
cargo test -p tokn-viewer-core benchmark_background_append_publication --lib -- --ignored --nocapture
```

### Pending-body source races

Follow-up profiling of the rebuilt debug viewer on 2026-10-18 still measured
high native CPU: 31.6 CPU seconds over 40 seconds in one observation and 27.2
over 40 seconds in another. WebContent was mostly idle. Stack samples caught
complete provider scans and compact recovery, rather than ordinary targeted
publication alone. A watcher probe with the same session roots and lifecycle
parents observed only targeted JSONL changes and unrelated parent events during
the second window; it did not observe a provider-wide scan. This does not rule
out service-level recovery after a new-file hint.

A pending body job can outlive its captured file revision. Treating that case
as a competing index commit published a full compact reconciliation while
leaving the obsolete job queued, allowing the same work to repeat on every
body retry. Known Codex/Pi JSONL source races now request one targeted header
restage without publishing stale notification state. A newer index generation,
uncertain identity, or unsupported source retains the conservative recovery
path. Regressions cover races before and during loading, successful restaging,
and competing-writer recovery.

After the development viewer rebuilt and restarted, a quiescent-Cargo window
used 0.65 CPU seconds over 45.01 seconds (1.44% of one core). All observed
watcher callbacks in that window were outside session roots. Both the restart
and the source workload could have affected the result.

## Remaining work

- Session residency and turn windows bound [retained histories](viewer-session-cache.md). Payloads outside the retained window
  live in temporary disk journals. Initial/replacement parsing can still have
  full-source transient allocations, and the selected-session memory target is
  soft so explicitly loaded history does not disappear.
- Embedded snapshot readers use bounded typed frames. The disk journal and
  external TCP frames still encode records, and materializing an explicitly
  requested large window still costs memory.
- Shared logical items avoid rebuilding tool operations for every request.
  Long single turns, open questions and linked sessions can still require
  scanning a large range for presentation. Measure these cases separately
  from repeated small turns.
- Indexed Local and Automatic now share the windowed provider reader. Ordinary
  standalone historical Codex/Pi loads still perform separate metadata/count
  and normalization passes.
- Managed Relay normalizes full payloads that Automatic consumes as path hints.
  A compact invalidation feed would avoid that duplicate work.
- Sidebar relation rebuilding and unwatched-provider recovery scans remain
  candidates for profiling after the current changes are loaded.
