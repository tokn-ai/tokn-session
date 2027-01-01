# Viewer agent runtimes

**Settings → Agent runtimes** configures the selected machine's native RPC
processes and server connections and lists its live Pi workers. The desktop's
reader, hosting, and connections appear under **Viewer services**.
Opening settings, inspecting profiles, and validating configuration never launch
an agent, resume history, or send a prompt.

## Profiles and storage

Profiles support managed Codex/Pi/OpenCode/ZCode/Qoder/Grok Build/DSH processes, attached Codex WS(S) or Unix sockets,
OpenCode legacy/current V2 HTTP/SSE, and DSH Gateway/legacy ApiProxy servers. Pi attachment needs explicit
IO handles and is not available through profiles. Managed profiles require an
absolute executable and working folder; attached OpenCode also requires its
native working folder. Endpoint URLs exclude embedded credentials, queries,
and fragments. OpenCode/DSH managed launch arguments are fixed by their adapters.
For current DSH, the profile's private bearer-token field holds its launch token;
the adapter exchanges it for the native API Cookie. Managed DSH reads the owned
child's tokenized readiness URL and suppresses browser opening. Current OpenCode
rejects an explicit workspace binding when its directory cannot attest that ID.

On a Unix host, set an attached Codex profile's endpoint to
`unix:///absolute/path.sock` to use a shared `codex app-server --listen unix://PATH`.
The path is resolved on the selected host. Clear any saved bearer credentials
for this profile. The server and each client need access to the same socket
through its filesystem permissions. This profile supports creating and
resuming threads with locally readable history. See
[sharing a live Codex thread](codex-ownership.md) for the setup and tests.

Native storage defaults to `~/.tokn/sessions/viewer/rpc-runtimes.json`, beside
the configured viewer index, with private permissions, bounded size, atomic
writes, and a revision fence. There are at most 32 profiles and one optional
default per provider. The session supervisor uses the default, or a single
suitable profile, when an explicit first Send needs a runtime. Saving a default
does not start it or replace an already connected binding. Corrupt or newer-format
storage is preserved;
repairing the file and choosing Refresh retries the read without restarting.

Automatic resolution prefers a suitable saved default or sole suitable profile.
An explicit profile must match its revision/provider and launch requirements;
invalid or ambiguous saved configuration does not silently fall back. OpenCode
and ZCode, Qoder, and Grok Build profiles must match the native session or draft project folder. If no suitable
profile exists, the host can discover local runtimes without saving a
profile:

| Provider | Executable override | PATH command |
| --- | --- | --- |
| Codex | `TOKN_SESSION_CODEX_EXECUTABLE` | `codex` |
| OpenCode | `TOKN_SESSION_OPENCODE_EXECUTABLE` | `opencode` |
| ZCode | `TOKN_SESSION_ZCODE_EXECUTABLE` | `zcode` |
| Qoder | `TOKN_SESSION_QODER_EXECUTABLE` | `qodercli` or `qoder` |
| Grok Build | `TOKN_SESSION_GROK_EXECUTABLE` | `grok` |
| DSH | `TOKN_SESSION_DSH_EXECUTABLE` | `dsh` |

**Tools** shows the copies available on the local machine. For automatic
launches the host first checks the override, then the managed copy installed
by Tokn, the Tokn bundle and PATH. An install or update affects future launches.
See [Host tools](../crates/tools/README.md) for inventory and installation.

Overrides are executable paths or names, without shell syntax or arguments. An
unavailable override fails instead of choosing another binary. Discovery checks
canonical paths and executable metadata without launching agents; native
compatibility is checked on connection. Discovered configurations are scoped to
their project and pin executable metadata, so a replaced binary requires fresh
resolution. The bounded transient inventory is not a saved-profile registry.

When macOS launches the app without a shell `PATH` containing `codex`,
automatic discovery can use the Codex CLI in the system or user's
Applications folder inside ChatGPT.

## Codex CLI daemon

On Unix, Automatic uses the shared CLI daemon when it discovers Codex.
To select a specific CLI, choose **Share the Codex CLI daemon** and enter
its absolute executable path and working directory. Existing profiles keep
their selected mode. Other platforms retain private automatic launch.

```text
   codex CLI ---------+
                      |  Unix socket       Codex tools, plugins,
   Tokn host ---------+-- WebSocket -----> CLI daemon + MCP + subagents
       |                                      |
       +-- bound thread <---- events + turns -+
       +-- peer thread <----- status + pages -+
       +-- offline or another daemon <---- local rollouts
```

For observation, the Tokn daemon checks the existing socket in
`$CODEX_HOME/app-server-control` and verifies the peer and local history.
With Automatic or the shared CLI profile, active threads started by another
client show **Following**. Codex can delay unfinished text until an item
appears in a turn page. A private or external profile disables this observer.

For an explicit action, Tokn invokes `codex app-server daemon start` to start or reuse the daemon
and reads its reported socket. With the same Codex home and a CLI using
the default daemon, plain `codex` connects to that server. Use
`codex resume <thread-id>` to open the same conversation. Detaching Tokn
leaves the CLI daemon running. A historical read never starts or resumes it.

Codex supplies tools, MCP servers, plugins, subagent roles and policies from
its own configuration. Tokn passes the project and optional model selection.
To use Tokn tool callbacks, custom launch arguments, environment overrides
or private thread settings, choose **Launch a private process**. This also
works for older CLIs without daemon support. A connection failure never
switches modes or retries the prompt.

## Private Codex command review

For a daemon-managed Codex app-server, a managed `prompt-user` rule can open
a native command review dialog in the focused local Desktop window. The dialog
shows the command, working directory, and requested permissions. **Allow once**,
**Decline**, and **Cancel** apply to the single live Codex request. Closing Desktop
or retiring the request invalidates the response. The daemon declines a checkpoint
when the reviewer is unavailable or the operation cannot be displayed in full.

The daemon verifies the native Desktop process over a per-user Unix socket or a
Windows named pipe. At startup it records the identity of the Desktop executable
installed beside it or in the platform's standard installation directories.
A daemon launched by a portable Desktop also trusts that running Desktop binary.
The daemon enables native approval when it finds an installed reviewer. Restart
the daemon after installing or replacing Desktop to recognize the new reviewer.
Attached Codex servers and the standalone Viewer HTTP server keep their own
approval policy.

ZCode requires a configured Agent CLI launcher with `app-server --stdio`
support. The runtime verifies that the app-server uses the Viewer’s ZCode
history database. Both honor `ZCODE_SESSION_DB_PATH`, its alias `ZCODE_SESSION_DB`,
and the user config's `storage.sessionDbPath`. The default is
`~/.zcode/cli/db/db.sqlite`. A desktop bundle with no Agent CLI on `PATH` needs an
explicit launcher or profile. See the [ZCode CLI distribution](https://github.com/zai-org/ZCode/blob/main/README.en.md#zcode-cli-distribution).

Qoder requires an installed, signed-in CLI with ACP v1 support. Run `qoder login`
in a terminal before sending. The Viewer launches `--acp`, verifies the matching
`QODER_CONFIG_DIR/projects` history namespace and resumes only exact root
identities in the selected project. Conflicting configuration/session flags in
profile arguments reject before launch. Images require negotiated prompt image
support. Send uses native prompt scheduling; Stop and advertised allow-once/deny
tool approvals are available. Overlapping managed prompts, strict idle admission,
steering, queues and structured questions are unavailable. Live text
and tool progress appear in a bounded transient current-turn panel; persisted
history remains authoritative after completion.

Grok Build uses a signed-in local `grok` executable and managed ACP over stdio.
Set `GROK_HOME` in the Viewer host environment for a custom history root. The
runtime and reader share that root, and resume requires the selected history's
exact project, ID, and independent session kind. The adapter negotiates
`session/resume` and keeps tool approvals per use. Send, Stop, streamed progress,
and negotiated image input are available. Standard ACP model choices can be
used for creation when the runtime supplies a catalog.

Pi creation uses `TOKN_SESSION_PI_EXECUTABLE`/`PATH` through its existing worker,
represented by the same plan contract; selecting a saved Pi profile for a draft
is not supported yet.

Availability, draft model catalogs and first Send use one `RuntimePlan` resolver.
Its configuration/revision, ownership, reuse scope, strategy and working folder
are distinct from a live instance. Public draft contracts carry an additive
SHA-256 `runtime_plan_id`, which the host compares before admission. It is a
configuration fence, not an authorization token. RPC creation receipts retain
the exact plan; retrying an existing request does not resolve a different default.
Existing-session activation combines a pinned plan with host-verified native
history. Executable paths, environment values and credentials remain host-side.

Reads expose environment variable names and credential kinds, never their
values. Writes can retain, replace, or clear saved environment/authentication.
Attached OpenCode supports Basic authentication. Codex WS(S) and legacy DSH
support Bearer authentication. Current DSH exchanges its saved launch token for
the native API Cookie. Managed OpenCode credentials use environment variables;
managed DSH reads its owned child's launch token. Public
arguments must not contain secrets. Validation checks schema and local path
readiness without running executables or probing endpoints. Saving a profile
does not require its executable or folder to exist yet.

## Lifecycle and access

Start/Connect checks managed launch files, explicitly opens an adapter, verifies
metadata, and registers it with the shared Rust `InteractionService`. One runtime
per profile gets a fresh instance ID and an exclusive cross-process profile lease. Saved edits apply on
the next connection. Stop targets that exact instance and awaits owned child
cleanup; Detach closes transport while leaving an external server running.
Delete requires the runtime to be closed.

When Tokn loses its control connection to the shared Codex CLI daemon, it
automatically detaches that client. Other clients and the server keep running.
A fresh Send or Attach waits for cleanup and can open a new connection.
Reading history and looking up receipts never reopen control or replay input.
Other runtime modes still require explicit cleanup after a disconnect.
An event gap on a connected runtime suspends its bindings for explicit recovery.

Start/close admissions survive caller cancellation and use bounded UUID
receipts. Repeating an ID cannot repeat an uncertain action. Public failures
exclude native diagnostics that might contain secrets. A failed cleanup keeps
ownership reserved until shutdown. Managed launch errors also reserve the
profile when the adapter cannot prove whether a child was spawned and reaped;
repeating Stop cannot establish that missing proof. Host shutdown closes
admission, waits for in-flight actions, and shuts down registered adapters before
releasing leases. Deletion holds the same lease, and startup rechecks the profile
under that lease so concurrent viewer processes cannot launch deleted profiles.
Normal Start/Connect retries reuse their request ID. After an explicit Refresh
confirms the same profile revision and no runtime, a separate New attempt action
can request a fresh admission. Active or quarantined instances exclude it.

Desktop commands and full-token direct HTTP administration expose the same
profile and lifecycle APIs. Encrypted Hub clients also require a current
device grant, agent control and the host-owned **Remote runtime management**
opt-in (off by default). Use the desktop switch or
`tokn-session-hub runtime-management --enable|--disable` on the host.
Remote clients cannot grant themselves this permission, which allows
configuring executables and their environment. See
[host enrollment](hub-enrollment.md) for permission storage.

`rpc-runtimes-changed` and `rpc-session-workers-changed` carry empty
invalidations. The visible settings page reloads bounded public inventory.
Delayed requests remain bound to their original machine, and profile revisions
reject stale edits.

## Pi session workers

Each active managed Pi conversation owns a worker. Settled workers exit after
five idle minutes. Saved conversations remain available in the session list.
Restart targets the displayed live instance, interrupts its current turn,
waits for its process to exit, and resumes the verified conversation. The next
Send waits for a concurrent restart and submits only its new prompt.

## CLI control

`tokn-session runtime list` and **Settings → Agent runtimes** use the same
per-user daemon. Either client can start it on demand. Use `start` or
`connect` with a profile name or ID. Use `status`, `stop`, `detach`, or Pi
`restart` with the live instance ID from the list. Closing Desktop or ending
a CLI command keeps the daemon, its runtime instances and pending interactions
available to the next client.

Run `tokn-session daemon start` to start or reuse the background host, or
`tokn-session daemon` to serve in the foreground. Use `tokn-session daemon stop`
for an orderly shutdown that reaps managed processes, detaches external
connections, and removes the discovery record. A restart assigns new live
instance IDs.

The daemon acquires the runtime owner lock before opening the service and
publishes a private loopback endpoint under `viewer/daemon-control.json`.
Clients verify a fresh challenge from the registered endpoint before sending
its bearer. A separate loopback listener and credential serve the existing
Hub connector under its configured remote permissions. Unix hosts also
register a private Viewer endpoint for SSH and [Windows Desktop over WSL](wsl-connections.md).
When upgrading from an older Desktop that still owns the registry, exit that
version before starting the daemon.

## Current integration boundary

Host-verified session bindings now serve the shared conversation controls.
Bindings verify catalog identity/provider, fence the runtime instance, recover
state/pending interactions, and reserve native ownership through uncertain
resume or transport loss until cleanup is confirmed. A cross-process lease
keyed by provider and native ID prevents another profile or owned Pi driver
from claiming that same session.
Codex subagents remain controlled through their parent. OpenCode V1 history cannot bind to a V2 runtime.

First Send can start/connect the selected runtime and resume/bind an existing
session. The host resolves the Codex app-server from its runtime configuration.
On Unix, automatic discovery uses the shared CLI daemon.

Plain-text Send can use Codex's native queue in two cases.

- The CLI daemon or a private app-server rejects resume because another
  writer owns the exact thread. Tokn preserves any lease retained for
  recovery after an earlier attempt.
- Another Tokn process holds the session lease. Send skips resume and
  requires the shared CLI daemon to report the saved thread as idle or
  active. A storage error blocks Send.

Both paths verify the thread ID and rollout. The writer uses its own
settings. Viewer confirms queue admission and retains uncertain replies
for receipt lookup without retrying. Attach, images and model overrides
still require control of the session.

Bound metadata and live callback answers use the common service. Runtime
failures do not automatically select another transport or replay a prompt.
Opening historical work remains view-only. Local desktop projects can create
Codex/OpenCode/ZCode/DSH sessions through saved or discovered runtimes. ZCode
Send starts idle sessions or guides active work at native boundaries;
guidance may become a follow-up. Queue explicitly requests a follow-up and
starts immediately when idle. Strict idle-only or turn-fenced steering is
unavailable. Model choices are captured per input, including guidance and queued
work; the current model call remains unchanged. Vision models accept images
through native artifact staging, including image-only sends. Busy guidance with
images queues natively. Catalogs remain instance-bound: cold-resumed sessions
initially expose their current model until native creation advertises full choices.
Its live panel shows questions, per-use tool
permissions and plan review without requiring a recorded question card. Options,
written answers and notes retain their native meaning. Permission controls expose
allow-once and deny. The operation or plan appears with the request. A response
is tied to its runtime instance and remains pending until native resolution.
Native callback reannouncements update correlation without duplicating the card.
Stop holds pending queued messages. If native admission requires a held-queue
decision, the Viewer retains the draft and directs the user to ZCode to keep
or clear that queue. Queue recovery across runtime restarts is not guaranteed.
Viewing clients receive an empty pending list. Stop follows native prompt state,
including the wait before the first output. Arbitrary Pi history adoption and
remote-only RPC history remain future work. See [shared session supervision](shared-session-supervisor.md).

Tests exercise profile persistence/redaction/revision rules, native RPC peers,
process reaping and leases, binding
ownership, cancellation, shutdown, transport authorization, and frontend state.
The separate [native RPC harness](../crates/interaction-tests/README.md) records
and replays real agents; the supervisor's scripted peers are not native-agent
captures.
