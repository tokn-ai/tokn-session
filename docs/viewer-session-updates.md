# Session delivery

The [session engine](../crates/session-engine/README.md) owns normalized
observations, logical items, user turns, tool correlation and activity.
[Source readers](../crates/session-source/README.md) follow provider files,
databases and existing native streams. The
[session service](../crates/session-service/README.md) manages journals,
window selection, subscription leases, revision checks and delivery.
The committed state identifies `history_source` as `storage` or `native`.
Action permissions are evaluated separately.
Viewer-core supplies the timeline projection, attention and resource links.
React and the Rust SDK apply changes to a single replica per subscription.
The terminal reader uses the same committed windows and cursor checks.

| Delivery level | What the client receives |
| --- | --- |
| `final` | User prompts, final replies and attention |
| `messages` | Also intermediate assistant messages |
| `steps` | Also work groups and requested activity summaries |
| `all` | Also complete group membership, logical details and individual source observations |

Each level has its own revision. Each item's `level` gives its minimum
delivery level. Both `detail` and `event` items require `all`. An inspector
can request a detail separately without changing levels.

The optional `scope.message_delivery` controls when assistant text appears.
`streaming` is the default. `completed` withholds in-progress assistant text
from the timeline, details and source observations in that subscription.
Prompts, questions, errors and running state still arrive live. For example,
`final` with `streaming` shows a final answer as it grows. `messages` with
`completed` also shows intermediate messages once each one finishes.
Viewer's **Settings → Live updates → Stream assistant messages** changes
the open conversation preference for this device. Sidebar delivery is
independent. Use a fresh subscription ID to change this option. Source history remains
available to other subscribers and explicit inspection.

## Loading and live delivery

The viewer opens one event stream per machine connection. Direct browsers,
remote desktop, Hub web and Apell use `POST /api/v1/events` with a fresh
connection prefix. The host sends general notifications plus timeline and
sidebar updates whose IDs belong to that prefix. Desktop Local receives the
same event families through Tauri. Clients establish listeners before listing
sessions so they can buffer events that precede a command response.

The SDK's `Session::follow` opens a scoped NDJSON stream on the private
daemon listener. It waits for `ready` before opening the timeline, renews
the lease while reading and reopens on a revision gap. See the
[SDK example](../crates/sdk/README.md#follow-a-conversation).

`open_session` registers live interest and returns a coherent timeline in
one command. A cold open defaults to Steps and targets the latest three turns with
collapsed groups. Opening a cached session paints its existing cards immediately
and sends the previous subscription ID, generation, revision and SHA-256 state
hash in `resume`.
When the host can identify that exact projection, it sends changed items,
removals, compact edits to each affected order and current state. An unchanged reopen sends zero
timeline items. A missing or invalid baseline produces a snapshot in the same
response. Send a returned `previous_cursor` or `next_cursor` as the one-shot
`history_cursor` to move one page. Carry the returned `scope.window_cursor`
on later reads of that range. To resume following, request `recent_turns`
without a window cursor.
Opening a group changes the requested group membership through the same command.

Each session has its own publication lock. The registry tracks leases, open
tickets and baseline identities. Source reads, projection and diffing run
outside that registry lock. Releasing an interest or superseding an open
invalidates the old ticket. A pending open participates in publication so an
append cannot fall between choosing the source and installing the baseline.

Both clients stage items, removals and three order splices as one revision.
The display order contains folded cards, semantic order includes messages
inside work, and source order preserves individual observations. Clients check
the subscription, generation, predecessor revision and state hash before
applying the next revision. Duplicate IDs, invalid splices and dangling
references require another baseline. The prior displayed page remains intact.

A delta may carry `resource_delta` for a specific `base_source_revision`.
Inspector and tool entries are invalidated by key even for a native-only
change. Gaps and unverified bases invalidate the session's affected cache in
full. The same resource can be shared by multiple coverage levels.

After a connection interruption it reopens its retained interest with its last
accepted revision and hash. A reader reset sends one `history-changed` invalidation to
the owner and a targeted notice to affected shared viewers. A replacement
discovered during normal publication also produces a small resync notice on
SSE. Recovering a timeline reads history only for the open session. Operations
that submit agent input are independent of reconnect and recovery.

`release_session` retires a selected interest when the viewer switches away.
The host keeps up to eight released projections within its existing memory
budget. Changes to an inactive session do not produce timeline pushes for it.
A host restart or eviction discards the corresponding resume baseline.
A saved paged view tries its cursor first. If the generation changed,
the Viewer walks overlapping windows until it finds the saved reading line
or runs out of history. Ordinary first opens read the latest turns.
While a tab reads an earlier page, new live output updates the session
indicators and outstanding questions without moving the reading line.

## Session list

The sidebar opens a metadata-only window for the current search and providers.
Expanding a parent opens a separate window for its children. The `sessions`
array holds summaries, each with its session key and a SHA-256 revision.
When the index commits a change, the host compares the revisions in each
affected window and sends only new or changed summaries in `sessions`. Keys
of sessions leaving a window appear in `removed_keys`. An unchanged window
produces no list event, including for shared viewers.

The frontend owns display order. For example, when a session becomes active,
the host sends its updated summary and the frontend uses the activity time to
place it. Changing between Time and Projects is local when all matching sessions
are loaded. For a partial list the host uses the requested ranking to select
page membership, and the frontend sorts the loaded sessions.

Each client keeps one `synced_through` cursor with the list it has applied.
When two clients watch the same page with the same permissions, the host
shares the work of checking its membership. It records when each summary last
changed and keeps recent removal keys. A client can disconnect, miss several
changes, and reopen with `since` to receive them in one batch. Multiple edits
to a session yield its latest summary. If the host has discarded the history
needed for that cursor, it sends the current page as a snapshot.

For example, if a phone misses a rename of A and the deletion of B while a
desktop stays online, the phone can send its own cached cutoff and receive A
in `sessions` and B in `removed_keys`. The desktop keeps its live subscription.
Paginated and filtered views track page membership so a session that enters a
full page can displace another. Indexing progress and compact assistant
previews use their own event types.

The host caches up to 64 distinct pages and supports up to 1,024 live list
subscriptions. Each subscription holds a routing ID and the last cutoff sent.
Subscribers to the same page share its summaries and removal history. An edit
produces one internal broadcast per group of subscribers at the same cutoff
and transport. HTTP streams expand only their matching subscription IDs.
Local desktop subscriptions use a separate delivery group. A lease
lasts 90 seconds and the viewer renews up to 64 together. When capacity is
needed, the host can evict a page with no active subscriptions. If every page
is in use, the user can still page through the index. The viewer retries
admission and resumes live updates when a lease becomes available.

## Background messages and session coverage

One independent compact interest covers either **All sessions** on the connected
machine (the default), or **Sidebar sessions**, the loaded root and child rows.
This scope is separate from delivery level. The background projection carries
the session's latest assistant first line, including intermediate replies,
message identity/delivery/phase, and direct attention/running state. It does not
carry tools, native records, or child text as the parent's preview.
Background delivery offers `messages` (the default, including intermediate
replies) and `final` (only final assistant previews). Question/running state and
authoritative clearing/removal stay live at both levels. Intermediate-only
changes do not consume final subscription revisions; activity changes alongside
an intermediate reply omit message coverage so the previous preview survives.

`subscribe_background_updates` registers
identity, scope, and background level only. Registration, scope/level changes, and reconnection never
read history or send a history snapshot. The first live update can advance from
revision zero without a backward baseline. Each subscription has its own
generation and decimal revision; updates are complete compact projections,
with unchanged projections suppressed. Heartbeats renew its 90-second lease.
Deduplication compares message and activity fields, so a tool-only source
checkpoint does not repeat an unchanged preview. Unknown staged bodies preserve
the last known message digest.
Expired leases fail renewal so a suspended desktop window can establish a fresh
interest when it wakes. Read acknowledgements retain the existing durable
notification/catalog authority; compact snapshots cannot restore a cleared dot.

The indexer's existing normalized body jobs persist this bounded projection in
the session index. Migration 9 adds it without requeueing old bodies. An unknown
message has a null `message_revision` and leaves an existing preview intact;
a committed empty message or removal clears it. Secondary local viewers follow
committed SQLite projections instead of opening sources for sidebar updates.
This does not change the indexer's existing source discovery/body work.
A runtime silently seeds compact SQLite fingerprints at startup, without sending
them or reading sources. Owner topology recovery checks tracked sessions;
shared-index followers compare present compact metadata against that baseline.
Subscription and reconnect therefore do not replay existing sidebar data.

The frontend keeps up to 2,048 compact previews independently of its eight rich
conversation replicas. Accepted session revisions can seed previews. Stale updates cannot
overwrite newer compact messages. Active semantic replicas
at Messages/Steps/All own their previews while subscribed, because their source
pipeline can be ahead of indexing. Subscription changes retain bounded preview text while
retiring live activity authority; stale IDs/generations are ignored. Gaps and
reconnects establish a fresh live interest without loading unopened history.
The scope and level preferences persist locally. The live-updates popup
controls the background subscription and the open conversation independently.
Changing conversation levels sends a single open for the requested projection.
The host's embedded reader supports compact background updates.

## Explicit resources and cache coverage

`open_session` with `scope.group_keys` requests complete group membership
at the active projection's revision. The Viewer resolves members directly
from the replica's item map. `load_session_details` takes `session_key` and
`event_key` and returns the display payload for a message or tool.

`inspect_session_event` independently returns normalized/source inspection
and opted-in native records. It applies the existing redaction and payload
bounds. Display expansion never implicitly fills inspection coverage.

`load_session_file` takes `session_key`, `event_key` and `file_id`. The host
matches the ID against the recorded message or file operation in that window.
Messages expose up to 64 `file_links` with UTF-16 start and end offsets.
Tool cards can carry a `file_id` for their original path. Clients without
metadata leave local references as text. [File previews](../apps/viewer/README.md#previewing-project-files)
read the current working tree on demand and expire when the dialog closes.
Timeline updates carry no file bytes.

The frontend separately tracks group, tool, and inspection resources as
missing, loading, complete, stale, or failed, with generation/revision metadata
for accepted loads. A session can have collapsed groups, loaded groups, and
only some tool payloads. Complete groups remain cached and interested after
collapse; live changes update their summaries. Changed semantic objects
invalidate only affected payloads. A source revision marker catches payload-only changes that leave summaries
unchanged; it conservatively invalidates loaded payloads when source changes
cannot be localized. Visible stale tools/inspection reload;
collapsed payloads wait until requested. Obsolete in-flight results cannot
replace newer coverage. Resource payloads have a 32 MiB/256-entry cache budget,
in addition to the existing bounded display replicas.

## Adapters and limits

Viewer protocol revision 10 uses the same open, release, resource and renewal
commands on Tauri and HTTP. The Hub transports HTTP-shaped commands and SSE
through the encrypted connection. Shared grants restrict access to their
explicit session keys and namespace subscription IDs per recipient and grant.
Shared viewers receive live updates to their own subscriptions. Idle
streams carry only transport heartbeats. Read markers and activity from unshared
descendants stay private.

The host admits up to 24 active timeline subscriptions with 90-second leases.
Active and released timeline projections share a 64 MiB target. The host evicts
released projections first. Renewal returns `renewed_ids` and `missing_ids`
without reading histories. Expiry, gaps and source failures suspend live
ownership of sidebar state while preserving the last displayed cards.
Targeted recovery revalidates only affected interests.

Compact background interests have an independent 24-entry limit, up to 4,096
sidebar keys/256 KiB per interest, and 10,000 in-memory deduplication entries.
Evicted fingerprints spill to a private temporary SQLite file with a bounded
page cache, so large follower scans do not replay unchanged messages. The spill
contains session keys and digests, never message text, and is removed on shutdown.
Frontend display replicas retain eight recent sessions with a 64 MiB target,
protecting the selected session. Eviction releases every active delivery level;
late opens cannot restore a released interest. Session activity does not promote its LRU
position. Each level has independent revision coverage; receiving final events
does not advance steps coverage. Source events at `all` remain separate from
folded display objects. Native inspection is independently opt-in.

## Local opening diagnostics

Cold source loading happens before taking the shared subscription lock; snapshot
capture and publication still share that lock. One slow cold session therefore
does not hold up unrelated live subscriptions while its source reader starts.
Codex window readers resolve lineage and scan backward to an execution
boundary. They seed the normalizer with preceding model and usage context
and decode the selected range. Each history subscription holds at most
two adjacent [pages](viewer-session-cache.md#history-windows). The shared
live follower advances independently.
Split tool results widen the source range to their invocation before publication,
including late live outputs. Completed lifecycle items already contain their
own display context. Dependency widening is bounded, with a full-reader fallback
for distant/missing invocations. Missing turn checkpoints and thread-spawn
filtering also use the full reader. Inherited prefix metadata, cutoffs and file
guards remain verified; omitted body parsing/validation waits until loading.
The tolerant decoder avoids temporary payload clones.

To measure selection, open and navigation on a local file, set
`TOKN_PROFILE_PATH` to the rollout path and run the ignored test in release mode.

```sh
cargo test --release -p tokn-session-service profile_local_codex_open -- --ignored --nocapture
```

`TOKN_PROFILE_PAGES` controls how far to read back before returning to the
latest event. The default is three moves. The test prints times, event
counts and estimated retained payload sizes. Measure the test executable
separately to exclude Cargo and compiler memory.

## Remaining costs

When the index signals a change, the host rereads affected pages and compares
summary fingerprints once per distinct active view. Multiple clients watching
the same page share this cost. Different filters, page boundaries or grants
can still require separate queries. Lease renewal and transport heartbeats
do not run them.

A direct append folds the new observations and rebuilds the affected suffix
after a verified turn boundary. A late result can move that boundary back.
Open questions, changed agent links, missed revisions and history expansion
can require a full projection of the retained window. After a local or
external index write the host checks whether the related sessions, paths or
target summaries changed. Changes to the current session's own preview leave
the links intact.

Folded work entries stay typed until selected for delivery. Simultaneous
requests for activity details share a Steps read with up to 128 group keys.
For an acknowledged revision, changing those keys revisits the turns from
the earliest added or removed group. A racing history change forces a fresh
projection.

A late request for a work row checks that the active delivery still contains
it before contacting the host. Folding a turn keeps the group disclosure state
and cached data. The Viewer mounts the child cards again on expansion.

A single long turn can therefore still be expensive. SQLite readers still
scan source rows for undetectable edits. Other providers and Codex fallback
paths may normalize full histories. See [performance notes](viewer-performance.md).
