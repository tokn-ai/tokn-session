# Tokn as a client of a shared agent daemon

**Proposed design.** The [handoff](handoff.md#viewer-and-session-engine)
describes the implementation on `main`.

Start with a developer already working in the Codex CLI. They open the same
thread on their phone, read earlier turns, send a follow-up and close Tokn.
The CLI continues working with its own tools, settings and approvals. A turn
started there is just as visible in Tokn as one requested from the phone.
Tokn may see a turn before it sees any local request or receipt.

## Two daemons, different responsibilities

The **provider daemon** runs the agent and decides what each connected client
may do. The **Tokn daemon** serves the Viewer, SDK and CLI. It authenticates
clients, shares history reads and coordinates requests. To the provider it is
one client among several. Tokn can also launch a private agent.

```mermaid
flowchart LR
  Native["Provider CLI / IDE"] <--> Agent["Provider daemon"]
  Agent --> Disk["Provider history"]
  subgraph Host["Tokn host"]
    Adapter["Provider adapter"]
    Source["session-source"]
    Service["session-service"]
    Engine["session-engine"]
    Control["interaction-core"]
    Adapter -->|read-only history handle| Source
    Source -->|normalized records| Service
    Service -->|apply edits| Engine
    Engine -->|immutable state| Service
    Control <-->|commands, receipts, callbacks| Adapter
  end
  Agent <-->|one native connection| Adapter
  Disk --> Source
  Service -->|windows, activity, inspection| Clients["Viewer / SDK / CLI"]
  Clients -->|queries, follow| Service
  Clients <-->|explicit actions, results| Control
```

The arrows show data flow. The host wires the components together and checks
access on both paths. A standalone CLI can embed the same reading components
with just a file or database. Opening history never starts a provider daemon,
resumes a thread, claims a writer lease or registers an approval handler.

## Three independent decisions

| Decision | Who makes it | Examples |
| --- | --- | --- |
| Where can I read this session? | The service selects a verified source supplied by the host. | Native pages and notifications, a watched rollout, SQLite, an explicitly configured Relay |
| What may I do now? | The interaction supervisor checks the caller, exact target and provider capabilities for each action. | Queue text, start, steer a specific turn, interrupt, answer a specific live callback |
| Who manages the process? | The runtime coordinator tracks the lifetime of each connection and process. | Detach from a shared daemon, reap a private child, no runtime at all |

There is no session-wide `is_owner` switch. A client may observe native output
without being allowed to send. It may also queue text for another writer
while reading a rollout. A Tokn lease coordinates Tokn processes only.
Changing the allowed actions alone leaves the reading position intact.

## Component boundaries

Today [the source reader](../crates/session-source/src/reader/viewport.rs)
builds `SessionState` for historical pages, while [the service subscription](../crates/session-service/src/subscription.rs)
builds it for live updates. Both need the same engine rules. Meanwhile,
[the runtime coordinator](../crates/interaction-core/src/runtime/mod.rs)
looks up native history through a control binding. These decisions can move
independently.

| Component | Owns | Boundary |
| --- | --- | --- |
| Provider adapter | Connection, protocol negotiation, request correlation, bounded notification replay and redaction | Exposes separate read and command handles. Only the runtime coordinator may launch, resume or close. |
| `session-source` | Discovery, physical reads, watches, native page and notification reconciliation, normalization | Produces ordered `NormalizedRecord` edits, source checkpoints and opaque page boundaries. No `SessionState`, UI windows, writer lookup or command handle. |
| `session-engine` | Deterministic edits, item identity, text and tool assembly, prompt boundaries, activity, questions and invalidation | Given the same records and prior state, derives the same logical items. No I/O, journal handles, leases or delivery policy. |
| `session-service` | Session selection, shared follower, journal lifetime, reading windows, inspection, exports, subscriptions and publication | Calls sources and engine. Exposes committed windows and revisions. No provider RPCs or activation. |
| `interaction-core` | Runtime lifecycle, verified action targets, capabilities, admission, receipts and pending requests | A receipt reports the outcome of an operation. Only observations can put a message in history. |
| Host and clients | Authorization, configuration, indexing schedule, presentation and user intent | The host supplies verified handles. Clients choose a window and delivery mode and apply whole revisions. |

Keep the current crates. Within `session-service`, separate **history** (one
temporary journal and live state per session and access scope) from **delivery**
(many windows, projections and subscription leases). Move the journal into
history. The source retains only its decoder state and physical bookmarks.

For example, when a tool result refers to a call on an earlier page, the
engine identifies the dependency. The service decides which records to retain
or fetch within budget. The source knows how to seek to them. The engine joins
them into one item.

### Interfaces inside the host

| Caller | Operation | Result |
| --- | --- | --- |
| Service → host | Resolve history for a verified session key | An existing read handle with a stream identity, explicit absence, or a lookup error |
| Service → source | Open, poll from a checkpoint, or fetch before a boundary | A baseline, ordered edits, an earlier page, no change, or a required reset |
| Service → engine | Apply normalized records to a previous state or an empty state | A candidate revision, changed items and dependencies, or a rejected edit |
| Client → service | Read, follow, page, inspect or export | A committed view, updates or source observations |
| Client → supervisor | Submit an action with a request ID and expected target | An admission receipt, a definite rejection or an uncertain outcome |

The read handle cannot send commands or keep a provider process alive.
Keep the native connection and its callback routing in the adapter. A future
provider can expose read-only subscriptions independently of any activation.
The same service should also accept a file source with no provider connection.

### Read contract

1. Resolve an authorized session key to a verified provider identity and
   storage location. An explicit Relay stays authoritative for the providers
   it covers. Otherwise prefer an existing native read handle. Only explicit
   absence selects local history.
   An identity mismatch or failed read is an error, never permission to
   switch to a different target.
2. Subscribe to changes before loading the first page. The source reconciles
   the initial page with notifications using native identities and sequence
   numbers. Its output is a baseline or an ordered edit batch with a new
   checkpoint. A wake-up only asks the reader to check for changes.
3. The service stages the journal entries and engine transaction together.
   Publish the new state, inspection handles and checkpoint only after all
   succeed. On failure retain the last complete view and recover from its
   checkpoint or request a fresh baseline.
4. A reader can page backwards while the follower advances. Pages pin their
   exact journal records. The sidebar can fold activity without retaining a
   timeline. Full exports scan separately. Streaming or waiting for completed
   assistant messages is a subscription preference.
5. A replaced stream, changed storage lineage or unrecoverable replay gap
   requires a new baseline and generation. Discard late pages from the old
   generation. Never splice file offsets and RPC cursors. If a verified native
   handle is withdrawn, reopen the verified local store in a fresh generation.
   A transient failure keeps the last view visibly stale while reconnecting.

The session key identifies the conversation. The source generation scopes
checkpoints and page boundaries. Each subscription has its own revision.
The action target names the runtime instance and, where applicable, a turn
or request. A replacement instance invalidates old action targets even if
the session key and on-disk history are unchanged.

### Interacting while another client works

The supervisor rechecks each requested operation at dispatch. If the CLI
finishes turn A and starts B while a Stop request is in flight, reject a Stop
targeted at A. Never interrupt B on its behalf. A recorded question can be
shown, but answering requires a matching live callback routed to Tokn.
Keep the provider's settings and tools when joining a shared daemon.

If the provider allows only queueing, offer **Queue** and leave the writer
in place. If the requested operation needs a different role, report that
requirement. Never take over the thread, change profiles or launch a second
agent to make the request succeed.

For Codex, distinguish two cases already covered by the test suite.

- [Two clients of the same daemon](../crates/interaction-tests/tests/sdk_codex/cli_daemon.rs)
  can see turns initiated by either client on a bound thread. Tokn detaches
  without stopping the daemon or its other client.
- [A separate writer](../crates/interaction-tests/tests/sdk_codex/external_writer.rs)
  can hold the thread in another server. After a definitive writer conflict,
  eligible plain-text Send can queue once for the verified thread and rollout.
  Queue acceptance says nothing about execution or completion. An uncertain
  response stays unresolved. Reconnecting the reader never resends input.

Today [native Codex history](../crates/codex-adapter/src/app_server/history.rs)
requires an active, verified binding. Tokn cannot assume that a shared socket
subscribes it to every thread. Until the adapter verifies passive observation
without activation, follow unbound threads through persisted history and
identify that source in the UI. Only an explicit user action can activate a
thread. A native recovery page can restore completed items but cannot recreate
every evicted streaming fragment.

## Migration and acceptance

1. **Separate source selection from control.** Replace
   [`from_index_with_codex`](../crates/session-service/src/server.rs) and
   [`with_codex_reader`](../crates/session-service/src/local.rs) with one
   host-supplied history resolver shared by the timeline, sidebar and reports.
   Keep the existing verified binding as the first native implementation.
   Test a read-only fake with no controller and a queue-only controller with
   no native reader. Neither read may acquire a runtime lease.
2. **Move window assembly into the service.** Split
   [physical page reads](../crates/session-source/src/reader/viewport.rs)
   from [window retention and inspection](../crates/session-source/src/window.rs).
   Remove the reader lock from displayed state. Reuse one commit path for
   the live edge, historical windows and reports. Test a late tool result,
   a rejected edit, a replaced source during a seek and inspection of an
   older retained revision.
3. **Finish the dependency split.** Move the
   [journal](../crates/session-source/src/journal.rs) to service history.
   Extract its semantic indexes and the activity folds into the engine.
   Put the [private Codex history messages](../crates/session-service/src/local/codex.rs)
   in the host transport. Verify that `session-source` has no direct dependency
   on the engine or interaction coordinator. Keep provider cursors and
   notifications behind the source boundary.
4. **Test a session started outside Tokn.** Extend the shared daemon fixture
   so the native client starts first and Tokn opens during an active turn.
   Assert zero starts or resumes on read, one copy of each observed turn,
   independent streaming preferences, stable paging during live output,
   no replay after a lost acknowledgement and continued native work after
   Tokn detaches. Exercise offline CLI reads and explicit Relay separately.

Keep existing public window, SDK and Viewer protocols during the internal
migration. Compare [opening time and retained memory](viewer-performance.md)
before and after the split. Shared reading must still work without loading a
full transcript or requiring a running provider.
