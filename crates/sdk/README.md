# Tokn Session SDK

Use `tokn-session-sdk` for the Tokn Viewer API. It covers daemon lifecycle,
session discovery and history, managed sessions, native input, and interactions.

The SDK and host must support the same Viewer API protocol. Call
`Client::connect()` to discover a local daemon without starting it.
Call `Client::connect_or_start()` with a CLI executable or a name on the local
PATH for cold startup. If another daemon is already running, the SDK connects
to it only after checking its protocol version. Dropping a client leaves the
daemon and its managed runtimes alive. An explicit `client.shutdown()` stops
that daemon instance and its owned runtimes. It waits for that instance's
registration to retire before returning.

To use an existing authenticated connection to a remote Viewer, call
`Client::connect_remote` with its command sender. Keep that sender bound to
one host. The SDK uses it to verify the protocol before sending session
requests. `Client::from_hosted` accepts a hosted Viewer credential from
`DaemonClient::hosted_client`. Send and input receipt operations use the
same commands on both connections. The host applies its Viewer permissions
to remote requests. Local shutdown and the local event stream use a native
connection.

Interactive clients can call `client.viewer()` for full Viewer API requests
and responses, including retained history windows, list and session leases,
managed draft snapshots, and runtime controls. Import those request and
response types from `tokn_session_sdk::viewer`. Machine-local operations
require a local connection.

Use `runtime_profiles` to read the configuration revision and
`save_runtime_profile` to record a managed executable or an attached endpoint.
`runtime_inventory` shows the live instances and their capabilities.
`start_runtime` uses the chosen profile revision. Pass an observed runtime to
`close_runtime` to stop precisely that instance or detach its connection.

## Browse and reopen sessions

Call `client.projects()` to discover launch folders and `client.list_sessions()`
to browse the daemon's indexed sessions. Keep the same `SessionQuery` while
following `next_cursor`. `pending_providers` identifies providers still being
indexed, and `source_errors` reports indexing failures. Open a returned
`session_key` with `client.session_by_key()`. This works for indexed sessions
created outside the SDK as well.

Use `session.children()` to list direct children. `read_window` opens a
bounded view and releases its lease before returning. Requesting history
does not start an agent.

```rust,no_run
use tokn_session_sdk::{Error, Session, UpdateLevel};

async fn browse(session: &Session) -> Result<(), Error> {
  let newest = session.read_window(UpdateLevel::Steps, None).await?;
  if let Some(cursor) = newest.state().previous_cursor.as_deref() {
    let earlier = session.read_window(UpdateLevel::Steps, Some(cursor)).await?;
    for item in earlier.timeline() {
      println!("{}", item.summary);
    }
  }
  Ok(())
}
```

Pass `next_cursor` to move forward. For details and observations choose
`UpdateLevel::All`. Each view is immutable and can outlive its subscription.

## Follow a conversation

Assistant text streams by default. To wait for completed messages use
`session.follow_with_delivery(UpdateLevel::Steps, MessageDeliveryMode::Completed)`.
This preserves live activity and questions. The mode follows the subscription
across page moves. Use `read_window_with_delivery` for a single page or
`SessionObserver::with_message_delivery` for a reconnecting observer.

A local session can subscribe before reading history. `follow` targets the
latest three turns. A long execution can fill a page on its own. Keep
calling `next` to receive complete revisions and
renew the lease. `load_earlier` and `load_newer` slide the same subscription
across overlapping pages. They return `false` at the corresponding edge.
`jump_to_latest` resumes the rolling live view. Drop previous views as you
go to release their payloads.

```rust,no_run
use tokn_session_sdk::{Error, Session, UpdateLevel};

async fn read(session: &Session) -> Result<(), Error> {
  let mut feed = session.follow(UpdateLevel::Steps).await?;
  let first = feed.view();
  for row in first.timeline() {
    println!("{}", row.summary);
  }
  if first.state().previous_cursor.is_some() {
    feed.load_earlier().await?;
  }
  if let Some(view) = feed.next().await? {
    println!("Updated to revision {}", view.cursor().revision);
  }
  feed.close().await
}
```

Cloned views retain their data. `timeline()` returns display rows.
`semantic()` includes the messages and individual items inside work.
`view.group_members(key)` looks up one group against that same revision.
It returns `None` if the requested group or any of its members is missing.

For a `Steps` feed, call `feed.set_expanded_groups(&keys).await?` with
the activity groups to keep open. Passing `&[]` closes them. The host can
send just the affected rows. Use `feed.load_detail(key)` for a normalized
display body or `feed.inspect(key)` for explicit source inspection, including
native records if the host makes them available. Both are async. An `All`
feed includes every group member, `observations()` and `detail(event_key)`
in the current window.

An invalid predecessor causes the feed to reopen. After transport EOF
reconnect the client and follow again. Explicitly close finished subscriptions.
Abandoned leases expire on the host.

For a shared event loop use `Event::SessionUpdated`, `Event::HistoryChanged`,
`Event::HistoryReset` and `Event::LiveOutputChanged`. The baseline from
`client.viewer().open_session(request)` and later timeline events both carry
`SessionDelta`. Call `SessionView::for_request(None, &request, baseline)` on open and
`SessionView::project(Some(&current), update)` as changes arrive. Maintain one
baseline per subscription. Remote clients can also use `client.viewer()` to
renew or release a subscription.

## Create and reconnect

```rust,no_run
use std::path::Path;
use tokn_session_sdk::{Client, Provider};

# async fn example() -> Result<(), tokn_session_sdk::Error> {
let client = Client::connect_or_start(Path::new("tokn-session")).await?;
let project = client.register_project(Path::new("/path/to/project")).await?;
let launch = client.prepare_session(&project, Provider::OpenCode, "Summarize this project").await?;
let session = client.create_session(&launch).await?;
let snapshot = session.snapshot().await?;

// Retain the prepared launch and any verified key for a later client.
let verified_key = snapshot.as_ref().and_then(|snapshot| snapshot.session_key.as_deref());
let recovered = client.recover_session(&launch, verified_key).await?;
# Ok(())
# }
```

Creation may return while the native session or initial prompt is still
starting. Read `snapshot` for the known native ID, verified session key, and
first-input state. Persist `CreateSession` in private state if the app needs
to retry the exact launch. The prepared launch includes the runtime plan
selected by the daemon. Use `launch_options` and `prepare_session_using` to
select an explicit profile and choose your own request UUID. If native dispatch
may have started, recover by its original UUID first.
`recover_session` checks the complete prepared launch against the retained
receipt without resending it. Pass a previously verified session key when
one is available.

For a session with a verified creation receipt, `session.attach()` and a
follow-up sent while disconnected use the runtime profile recorded at
creation. A fresh connection resolves the current revision of that saved
profile. If it was removed or is incompatible with the session, attachment
and input report the problem. Sessions created with automatic executable
discovery keep using discovery for the same provider and folder, including
after an executable upgrade. Indexed sessions without a creation receipt
use the host's usual runtime selection.

On Unix, a Codex profile with `RuntimeMode::Attached` can create or resume
a thread on the same app-server as the stock CLI. Set `endpoint` to
`unix://` followed by the absolute socket path. The daemon needs local access
to the thread's history. Reconnecting to that server can change the Tokn
`instance_id` while the native thread and active turn stay the same. See
[sharing a live Codex thread](../../docs/codex-ownership.md).

If the daemon still owns a connected binding after an event gap,
`session.attach()` can refresh that session's native state and pending
interactions in place. The returned `instance_id` identifies the verified
runtime. Other sessions on a shared runtime retain their own recovery
requirements. Controls that depend on the shared runtime's state, such as
Grok queueing, still wait for the required sibling baselines.

If coordinator event overflow suspends a managed Codex or verified ZCode
0.18.0 attachment, call `session.attach()` using the original session key.
Recovery verifies the same resident session and runtime instance. For ZCode,
it also verifies the recorded native generation and keeps the effective MCP
catalog. Saved MCP changes remain available for explicit application or
a later cold attach. A restored Codex binding can handle its original
pending app-tool calls. Shared runtime controls wait for the remaining
suspended bindings.

Call `client.creation_models(&launch)` to present the available first-prompt
models for the prepared project and runtime. Pass the catalog and the selected
choice to `launch.with_model(&catalog, choice)` before saving and submitting
the launch. The daemon rechecks the catalog during admission. If a catalog
has no choices, `reason()` explains the provider's fallback when available.
Call `with_runtime_default_model` to clear a draft's explicit selection.

After launch, call `session.model_status()` to read the runtime's current
model and `session.models()` to read its available models and capabilities.
Both reads use an existing runtime connection without starting an agent or
resuming a session. An unbound RPC session returns unavailable status and
an empty catalog. OpenCode reports its current model and model catalog.
Ordinary follow-up prompts use the session's selected model.

Use `client.events()` to follow managed snapshots and runtime changes. If
native history arrives after admission, the daemon publishes a new
`Event::ManagedSessionChanged` with the verified key, including for pending
receipts recovered after a daemon restart. Subscribe before reading the retained
receipt after reconnecting so you can observe future updates and recover a key
that was already published. `Event::SessionNotification` carries the
opaque session key and latest indexed message preview. Use
`Session::control_status` for the current runtime, cancellation target
and bounded live output. The read window exposes `view.state().history_source`
as `HistorySource::Storage` or `Native`. A passive Codex peer can report
`Native` while `control_status().await?.connected` is false. Reading opens no agent.

The [pet client](../../apps/pet/client/src/observe.rs) shows how a local
observer can subscribe before reading the active catalog. Session notifications
carry an opaque key, update time and removal flag. Use `Session::context`
on the local connection for admitted identity and project metadata. Treat
`HistoryChanged` and `HistoryReset` as invalidations and read the committed
window again. Use `Session::follow` for revision delivery on one session.
Other clients can change a conversation while the feed remains open. `Session::input_status` reports live input
availability. `Session::send` accepts a `Message` with a caller-generated
UUID and optional provider delivery mode. `Session::input_receipt` reads the
exact message admission using the original message, including that UUID.
To avoid saving the prompt, prepare `session.prepare_input_receipt(&message)`
before sending. Persist the returned handle privately and call
`session.lookup_input_receipt(&handle)` after reconnecting. The SHA-256
fingerprint identifies the exact input, including attachment order, model
intent, and delivery mode. A known or guessed message can be checked against
the fingerprint, so the handle still needs private storage.

For automatic recovery on a local daemon, use
`SessionObserver::for_creation(request_id, level)` or, with a known native key,
`SessionObserver::for_session(session_key, level)`. Choose the same `UpdateLevel`
you would use for `follow`. The observer tracks the live edge.

- Each `Ready(client)` follows a fresh subscription. Read the creation receipt
  and pending interactions through that client. Once you verify a native key
  from the receipt, call `pin_session` to follow it on the same stream.
- `Window(view)` supplies the first bounded `SessionView` after pinning or
  reconnecting and each subsequent revision. The observer applies deltas,
  renews the lease and recovers gaps using the same reader as `SessionFeed`.
- `Changed` carries an activity or control notification. `Refresh` asks for
  another control-state read in case a notification was missed. Neither
  requires reloading the timeline.
- `Stale` marks a disconnect. Keep the previous view visible until a new
  `Window` arrives. The observer rediscovers the daemon with bounded backoff,
  without starting a process or replaying input. Call `refresh_failed` if a
  separate control read detects a disconnect first.

Call `observer.close().await?` to release the window when finished.

The regular Viewer uses the same operations for Send and for checking delivery
after an interrupted request. The daemon saves a private reservation before
sending a follow-up and can recover admission status from the same journal
after restart. It returns a
retained result for an exact retry and rejects reuse of the UUID with altered
input or a different session. An interruption before admission was confirmed
leaves the exact request protected from replay, with status `Unknown`.
Unknown also covers inputs without matching saved evidence, such as requests
from before durable receipts were introduced. Inspect the conversation before
issuing new input after an ambiguous outcome.

An accepted receipt confirms admission. The session state reports turn
completion. The journal retains the request identity, fingerprint and
delivery status. Model result details are available from the live receipt
cache. Durable receipts remain available across restarts as long as the
daemon's private journal is retained.

To interrupt the observed turn, keep the status that enabled the action.
When `status.cancel_target.is_some()`, call
`session.cancel_turn(request_id, &status).await`. A replacement runtime
invalidates the target. Codex also checks the exact active turn.
`stop` uses the managed session identity and can cancel a pending creation.

## Image attachments

Use a separate upload UUID for each image. For the first prompt, stage the
bytes with `client.project_image_upload(&project, upload_id)?` and pass the
returned image to `launch.with_images(&images)?`. For a follow-up prompt,
stage with `session.image_upload(upload_id).await?` and use
`session.attach_images(message, &images).await?` before sending. In either case,
call `upload.stage(&bytes, "image/png", Some("diagram.png")).await?` to stage
the actual encoded raster. The daemon validates the bytes and destination.

Retry an interrupted upload on the same daemon using the same destination,
UUID, bytes, MIME type, and name. Preserve the resulting prepared launch or
message and its original request ID to inspect the prompt receipt after an
interruption. Unused uploads expire or can be discarded with `upload.release()`.

## Grok follow-ups

On Grok Build 1.0.96, `session.input_status()` lists `Queue` for a supported
attached session. Submit the follow-up while Grok is running a turn.

```rust,ignore
let follow_up = Message::new(Uuid::new_v4(), "Check the failing test next.")
  .with_delivery(DeliveryMode::Queue);
let receipt = session.send(&follow_up).await?;
```

An accepted receipt confirms that exact input. It can arrive before the
previous prompt finishes. Use `session.control_status()` to monitor execution
and `session.pending_interactions()` to read any approvals the follow-up needs.

Queue uses Grok's native follow-up settings. Grok can combine consecutive
queued inputs or apply them as guidance during active work. To start an idle
session, send an ordinary prompt. Stop applies to the turn running when Grok
handles the command.

## Human interactions

Call `Session::pending_interactions` and present each `PendingRequest` to the
operator. `Event::InteractionsChanged` signals when to refresh native requests
for its session key. When the event has no key, refresh all observed sessions.
Use `Session::begin_send` when the same task needs to present an interaction
while the provider processes the message. A new send returns a pending receipt
once the daemon records it. The daemon continues delivery while the caller
handles questions or permissions and later reads the outcome with
`input_receipt` or `lookup_input_receipt`. Grok can wait for a question or approval before
returning a native result, so a task awaiting `Session::send` needs a separate
task to handle its pending interactions.

Managed dialogs update through `Event::ManagedSessionChanged`.
`PendingRequest::Native` exposes questions with option labels and
allowed permission decisions. `PendingRequest::ManagedDialog` carries the
provider's dialog kind and available controls. Call `Session::respond` with an
explicit `InteractionResponse`, the interaction selected by the operator, and
a new request UUID. Keep the UUID, observed interaction, and exact answer.
Use `Session::interaction_receipt` to check admission of that native reply
without dispatching an answer. An unknown result means the daemon has no
retained evidence for that exact reply. The original session, runtime instance,
and interaction identity constrain any explicit retry. For a managed dialog,
inspect the latest snapshot before replying again.

Ordinary Codex app-server questions and approvals appear through
`pending_interactions` when the session is bound. Present the offered decisions
with the command details. `humanCommand` checkpoints use the focused native
Desktop reviewer.

Verified managed ZCode 0.18.0 sessions expose live forms from their
session-isolated stdio MCP servers through the same list and
`Event::InteractionsChanged`. A tool approval and its subsequent form are
separate requests. Handle the approval when offered. Use `pending.mcp_form()` to
present the form and build a response from the operator's explicit choices.
`McpFormResponse::Accept` maps field names to typed `McpFormValue` values.
Omit unanswered optional fields. Use `Decline` or `Cancel` for those distinct
operator actions.

```rust,ignore
if let Some(form) = pending.mcp_form() {
    let response = InteractionResponse::McpForm {
        response: present_mcp_form(form).await?,
    };
    let request_id = Uuid::new_v4();
    let receipt = session.respond(&pending, request_id, response.clone()).await?;
    // Keep the observation, UUID and exact response for interaction_receipt.
}
```

The daemon verifies the selected live callback before forwarding the response.
Use the receipt to inspect the native write and refresh pending interactions
after event loss. Treat form messages, fields, and answers as private.

Grok Build 1.0.96 surfaces ordinary blocking questions from the bound root
session. Send `InteractionResponse::Answers` with one `QuestionAnswer` per
question. Use the offered option labels and preserve multiple selections when
the question allows them. The `custom` field carries a free-text answer or a
note accompanying selected options. Use `InteractionResponse::Reject` to
decline the question batch.

Providers that surface a question in history expose its normalized request ID.
Read `let status = session.recorded_question(id).await?;`. If the question is
available, use `session.answer_recorded_question(id, &status, request_id, answers).await`.
The status identifies the native callback for this observation. A replacement
connection requires a fresh status. Keep prompts, credentials, question
replies and serialized handles in private application state.

### Requests from direct children

Call `session.pending_child_interactions()` on the bound parent and use
`pending.child_session_id()` to identify the child in the operator's view.
Pass the observed request to the same parent's `respond` and
`interaction_receipt` methods. The daemon verifies the native child, parent,
callback, and runtime instance before dispatch. These calls use the existing
runtime connection. An `InteractionsChanged` event for the parent is a signal
to refresh its own and its children's pending requests.

OpenCode Current V2 exposes native child questions and permissions. Codex
app-server 0.163.0-alpha.11 exposes ordinary child command approvals. Its
blocking question tool is root-only. When Codex offers `Cancel`, present it
as declining the command and interrupting the child's turn. `Deny` declines
the command and lets the turn continue when Codex offers that decision.

Grok Build 1.0.96 exposes permissions from verified direct children. Grok
addresses these ACP callbacks through the parent session. Tokn checks the
requester's child session, current native attempt, and live parent roster
before presenting or answering the request.

## Session extensions

### Discover MCP controls

Call `session.mcp_capabilities()` to discover saved settings, the live server
catalog, named server status, live replacement, and applying saved settings
in place. The result
distinguishes `Available`, `Unsupported`, `NeedsAttachment`, and
`NeedsRecovery`. Any available live operation is tied to the returned
runtime and instance. Refresh after attachment or a runtime change.

This lookup sends no provider commands and can run on a verified historical
session before attachment. Availability describes protocol and daemon support.
Each operation still checks its current inputs and native readiness when you
call it. Runtime and profile MCP settings have their own APIs.

### ZCode tool visibility

On a verified ZCode CLI 0.18.0 launch, call
`launch.with_initial_hidden_tools(["WebFetch", "WebSearch"])?` to hide those
exact tools from the first parent prompt. The daemon uses native Queue
admission, which starts the input when the session is idle. Agent children
use their own tool configuration. Save the prepared launch for exact recovery
of the first prompt and its hidden tool names.

After attaching to ZCode CLI 0.18.0, inspect
`session.input_status().await?.per_input_tool_visibility`. Supply exact
model-visible names on a message with explicit `Queue` delivery.

```rust,no_run
# use tokn_session_sdk::{DeliveryMode, Error, Message, Session, Uuid};
# async fn example(session: &Session) -> Result<(), Error> {
let message = Message::new(Uuid::new_v4(), "Summarize the conversation so far")
  .with_delivery(DeliveryMode::Queue)
  .with_hidden_tools(["Read"])?;
session.send(&message).await?;
# Ok(()) }
```

ZCode starts the input when idle or queues it for its own turn. The policy
filters the tools advertised to the model for that turn. ZCode continues to
apply its native execution permissions. A plain follow-up uses the runtime
configuration again. The receipt fingerprint binds the exact hidden tool names.

The daemon verifies the exact ZCode launcher before advertising version-gated
tool controls. After a version probe times out, the daemon can retry once
when it confirms the first process has exited and the app-server has
verified its workspace and storage. Ordinary attachment and input remain
available if the daemon cannot confirm the version.

### ZCode MCP configuration

For ZCode CLI 0.18.0, call `with_initial_mcp_servers` on a prepared
session to supply the complete replacement for its native file-backed MCP
servers. Use `McpServer::stdio` with an absolute executable path. The explicit
list enables MCP for the session. Plugin and host servers follow ZCode's own
precedence. A launch with an empty list inherits the native settings.

```rust,no_run
# use tokn_session_sdk::{Client, CreateSession, Error, McpServer};
# async fn example(client: &Client, draft: CreateSession) -> Result<(), Error> {
let launch = draft.with_initial_mcp_servers(vec![
  McpServer::stdio("reference", "/path/to/reference-server"),
])?;
let session = client.create_session(&launch).await?;
# Ok(()) }
```

Once the daemon-managed session publishes its verified key,
`session.mcp_configuration()` reads the saved revision and server count. Pass the result to
`session.set_mcp_configuration(&observed, servers)` to change the next cold
attachment. An empty list restores inheritance at that attachment. Use
`session.compare_mcp_configuration(&servers)` to confirm the exact saved
list after an interrupted update. The saved snapshot describes configuration.
To apply a saved revision now, prepare the operation on an already bound,
idle session and retain the returned handle before submitting it.

```rust,no_run
# use tokn_session_sdk::{Error, Session, SessionMcpApplyReceipt, Uuid};
# async fn example(session: &Session) -> Result<SessionMcpApplyReceipt, Error> {
let saved = session.mcp_configuration().await?;
let prepared = session.prepare_mcp_configuration_apply(&saved, Uuid::new_v4()).await?;
session.apply_mcp_configuration(&prepared).await
# }
```

`Applied` confirms the next generation of the same native session in the
same app-server process. Sibling sessions keep their existing configuration.
The operation sends no model input. ZCode connects to the configured MCP
servers and discovers tools on its native schedule. Active work, queued
input, pending interactions, or a changed generation or saved revision can
prevent the operation.

After a client disconnect, use
`session.mcp_configuration_apply_receipt(&prepared)` to read the exact
retained result. An exact retry on the same daemon returns that result while
the receipt is retained. If the daemon cannot confirm the native transition,
the result is `Unknown`. An unconfirmed transition can require retiring the
affected runtime and attaching again to load the saved settings.

Applying a saved revision and cold activation with a saved replacement use
ZCode's native resume response, which includes a legacy session snapshot.
The daemon limits that response to 16 MiB. A larger response can disconnect
the shared app-server. Standalone ZCode CLI edits that launch their own
connection use the agent's native configuration.

### Codex MCP status

After an explicit `session.attach()`, pass the returned `SessionAttachment` to
`session.codex_mcp_server_status(&attachment, server_name)`. The daemon reads one
named server on that exact Codex instance and thread. `NotReported` means Codex
returned no matching server. `Unknown` means Codex returned the server without
a recognized runtime state. Readiness describes the native connection. Tool
availability also depends on the session's tool policy.

This read sends no model input and performs no thread startup or resume. Codex
can apply an already-pending MCP configuration refresh during the lookup.
Retired bindings return `StaleTarget`. App-server versions without named status
support return `Unsupported`.

### Codex web search

Save a managed Codex profile with
`client.save_codex_runtime_profile(revision, profile, codex::CodexWebSearchPolicy::Disabled)`.
Select that profile when preparing a session. Codex applies the saved policy
when Tokn starts or cold-resumes a thread. The stock `web_search` tool is
omitted from the model's tools and configured MCP servers keep their settings.

Use `client.set_codex_web_search_policy(revision, profile_id, policy)` to update
an existing profile. `Inherit` uses Codex's native configuration. An existing
runtime holds its launch-time policy. The next runtime uses the current saved
revision, including when it resumes the original native session after a daemon
restart. Check `runtime_profiles()` and the profile's `codex_web_search_policy`
after an interrupted save. Tokn keeps the override in its own profile store and
passes it through the private app-server connection.

### Codex image-viewing tool

Call `client.set_codex_view_image_policy(revision, profile_id, policy)`
on a managed profile with Codex app-server 0.163.0-alpha.11 or later.
`codex::CodexViewImagePolicy::Disabled`
removes the stock `view_image` tool from the model's catalog when the
thread starts or cold-resumes. The daemon checks the effective feature on the
loaded thread before admitting SDK input. A conflicting required setting
prevents dispatch.

Use `set_codex_mcp_servers` on the same profile to register your own
image tool under its assigned MCP name. The stock-tool policy composes with
existing web search, MCP server, and child role settings. `Inherit`
uses Codex's native configuration on the next activation. Running instances
keep their launch profile. After an interrupted save, check the revision and
`codex_view_image_policy` through `runtime_profiles()`.

### Codex app-owned tools

Add a namespaced function with
`CreateSession::with_codex_dynamic_tools(Vec<codex::CodexDynamicTool>)`
before creating a managed thread on Codex app-server 0.163.0-alpha.11 or
later. Supply its namespace, function name, description, and object input
schema. The daemon saves the declarations for the exact thread and reuses
them on a cold attach. Changing the declaration requires a new thread.
Save the prepared launch privately to recover the exact creation request.

Subscribe with `client.events()` before submitting a launch or reading an
attached session's pending calls. `Event::AppToolCallsChanged` tells you when
to refresh `Session::pending_app_tool_calls` for its session key. A hint with
a null key asks you to refresh every app-tool session you observe. The first
call can arrive before the daemon publishes the key. Read the initial roster
when `ManagedSessionChanged` publishes the key for your launch.

```rust,no_run
# async fn example(draft: tokn_session_sdk::CreateSession, client: &tokn_session_sdk::Client)
#     -> Result<(), tokn_session_sdk::Error> {
use tokn_session_sdk::{AppToolResult, Event, Uuid, codex::CodexDynamicTool};

let launch = draft.with_codex_dynamic_tools(vec![CodexDynamicTool {
  namespace: "example".into(),
  name: "lookup".into(),
  description: "Look up an example status.".into(),
  input_schema: serde_json::json!({
    "type": "object",
    "properties": {"key": {"type": "string"}},
    "required": ["key"],
  }),
}])?;
let mut events = client.events().await?;
let session = client.create_session(&launch).await?;

let mut key = None;
while let Some(event) = events.next().await? {
  match event {
    Event::ManagedSessionChanged(snapshot) if snapshot.request_id == launch.request_id && key.is_none() => {
      key = snapshot.session_key;
    }
    Event::AppToolCallsChanged { session_key } if session_key.is_none() || session_key == key => {}
    _ => continue,
  }
  if key.is_none() {
    continue;
  }
  for observed in session.pending_app_tool_calls().await? {
    let call = observed.call();
    if call.namespace == "example" && call.name == "lookup" {
      let valid_key = call.arguments["key"].as_str() == Some("status");
      let result = AppToolResult {
        success: valid_key,
        text: if valid_key { "Example status is ready." } else { "Unknown example key." }.into(),
      };
      session.respond_to_app_tool_call(&observed, Uuid::new_v4(), result).await?;
    }
  }
}
# Ok(())
# }
```

After reconnecting, subscribe again and read a fresh roster for each observed
session. Refresh after runtime lifecycle changes as well. When a roster
reports that the connection needs recovery after event loss, call
`session.attach()` and read the roster again. A different returned instance
ID retires previously observed callbacks.

After an interrupted reply, reconnect to the same daemon and use
`session.app_tool_receipt(&observed, request_id, &result)` with the original
observation, request ID, and result. `Sent` means the result was written to
the native connection. A new runtime instance can expose fresh calls for the
same thread. Observations and receipts from the old instance stay retired.
Treat saved observations as private because they contain call arguments.

### Managed Codex MCP servers

Call `client.set_codex_mcp_servers(revision, profile_id, servers)` to save the
ordered list for a managed profile on Codex app-server 0.163.0-alpha.11 or
later. Supply `codex::CodexMcpServer`
definitions using `Stdio` or `StreamableHttp`. Pass an empty list to clear the
Tokn-managed registrations. A new runtime applies the saved list on thread
creation and cold resume. An existing runtime keeps its launch-time list.

Save secret values in the profile's private environment. Streamable HTTP
`env_http_headers` maps header names to those environment keys. Stdio
`env_vars` selects keys to pass to the subprocess. The native configuration
contains references to environment keys. Profile reads report app aliases and
daemon-assigned `native_name` values while keeping transport settings private.
Use the returned native name with `session.codex_mcp_server_status()`.

Tokn assigns separate native names and checks the exact project's effective
Codex configuration for collisions before opening the thread. A changed
connection or referenced credential rotates its native name. Native config
edits can race the separate collision check and thread request. After a lost
save response, call `client.compare_codex_mcp_servers(profile_id, &servers)`
to compare the ordered definitions at the returned revision.

### Managed Codex child roles

Call `client.set_codex_subagents(revision, profile_id, subagents)` with
`codex::CodexSubagent` definitions to add custom child roles or override
a stock role such as `explorer` under its native name. Supply a name,
description, and developer instructions for each role. Descriptions and
instructions can reach the model. Existing native configuration precedence
continues to apply, including machine-managed settings.

Managed roles are available on Unix hosts with Codex app-server
0.163.0-alpha.11 or later. Tokn writes each runtime's definitions to private
TOML files and supplies them on thread creation and cold resume. A running
instance retains its launch-time definitions. Saving an empty list clears the
overrides for the next instance, and the native configuration stays available.
Cold resume uses the current saved profile. A child recorded under a removed
custom role can require that role again when Codex recovers it.

Profile reads expose only the role names. After a lost save response, use
`client.compare_codex_subagents(profile_id, &subagents)` to check the full
ordered definitions at the returned revision without starting Codex.

### Discover subagent controls

Call `session.subagent_capabilities()` to check saved session settings, active
child inspection, cancellation, and child interactions independently. Each
control reports `Available`, `Unsupported`, `NeedsAttachment`, or
`NeedsRecovery`. An eligible detached session reports `NeedsAttachment`
until the provider connects and confirms support. `NeedsRecovery` indicates
an unresolved history or binding. The lookup uses published history and the
daemon's current binding and sends no provider requests.

Available live controls refer to the returned runtime and instance. Refresh
the capabilities after attachment or a runtime change. To cancel a child,
use a current `session.subagents()` observation to prepare its cancellation.

### Live child inspection

Use `session.subagents()` and `observed.active()` to inspect running children
of an already bound Codex, OpenCode, Grok, or managed ZCode session. Codex
app-server 0.163.0-alpha.11 or later supplies each loaded child's native ID and role. This includes
ephemeral children. The `codex` field also reports its nickname, ephemeral
state, and native waiting flags. OpenCode Current V2 reads executing sessions
from the current process and checks each child's native parent and location.
Managed ZCode 0.18.0 observes the live parent and the child's exact execution,
including a child resumed by the parent. The roster read leaves native sessions
in their current state.
Question and permission replies remain scoped to their exact session binding.
An oversized or interrupted native scan returns an error, and a later read
can observe a fresh roster.

When `observed.can_cancel()` is true, pass that observation and the selected
entry's `id` to `session.cancel_subagent()`. Grok's native cancellation verifies
the runtime instance, parent, and child before applying the request.
OpenCode interrupts the execution current in that child session when the native
request arrives. It acknowledges dispatch before cleanup, and independent
background jobs can keep running. ZCode stops the execution captured in the
observation. A ZCode child may appear before its execution is available to the
SDK. Refresh that roster before preparing its cancellation. If the child resumes
with a new execution, prepare a cancellation from the fresh observation with a
fresh request UUID.

For recovery, create `observed.cancellation(&child.id, request_id)` and retain
that handle privately before calling `session.submit_subagent_cancellation`.
After reconnecting to the same daemon, reopen the parent using the handle's
`parent_session_key()` and call `session.subagent_cancellation_receipt(&handle)`.
This read works after the original runtime retires. `Acknowledged` records
the native reply. A daemon restart or receipt eviction can yield `Unknown`.

### Grok MCP configuration

For a new Grok session, prepare the launch with `Provider::Grok` and call
`launch.with_initial_mcp_servers(servers)?` before `client.create_session(&launch)`.
Tokn applies these servers before dispatching the first prompt. Store the prepared
launch privately because it can contain credentials in command arguments,
environment variables, URLs, or headers. After an ambiguous outcome, recover
the original launch by its request ID before attempting any retry. A retry
must use the same server configuration.

Use a unique name for each initial server. A Grok catalog entry for a
same-name workspace or global server can mask the session endpoint. If the
ready entry reports a different endpoint, Tokn leaves the prompt unsent and
reports the conflicting name.

The daemon stores the initial set in its private configuration for that native
session. After a restart, use `session.attach()` to open the same RPC session and
restore its initial tools without sending a message. This lets you inspect and
replace its tools before the next prompt. The creation receipt carries a
fingerprint of the settings.

Use `session.mcp_servers()` to inspect an already bound runtime. Its
catalog describes server readiness and exposed tools. Pass the observed
catalog to `session.replace_mcp_servers` with a fresh request UUID and the
full desired session override. Supplying an empty list clears the override.
The runtime instance check prevents applying a mutation to a replacement
process. Replacements apply to the current instance. Native and administrator
configuration can add or take precedence over those entries. Provider
policies determine which registered tools a session can use.

To recover a live replacement after a lost response, retain the observed
`McpServers`, request UUID, and exact server list. After reconnecting to the
same daemon, call
`session.mcp_replacement_receipt(&observed, request_id, &servers)`.
`Acknowledged` records Grok's reply for that operation. `Pending` means the
daemon is still waiting, `Uncertain` means it could not confirm the native
outcome, and `Failed` means it recorded a failure. `Unknown` means there is no
retained receipt. The read is scoped to the original runtime instance. Use
`session.mcp_servers()` separately to inspect the current live catalog.

Use `session.mcp_configuration()` to read the saved Grok configuration revision
and server count. Call `session.set_mcp_configuration(&observed, servers)` to
save the next attachment's full override. An empty list durably clears the
session override. An equal current value can be retried safely. This change
takes effect when a new runtime attaches and leaves the active provider and
model untouched.

After an interrupted save, call `session.compare_mcp_configuration(&servers)`
with the exact candidate list. The daemon compares server order and every
transport field, including private values, and returns only the verified
session key, the saved revision, and `matches_current`. An empty candidate
matches a saved clear. A session with no saved override returns a mismatch.
The comparison reads the saved state without changing the configuration,
refreshing session history, or attaching a runtime. The reported revision
identifies the state observed by the comparison.

### Grok web tools

For a managed Grok Build 1.0.96 runtime, pass
`grok::GrokWebPolicy::DisableSearchAndFetch` to `client.save_grok_runtime_profile`
to save the profile and disable Grok's built-in web search and fetch together.
Prepare the session using that profile and supply your replacement MCP server
with `launch.with_initial_mcp_servers(servers)?`. The replacement uses its own
native MCP name and follows Grok's ordinary tool permission flow.

Use `client.set_grok_web_policy(revision, profile_id, policy)` to update an
existing profile. `GrokWebPolicy::Inherit` restores Grok's own configuration for
the next process. A running instance keeps the policy it started with. Close
that exact instance and reattach the session to apply the new revision. After
an interrupted write, `runtime_profiles()` reports each saved profile's
`grok_web_policy` and the catalog revision.

### ZCode subagent profiles

On managed local ZCode CLI 0.18.0, `zcode::ZCodeSubagentConfiguration`
selects which subagent profiles a session can use.

- `Inherit` uses ZCode's native settings, including its installed profiles.
- `Managed { profiles, stock_models }` supplies named profiles and model
  overrides for stock `Explore` and `general-purpose`. A profile with an exact
  stock name supplies its own instructions, model, and tools. ZCode resolves
  installed plugin profiles using its native rules.
- `BuiltInOnly` selects the stock ZCode profiles and their default models.

Pass the configuration to `launch.with_initial_zcode_subagent_configuration`
to have it ready before the first prompt. Keep the serialized launch private
for exact recovery. To update an existing session, call
`session.zcode_subagent_configuration()` for the saved revision and
`session.set_zcode_subagent_configuration(&observed, &configuration)` to
replace the settings. Refresh the saved revision after a conflict.
`session.compare_zcode_subagent_configuration` compares
the full saved value after an interrupted write. Regular reads return the
mode, profile names, revision, and attachment status.

An attachment already using host settings receives a managed or built-in
update on its next native configuration read. `delivered_revision` records
the last settings response the daemon sent to ZCode. ZCode fixes the
definitions for each parent turn when it reads that response. If an interrupted
save leaves the attachment's `active_revision` behind the saved revision,
read the latest saved status and repeat the save with that revision and the
same settings. When `active_revision` matches the saved revision, the next
native configuration read delivers those settings. Switching into or out of
`Inherit` on an active session reports `RequiresColdActivation`. The saved
mode takes effect at the next cold attachment of the same session.

### Grok subagents

On Grok Build 1.0.96, use `grok::GrokSubagent::new` and
`launch.with_initial_grok_subagents(agents)?` to register custom definitions
before the first prompt. The daemon starts Grok with a private Markdown-only
package so both discovery and native spawning can resolve `tokn-session:<name>`.
Sessions with identical definitions can share an instance of the same profile
revision. Different packages and ordinary sessions use separate instances. A
prepared launch includes the complete definitions in its receipt fingerprint.
Keep the serialized launch private for exact recovery.

Use `session.grok_subagent_configuration()` to read the saved revision and
qualified names. Call `session.set_grok_subagent_configuration(&observed, agents)`
to replace the complete list for the next attachment. An empty list clears
it. After an interrupted write, `session.compare_grok_subagent_configuration`
checks the exact desired definitions without returning prompt contents. A
running attachment retains the configuration it loaded. Close its exact
runtime and call `session.attach()` to apply the saved change to the same
native ID. Check `runtime_inventory()` for other sessions sharing the runtime
before closing it.

### Grok project overrides

Use `GrokSubagent::override_builtin` to prepare `general-purpose`, `explore`, or
`plan` under its native name. Explore and Plan retain their base tools and plan
permission mode. A definition can also configure prompt mode, tool selectors,
and MCP inheritance. Use `render()` to review the exact Markdown and relative
path. `GrokSubagent::new` with the built-in name can provide a custom toolset.

On macOS and Linux, call `client.grok_project_subagent_configuration(&project, builtin)`
to inspect a registered project's destination. Use the observed configuration
and a fresh request UUID with `client.set_grok_project_subagent_configuration`
to install or update the override. The first install creates a relative link
under `.grok/agents/` when the destination is free. If a checkout editor later
replaces or removes that link, the daemon reports a conflict and preserves the
checkout edit.

Use `client.clear_grok_project_subagent_configuration(&observed, request_id)` to
deactivate the override. The owned link stays in place for later reactivation.
Grok can fall back to the existing `.claude` definition or stock built-in.
Grok Build 1.0.96 reads the new version on subsequent child launches, including
children of an already running parent. Its normal project lookup and trust
rules still apply.

Updates publish a new generation in an ignored directory under `.grok/` and
preserve prior generations. Keep the request and its observed revision to
retry an interrupted write. `client.compare_grok_project_subagent_configuration`
checks the active version against the proposed artifact or a clear operation.
Review the relative marker when staging checkout changes. The override applies
to Grok sessions that discover the registered folder's project definitions.

### OpenCode tools and subagents

`opencode::Extensions` configures a managed OpenCode profile before launch.
Supply MCP servers to add tools or override a named server, and supply named
subagent definitions to add or override a subagent. To use an application
fetch tool, set `deny_native_web_fetch` and supply the replacement server.
The model sees the MCP tool under its own name. An agent-specific permission
may still advertise stock `webfetch`. OpenCode applies the execution denial
according to its policy precedence, including administrator policy.

Save the managed profile, then call
`client.set_opencode_extensions(profiles.revision, &profile.profile_id, &extensions)`
with the observed profiles snapshot. The daemon saves the entire extension set
as a separate layer over the profile's existing inline JSON or JSONC. It keeps
the original document and unrelated environment values private. Same-name
MCP entries take effect while the overlay is installed. A same-name subagent
keeps its saved model, visibility, and permission rules. If both legacy
`agent` and `mode` define that name, use an explicit `agents` entry to
resolve which definition should apply. Pass `Extensions::default()` to
restore the profile's original inline setting and remove overlay-only entries.

The returned snapshot has the new revision. A connected process continues with
the settings it started with. Use `runtime_inventory` and `close_runtime` to
close the exact instance when you are ready, then start the updated profile.

If the result of an update is uncertain, call
`client.compare_opencode_extensions(&profile.profile_id, &extensions)`. The
daemon compares the complete overlay and returns the observed revision and
`matches_current` without returning saved configuration values. This describes
the saved state at the time of the read. An in-flight write can change it.

`extensions.apply_to(&mut profile)` and `to_inline_config()` build caller-owned
inline configuration. Inline entries written through those methods belong to
the underlying profile and will be visible again after clearing the overlay.

For OpenCode 2.3.2, pass a `ToolPolicy` to save an exact native MCP permission
with the server that supplies the tool. This example asks for approval on
`documents_fetch_document`, supplied by a server named `documents` in
`extensions.mcp_servers`.

```rust,ignore
use tokn_session_sdk::opencode::{PermissionEffect, ToolPolicy};

let policy = ToolPolicy {
  deny_native_web_search: true,
  ..ToolPolicy::default()
}
.with_mcp_permission("documents", "fetch_document", PermissionEffect::Ask);
let saved = client
  .set_opencode_extensions_with_tool_policy(profiles.revision, &profile.profile_id, &extensions, &policy)
  .await?;
```

Use OpenCode's normalized tool name after the server prefix. The rule matches
that exact OpenCode action, so choose unique names across the effective tool
catalog. OpenCode still applies its native policy precedence and any saved
approvals. Handle a pending `Ask` through `Session::pending_interactions` and
`Session::respond`. A rule for one action grants no permission to other
actions on the same server. `deny_native_web_search` disables stock search,
including explicit provider selection. Use `Extensions::deny_native_web_fetch`
to disable stock fetch as well.

Use `compare_opencode_extensions_with_tool_policy` to check the exact saved
overlay and policy after an interrupted write. `set_opencode_extensions`
replaces the complete overlay with an empty tool policy. For caller-owned
profiles, `apply_to_with_tool_policy` and `to_inline_config_with_tool_policy`
render the same rules into the base configuration.

Once an OpenCode runtime starts, call `client.opencode_mcp_servers(&runtime)`
to check its MCP server names and connection states before creating a session.
This reports the native state for that runtime's directory. A server can move
from `Starting` to `Ready` or report `NeedsAuthentication` or `Unavailable`.
The response carries the exact runtime and instance IDs. If the instance
closes or is replaced, refresh `runtime_inventory` before checking again.
The daemon shares server names and states and keeps provider diagnostics and
endpoint configuration private. `Ready` describes the MCP connection.
OpenCode evaluates each tool's availability and permissions in its session.

To restrict one new OpenCode session on a shared runtime, use
`launch.with_opencode_tool_denials(["documents_fetch_document", "webfetch"])?`
before `client.create_session(&launch)`. Use exact native action names as
OpenCode presents them. OpenCode stores the rules with that session and passes
them to new child sessions. Other sessions can continue using the same MCP
connections under their own rules. Persist the prepared launch to recover
the exact request after an interruption.

Tokn records a fingerprint of the rules before native creation and verifies
them before the first prompt, reattachment, and later input. A missing or
changed rule set stops those operations. OpenCode exposes permission changes
and input as separate native operations, so another native client can race
the check. The rules cover OpenCode's named session actions and follow the
provider's own tool execution paths.
