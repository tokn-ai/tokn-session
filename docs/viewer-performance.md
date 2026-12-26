# Viewer read performance

## First launch with a large library

Measure time to the first usable row separately from the time to finish all
previews. With a new private index, the host checks up to 32 recent Codex
paths against their headers while native watches start. A missing Desktop
database falls back to the filesystem. The directory walk supplies a file
count. Verified sessions appear in batches, and the inbox reports how many
files it has checked. A file can be a duplicate or unreadable, so the two
counts can differ. Opening a row starts its own reader. Session control waits
for reconciliation.

After the first publication, the file counters update independently of the
list. During a large scan the host refreshes the list as the collection
doubles, with a minimum interval of 750 ms and a maximum of four seconds
between qualifying batches. Finishing an offscreen preview does not change
the rank of a row. A batch that only touches idle sessions reads those IDs
directly. If a session was running or is now running, the same update checks
related sessions to preserve the parent's activity indicator. Search and
activity filters still check for newly matching rows.

Measure indexing throughput from committed counts in `session_progress`.
The UI samples progress every 150 ms during a large import. The worker
publishes changes after up to eight attempts or about 200 ms and continues
immediately. To check priority, open a pending session outside the newest
page and watch its next detail update. During live writes, compare source
revisions before counting repeated session IDs as duplicate work. A provider
with an active backlog should remain on **Loading details** between commits.
An ordinary append after 32 or more older reads should parse only the new
records. Creating a file with a previously unseen identity under a watched
root should leave the full discovery count unchanged.

With `TOKN_VIEWER_PROFILE=1`, compare `publish_recent`, `register_watches`,
`discover_files`, `preview_recent_activity` and `read_session_list` to the
first rendered row. Some spans overlap. Time navigation and the first open
separately in Firefox. For a running session, page back twice, reverse the
scroll direction, then jump to the latest reply. Count requests carrying a
history cursor separately from live subscription renewals and scope changes.

Two Local release runs used fresh private indexes over the same live library
of about 15,400 Codex sessions. Firefox was already running when the host
started. Timings include connecting to the new host and loading the UI.

| Milestone | First run | Second run |
| --- | ---: | ---: |
| First committed headers | 32 at 103 ms | 31 at 130 ms |
| First visible inbox rows | 791 ms | 667 ms |
| Click on an active 107 MiB session to visible timeline | 379 ms | 341 ms |
| Jump from older history to live end | 158 ms | 205 ms |

The first run finished checking membership at 13.5 s and enabled controls
at 14.2 s. The host read the list 47 times through the first 814 completed
activity checks. Scrolling back two pages, then down and up across the same
boundary required two history requests in total. In the second run the
active session appeared after the first batch. A live append while reading
two pages back left the scroll offset unchanged and showed New activity.
Both jumps reused the live subscription. Neither run reported a browser
exception or failed API request. Source activity and machine load vary.

The macOS recursive watcher can start without delivering callbacks. A second
kqueue watches up to 32 recent JSONL files and six directories. It samples
at most 256 names per directory to distinguish additions from replacements.
Both sources use the same bounded event queue. Periodic reconciliation
covers changes outside that set if native events go missing.

## Profile a session end to end

Run from the repository root. The default input is the small, synthetic
Codex rollout used by the Viewer demo.

```sh
cargo build --release --locked -p tokn-viewer-api --bin tokn-viewer-api
pnpm -C apps/viewer run build
pnpm -C apps/viewer exec playwright install firefox
pnpm -C apps/viewer --silent profile:session
```

To measure a saved session, set `SESSION_FILE` to an absolute path outside
the checkout. Choose a settled source. The profiler checks for changes
during the copy and stops if the source moved or changed.

```sh
pnpm -C apps/viewer --silent profile:session --source codex --file "$SESSION_FILE" --pages 4 --runs 3
```

| Source | Input |
| --- | --- |
| `codex`, `pi`, `dsh`, `qoder`, `workbuddy` | One standalone session log, including supported compressed logs |
| `grok` | The native `updates.jsonl` with its adjacent `summary.json` and original parent directories |
| `opencode`, `zcode` | The SQLite database with its adjacent WAL if present. Use `--row N` to select a zero-based visible inbox row |

For plain JSONL, `--replay-lines N` holds back the last N complete lines
and appends them to the private copy after opening. Choose a suffix with
a visible change at the end of the conversation. A metadata-only suffix
can time out waiting for a visible change. Keep the header in the initial
file and the withheld tail within 16 MiB. Add `--native` to retain native
inspection data. Linked rollouts that require additional files need the
provider's own test harness.

Each run uses a new temporary home, local index, loopback release host,
random token and clean Firefox context. Page requests to other origins are
blocked. The copy is removed when the run finishes. Treat it as private
session data while the profiler is running. Output contains counts, timings
and host memory samples. The script suppresses host diagnostics and
browser error text.

The output is JSON Lines, one row per action. Inbox time starts at navigation.
Other actions start at a click or immediately before the replay write.
`open_start_ms` measures the delay until the browser starts the first
open request. `first_open_ms` measures the first completed response. `stream_ms`
measures receipt of a decoded session update. `commit_ms` measures the first
matching DOM change. `frame_ms` uses two animation callbacks to estimate a
frame opportunity after that change. It cannot measure when a pixel reached
the screen. The request counts include a further 250 ms of follow-up work.
On macOS and Linux, `host_rss_bytes` samples resident memory for the Viewer
host after the follow-up interval. It is null when unavailable. The sample
excludes Firefox and can miss brief peaks within the action. Use
`--pages 1000` to continue until the beginning or the profiler's page limit.
After opening work and Inspector where available, the profiler follows
the newer cursor back toward the tail with the same page limit. Each
`earlier` or `newer` row reports the number of prompts and rows in the
current window. These counts can decrease as pages leave memory.
The profiler reports page exceptions and HTTP errors for each action.
`image_errors` counts the subset of API errors from lazy image requests,
which can finish after the originating action. Within that count,
`unavailable_image_files` counts responses where the host could not
open a referenced local file or read its metadata. The profiler still exits
unsuccessfully for those errors, but finishes the trace so a missing
attachment cannot hide later measurements. Other failures stop the run.

`TOKN_VIEWER_PROFILE=1` enables host stage timings, which the profiler collects
as `stages_ms`. A stage may appear several times within a sample. Spans overlap
and include nested work. For example, `open_session` can wait for a reader
while `engine_apply` consumes its records. Compare stages independently.
For Codex, `journal_append` and `journal_prepend` sum the writes and index
work for each staged range. `journal_details` sums reads for Inspector or All.

## Shared reader and live Viewer

These release measurements used a 144.1 MiB plain Codex rollout. They are
individual runs on one machine. The process and workload differ by row.

| Workload | Time | Resident memory |
| --- | --- | --- |
| [Local reader](viewer-session-updates.md#local-opening-diagnostics), open and traverse both ways | 74 ms to open, 3.48 s for the run | 37.4 MiB peak |
| Viewer host and production UI, open and replay 18 withheld records | 95 ms to the first frame, 51 ms to show the append | 30.6 MiB at open, 57.4 MiB highest host sample over the round trip |
| CLI `show --format jsonl`, including all 32,181 observations | 1.56 s | 26.2 MiB peak |

The reader and CLI peaks use macOS `time -l`. The Viewer samples include
the host's index and display projections and exclude the browser. To repeat
the live test, use `--replay-lines 18 --pages 100` on the same file with the
[session profiler](#profile-a-session-end-to-end). One open returned its
first response after 39 ms. The timeline mounted at most 33 rows. Median
time to a frame was 80 ms over 35 moves toward the beginning and 94 ms over
34 moves back. Host RSS was 46.5 MiB at the beginning and 51.4 MiB on return.
The profiler exited unsuccessfully for eight unavailable local image files.
It recorded no other API errors or page exceptions.

The local directory held over 15,500 logical Codex sessions. Before the
limited query, `list --source codex --limit 1` opened every header and took
7.53 s. Two later runs took 0.38 and 0.64 s. A complete listing still took
7.28 to 8.68 s. File modification times narrow the read. The entire cutoff
millisecond participates in tie breaking. Explicit Codex directories,
unrecognized filenames and unresolved lineages use full discovery.

## Saved-session comparison

These measurements used release hosts in Local mode and production web
assets with headless Firefox on the same machine. The inputs were saved
Codex, Pi, DSH, ZCode, OpenCode and WorkBuddy sessions. Separate smoke
tests used Grok and Qoder fixtures. Each trial used an isolated source
copy, a fresh index and a new browser context. Three paired runs alternated
build order against `2af228f`. Inbox measures navigation to
first row. Other times end at a frame opportunity after the DOM changed.
Host launch, copying and browser launch are excluded.

| Action | Earlier median | Updated median |
| --- | ---: | ---: |
| First inbox row, 682 source files | 2,401 ms | 423 ms |
| Open 144 MiB plain Codex | 84 ms | 102 ms |
| Replay a live update in that session | 290 ms | 71 ms |
| Open 19 MiB plain Codex | 180 ms | 160 ms |
| Open 73 MiB compressed Codex | 369 ms | 299 ms |
| Open 2.9 MiB compressed DSH | 1,821 ms | 240 ms |
| Open 35 MiB ZCode database | 525 ms | 225 ms |
| Load its first earlier page | 281 ms | 83 ms |
| Open 0.6 MiB Pi | 128 ms | 59 ms |
| Replay a live update in that session | 253 ms | 55 ms |
| Open OpenCode | 46 ms | 37 ms |
| Open the first WorkBuddy row, varying sessions | 38 ms | 54 ms |

Each replay median pools three original chunks per run, written only to
the private copy. The updated build completed all 36 scenarios, including 45
replay writes, 48 earlier pages, 33 work disclosures and 36 Inspector reads,
with no failed API requests or page exceptions. The earlier build completed
27 scenarios. In each round one live update and two paging scenarios timed
out. Timed-out actions have no latency value. These samples exclude managed
relays, remote tunnels and provider inference.

Seven additional pairs on the 144 MiB Codex session measured 60 ms versus
66 ms to open and 311 ms versus 79 ms for updates. The slower first open
led to the [large-window follow-up](#large-codex-windows).
WorkBuddy sorted the copied logs differently across trials,
so its first-row result includes different conversations. Seven more pairs
using one fixed WorkBuddy log measured 45 ms versus 41 ms. Both builds
showed the same three rows in every trial.

The standalone profiler also exercised all eight providers in both modes.
It recorded 53 actions with the default settings and 41 with `--native`,
without API errors or page exceptions.

For 10 DSH sessions, the new reader matched the earlier one with native
details both enabled and disabled. The [Codex comparison](#large-codex-windows)
also checks paging against a full read.

Both Pi and ZCode kept three prompts visible on open. Folding intermediate
tool replies reduced the initial timeline from 130 to 7 rows and from 437 to
67 rows respectively. On DSH, median host resident memory sampled at open
fell from 280 to 97 MiB. A single compressed Codex frame still needs a
sequential decode on cold open. The anonymous decoded file is reusable for
subsequent pages while it remains within the shared storage budget.

In a separate run without replay, the Viewer reached all 37 prompts in
the plain 144 MiB session in 12 earlier pages and all 88 prompts in the
73 MiB archive in 29 pages. The slowest pages took 724 ms and 199 ms
respectively. Host resident memory sampled during those reads peaked at
432 MiB and 144 MiB. The live payload budget excludes index structures,
projections and temporary allocations.

### Large Codex windows

These measurements cover the earlier, growing history window. For the
current paging model see [sliding Codex windows](#sliding-codex-windows).

The 432 MiB figure was the highest host RSS sample while paging through
the 144 MiB session. The first open read only the last three prompts
(1,042 records, 789 events and 2.75 MiB of source data). Reaching the
beginning brought the window to 48,714 records and 32,181 events.

In that full window the previous build kept 35.6 MiB of encrypted
reasoning and about 65.6 MiB of native JSON inside usage, metadata and
activity events, even with native inspection disabled. Tool outputs took
about 20.1 MiB in the source events and another 20.1 MiB in assembled
tools. These estimates come from measuring individual fields in
isolation. RSS also includes indexes, overlapping revisions, temporary
work and pages held by the allocator.

The embedded Viewer now retains display fields and reads details from
the same revision of the temporary journal. A separate allocation trace
measured live Rust allocations of 6.2 MiB before and 2.4 MiB after on
first open, then 208.2 MiB and 57.0 MiB after loading all 37 prompts.
Native inspection also settled at 57.0 MiB on the updated host.

To isolate the host changes, seven pairs of Local release runs kept the
same UI and alternated host order against `5b77bf6` on fresh copies of
the complete files. Each run opened Steps, paged back to the beginning,
expanded a work group and opened Inspector.
Neither host had native inspection enabled. All 574 earlier pages across
the two builds completed without a failed request or page exception.

| Median per run | 144 MiB plain, before | After | 73 MiB compressed, before | After |
| --- | ---: | ---: | ---: | ---: |
| Host RSS at first open | 34 MiB | 26 MiB | 35 MiB | 31 MiB |
| Highest sampled host RSS | 413 MiB | 165 MiB | 186 MiB | 140 MiB |
| Host time to open | 51.8 ms | 36.5 ms | 259 ms | 231 ms |
| Click to first frame opportunity | 122 ms | 104 ms | 318 ms | 274 ms |
| Slowest earlier page on the host | 761 ms | 432 ms | 148 ms | 110 ms |
| Total waits for earlier pages | 4.21 s | 2.93 s | 3.19 s | 2.75 s |

RSS samples here were taken after each action on the host process,
excluding Firefox. Shorter peaks between samples are possible. Waits
sum click-to-frame intervals for 12 and 29 pages respectively, excluding
pauses between clicks. The plain session's busiest range used to count
a question reply as a prompt and retry. The reader now decodes 45.8 MB
there in one pass, down from 91.1 MB. The compressed session still
needs sequential decoding on first open.

The size of the last three prompts matters. In a copy ending at an
earlier turn boundary, they covered 41 MiB. Over five paired opens,
host RSS at the first frame fell from 131 to 57 MiB and median time to
that frame fell from 783 to 642 ms.

The UI now starts a cold read on selection while rendering the loading
state. It still waits for the update listener and uses the same subscription
for the first page and subsequent changes. With the host held fixed, nine
paired trials on the plain session cut the median interval from click to
request from 14 ms to 1 ms.

Seven more pairs compared the complete builds, including the UI change.
The macOS `time -l` counters cover the host's entire lifetime, including
peaks between actions. All 574 earlier pages, 28 work disclosures and
28 Inspector reads completed without API errors or browser exceptions.

| Median per run | 144 MiB plain, before | After | 73 MiB compressed, before | After |
| --- | ---: | ---: | ---: | ---: |
| OS maximum resident set size | 398 MiB | 162 MiB | 166 MiB | 127 MiB |
| OS peak memory footprint | 318 MiB | 97 MiB | 92 MiB | 59 MiB |
| Total waits for earlier pages | 6.00 s | 4.58 s | 5.79 s | 5.46 s |

First-frame timings varied with machine load. In the full paging runs,
the plain file took 179 ms versus 184 ms and the archive took 425 ms
versus 525 ms. Each run issued one initial `open_session` request.

To check the initial delay separately, 15 rounds rotated the order of
three builds. Each trial used the entire 144 MiB file and stopped after
the first page. The updated Viewer reached a frame sooner in 11 of 15
pairs against `5b77bf6`. Host instruction counts include startup, local
indexing and shutdown.

| Median at first open | `2af228f` | `5b77bf6` | `5b0362c` |
| --- | ---: | ---: | ---: |
| Click to request | 10 ms | 11 ms | 1 ms |
| Click to response | 94 ms | 71 ms | 63 ms |
| Click to first frame opportunity | 178 ms | 130 ms | 120 ms |
| Host RSS at first open | 35 MiB | 34 MiB | 26 MiB |
| Host instructions retired | 666 million | 543 million | 406 million |

The same opening test on the compressed archive measured 267 ms versus
264 ms in 15 pairs against `5b77bf6`. In nine pairs with the last three
updates held back from the plain file, opening took 95 ms versus 51 ms.
All 27 replay writes per build reached the timeline. Their median wait
was 70 ms versus 71 ms.

Paging through 28 saved Codex sessions (three plain and 25 compressed)
matched a full read on ordered record IDs, normalized events and prompts.
The check covered 407 page expansions, 364,293 records, 213,743 events
and 1,335 prompts. Four sessions with native inspection enabled
matched the previous release on items, groups and all three orders in
Final, Messages, Steps and All after normalizing session and generation
keys. All still returns the requested detail payloads. On the plain
session that first response alone was 10.1 MiB.

### Sliding Codex windows

The 162 MiB measurement above was a lifetime high-water mark for the
release host. Reaching the first prompt used to keep all intervening
events, their indexes and their display items reachable. During an update
the old and new revisions could overlap. The 57 MiB of live Rust
allocations at rest excluded that transient work and unused allocator
pages. Neither figure describes the cost of simply opening the file.

Each [reading window](viewer-session-cache.md#history-windows) now holds
up to two adjacent pages. The shared live reader follows the tail
independently. Scrolling reuses the overlap and drops the far page when
its last reader leaves. Small numeric bookmarks on disk let the reader
reopen that range in either direction. The browser releases unused image
URLs, expanded details and timeline rows as they leave the window.

The reader targets three prompts, 4 MiB of decoded input or 2,048 records
per page, whichever comes first at a safe execution boundary. In the
144 MiB session, counting only prompts let one page span 10,334 events.
The largest source page now holds 1,372 events. A long execution, an
unresolved dependency or a source without checkpoints can still require
more memory. The live journal indexes records appended since opening.

Five pairs of release runs per file alternated order against `cfe650b`
with build and test jobs idle. Each run used a fresh local host, index
and Firefox context, opened the latest page, paged to the beginning,
expanded work and opened Inspector. The first two rows use macOS
`time -l` for the host process. The next two are samples after the
250 ms follow-up interval. All exclude Firefox. The older 162 MiB result
and this baseline came from different runs.

| Median per run | 144 MiB plain, before | After | 73 MiB compressed, before | After |
| --- | ---: | ---: | ---: | ---: |
| Peak host RSS | 150.6 MiB | 39.9 MiB | 115.2 MiB | 78.7 MiB |
| Peak host memory footprint | 104.0 MiB | 25.5 MiB | 63.4 MiB | 41.8 MiB |
| Host RSS at open | 24.3 MiB | 25.9 MiB | 29.5 MiB | 27.9 MiB |
| Host RSS at oldest page | 147.9 MiB | 36.1 MiB | 95.4 MiB | 43.7 MiB |
| Most mounted timeline rows while paging | 429 | 33 | 300 | 24 |
| Earlier page requests | 12 | 35 | 29 | 34 |
| Median click to frame per earlier page | 251 ms | 94 ms | 106 ms | 72 ms |
| Sum of earlier page waits | 3.73 s | 4.17 s | 3.54 s | 3.00 s |
| Host instructions over the run | 20.1 billion | 15.9 billion | 15.3 billion | 11.7 billion |

The plain file's peak RSS ranged from 130.9 to 158.8 MiB before and
38.4 to 42.3 MiB after. Smaller pages reduced the typical wait per move
in every pair. The extra requests raised the median time to traverse the
entire plain file by 0.44 s. The totals exclude the follow-up interval.

Another five pairs per file ran alongside verification jobs. The plain
file's median peak RSS fell from 142.0 to 39.2 MiB and total page waits
fell from 13.02 to 9.75 s. For the archive, peak RSS fell from 95.9 to
73.1 MiB while sampled opening RSS rose from 30.6 to 38.6 MiB. The
compressed input needs a sequential decode and the activity reader can
be indexing concurrently. Opening samples varied substantially with load.

Nine additional alternating pairs on the 144 MiB file stopped after the
first page, with the build and test jobs idle. Both builds made one open
request, mounted 15 rows and used about 25 MiB RSS. Median click to frame
was 128 ms before and 114 ms after. The new build was faster in five pairs
and ranged from 89 to 297 ms. Time to first response was nearly identical
at 59 and 60 ms. These runs show a similar opening cost for both builds.

A separate counting allocator trace on the plain session covered two
round trips. Live Rust allocations were 3.5 MiB at open, at most 6.5 MiB
between pages, then 3.1 and 3.0 MiB at the two returns to recent work.
Including temporary work, the peak was 9.9 MiB. On the compressed session the
largest settled reading was 3.7 MiB, with a 19.5 MiB transient peak.
Stack traces showed large row buffers and duplicate image results in the
background activity reader. Borrowing their URLs and releasing oversized
buffers after each row removed the extra owned copies. The raw line still
needs space while the decoder validates it.

The isolated host could not open four local image references per plain
backward traversal. The profiler reports these as image errors and exits
unsuccessfully after finishing the trace. All 37 plain and 88 compressed
prompts were reached in every pair, with no other request or page errors.
With native inspection enabled, an additional run replayed the final six
plain records, visited all 37 prompts in both directions and peaked at
41.3 MiB host RSS.

With the extra live and return windows enabled, a later run replayed 18
records on a private copy of the 144 MiB session. It took 128 ms to open,
86 ms to show the append, 35 steps to reach the beginning and 34 to return.
The timeline mounted at most 33 rows. Sampled host RSS was 29.3 MiB at
open, 41.4 MiB at the beginning and 43.0 MiB on return. The largest sample
was 50.7 MiB. A separate run of the same round trip measured 50.9 MiB
lifetime peak host RSS using macOS `wait4`. These are individual runs,
and the earlier one-way measurements used a different workload.
The profiler reported eight failed thumbnail requests and no other errors.
All eight local Markdown image paths were missing on disk.

A separate comparison against both a full native read and the streaming
activity reader covered six plain and 50 compressed Codex sessions,
including 13 with parent history. The activity reader validated 5,225
duplicate image records without copying their image URLs.
All 1,253 pages matched on ordered record IDs, event contents and prompt
counts across 1,141,192 records, 711,339 events and 2,789 prompts. Reading
each page again in the opposite direction produced the same result.
In Firefox, the largest session (473 MiB) returned all 201 prompts in
both directions and mounted at most 34 timeline rows. The instrumented
host peaked at 55.6 MiB RSS. Live allocations settled at 4.0 MiB on open,
4.4 MiB at the beginning and 3.7 MiB on return, with at most 9.8 MiB
between moves. Its 12 image failures were unavailable local files.

### Rapid writes and folded work

A separate stress test replayed 100 writes to the 144 MiB Codex copy with
a 19 ms pause between writes. A late UI effect requested a work row after
the host had already removed it. This happened once in each of five runs.
Checking the active delivery before the read eliminated those five failed
requests on repeat. All five final replies matched a fresh read.

With a 10 ms pause, releasing hidden cards after work folded reduced the
final page from 6,393 to 693 DOM elements for the 19 MiB session and
from 4,914 to 599 for the 144 MiB session. These two comparisons isolate
the last UI changes on top of the updated host.

### SQLite live edits

A separate test restored the last assistant text in five chunks on private
copies of two saved databases. Each edit changed the text in place without
advancing the message timestamp. Each cell is the median of 15 edits over
three paired runs from the start of the write to a frame opportunity.

| Writer behavior | ZCode earlier | ZCode updated | OpenCode earlier | OpenCode updated |
| --- | ---: | ---: | ---: | ---: |
| Open before Viewer starts | 372 ms | 105 ms | 252 ms | 53 ms |
| Reopened for each edit | 380 ms | 137 ms | 250 ms | 68 ms |
| Opened after viewing began | 351 ms | 106 ms | 253 ms | 54 ms |

All 90 updated edits rendered without HTTP or page errors. A full read,
a cached read and the compact journal reader agreed on record IDs, events
and native details for all 15 ZCode and eight OpenCode sessions. Each mode
covered 2,053 records and 6,040 events. The command above takes read-only
measurements on SQLite copies. In-place editing was a separate local test.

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
| Viewer `TimelineItem` | 2,504 bytes | 512 bytes |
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

- The [reading window](viewer-session-cache.md) bounds paged display history.
  The live journal still indexes new appends and other providers can journal
  entire histories. A large execution, an unresolved dependency or a source
  without checkpoints can still raise memory during opening or replacement.
- Embedded snapshot readers use bounded typed frames. The disk journal and
  external TCP frames still encode records, and materializing an explicitly
  requested large window still costs memory.
- Shared logical items avoid rebuilding tool operations for every request.
  Long single turns, open questions and linked sessions can still require
  scanning a large range for presentation. Measure these cases separately
  from repeated small turns.
- Interactive windows and explicit full reports use the same session
  reader. Full reports scan the source and spool the journal before rendering.
  Large explicit exports should be measured separately from initial opens.
- Sidebar relation rebuilding and unwatched-provider recovery scans remain
  candidates for profiling after the current changes are loaded.
