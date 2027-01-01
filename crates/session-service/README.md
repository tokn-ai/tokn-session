# Tokn session service

The [session service](src/service.rs) coordinates observation and explicit
actions for a session key. It depends on the [source](../session-source/README.md),
[engine](../session-engine/README.md) and interaction core. It can run
without the Viewer or a provider process.

A host constructs `SessionService::new(scope)`. Install `with_publication`
for history delivery, `with_interactions` for authorized actions, or both.
The type exposes only the installed operations. A session share cannot act.
The host supplies presentation, access verification and drivers. Provider
adapters own native connections.

| Module | Responsibility |
| --- | --- |
| `index`, `local` | Resolve indexed and trusted local selections. |
| `reader`, `journal` | Stage changes, validate identity and publish a complete generation-scoped journal revision. |
| `server`, `subscription`, `protocol` | Share followers and commit engine transactions over embedded channels or the loopback snapshot protocol. |
| `reading`, `cursor` | Retain windows and dependencies, seek within a generation and inspect exact committed observations. |
| `activity`, `live_output` | Manage bounded reader caches and transient output per runtime instance. The engine folds the observations. |
| `delivery`, `model`, `publication` | Define queries and updates, project through `Projector`, manage leases and publish snapshots or deltas. |
| `replica` | Validate complete updates and construct immutable Rust `SessionView` values. |
| [`interaction`](src/interaction.rs) | Inspect capabilities, select transport, dispatch input and controls, correlate live requests and look up receipts. |

## Reading

A `HistoryResolver` can supply an existing passive handle. An absent handle
selects local storage. Replacing the stream resets the reader generation.
Each subscription has its own projection and revision. Older windows retain
their own journal pages while a live follower advances. The temporary files
disappear when the last reference drops.

`LocalSession::follow` opens one selection. Start with `LocalFollow::latest`,
then use `live_view()` and the previous or next cursor with `read`.
`LocalSession::report` streams a full forward scan into a separate journal.
Use `observations` for source events or `windows` for logical items.

Hosted readers use `OpenSessionRequest::window`. One-shot reads release
their subscription. Followers renew it and reopen after gaps. A delta must
match the subscription, session, level, generation, revision and state hash.

## Acting

A host implements `SessionHost` and the applicable input, live control and
callback traits. Input preparation returns a dispatch future. Only the broker
polls it after reserving the request. Stop and callback responses carry
the target observed by the client. The runtime coordinator rechecks live
bindings. A receipt never creates a history item.

See [session architecture](../../docs/session-architecture.md),
[delivery](../../docs/viewer-session-updates.md) and the [SDK](../sdk/README.md).
