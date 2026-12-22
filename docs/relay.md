# Relay records

`tokn-session-relay stdout --format json` emits one `SourceRecord` per JSONL
line. ZeroMQ publishes the same JSON as its second frame; the first frame is
the unchanged `provider.session_id` topic. Use `--native` with either output
mode to include provider data alongside the normalized events.

Native filesystem notifications accelerate the feed but are not required for
startup or continued operation. If watcher creation, registration, or its
callback stream fails, Relay releases the backend, reports one warning, and
continues using the configured `--poll-interval` (30 seconds by default).
Runtime failures trigger one recovery scan before regular polling resumes;
restart Relay to retry native watching. This also handles macOS's per-process
file limit when recursive kqueue watches exceed the available descriptors.
Watcher callbacks coalesce changed paths in a bounded inbox. A burst that
exceeds the path limit triggers a full recovery scan. File and provider read
failures produce warnings without discarding successful records from the same
scan. See [Relay I/O reduction](relay-io-reduction.md) for a reproducible
comparison with the merged implementation.
The Viewer embeds the same source readers and uses its own index watcher
and recovery scheduler. It does not start a child process for reading.

```json
{
  "path": "/sessions/pi.jsonl",
  "topic": "pi.session-1",
  "session": { "provider": "pi", "session_id": "session-1" },
  "operation": "upsert",
  "record_id": "jsonl:128",
  "native": { "type": "message", "id": "message-1", "message": {} },
  "events": []
}
```

The example abbreviates session context and native content. `events` contains
zero or more ordered `AgentEvent` objects. One native record may produce
reasoning, messages, tools, and usage together. An empty batch is valid, even
without native data. Batches follow source records, not a timer or arbitrary
number of messages. Replay windows retain entire records, including events
before the selected message within the same record.

`native` is omitted by default (`FeedConfig.include_native = false`), and is
not added to every `AgentEvent` variant. Existing native/provenance fields in
the IR remain unchanged. Opting in can expose additional provider metadata;
neither mode is a redaction or security boundary.

Compaction observations use the same record batches and snapshot/follow updates;
no extra transport or native subscription is required. Codex, Pi, OpenCode, ZCode, and DSH
normalization supplies these events even with native disabled. The viewer
projects correlated observations into a stable expandable card; terminal-pet
does not treat them as conversation replies or turn completion.
This adds an `AgentEvent` variant: strict enum consumers must upgrade alongside
the producer. The transport framing/version is unchanged; older consumers are
not guaranteed to understand the expanded event vocabulary.

## Source boundaries and identity

Record keys are scoped by `(path, topic, record_id)`. An `upsert` replaces the
whole batch at that key, rather than appending every event again.

- Codex/Pi: one complete JSONL line, decoded once. Native data is the parsed
  original JSON value, including unknown fields (not original whitespace).
  `jsonl:<byte-offset>` identifies the line in the current file. Partial lines
  remain buffered until newline. Malformed lines produce warnings.
  The Codex history reader used for snapshot/follow instead emits
  `segment:<ordinal>:<byte-offset>` within the resolved session. The zero-based
  ordinal includes skipped ancestors, so paging and compression preserve the
  identity without repeating a file path in every ID.
- OpenCode/ZCode: a consistent read-only SQLite session snapshot is normalized into
  a session record and one record per message, with ordered hydrated parts.
  IDs are `session:<id>` and `message:<id>`. Native data is the decoded row
  structure (`data`, `parts`, IDs and timestamps), not every SQL column or a
  SQLite change feed. Any change to the batch, or to requested native data,
  republishes the record. Removed message records in an observed session emit
  `operation: "remove"`, an empty batch, and no native payload.

- WorkBuddy: a synthetic `session:<id>` batch followed by `row:<ordinal>`
  batches for complete nonblank JSONL rows. Native IDs can repeat; row ordinals
  keep those records distinct. Catalog metadata supplies session context.
- DSH: a `session:<id>` header batch followed by `row:<ordinal>` physical
  storage rows, including packed chunks. Native payloads preserve the packed
  row; events flatten its direct logical members. Subagent seed filtering and
  assembled-message/usage reconciliation match historical loading. Plain JSONL
  and concatenated `.jsonl.zstd` frames are supported.
- Qoder: complete chained JSONL records from native project transcripts are
  normalized through the historical reader. Changed snapshots replace records
  by their stable record identities, preserving branch and subagent semantics.
- Grok Build: the catalog uses `summary.json` and the timeline uses complete
  records in `updates.jsonl`. Both file revisions trigger snapshot refresh.

Standalone stdout and ZeroMQ feeds carry provider updates for consumers
such as pets. There are no delivery acknowledgements or durable replay
cursors. Use the session service for reading and inspecting history.

## Local snapshot/follow service

[Session service](../crates/session-service/README.md) owns the local
protocol. The Viewer embeds the service by default. Browser clients use
the [Viewer API](viewer-api.md). To run the service independently, use

```sh
tokn-viewer-api snapshot --bind tcp://127.0.0.1:5557 --native
```

`--native` is optional. Snapshot roots use provider-owned environment
overrides, shared with the embedded reader:

| Provider | Default storage | Environment override |
| --- | --- | --- |
| Codex | `~/.codex/sessions`, `~/.codex/archived_sessions` | `CODEX_HOME` |
| Pi | `~/.pi/agent/sessions` | `PI_CODING_AGENT_SESSION_DIR` |
| OpenCode | `~/.local/share/opencode/opencode.db` | `OPENCODE_DB`, `XDG_DATA_HOME` |
| ZCode | `~/.zcode/cli/db/db.sqlite` | `ZCODE_SESSION_DB_PATH` or `ZCODE_SESSION_DB` |
| Qoder | `~/.qoder/projects` | `QODER_CONFIG_DIR` (configuration root) |
| Grok Build | `~/.grok/sessions` | `GROK_HOME` (configuration root) |
| WorkBuddy | `~/.workbuddy-ai` catalog and `projects` histories | `WORKBUDDY_CONFIG_DIR`, `CODEBUDDY_CONFIG_DIR` |
| DSH | `~/.dsh/sessions` | `DSH_HOME` |

TCP uses snapshot protocol 4. A big-endian u32 length precedes each JSON
frame. The embedded connection passes the same transactions through a
bounded channel. A handshake advertises providers and native availability.

- Request a list of headers, then use a discovered `session_key`.
- Send `{"version":4,"action":"follow","session_key":"<session-key>"}`
  to hold the rolling live edge. The initial window targets three visible
  prompts with enough context to display work crossing a turn boundary.
- Use `read_window` on a separate connection with the same key, generation
  and a `seek` value. A `page` frame supplies the anchor and next position.
  The live follower continues while clients page in either direction.
  A replaced generation invalidates those positions.

The CLI, SDK and Viewer use the same [reading mechanics](viewer-session-cache.md).
Applications should keep cursor strings opaque. A full report is a separate
local operation. Standalone feed replay options never affect a reading window.

Embedded clients can receive a compact Codex page and a reference
to its committed journal. Its native data is limited to records Inspector
can address. The socket protocol and public snapshot readers always deliver
complete normalized rows. For these readers, a full source record, including
any requested native payload, must fit the journal record limit.

Catalog discovery returns lightweight headers immediately. A shared background
cache backfills Pi's latest `session_info` name and first user preview, plus
first-prompt fallbacks for untitled OpenCode/ZCode/Codex root sessions and
WorkBuddy/DSH titles and previews. Native titles
take precedence. Names/previews arrive on subsequent catalog polls, independent
of `--native`; a cleared Pi name falls back to its first prompt.
Pi advances a byte cursor through complete appended lines rather than rescanning
history on each update. Other hydration is cached by file/DB+WAL revision.
The cache retains at most 512 characters per title/preview, not events or native
bodies; work runs in bounded batches off the request path. Failed reads preserve
last-good metadata and retry on source changes. It is in-memory and backfills
again after service restart. Followed Pi names can update in header-only commits.

A follow connection receives `begin`, `window`, zero or more `record` frames, then
`commit`. Begin and commit carry matching generation and decimal-string
revision values; begin also carries the session header, history status and `reset` flag.
The first transaction has `reset: true`. Subsequent JSONL transactions append
new records in the same generation. File replacement, truncation and detected
same-length rewrites start a fresh generation and replace the entire snapshot.
OpenCode/ZCode DB/WAL changes reconcile raw rows in one read transaction. Unchanged
message records reuse disk-journal positions and compact normalization checkpoints; changes to
model state recompute dependent records until the state converges. SQLite rows
are still scanned because timestamps/counts cannot reliably identify edits.
Unrelated writes and WAL checkpoints publish nothing when the session is
unchanged. Header-only changes can commit without record frames.

Each `record` frame carries an `edit`. During a reset every edit is
`{"type":"append"}`. For an existing window the service sends ordered
`{"type":"replace","position":n}` edits before appends. Position is the
zero-based record number in the reader's retained window, independent of the
number of observations each record produced. The latest replacement per
position and every new record cover coalesced revisions.

OpenCode and ZCode can replace native payloads and compatible assistant,
reasoning and tool snapshots without changing generation or detail keys.
Replacements must keep record identity, event layout and dependencies.
Reordering, deletion, database replacement, a changed prompt or an incompatible
edit requires a new image. A bounded overlay holds up to 128 changed records
and 4 MiB per history. Exceeding it rebuilds the journal and resets readers.
The stdout and ZeroMQ transports are separate.

WorkBuddy also invalidates followed snapshots on catalog DB/WAL changes.
WorkBuddy/DSH share the append/reset reconciliation: an unchanged prefix keeps
the generation; edited/deleted records reset it. Appending an assembled DSH
message can suppress earlier stream/usage records, which requires a reset.
DSH's 128 MiB limit applies to both the stored file and decoded source bytes.

Event histories are loaded on demand into temporary disk journals with compact
in-memory indexes. Concurrent subscribers share one reader and normalizer per
session; complete appended JSONL lines decode only once.
An idle session is released after its last subscriber leaves. Source errors,
invalid frames and interrupted transactions never commit partial data.
Slow clients are disconnected and reconnect to a complete snapshot; there is
no durable event journal or resume-after-restart cursor. Disposable journal
files close when the last reference to that history leaves. Heartbeats are sent
every two seconds. Coalesced notifications include every intervening append.

Limits: numeric loopback addresses only (no remote authentication), 64 client
connections, and 16 active sessions. Resource budgets are separate:

- Wire frames/encoded journal records: 8 MiB each.
- Buffered catalogs and retained client windows: 128 MiB each; window accounting
  includes all retained appends.
- Readers that materialize a complete source or selected range: 128 MiB per
  operation, including raw OpenCode session-row payloads per scan. Codex appends
  charge only the newly materialized batch.
- Codex records: 128 MiB each, with a 120-second read deadline. Sequential
  plain/compressed projections have no total-source cap. Backward compressed
  reads share 512 MiB of temporary disk; retained inherited prefixes alone are
  decoded and reservations release after the read.
- History journals: process-wide 2 GiB scratch disk, 64 MiB estimated compact
  indexes, and one million records. Clones share reservations; failed writes
  roll back before releasing credit.

These are payload/work/storage budgets, not exact process-RAM caps; decoded
objects and snapshots add overhead. Exceeding an operation's budget fails
explicitly and preserves committed history rather than returning partial data.
Any local process can connect; `--native` may expose sensitive provider data.

### Viewer connection

Automatic mode uses an embedded reader and a shared local index. External
mode uses the configured endpoint for the providers it advertises. Other
providers continue to use the local index and the same reading service.
The host retains the last good revision when a source disconnects. It
discards incompatible baselines after a source or native-policy change.

The [Viewer contract](viewer-session-updates.md) adds per-subscription
revisions, item orders, resource invalidation and scoped sharing. Reading
the current window never starts an agent. Native inspection is opt-in.

## Consumer migration

This intentionally replaces the old wire `event: AgentEvent` field with
`events: AgentEvent[]`; update external consumers together with Relay.
`TailUpdate.records` is the Rust library batch. JSON and ZeroMQ use the same
contract; human output still renders every normalized event separately.

All bundled pets use `apps/shared/relay.ts`. It validates a whole record before
dispatching its events sequentially, retaining path/session context and
awaiting each worker for backpressure. Empty batches do not wake workers.
Workers and rules still use internal single-event `RelayEvent` values; the
shared adapter is used by standalone pets and the supervisor. They ignore
native data and removals and remain activity observers, not record stores or
history-reconciliation clients. A bounded 4,096-record activity cache suppresses
unchanged OpenCode/ZCode/WorkBuddy/DSH event occurrences when a snapshot is updated
(including native-only edits or shifted context events). Additional identical
occurrences remain activity; cache eviction can allow replay and is not durable deduplication.
The default spawned Relay does not request
native data. Legacy wire envelopes are rejected rather than guessed.
