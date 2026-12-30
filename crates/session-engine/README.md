# Tokn session engine

A session has one ordered history and many readers. `SessionState` holds the
session reference, history status and an immutable `Events` revision. It has
no network, storage, provider adapter or UI dependencies.

| Reader | What it reads |
| --- | --- |
| Viewer and CLI | `items()` yields logical messages, tools and compactions in display order. |
| Inspector and export | `iter()` yields individual observations. `records()` preserves record boundaries when supplied by the source. |
| Navigation | `turns()` locates visible prompts and final replies. |
| Sidebar | `activity()` reports running state, latest reply, unread counters and pending questions. Background indexing can fold `Activity` without retaining history. |

## Interaction data

The engine understands what a provider observed. A recorded question can
remain visible after its callback closes. A turn started by another client
can change activity without a Tokn input request. `output::LiveOutput` folds
bounded transient deltas separately from durable history. Admitting commands,
selecting live callbacks and managing processes belong outside the engine.

`HistoryIndex` tracks prompt positions, model observations and dependencies
such as a late result referring to a tool on an earlier page. The service
chooses a bounded range and asks the source to read it.

## Commit a source batch

Normalize provider records to `NormalizedRecord`. Start a transaction on the
last committed revision. Apply ordered replacements first and then appends.
The caller supplies the encoded size to charge for each retained record.

```rust
use tokn_session_core::NormalizedRecord;
use tokn_session_engine::{Events, RecordEdit};

fn append(previous: &Events, record: NormalizedRecord, bytes: usize) -> Result<Events, String> {
  let pending = previous.transaction().apply(RecordEdit::Append, record, bytes)?;
  Ok(pending.commit())
}
```

A failed edit consumes the transaction. The reader validates the source
generation, framing, retained size and final commit before publishing. Old
revisions keep their data through shared persistent collections. A revision
cursor holds only its identity and cannot pin a conversation in memory.

## Identity and replay

A source record can produce zero or more observations. Each observation has
one source position. Native data stays with the record and is withheld for
every sibling if any observation is hidden or redacted. Append fragments form
one text block while complete provider snapshots remain distinct. A tool
keeps the first observation as its key even when a late result moves its
display position. The Viewer adds the window generation and absolute offset.
The engine stores each observation's item anchor and an order flag together
in the persistent source-position index. Range reads seek to the requested
position and skip fragments already represented by another item.

Text aggregation stores a source range. Reading `SessionItem::event()` joins
contiguous fragments once per revision or borrows the provider's terminal
snapshot. Hidden and unrelated observations end a stream for both the
timeline and the compact sidebar preview.

An append folds only new observations. An edit to the last record can replay
from one checkpoint every 128 observations. Earlier edits can require a full
fold. A native-only edit invalidates the affected inspectors without replaying
conversation content. A changed record ID, shape or dependency requires a new
source image. The service verifies the source identity and publishes a
new generation when reconciliation requires a fresh baseline.

`changes_from` accepts only a direct predecessor. `replay_start` returns a
closed turn boundary that precedes the earliest affected item. A late tool
result crossing a boundary revokes it. When the dependency range is uncertain
the Viewer builds the retained projection in full. This includes skipped
revisions, cross-session links, pending questions and history window changes.

An isolated edit to the last visible assistant reply can start replay at the
reply when its identity, phase, delivery and timestamp stay unchanged. A clock
change can also affect the preceding work group and needs a wider replay.

See [the reading service](../session-service/README.md),
[source delivery](../../docs/relay.md#local-snapshotfollow-service),
[Viewer subscriptions](../../docs/viewer-session-updates.md) and
[component benchmarks](../../docs/viewer-performance.md).
