# Shared session supervisor

The [session service](session-architecture.md) routes explicit actions to
`interaction-core`, which owns live session orchestration. The per-user
daemon supplies host policy through `viewer-core` and native connections
through the provider adapters. Desktop and CLI clients can disconnect while runtimes,
session bindings, callbacks and turn state stay with the daemon. A foreground
`tokn-viewer-api` can also compose an independent host. Historical readers and
timeline delivery remain separate. Opening a session, checking control
availability, or reading an unbound session's model context never starts an
agent, resumes a native session, or sends input.

## Routing and activation

Codex defaults to **RPC**. The composer offers an explicit **Codex Desktop**
alternative, saved per native thread on the selected machine. There is no
automatic fallback between these transports. Desktop uses the existing owner
discovery/input path; it does not provide a verified model catalog.

The first Send verifies the host's historical identity and working directory,
resolves a runtime plan, starts/connects it if necessary, and binds the native
session before delivering input. An explicit profile is checked at its exact
revision and never falls back. Automatic prefers a suitable provider default or
sole suitable saved profile; ambiguous profiles require a default. OpenCode and ZCode
profiles must match the session's native directory. With no suitable saved
profile, the host can discover local Codex/OpenCode/ZCode/DSH executables through
`TOKN_SESSION_CODEX_EXECUTABLE`, `TOKN_SESSION_OPENCODE_EXECUTABLE`, `TOKN_SESSION_ZCODE_EXECUTABLE`, or
`TOKN_SESSION_DSH_EXECUTABLE`, then `PATH`. These project-scoped
configurations do not write saved profiles. An invalid explicit executable
override does not fall back to another binary.

On Unix the discovered Codex client uses the
[CLI daemon](viewer-rpc-runtimes.md#codex-cli-daemon). The shared connection
can read a thread after explicit activation. Private process settings and
application tool callbacks require a saved managed profile.

On macOS, automatic Codex discovery also searches the Codex CLI bundled in
ChatGPT when `PATH` has no executable. The viewer and CLI preserve the
discovered launcher name so package-manager shims can dispatch to Codex.
CLI `create` passes piped context alongside the prompt, including when the
prompt is a literal `-`.

`interaction-core::runtime_plan` separates configuration identity from a running
instance. `RuntimePlan` records provider, configuration/revision, ownership,
reuse scope, lifecycle strategy and working directory. The host uses
the same resolution for creation availability, draft catalogs and first Send.
The additive opaque `runtime_plan_id` fences the configuration shown to a draft;
the host rechecks it before admission. Existing-session activation also requires
a host-verified native descriptor and rechecks the pinned configuration before
launch. Connected bindings retain their exact runtime when defaults change.
Resolution itself reads only configuration/filesystem metadata. Native adapter
handshakes establish protocol compatibility when a runtime actually starts.

Missing executables, directories, or profiles produce an unavailable capability
or a definite pre-send failure. A dropped acknowledgement after input is written
remains uncertain; reconnecting or choosing another transport never replays it.
An existing broken/gapped runtime requires explicit reconciliation, rather than
being silently replaced by the next Send.

Changing Codex transport is an explicit operation. The host checks unresolved
admissions under the session gate and requires an existing RPC binding to be
idle, have no pending inputs/questions, and have current recovery proof before
releasing it. Desktop switching also checks recorded activity. Releasing a
session does not stop a server shared by other sessions. Stop cancels the native
turn; it does not mean stopping the runtime or clearing its queued inbox.
For a healthy bound Codex RPC session, the composer follows live execution
state to show Stop when the runtime starts a turn. It coalesces status reads
on slow connections and keeps a failed Stop visible across background updates.

If a locally managed Codex server reports that an exact thread ID is absent
from its store, Tokn can resume the selected plain legacy rollout after
rechecking its header. Codex must confirm both the thread ID and the rollout
path before Tokn binds the session. Paginated history requires its original
Codex home. A definitive rejection releases a newly acquired session
reservation so the user can select the correct runtime and retry. An uncertain
resume keeps its reservation until the runtime closes. An archived thread
must be unarchived in Codex first.

## State and ownership

Native protocols, adapter workflows, shared orchestration and host composition
have separate responsibilities. The core never imports provider crates or viewer
types:

- `managed_sessions` owns durable creation receipts, coalesced resume, process
  leases, restart fences, admission queues and idle retirement. Its driver trait
  supplies native behavior; its host trait supplies opaque verified session keys.
- `admission` owns message/control receipts, uncertain-delivery retention and the
  atomic admission fence used while changing routes.
- `session_supervisor::SessionCoordinator` owns session gates, deduplicated route
  transitions and route ownership. Host hooks supply idle release and persistence.
- `runtime::RuntimeCoordinator` owns configured process/connection lifecycle,
  instance fences, native binding recovery, quarantine and awaited shutdown.
  Host hooks select and validate profiles and construct concrete adapter handles.
- `runtime_plan` defines pure configuration intent and verified-history evidence;
  it does not start processes or acquire native ownership.
- `viewer-core` owns executable/profile configuration, authorization, project and
  index integration, historical identity verification, and display projection.

Provider adapters retain native transport, state interpretation and command
sequencing. Pi's managed workflow lives in `pi-adapter::managed`, and its bridge
protocol lives in `pi-adapter::bridge`. Typed native models and dialog validation
live in `pi-protocol::rpc`. Persisted header validation lives in `tokn-session-pi`.
The former viewer `managed_pi` module no longer exists. Pi now resolves through
the common plan boundary as a session-scoped worker, while retaining its driver,
catalog, lifecycle and receipt strategy. Saved Pi RPC profiles do not replace
that creation workflow in this migration.

`viewer/session-leases` contains private cross-process leases keyed by a SHA-256
digest of provider and native session ID. RPC profiles, the owned Pi driver,
and explicitly selected Codex Desktop control use the same scope. Session
ownership is independent of the profile lease, so configuring a second profile
does not authorize concurrent control of the same native session. Cloned lease
handles share one lifetime; only the final holder explicitly unlocks the file.
Cleanup or resume uncertainty preserves the relevant ownership reservation.
These leases coordinate Tokn hosts sharing that storage; they do not fence
independently operated native applications or servers that ignore them.

Codex transport preferences live in private, bounded
`~/.tokn/sessions/viewer/session-controls.json`. Runtime profiles remain in
`rpc-runtimes.json`; Pi creation receipts remain in `managed-sessions.json`,
while RPC creation receipts use `session-creations.json`.
Legacy version-one Pi receipts migrate to version two with explicit provider
identity; their existing `managed-pi` process-lease namespace is retained.
Custom index locations use the corresponding viewer state directory. Input and
control receipts prevent duplicate native writes while retained, including when
the API caller disconnects. They do not promise persistent exactly-once delivery
after host restart. Question responses and cancellation remain independent of a
message awaiting native acknowledgement, allowing extension preflight to finish.

## Provider behavior and current limits

| Provider | Existing-session control |
| --- | --- |
| Codex | Explicit app-server create/resume binding; start-or-steer, turn interruption, model catalogs, and live callback questions. Desktop is an explicit alternative. |
| Pi | Viewer-owned sessions keep the exclusive Pi workflow driver; independently running bridges keep their existing owner. A Pi profile cannot adopt arbitrary saved history from an ID alone. |
| OpenCode | Native V2 creation, local history, runtime/profile binding and start-or-steer. V1 and mixed histories remain read-only. |
| ZCode | Managed native app-server, verified local history, creation/resume, model-bound Send/Queue, images, live questions, per-use permissions and plan review. Model choices come from the current runtime's advertised catalog. |
| DSH | Existing native sessions through a saved or locally discovered ApiProxy runtime. State/model inspection does not activate cold agents. Local project creation uses the native default preset. |

The Pi driver owns model-on-send sequencing, native extension dialogs,
dialog-aware deadlines, stream/error interpretation and idle eligibility. The
core owns durable creation, verified identity publication, restart/resume and idle
retirement policy. Pi's adapter owns the process, pipes, bounded framing and
correlation, ordered control events, stderr, and reaping. Known-session leases
precede resume; new-session identity is claimed before the first prompt.
Cleanup completes before ownership is released, and an unconfirmed cleanup
retains its reservation.

The common RPC adapters expose real model catalogs but cannot guarantee applying
draft model intent only when an admission starts an idle turn. ZCode separately
captures each input's model choice through native V4 admission, including Guide
and Queue. Other generic RPC selectors remain read-only. Pi's existing owned
workflow is preserved separately; its host coordination does not strengthen
generic native capability guarantees. Strict delivery modes also remain
provider-specific. ZCode Send uses native advisory guidance: it starts when idle,
can join active work at a native boundary, or becomes a follow-up. Queue explicitly
requests the next turn and can start immediately when idle. The host advertises
these actions from bound adapter capabilities; unsupported explicit modes reject
without fallback. The other RPC providers retain native start-or-steer.
Message receipts bind delivery intent as well as content; retrying a UUID with
a different mode cannot resend or reinterpret the original input.
ZCode Stop holds remaining native queued input. Queue editing and resuming held
input remain in ZCode; reconnecting does not replay accepted or uncertain input.

Existing question cards can answer only a matching live RPC callback, with exact
session/request/question IDs and validated complete answer batches. Recorded
history alone cannot authorize a reply. Native callback envelopes and credentials
remain host-side. The separate Codex `request_user_input_async` tool emits
assistant-item metadata without a callback and is unavailable through RPC;
answering it through Desktop requires explicitly selecting Desktop control.
ZCode uses a live pending panel above the composer. Its list/respond commands
verify the saved session and fence the exact runtime instance without activating
a new runtime. Native callback IDs stay host-side. Repeated announcements retain
one card; native resolution, cancellation and disconnect retire it. Responses
use control receipts, and an uncertain write stays unreplayed. Questions support
multiple selections and notes, while permission buttons follow the native
per-use decisions. Viewing grants and shares cannot discover or answer live
requests. Existing recorded question cards retain their current flow.
The desktop New session flow uses the same supervisor for Codex/OpenCode/ZCode/DSH
creation, while preserving Pi’s specialized worker. Remote-only history and
additional provider coverage for the live interaction panel remain follow-ups.

Session commands retain existing agent-control authorization and read-only share
rules. Editing executable/environment profiles or administering runtimes remains
a separate host permission; the remote runtime-management opt-in is not granted
by viewing a conversation. See [runtime configuration](viewer-rpc-runtimes.md)
and [live interaction](interaction-core.md) for transport and capability details.


## Durable native creation

`interaction-core::creation::CreationManager` admits immutable creation intent
before native effects. Its persisted phases distinguish native-creation
uncertainty, known native identity, first-input uncertainty and history readiness.
Request leases and a shared UUID/provider ledger cover independent processes and
Pi/RPC strategy boundaries. RPC receipts persist the resolved plan and original
optional client proof, so retries keep their exact runtime even after defaults
change. Pi receipts retain the optional plan proof in their existing workflow.
Legacy receipts preserve their prior fingerprints. Receipts never persist
prompt/image bodies, executable paths, endpoints or credentials. Repeating or
reloading a request does not resend creation/input.

The runtime coordinator creates and reserves the exact native target, then adopts
an indexed host-verified key without calling native resume. While initial input
awaits a question, bounded history verification can publish the conversation so
normal callback controls can answer it. Live binding recovery failures remain
visible/retryable; history-only publication is allowed when that exact prior
runtime no longer exists after a host restart. Cancellation fences first input
and drains the admitted workflow while keeping shared servers alive.
Lost OpenCode/ZCode/DSH create acknowledgements can reconcile through their planned
native IDs, verified local history and an existing exact runtime owner. This
does not retry native creation or first input, and preserves the uncertainty.
