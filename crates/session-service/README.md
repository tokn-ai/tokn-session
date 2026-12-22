# Tokn session service

The service coordinates access to the [source](../session-source/README.md)
and [engine](../session-engine/README.md). It has no Viewer dependency.

The arrows below show data flow. The CLI embeds a service for its selected
session. The desktop daemon shares readers across active subscriptions.

```mermaid
flowchart TD
  P["Provider files and databases"] --> S["session-source<br/>watch, decode, journal"]
  S -->|normalized records| E["session-engine<br/>commit items, turns and activity"]
  E -->|immutable revision| W["session-service<br/>live edge and reading window"]
  W --> C["CLI terminal reader"]
  W --> V["viewer-core<br/>project the visible items"]
  V --> D["session-service<br/>publish a snapshot or revision delta"]
  D --> A["Viewer replica"]
  D --> R["Rust SDK SessionView"]
  S -->|explicit full scan| F["SessionReport"]
  F -->|engine items| T["CLI pretty output"]
  F -->|source observations| J["CLI JSONL export"]
```

| Module | Responsibility |
| --- | --- |
| `index` | Validate indexed selections and resolve headers. |
| `server`, `subscription`, `protocol` | Share an active source reader and commit each transaction over an embedded channel or a local socket. |
| `reading`, `cursor` | Keep a live edge and a separately positioned reading window. Validate generation and direction before a seek. |
| `delivery`, `model` | Define session queries, item types, scopes, order edits, leases and revision payloads. |
| `publication` | Serialize publication per session, compare projections and manage subscription baselines. Hosts implement `Projector`. |
| `replica` | Validate snapshots and edits, then construct the immutable Rust `SessionView`. |
| `local` | Resolve a trusted CLI selection, follow it or request a full report. |

## Reading paths

`LocalSession::follow` opens a single selected source without scanning every
provider. `LocalFollow::latest` gives a `CommittedWindow`. Start with
`live_view()` and pass its previous or next cursor to `read`. Keep the live
subscription open while paging. Dropping the local follower ends its lease.

Hosted readers start with `OpenSessionRequest::window`. A one-shot read
releases the subscription after the first response. A follower renews it
and handles replacement or a gap by opening again. Every response must
match the requested subscription, session and level. A delta also needs
the current generation, base revision and state hash. Keep cursors opaque.

`LocalSession::report` scans to a temporary journal. `observations` visits
normalized source events in order for JSONL export. `windows` passes logical
items in disjoint groups to a renderer. Neither changes an interactive
reader's window.

See [delivery](../../docs/viewer-session-updates.md) for the public contract
and [the SDK](../sdk/README.md) for a client example.
