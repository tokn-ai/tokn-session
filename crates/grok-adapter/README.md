# Grok ACP adapter

Managed, project-scoped Grok Build stdio integration using standard ACP v1.
`GrokAdapter::launch(LaunchOptions)` starts the configured executable with
`--no-auto-update agent --no-leader stdio`. Optional prefix arguments are limited
to one absolute JavaScript launcher file. Native flags and subcommands cannot
override storage, project, transport, authentication or permission policy.
The host must pin `GROK_HOME` to its historical source namespace.

`launch_with_web_policy` can disable native web search and fetch for the whole
process using Grok Build 1.0.96's `--disable-web-search` flag. A requested
policy requires a compatible shell handshake before the adapter can create
or attach to a session. MCP tools follow their own provider configuration.

`create_session(model)` confirms the native ID; an optional model is validated
against the new session's standard `configOptions` and selected through
`session/set_config_option`, confirming the returned complete state.
`resume_session(id)` requires negotiated `session/resume`, retaining the exact ID.
It never falls back to `session/load`: Grok's load can restore tracked code,
whereas resume skips replay and code restoration. Model inspection only reads
resident catalogs; it never creates or resumes sessions to discover choices.

`launch_with_extensions_and_cleanup` can start Grok Build 1.0.96 with one
typed custom subagent package for the process. The adapter renders it outside
the checkout, confirms its exact identity and agent inventory before exposing
each binding, and cleans it up after reaping the native process. Custom
subagents use the qualified name `tokn-session:<name>`. Each create or resume
must specify the exact startup package. A different package requires a fresh
process, which can attach to the same native session.

Ordinary `DeliveryMode::Prompt` sends text and negotiated inline images.
Strict Start, steering, model-on-send and revision fences are unsupported.
The adapter publishes Running before dispatch, orders Stop after the prompt
frame, and confirms admission only from its matching `session/prompt` result.
Streaming updates and permission requests do not prove prompt admission.
The terminal host event is `grok.prompt_result` with `prompt_id` and either
`stop_reason` or `error_kind`. Live updates retain standard ACP content and the
host prompt generation; consumers must project safe display fields.

Explicit `DeliveryMode::Queue` is available for the Grok Build 1.0.96 shell.
It requires a verified active native turn in the bound session. Use Prompt
when the session is idle. A queue receipt confirms the exact submitted prompt ID
when Grok reports it waiting or running. The adapter continues to track the
terminal result until Grok responds or disconnects. Grok's scheduling settings can merge queued
prompts or promote them into the active turn. Queue state exposes a count and
turn status. Prompt text and client attribution stay inside the adapter.
Grok applies Stop to the turn running when it processes the cancellation.
Queued prompts can advance after the stop.

Per-use permissions expose the offered allow-once and deny choices, with bounded
native operation previews. Without an operation preview only denial is offered.
Always-allow and Grok's enable-always-approve option are excluded. The adapter
uses `tokn-grok-protocol::acp` to set `_meta.yoloMode=false` and `autoMode=false`,
which keeps new and resumed sessions in ask mode. Unsupported reverse requests
receive an ACP method error. Structured questions and plan-mode transitions are
not advertised.
Pending responses are retained until native tool/prompt termination; a pipe write
does not assert resolution. Conflicting request envelopes are cancelled without
redirecting an approval. With native queue support, tool events bind each
permission to its prompt generation. Resolving or cancelling one generation
preserves permissions for newer turns. Unknown/partial writes are never retried.

Bounds: 128 resident sessions, 64 pending permissions, 32 outstanding requests,
16 MiB inbound frames, 36 MiB outbound frames, 20-second setup and queue admission
requests, a one-hour ordinary prompt result deadline, and bounded shutdown.
The adapter tracks up to eight outstanding prompts per session and 24 per runtime.
Images are limited to four,
8 MiB each and 24 MiB combined decoded data. Vision is negotiated at runtime;
ACP does not establish per-model image support, so model choices do not invent it.

Provenance: official `xai-org/grok-build` source and the official Grok 1.0.96
binary (`d7d7ffad0170`) informed this implementation. The public stable pointer
still selected 1.0.96 during verification; staged 2.x availability is separate.
The anonymous real-process test verifies initialization and authentication failure
without login, browser launch or inference. Scripted Rust peers cover lifecycle,
models, streaming, permissions, cancellation ordering and failure semantics.

```sh
cargo test -p tokn-grok-adapter
TOKN_GROK_ACP_EXECUTABLE=/path/to/grok cargo test -p tokn-grok-adapter \
  --test adapter real_anonymous_handshake_and_authentication_failure -- --ignored
```
