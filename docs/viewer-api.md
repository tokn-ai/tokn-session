# Viewer API

Windows Desktop can open the registered API in a [WSL distribution](wsl-connections.md).
Unix Desktop and CLI can bootstrap the remote API over [SSH](ssh-connections.md).

For one endpoint spanning multiple hosts, use the [Session Hub](hub.md).
Each host retains this API on loopback and connects outward to the Hub.
Clients use [encrypted machine access](hub-e2ee.md), with decryption on the
viewing device.

The same frontend runs in Desktop and in a browser. Desktop forwards local Tauri
commands to the per-user daemon. The daemon also serves Desktop's optional Hub
connector on a separate loopback listener. The standalone `tokn-viewer-api`
binary can serve a browser frontend and the Viewer API independently.

```text
Desktop → Tauri           → local listener ─────┐
CLI runtime commands      → local listener ─────┼→ daemon-owned Viewer API
Desktop's Hub connector   → hosted listener ────┘
SSH or WSL → registered hosted endpoint → daemon or standalone Viewer API
Browser → standalone hosted listener → standalone Viewer API
```

`ViewerApi::new` builds one Axum route table. The daemon shares it across
listeners, each configured by the host with a `ViewerAccess` policy, its own
credentials, and its own request and stream limits. Local access rejects
requests with an `Origin` header, exposes private daemon commands, and streams
NDJSON on `GET /api/v1/events` or a scoped `POST /api/v1/events`. Hosted access serves browser and remote clients
with SSE and the hosted authorization policy, including scoped sharing. Both
the standalone server and the private endpoint for SSH and WSL use hosted access.

The [session service](../crates/session-service/README.md) resolves indexed
selections and manages subscriptions, revisions, scopes and navigation.
The [source reader](../crates/session-source/README.md) follows provider
files and databases. `viewer-core` projects timeline cards and owns the
index scheduler, inspection resources and live input. One process holds
the indexing lease. Other processes follow the shared index.

## Run locally

From the repository root, build the reused frontend and start the viewer server
on the machine containing sessions:

```sh
pnpm --dir apps/viewer install --frozen-lockfile
pnpm --dir apps/viewer build
cargo run -p tokn-viewer-api
```

Open `http://127.0.0.1:5558`; the browser defaults to the server that delivered
the page. The connection screen remains available for selecting another
machine.
The API defaults to loopback with no token. Set `TOKN_VIEWER_TOKEN` to require
bearer authentication on every data and event endpoint. The browser keeps the
token in memory only; reloads require reconnecting.

Assistant responses offer **Translate → 简体中文** when the browser supports
the local [Translator](https://developer.chrome.com/docs/ai/translator-api)
and [Language Detector](https://developer.chrome.com/docs/ai/language-detection)
APIs. Availability depends on the browser, device, and language pair. Translation
runs on the reader's device; viewer-api only supplies the original response.
The browser may download language models on first use. The UI shows preparation
and download progress, with **Continue translation** if another click is needed
to authorize a model download. Cancel also stops pending preparation.

These APIs require a secure context: HTTPS or a trustworthy loopback URL such
as `http://localhost` or `http://127.0.0.1`. A plain HTTP LAN address is not
eligible. Unsupported browsers show a disabled translation action with the
reason. Code, links, and Markdown formatting are preserved, and **Show original**
switches back without another request. The desktop app continues to use Apple
Translation on supported Macs.

For truncated assistant responses, timeline summaries and matching details
include an optional `content_revision` digest of the complete text. A client
can use it to keep a translation across unchanged page refreshes and detect a
response that changed before its detail loaded.

For frontend development, start both servers with one command:

```sh
pnpm --dir apps/viewer dev:web
```

The launcher builds and starts `viewer-api` on a free loopback port, starts
Vite with HMR, and prints `http://127.0.0.1:1437/#token=…`. Open that link to
connect automatically. The random token is passed to the API through its
environment; it is not embedded in frontend code. The browser removes the
fragment before rendering and keeps credentials in memory. Treat the printed
link as a credential. On reload, reopen the link or enter the token manually.
Ctrl-C stops both servers. Set `TOKN_VIEWER_DEV_PORT` to change Vite's port.

To manage the processes separately, use two terminals:

```sh
cargo run -p tokn-viewer-api -- --api-only
pnpm --dir apps/viewer dev
```

Open `http://localhost:1437` and connect using the prefilled address. Vite
serves the React source with HMR and proxies `/api` requests, including SSE,
to `127.0.0.1:5558`. No frontend build or CORS flag is needed. The Rust process
continues running while frontend edits update the page. Rust changes still
require restarting the API process.

For a remote machine, a loopback API plus an SSH tunnel is sufficient:

```sh
ssh -N -L 5558:127.0.0.1:5558 your-machine
```

Open `http://127.0.0.1:5558` after creating the tunnel. Same-origin requests do
not need CORS configuration. `--allow-origin` is only needed when a UI
connects directly across origins instead of using the Vite proxy; it must match that
frontend's exact origin. Repeat the flag for additional origins. There is no
wildcard option. Non-loopback `--bind` requires a token; use HTTPS termination
or a private encrypted tunnel when transmitting sessions across a network. The
server speaks HTTP and does not configure TLS or a hosting provider.

Options:

- `--bind 127.0.0.1:5558`: listening address; port `0` chooses a free port.
- `--web-root apps/viewer/dist`: compiled Vite directory containing
  `index.html`; `TOKN_VIEWER_WEB_ROOT` provides the same setting.
- `--api-only`: disable static serving and skip the frontend build requirement.
- `--allow-origin http://localhost:1437`: allowed frontend origin.
- `--index-path <file>`: defaults to `~/.tokn/sessions/index.sqlite`. Hosts sharing
  this file share one indexer; use a separate path for different provider roots.
- `--native`: include provider-native Inspector records.
- `TOKN_VIEWER_TOKEN`: access token (also accepted through `--token`).

Provider roots use the existing environment overrides in [snapshot configuration](session-snapshots.md).
Choose **Change machine** to close requests/subscriptions and clear the viewer
before connecting elsewhere. Only one machine is selected at a time. The
browser does not change the server's reader configuration.

The message composer sends explicit actions through the
[session service](session-architecture.md) and the host's session supervisor. Codex
uses the configured app-server. Pi retains its owned/bridge
driver, and configured OpenCode V2/DSH runtimes use their native adapters.
First Send activates and binds existing work; opening history does not. The
same API token authorizes both history access and message submission.
See [session routing](shared-session-supervisor.md) for provider limits.
See [message input behavior](../apps/viewer/README.md#sending-messages).

## API contract

Hosted `GET /api/v1/health` reports Viewer protocol `10`. Clients check it
before starting an event stream. `POST /api/v1/sdk_info` reports SDK protocol
`42` on both listeners. Deploy matching builds of the host and clients.
Commands are `POST /api/v1/<command>` with the same snake_case payload as the
Tauri adapter, normally `{"request":{...}}`. Commands without a request take
`{}`. Responses use the shared service and Viewer models. Supported commands:

- `list_sessions`, `list_session_children`
- `open_session_list`, `renew_session_lists`, `release_session_list`
- `open_session`, `release_session`, `renew_session_subscriptions`
- `load_session_details`, `inspect_session_event`
- `subscribe_background_updates`, `renew_background_subscriptions`
- `acknowledge_session_attention`
- `update_session_view`
- `get_session_index_progress`, `retry_session_index`, `get_reader_status`
- `get_session_input_status`, `submit_session_input`
- `prepare_session_input_receipt`, `lookup_session_input_receipt`
- `get_session_control`, `cancel_session_turn`
- `get_session_question_status`, `submit_session_question_answers`

Session keys are admitted against the server's index before any
history access. A syntactically valid key containing an arbitrary source path
does not grant access. Each listener admits up to 16 concurrent command
requests and 32 event subscribers. Command request bodies have a 1 MiB limit.
The hosted sharing envelope allows another 64 KiB.
Error responses contain `error`. Invalid JSON and body-limit responses may be
plain text.

`open_session_list` watches sessions matching a `query`, or the direct
children of a `parent_session_key`. Pass a `subscription_id`, `limit` and
optional `offset`. The first response has a null `base_cursor`. Its `sessions`
array contains a `{ session, revision }` entry for every session in the window.
Each entry’s `revision` is a lowercase SHA-256 digest of the visible session summary. The
same summary has the same revision across subscriptions. Clients merge entries by
`session.session_key` and sort them locally. Array positions have no protocol
meaning.

`query.activity` defaults to `all` for the root roster. The `needs_input`,
`running` and `unread` values select a flat window that includes matching
subagents. The host applies activity, provider and search filters before
sorting and pagination. Direct-child subscriptions use only their parent key.

Each subsequent `session-list-updated` event carries new or changed summaries
in `sessions`, keys leaving the window in `removed_keys`, and current pagination
and indexing metadata. A rename sends one updated summary. A metadata-only
update has empty `sessions` and `removed_keys` arrays.

Keep the response's opaque `synced_through` cursor with the list after applying
the entire update. A delta's `base_cursor` identifies the cached list it can
update. The separate pagination cursor `next_cursor` selects the next page.

After reconnecting or missing a delta, reopen the window with
`since` set to its last applied `synced_through`. Clients reading the same
window with the same permissions share its change history. A new subscription
can resume that window using the same cursor. The response contains the latest
summaries of sessions added or changed since that point and the keys of
sessions that left. A host restart, an expired cutoff, or a cursor from an
unrelated window returns a fresh snapshot with `base_cursor: null`. Keep the
subscription ID when increasing a window's limit to request just the added or
changed summaries if its previous cutoff is available. A new filter uses a
fresh subscription ID. Switching between Time and Projects reuses a fully
loaded list. When more sessions exist, the viewer asks for the page under the selected
ranking. `renew_session_lists` renews the client's loaded
windows in one request with `ids` and returns `renewed_ids` and `missing_ids`.
Renewal only extends the lease. `release_session_list` takes
`{"request":{"subscription_id":"…"}}` and returns whether it released a lease.

`open_session` accepts `session_key`, `subscription_id`, an optional delivery
level (`final`, `messages`, `steps` or `all`), an optional `scope` and an optional
`history_cursor`. It starts live delivery and returns the initial three-turn
window in one response. Pass the cached `{subscription_id, generation, revision, state_hash}`
in `resume` to receive changes against a retained baseline. The response is a
snapshot when the baseline is unavailable. The same command can move to earlier
turns or expand a group. `release_session` takes the current subscription ID and
session key. A released projection can still satisfy a later resume.

Each revision carries a host-issued `state_hash`, a lowercase SHA-256 hex
digest. The host links each change to the previous digest and includes the
projected items, session metadata, removals and order changes in that chain.
Clients store this digest alongside the applied revision. A delta applies
only to its `base_revision` and `base_state_hash` within the same generation.
On a mismatch the client requests a fresh snapshot. An unchanged reopen
retains the same digest.

A snapshot supplies the full `item_order`, `semantic_order` and `event_order`.
A delta can carry one splice per changed order in `order_edits`. Each splice
keeps the first `start` IDs, removes the next `delete_count`, inserts the
listed IDs and keeps the suffix. Omitted orders retain their previous values.
For example, appending a ninetieth message to the display order sends
`{"start":89,"delete_count":0,"insert":["message-90"]}` for `item_order`.
Edits to an existing message send its updated item. They require an order
splice only if its position or membership changes.

If `resource_delta.base_source_revision` matches the retained source revision,
discard the details and images named by `invalidated_keys`. Clear all cached
resources when the source changes without a matching base. A content-only
revision can change an inspector even when the timeline text is identical.

A one-shot read uses the same `open_session` request as a subscription.
Apply the baseline, then call `release_session` even if validation fails.
For interactive reading, keep the lease and use the response's
`state.previous_cursor` or `state.next_cursor` as `history_cursor` with
`scope.history` set to `retained`. A move replaces the window. Keep
`state.scope.window_cursor` when reopening the pinned view. Use
`recent_turns` without a history cursor to return to the live edge.
Treat every cursor as opaque. `total_events` counts projected rows in the
current window. A missing previous cursor means the start was reached.

`load_session_details` takes `session_key` and `event_key` for an item's
display payload. `inspect_session_event` reads the underlying observation
and permitted native data. Ask for work members in `scope.group_keys` on
the existing subscription. Each response is a complete revision.

`subscribe_background_updates` takes `{"request":{"subscription_id":"…",
"scope":"all","session_keys":[]}}`. Scope defaults to `all`; `sidebar` uses
the supplied loaded root/child keys. The acknowledgement contains identity,
generation, decimal revision, and `subscribed`, with no history. Send
`unsubscribe:true` to release. `renew_background_subscriptions` takes `ids`
and only renews leases. Shared grants
clamp `all` to their exact granted keys.

`background-session-updated` contains `subscription_id`, `generation`,
`revision`, `session_key`, compact activity fields, `message_revision`, and
`latest_assistant_message` (`message_id`, `delivery`, `phase`, `preview`). Preview
text is limited to 240 characters. A null message revision means unknown, not
cleared; a non-null revision with a null message means known empty. `removed`
retires a deleted session. No tool payloads or native records are included.
Scope changes and reconnects establish fresh live interests without history
requests. Initial and older timeline windows use `open_session`.

`update_session_view` takes `view_id`, a monotonically increasing `revision`,
an optional selected `session_key`, and up to 128 `candidate_session_keys` from
the filtered sidebar. Renew every 30 seconds; send null selection and an empty
candidate list to release. Leases expire after 90 seconds. This controls cache
residency/preloading only and never marks messages read. See
[session cache](viewer-session-cache.md) for the eviction and retention policy.

`get_session_input_status` takes `{"request":{"session_key":"…"}}` and returns
`available`, `message`, and `max_length`. ZCode additionally returns
`delivery_modes`: empty before binding, then supported `guide` and `queue`
actions. `submit_session_input` additionally takes a UUID `request_id` and the
exact `text`, with optional `delivery` for these explicit ZCode actions.
Omitting delivery uses native guidance for ZCode and preserves other providers'
existing behavior. Its receipt contains
`request_id`, `status` (`accepted`, `not_sent`, `unknown`, or `pending`), and
`message`. Acceptance means the owning app admitted the input. History and
events show the resulting conversation. The backend resolves the session key
and rechecks its source header before contacting the runtime. It rejects
concurrent sends to the same owner. Repeating an identical request returns
its retained receipt. Changing its target, text or delivery mode is rejected.

`prepare_session_input_receipt` accepts the exact Send request and returns a
handle with `session_key`, `request_id`, and `fingerprint`. Use it with
`lookup_session_input_receipt` after a lost response or reconnect. The lookup
is read-only and takes the handle alone. Daemon listeners share durable
receipts. The standalone server keeps its recent receipts in memory.
Disconnecting leaves admitted delivery in progress. An unknown result should
be checked before another send.

On the private daemon listener, `get_session_context` takes an opaque
session key in `request`. The host verifies the provider, native ID and
source path against the catalog and returns identity, parent, working folder
and optional project labels. It never opens a runtime. Hosted and shared
clients cannot use this command. Local `configure_reader` changes native
inspection on the host. `get_reader_status` reports phase and settings.

On the private daemon listener, `GET /api/v1/events` delivers local NDJSON.
The SDK opens `POST /api/v1/events` with `{"subscription_prefix":"<id>"}`
before requesting a session. This stream includes general notifications and
updates for that prefix. Wait for `ready` before opening the subscription.
Use a fresh prefix per stream and a colon before the per-subscription ID.
If the transport closes, reconnect and open a fresh view.

Qoder and Grok can emit `session-live-output-changed` before their history is
durable. Reread control status for the matching `session_key`. A null key
requests a refresh after the host lost the specific target.

`POST /api/v1/events` opens one SSE connection for a browser, desktop remote
viewer, or Apell applet. The JSON body supplies `subscription_prefix`, a random
ID for this viewer connection. Each timeline or sidebar subscription uses
`<subscription_prefix>:<unique ID>`. The host forwards matching
`session-updated`, `session-list-updated` and `background-session-updated` events. When a timeline
changes source generation during publication, `session-subscriptions-lost`
names the subscription to reopen. An explicit reader reset sends the owner a
`history-changed` event and shared viewers a targeted `session-subscriptions-lost`.
Owner streams also receive `session-notification`, `reader-status`,
`session-index-changed`, and `session-index-progress`. A notification includes
`updated_at_ms` when available. `removed: true` retires the key. A
`history-changed` event with `reset: false` invalidates the named history.
A reset with a null key covers all tracked histories. Owners can use
`GET /api/v1/events` to monitor general events alone.

Streams begin with `ready` and use 15-second SSE comments to keep idle
connections alive. Shared list updates include only sessions visible to the grant.
A lagging subscriber disconnects. On reconnect the viewer revalidates its open list
windows and selected timeline, renews background interests, and reads current status.
Session updates include `follow_error` while followers retry, preserving last-good cards with a
visible stale-data warning until recovery. The browser shows its
connection state and preserves last-received data during temporary outages.
Ctrl-C closes event streams and stops background readers.

For local tools, `tokn-session-service` also offers a separate loopback endpoint.
Start it with `tokn-viewer-api snapshot --bind <loopback-address> [--native]`.
Protocol `4` carries ordered record edits and a commit. Embedded readers use
the same transactions over bounded in-process channels. See the
[snapshot protocol](session-snapshots.md).

Session summaries include `is_running`, `has_running_descendant`,
`unread_final_count`, and `unread_descendant_count`. These are additive to the
legacy unread booleans. Running takes display precedence over unread; counts
represent only this session’s completed final assistant messages, not index
refreshes or subagent replies. Compatibility fields `has_unread_descendant` and
`unread_descendant_count` always return false and zero; clients ignore values
from older servers. Acknowledgement
revisions remain opaque and must come from the displayed latest window.

Session list requests accept `query.order` (`time`, the default, or `project`)
to select which sessions fall inside a page. Project ranking groups folder identities by
their durable discovery anchor, newest first, then session activity. Git metadata
is read only in the recorded working folder; explicit worktrees can share a
repository identity, while non-Git subfolders remain independent projects.
Root summaries include nullable `project_key` and `project_order_ms`; `cwd` remains
the original session working directory. Clients should group by `project_key`,
falling back to `cwd` for older servers. Clients keep Recent display positions
in memory. Cursors belong to the filters and ranking used to select the page.

### History and control

An open window reports `history_source` as `storage` or `native`.
A Codex peer can have `native` history with `connected: false` and no
`cancel_target`. Always check the control response before offering Stop.
`get_session_input_status` describes message delivery. `get_session_control`
reports `available` (readiness), `connected` (a verified live session) and
optional `is_running` (known turn activity). The `read_only` flag distinguishes
viewing grants and unsupported histories from a recoverable failure.
Send can resume an available, unbound history. Both reads are passive.
Runtime configuration belongs to the selected host.

When the host supplies `cancel_target`, echo it as `target` with the same
`session_key` and a new UUID `request_id` in `cancel_session_turn`. A `bound`
target carries the runtime and instance IDs plus the execution ID when
supported. A `managed` worker target carries its instance ID. An outdated
target cannot stop a replacement.

### Question answers

`get_session_question_status` accepts `session_key` and `question_request_id`.
It returns availability, the pending question IDs, size limits and, for a
live RPC callback, a `target` containing `runtime_id`, `instance_id` and
`interaction_id`. Pass that target unchanged to
`submit_session_question_answers` along with both keys, a UUID `request_id`
and an `answers` array. Include every question in a native batch once.
An answer carries `question_id` and an allowed `option_index` or `text`.
A selected option may include text only when the provider allows a note.

The live target is required for submission. A recorded question without a
matching pending callback is read-only. Replacing a runtime or resolving
the callback invalidates a previously issued target. Viewing
grants and session shares cannot submit responses. A delivery result is
`accepted`, `not_sent`, `pending` or `unknown`. Avoid automatic retries after
an uncertain response.
