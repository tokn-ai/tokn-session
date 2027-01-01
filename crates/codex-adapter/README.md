# tokn-codex-adapter

The `executable` module resolves the Codex launcher for both CLI and viewer
hosts. It checks an explicit override, the process PATH, and standard ChatGPT
install locations on macOS. Disable default features to use discovery alone.

Rust adapter for Codex's public `app-server` RPC. It uses wire types from
`tokn_codex_protocol::rpc` and the provider-independent
`tokn-interaction-core` contract. The viewer uses this adapter for Codex input.

On Unix, `CodexAdapter::connect_cli_daemon` runs the CLI's idempotent
`codex app-server daemon start` and connects by WebSocket to the returned
Unix socket. The CLI owns the daemon, its tools, plugins, subagent roles and
policies. Closing the adapter detaches just this client. Pass the executable
and working directory without extra launcher arguments or thread overrides.

`managed_history` returns a read-only handle for a thread bound on the
CLI daemon or a private child. Explicit external endpoints lack this
capability. Each adapter retains up to 8,192 notifications or 16 MiB across
its threads. The handle signals gaps and reads native turn pages without
changing runtime control state. Closing the thread expires the handle.
Server requests, approval callbacks and private launch settings are excluded.

On Unix, `CliHistorySocket::discover` and `CliHistoryObserver::connect` open
an existing shared daemon as a separate read-only client. Drive `next` to
discover active threads and maintain their revision watches. Verify the
returned path and native ID against local history before publishing a reader.
The observer uses `thread/loaded/list`, metadata-only `thread/read` and
`thread/turns/list`. It never launches Codex or calls `thread/resume`.
Changes signal a fresh native page. Only joined clients receive token deltas.

The default `app-server` feature enables live control. `CodexAdapter::spawn`
owns an explicitly configured `codex app-server --listen
stdio://` child. `attach` accepts stdio handles supplied by their owner.
`connect` attaches to a WS(S) endpoint with optional bearer authentication,
or on Unix to `unix:///absolute/path` using the native WebSocket upgrade.
Unix endpoints use filesystem permissions and accept literal paths including spaces.
Executables, arguments, environment, endpoints, and credentials
are host configuration. There is no process discovery, credential extraction,
or automatic attachment to Desktop. Native TCP WebSocket transport is experimental.

Initialization happens once per transport, with experimental API opt-in for
native question/approval metadata. Create a thread with `create_thread`, or
explicitly load and subscribe to saved work with `resume_thread`. General
control requires this connection's successful create/resume binding.
For a one-shot steer of an already active thread, use `inspect_active_thread`
to verify its native identity and `steer_active_thread` to target the observed
turn. This path reads metadata and at most one turn row. Resume omits old turn
bodies.
`create_thread_with_descriptor` additionally returns native cwd, history path,
and ephemeral status for host verification; it checks explicit creation settings.
The returned path can precede native file persistence. Creation never sends an
initial prompt, discovers a history file by guessing, or retries an uncertain write.

Register the adapter with `InteractionService` to reuse instance-bound dispatch,
live pending requests, receipts, and shutdown. The adapter also protects direct
mutation calls with bounded receipts whose admission survives caller cancellation.
Disconnect invalidates the connection; reattachment is explicit and uncertain
writes are never replayed automatically.

Supported commands:

- Metadata, current thread state, and paginated native model catalog reads.
  Catalog entries belong to the server's startup provider, so choices do not
  invent a provider identity from the selected thread.
- `StartOrSteer` uses native `turn/start` and returns `Accepted`; Codex does not
  say which disposition occurred. `Steer` uses `turn/steer` with the active turn
  ID precondition. Its optional `expected_revision` is that native turn ID.
- Turn interruption uses the exact active turn ID. Inline images use validated,
  bounded data URLs. Strict idle-only Start, automatic Queue, and atomic
  idle-only model-on-send reject with explicit unsupported errors.
- Native callback questions, including `isBlocking: false`, retain exact server
  request and question IDs. Selected options and optional notes stay separate in
  the common contract; notes encode as native `user_note: ...` answers. Secret
  prompts retain `is_secret` for an eventual UI to mask. The distinct
  `request_user_input_async` tool emits assistant-item metadata without a callback
  and remains native-only through this adapter.
- Command/file approval supports approve-once and deny, respecting native
  `availableDecisions`. A generic permanent grant cannot be expressed faithfully
  and rejects. Native `humanCommand` checkpoints stay outside this generic
  response API. Unknown command approval kinds reject. Unknown server requests
  receive a method-not-supported RPC error.

Hosts can use `queue_external_writer` after an exact native writer-conflict
rejection. For a busy Tokn session lease, `queue_after_writer_conflict`
requires the shared CLI daemon to confirm a loaded, persistent thread.
Both paths verify the thread ID and rollout over a metadata read and send
one text-only `thread/queue/add` on that connection. A matching receipt
confirms queue admission. The host deduplicates requests and retains
uncertain receipts for reconciliation.

Hosts with a trusted human presentation channel can explicitly use
`CodexAdapter::spawn_with_human_command_reviewer`. The callback receives exact native command, cwd,
reason, environment, additional permissions and original thread/turn/item/approval
identities. It returns AllowOnce, Decline or Cancel. `requiredHumanApproval` is
advertised only by that opted-in owned stdio process; default spawn, attached
transports and metadata probes do not claim human review. This native capability
is a client trust assertion, not proof of user presence. The host must present
the operation to a person and must not route it through model-controlled content
or the serializable generic Respond API.

Human requests never enter generic pending interactions or native runtime event
payloads. Each callback carries a cancellation signal; exact native resolution,
thread closure and disconnect retire it. The broker bounds concurrent reviews,
declines unsupported shapes, preserves original RPC IDs, and never replays an
uncertain response. An identical native replay does not present a second dialog;
a new RPC envelope reusing an approval identity is declined independently.

Responses and notifications update one ordered pump. Epoch guards keep delayed
query snapshots from replacing newer live state. Identical pending-request
replays are idempotent; terminal turn/thread events retire the appropriate
requests. A successful question response confirms a complete transport write,
because native callback responses have no separate acknowledgement.

JSONL/WebSocket frames, pending calls, event queues, session state, requests,
stderr, and receipts are bounded. A damaged partial write or lost/overflowed
stream is terminal. Managed close stops and reaps only the owned child and
continues cleanup if its caller disconnects; attached close only detaches its
transport. Always await the host interaction service's shutdown.

Unit tests exercise failure and ordering cases with synthetic peers. The private
`interaction-tests` crate additionally records a real Codex process against a
loopback Responses server, then replays that traffic in ordinary workspace tests.
No provider account is required. See its README for executable provenance and
capture instructions.
