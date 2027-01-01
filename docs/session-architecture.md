# Tokn as a client of a shared agent daemon

A developer can start a conversation in the Codex CLI, open it in Tokn,
read earlier turns and send a follow-up. Either client can start a turn.
Closing Tokn leaves the shared daemon and its other clients running.

The **provider daemon** runs the agent. The **Tokn daemon** serves the Viewer,
SDK and CLI. The **provider adapter** owns Tokn's native connection and
understands its protocol. The host can also ask an adapter to launch a
private process. Reading and acting on a conversation use the same session
key regardless of how that process started.

```mermaid
flowchart LR
  Other["Provider CLI / IDE"] <--> Agent["Provider daemon"]
  Agent --> Disk["Files / SQLite"]
  Agent <-->|native protocol| Adapter
  subgraph Host["Tokn host"]
    Adapter["Provider adapter"]
    Source["session-source"]
    Service["session-service"]
    Engine["session-engine"]
    Runtime["interaction-core"]
    Adapter -->|read-only handle| Source
    Source -->|records and checkpoints| Service
    Service -->|observed changes| Engine
    Engine -->|items, activity, questions| Service
    Service <-->|verified actions and receipts| Runtime
    Runtime <-->|commands and callbacks| Adapter
  end
  Disk --> Source
  Clients["Viewer / SDK / CLI"] <-->|read, follow, act| Service
```

The arrows describe data flow. The host supplies policy, configuration and
drivers. A standalone CLI can embed the reading path with just local storage.
Run `bash scripts/check-session-boundaries.sh` to check the transitive Rust
dependencies of the source, engine and service.

## Responsibilities

| Component | Owns | What crosses the boundary |
| --- | --- | --- |
| [Adapter](../crates/codex-adapter/src/app_server/history.rs) | Native connection, negotiation, correlation and bounded notification replay | A passive history handle and separately authorized commands |
| [Source](../crates/session-source/README.md) | Discovery, physical cursors, watches, replay and normalization | Ordered records, changes, opaque boundaries and reset signals |
| [Engine](../crates/session-engine/README.md) | Deterministic transactions, logical items, turn and tool dependencies, activity, questions and transient output | Immutable revisions and derived state. No provider calls, storage or input dispatch |
| [Service](../crates/session-service/README.md) | Session access, journals, generations, windows, inspection, subscriptions, explicit actions and receipt lookup | A committed view or the result of a requested operation |
| [Interaction core](../crates/interaction-core/README.md) | Runtime lifecycle, verified bindings, native ownership, callback routing, admission and bounded receipts | Capabilities, exact targets and delivery outcomes |
| [Host](../crates/viewer-core/src/service/session_host.rs) | Caller permissions, catalog verification, local resources, runtime configuration, index scheduling and presentation | Verified handles, a projector and the requested driver operations |

## One session, independent capabilities

The SDK's `Session` sends the same conversation key to the host's
[`SessionService`](../crates/session-service/src/service.rs) for reads and
actions. A host can install publication, interaction, or both.
Listing, opening, paging, exporting and following do
not launch an agent, resume a thread, claim the writer role or register for
approvals. A private process, a shared connection and a file with no runtime
can all provide readable history. A Tokn lease coordinates Tokn processes only.

Consider a provider asking a question. The engine can reconstruct the
question and any recorded answer offline. Two people reading that revision
see the same question. The service can offer an answer form to one of them
and a read-only card to the other, depending on their permissions and the
current callback. Replaying the revision has no effect on the agent.

**Observation.** The [resolver](../crates/session-service/src/reader.rs)
returns an existing read handle for the exact provider, native ID and path,
explicit absence, or an error. Absence selects local storage. A failed read
cannot publish half a batch. A new stream, a replay gap requiring a new
baseline, or a switch between storage and the native stream creates a new
generation. Old bookmarks cannot seek the replacement. A displayed window
pins its committed records for inspection while the live follower advances.
The Viewer and SDK report `history_source` as `storage` or `native`.

**Interaction.** The [action API](../crates/session-service/src/interaction.rs)
checks access and resolves a verified target. Runtime settings belong to the
host. The Viewer reads readiness, connection state, activity and any Stop
target without activating the session. An explicit Send can start or join a
runtime. Bound steering, editing, Stop and callback replies require a live
target. To answer a pending question the caller echoes the observed runtime,
instance and callback IDs. To stop a turn it echoes the cancellation target.
Codex verifies the active turn ID again at dispatch. Providers without a
turn identifier can guard only the runtime instance.

**Admission.** A request UUID and its content identify a retry. A duplicate
can return `pending` while the first dispatch is in flight. A definite
rejection is `not_sent`. Lost acknowledgement can leave the result
`unknown`. Read the retained receipt before deciding what to do next.
An accepted message can be queued. Only source observations add it to the
timeline. Reconnecting a reader never resends input.

## Other clients

The [pet supervisor](../apps/pet/README.md) and standalone pet apps use the
same local daemon as Desktop. A private Rust client subscribes to the SDK
event stream, reads indexed session context and opens committed windows
for active and changed sessions. The terminal pins the selected session key
when editing begins and checks input status on Send. Discord is read-only.
Neither worker watches provider storage or connects to an agent directly.

Remote Viewer clients reach the same host through [WSL](wsl-connections.md),
SSH, the hosted API or an encrypted [Hub tunnel](hub.md). Hub transport choice
is independent of the session's history source. A machine's reader settings control native details
in Inspector. The optional [snapshot endpoint](session-snapshots.md)
exposes a local read-only protocol for tools that need record transactions.

## Codex today

The Tokn daemon chooses a history source independently of control.

| Thread | History available to the Viewer, SDK and CLI |
| --- | --- |
| Verified local binding | Native turn pages and the joined client's buffered notifications, including streaming deltas. |
| Another client on the shared Unix daemon | Lifecycle notifications and native turn pages while Tokn can verify the loaded thread and local rollout header. |
| Independent daemon, explicit external endpoint, unloaded thread or offline host | Saved rollouts. |

With Automatic or the shared CLI profile, the [observer](../crates/codex-adapter/src/app_server/observer.rs)
connects only to the existing socket for this Codex home. It discovers active
threads on startup and follows later starts. Codex sends private item deltas
to joined clients. A passive reader checks the latest turn's `itemsRevision`
while active and reloads changed pages through `thread/turns/list`. Text may
first appear when an item completes. The reader stays available after the
turn ends until unload or disconnect. Observation never resumes a thread,
registers a runtime, answers a callback or enables Stop. A verified local
binding takes precedence and starts a new reader generation.

Run `bun scripts/test-codex-daemon.ts` on a Unix host with the stock CLI.
The [shared connection tests](../crates/interaction-tests/tests/sdk_codex/cli_daemon.rs)
check active threads before and after host startup, live capabilities,
stream preferences and native tools. They verify that inspection after Tokn detaches
leaves the other client running and Tokn disconnected. The
[reconnection test](../crates/interaction-tests/tests/sdk_codex/cli_reconnect.rs)
cuts Tokn's control socket mid-turn. The feed receives the reply and the
peer's next turn. Reusing a request ID returns its receipt, and a fresh
Send reconnects without duplicating the original turn. The
[external writer tests](../crates/interaction-tests/tests/sdk_codex/external_writer.rs)
cover an independent Codex writer and a shared CLI daemon with a second
Tokn process holding the session lease. They verify plain-text Send while
the writer is busy and idle, duplicate request IDs, and control after the
lease is released. The original subscriber sees all three turns.
The [history test](../crates/interaction-tests/tests/sdk_codex/managed_history.rs)
follows the same key through native reads, detachment, saved history and
reconnection, including paging back to earlier turns.
