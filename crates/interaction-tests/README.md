# Real-agent RPC contracts

This private workspace crate runs real Pi, OpenCode, DSH, and Codex processes with a
scripted OpenAI-compatible server bound to loopback. It captures native RPC, not
handwritten substitutes for an agent. The default tests replay checked-in traffic
through the actual Rust adapters and need neither Node/Bun nor provider accounts.

```sh
cargo test -p tokn-interaction-tests
```

## Run the actual agents

Dependency setup can access package registries. Runtime tests use cleared
environments, temporary homes/projects, explicit model routes, and dummy keys.
They do not read personal sessions or use hosted model services. These captures
were verified with Node 24.10.0, Bun 1.3.13, and pnpm 10.30.3. Pi uses npm. No vendor source is modified:
preparation archives exact pinned revisions into new disposable directories.

```sh
git submodule update --init vendor/pi vendor/opencode vendor/dsh
scripts/rpc/prepare-pi.sh vendor/pi /tmp/tokn-rpc-pi
scripts/rpc/prepare-opencode.sh vendor/opencode /tmp/tokn-rpc-opencode
scripts/rpc/prepare-dsh.sh vendor/dsh /tmp/tokn-rpc-dsh

export TOKN_RPC_NODE="$(command -v node)"
export TOKN_PI_RPC_ROOT=/tmp/tokn-rpc-pi
export TOKN_OPENCODE_RPC_ROOT=/tmp/tokn-rpc-opencode
export TOKN_DSH_RPC_ROOT=/tmp/tokn-rpc-dsh
export TOKN_CODEX_RPC_EXECUTABLE=/absolute/path/to/codex
scripts/test-real-rpc.sh all
```

Each test verifies its source-revision marker. Pi additionally needs generated
model metadata omitted from upstream Git; its setup script verifies the matching
release artifact's SHA-256 before building. Setup fails on existing output
directories rather than altering another checkout.

Codex uses an explicitly supplied native `codex-cli 0.163.0-alpha.11` executable
and the Responses streaming API. Its fixture records the actual executable
SHA-256 separately from the upstream protocol source inspected for development;
that source reference does not claim to identify the Desktop binary's build.
The test invokes `app-server` with an isolated `CODEX_HOME`, a local model
provider, disabled analytics, and no provider authentication. Run it independently
with `scripts/test-real-rpc.sh codex`; no Node/Bun installation is needed.

The scenarios cover metadata/models, normal assistant output, tool-driven native
questions and answers, steering while a stream is held open, queued follow-up
input, and cancellation. OpenCode also exercises native permission approval.
Codex covers choice/free-text answers, command approval, duplicate admission,
explicit and atomic steering, interruption, and explicit resume. Its strict
idle-only Start and Queue operations reject honestly because the supported
native RPC contracts do not guarantee those delivery modes.

OpenCode's native V1 and V2 configuration readers differ. The scenario supplies
configuration accepted by both, which V2 migrates internally. The adapter keeps
the legacy-history check and reports an explicit unsupported reason if native
V2-only configuration prevents that check; a captured rejection covers this case.

The local model server implements Chat Completions and Responses streaming,
with explicit gates for running-state tests. Exhausting
its response script is an error; no request falls back to an external provider.

## Shared Codex server on Unix

Run `scripts/test-codex-owner.sh` with `jq` and a native Codex executable
supporting `exec --remote` and `queue --remote`. It builds the CLI and SDK
tests, runs each in a clean temporary home with a loopback model, and checks
live control in both directions plus the separate-writer queue case.
Set `TOKN_TEST_DESKTOP` to the absolute path of the packaged Tokn executable
to exercise its daemon. This opt-in check uses the installed CLI independently
of the pinned Linux suite. See [Codex ownership](../../docs/codex-ownership.md).

## Codex managed checkpoint smoke

Run this smoke in a disposable Linux environment with a Codex executable that
advertises the experimental `requiredHumanApproval` capability. Configure that
environment's managed `requirements.toml` with a `prompt-user` rule for `touch`.
The test launches Codex in a temporary folder with a loopback model and checks
that one command runs after Allow once and no command runs after Decline or Cancel.

```sh
export TOKN_CODEX_HUMAN_APPROVAL_EXECUTABLE="$(command -v codex)"
cargo test -p tokn-interaction-tests --test codex real_codex_managed_command_checkpoints -- --ignored
```

## Current DSH package smoke

The retained DSH capture uses its original ApiProxy revision. A separate ignored
test exercises the current Gateway against published `@deepseek-ai/dsh@0.2.2-rc.5`:

```sh
npm install --prefix /tmp/tokn-rpc-dsh-current --ignore-scripts --omit=dev @deepseek-ai/dsh@0.2.2-rc.5
export TOKN_DSH_CURRENT_ROOT=/tmp/tokn-rpc-dsh-current/node_modules/@deepseek-ai/dsh
# TOKN_RPC_NODE must identify Node >=24.9.
cargo test -p tokn-interaction-tests --test dsh_current -- --ignored --nocapture
```

This is a real managed runtime with an isolated profile, cleared environment,
dummy key, telemetry disabled, no browser opening, and a loopback-only scripted
model. It verifies creation, streaming, timed questions, steering, queueing, and
cancellation. Its published package version and inspected Git revision are
identified separately; it does not relabel or overwrite a recorded fixture.

## Run the managed SDK acceptance in Docker

Run the SDK through the Tokn Session daemon and OpenCode 2.3.2 on Linux.
Build the CLI and test harnesses on the host before starting Docker or Podman.
The host script uses Cargo for a matching native target and Cargo Zigbuild for
cross-compilation. Install the requested Rust target and Zig for a cross-build.
The example uses the same Linux ARM64 target as the ZCode fixture. Supply an
OpenCode executable for the cached test image's architecture.

```sh
RUSTUP_TOOLCHAIN=1.99.0 scripts/build-sdk-test-artifacts.sh \
  aarch64-unknown-linux-musl target/sdk-test-artifacts
TOKN_SDK_ARTIFACTS_DIR=target/sdk-test-artifacts \
TOKN_SDK_OPENCODE_BIN=/path/to/linux/opencode \
  scripts/test-sdk-docker.sh
```

Set `CARGO_NET_OFFLINE=true` when the host Cargo cache is populated. The runner
also accepts prebuilt Linux executables from a trusted build.
Provide `tokn-session` and `sdk_opencode` in the artifact directory, plus
`sdk_grok_mcp`, `sdk_codex`, and `sdk_zcode` for the enabled providers.
Use `SDK_DOCKER_ENGINE=podman` to select Podman. The runner mounts private
read-only copies of the executable inputs and starts one container with
networking disabled. A scripted model and the daemon's authenticated
endpoints communicate over loopback.

The first scenario creates a session through the public Rust SDK, receives a
notification for that session when a native question needs attention, and
reconnects while the question is pending. It checks delivery receipts and the
original session identity, answers the question, allows one harmless file
write, denies a separate write, and cancels a held turn. The model records
request counts and the test checks that the denied file stays absent.

The planned ownership case changes one model-list response after the daemon
reserves a native OpenCode session ID. A separate owner cannot acquire that ID
while the model read is held. After the refused creation finishes, the same
lease is available and the native server has received no create or prompt. A
valid launch then sends its first prompt on the original runtime.

The extension scenario updates an existing managed OpenCode profile with
private inline configuration. After discarding the write responses, a
reconnected SDK client checks the saved overlay and revision against matching
and changed desired configurations. The scenario verifies the connected runtime
keeps its original configuration until restarted and the new runtime retains
the caller-owned MCP server. Before the first prompt on each runtime it reads
MCP readiness without starting a session or sending a model request. It
checks ready, disabled, and failed loopback servers, the omission of a
policy-denied server, and rejection of handles to closed and replaced runtimes.
The replacement's exact native permission asks
for one approval before fetching a loopback document. A sibling action on the
same server stays blocked. Both stock web tools are omitted from the primary
catalog, and attempted calls fail in the primary session and the overridden
`explore` subagent. The child receives its custom instructions and retains its
existing per-agent permission rules. Clearing the extensions and restarting
restores the original MCP tool and subagent and allows native webfetch again.

The session denial scenario runs two sessions on one OpenCode instance. One
launch denies a named MCP action and native webfetch on its first prompt.
Both attempted calls are blocked in that session and its Explore child. A
sibling MCP action stays available, and the ordinary session still invokes
both allowed tools. After a cold attach on one new runtime, the fixture
recovers both exact native IDs and verifies that their permissions still differ.

The child interaction case spawns one real OpenCode child and answers its
question and two permission requests through the exact parent. The parent's
own interaction list stays empty, and an unrelated root on the same runtime
cannot answer the child. An exact response receipt survives SDK reconnect.
Only the approved local write runs, and response retries leave the original
parent prompt and child unchanged. The parent receives an SDK interaction
invalidation while the child's question is pending.

The active child case holds three native OpenCode children and a parent reply.
Each parent sees only its own active children. The SDK interrupts one exact
child and observes its native cancellation report while the parent, sibling,
and unrelated child complete normally. An unsubmitted receipt is unknown,
an exact retry reuses its acknowledgement, and a fresh interrupt of the idle
child fails. A fresh SDK client recovers the acknowledgement after the runtime
closes without sending model input or starting another runtime.

To add the Grok MCP scenario, supply Grok Build 1.0.96 and Bun 1.3.13 for the
same architecture. The runner gives Grok a separate home and validates its
session-scoped MCP catalog against a disposable stdio tool. A fresh client
recovers an earlier replacement acknowledgement after a later live clear.
The lookup leaves the live catalog cleared, detects a conflicting candidate,
and distinguishes an unknown request from a retired runtime. The fixture
also recovers a discarded save by comparing two configurations with identical
catalogs and different private settings. After a daemon restart, comparison
leaves the runtime inactive. An explicit attach and approved tool call verify
the saved configuration. A plain session has no saved match, while an explicit
durable clear matches the empty list.

A separate scenario compares the tools Grok sends to child models for stock
and SDK-rendered Explore and Plan agents. The queue scenario holds a native
model response open, checks two exact queued input receipts before release, and
verifies each follow-up reaches the model in order. The fixture pins Grok's
queue behavior and leaves prompt combination disabled. After closing the
runtime, it checks that another queue request leaves the session inactive.
The custom subagent scenario checks the model's catalog on the first prompt
and runs the registered child with exact approval, checking its instructions
and the result sent to the parent model. It verifies a plain same-project
session stays on a separate runtime through explicit attachment, then executes
the replacement child after reattaching the original session and checks the
catalog after clearing its definitions. It also checks saved revisions and
the project's existing Markdown bytes.
The Grok web policy scenario compares native model tool catalogs with the web
tools inherited and disabled. It recovers the original launch after a daemon
restart, attaches the same native session on its non-default restrictive
profile, and approves one app MCP replacement call to a loopback document.
After that profile's policy changes, a cold Send resumes the same session
on the current saved revision with inherited tools.
The managed Explore scenario installs, updates, clears, and reapplies a
same-name project override. Each fresh attachment executes the native child
with exact approval and checks its instructions and returned result. The case
also verifies that the caller's `.claude` definition is preserved and becomes
active after clear, and that an external replacement is protected.

The Grok child approval case reuses one native tool-call ID for the parent
spawn and the child's MCP request. The SDK exposes the requests separately
and signals the exact parent to refresh. An unrelated root on the same
runtime cannot observe or answer the child's request. The denial reaches the
child without an MCP tool call, the parent receives the native denial result,
and a fresh SDK client recovers the exact response receipt.

The Grok root question case observes a keyed native question and verifies
the model waits for its answer. An unrelated root on the same runtime cannot
answer it. Single and multiple choices, a note attached to a choice, and a
standalone written answer reach the model. An exact response receipt survives
SDK reconnect. A later cancellation returns the native decline result, and an
exact retry sends no new model input.

```sh
TOKN_SDK_ARTIFACTS_DIR=target/sdk-test-artifacts \
TOKN_SDK_OPENCODE_BIN=/path/to/linux/opencode \
TOKN_SDK_GROK_BIN=/path/to/linux/grok TOKN_SDK_BUN_BIN=/path/to/linux/bun \
  scripts/test-sdk-docker.sh
```

To add the Codex scenarios, supply the official Codex
0.163.0-alpha.11 Linux musl archive for the test image's architecture. The runner
checks the pinned SHA-256 for ARM64 or AMD64 and extracts the complete package
with its resource directories. The named MCP status case checks an explicitly
attached thread with connected, disabled, and unreported MCP server names. It
verifies that a stale lookup leaves the closed runtime inactive, and that an
explicit attach recovers the same native thread on a fresh instance. Status
reads send no model requests.

The web search case checks that the first native model request inherits cached
search or omits it according to the saved profile, while the same local MCP tool
stays visible. The restrictive policy survives daemon restart and cold attach.
Saving Inherit leaves the live thread restricted until a cold send resumes the
same native thread on the updated profile. Codex configuration and project files
keep their original bytes.

The stock `view_image` cases compare inherited and disabled native tool
catalogs and verify that a qualified app MCP tool can return a synthetic image
on the same Codex thread after cold attach. Unrelated tools and cached web
search stay available. Saving Inherit restores the stock tool at the next
activation, and an enterprise requirement to keep `view_image` enabled
refuses the conflicting launch before model input. The runner installs the
enterprise requirement at the container's system configuration path for that
case and removes it when the case exits.

The managed MCP case verifies that a saved server can share a logical name
with a user-configured server and still get a distinct native name. The
loopback endpoints check that each route receives only its own headers. The
case recovers the saved configuration by exact comparison, then verifies
the same native thread picks up a rotated endpoint on a cold resume and
returns a harmless MCP result from that endpoint to the model. It also
checks that a collision with a user-owned native name prevents the managed
server from connecting or sending model input.

The managed child role case spawns a custom role, a managed replacement for
the stock explorer, and a caller-owned role. Its loopback model checks the
developer instructions in each native child request and the spawn result
returned to the parent. A second profile keeps the stock explorer, and the
managed profile recovers the same parent after a daemon restart. Clearing
the saved roles restores the stock explorer on a fresh instance. The
fixture also verifies revision fences and preserves caller config, role,
and project files.

The live child inspection case holds two native Codex children under separate
parents on the same runtime. Each SDK parent sees its own active child and
its native role and status. Releasing one child removes it from the roster
while the other stays active. A cancellation request is rejected without
changing the child, and inspecting a retired instance leaves Codex stopped
without sending model input.

The Codex child approval case checks the request on the native child through
the exact parent. Cancelling the approval interrupts only the child's turn,
leaves the requested command unexecuted, and retains a response receipt.

The Codex managed history case holds a response open and checks its live
text in the SDK, the terminal follower and a CLI export. It keeps readers
open while closing and replacing the runtime, then checks native paging
and verifies each prompt appears once in the full export.

The Codex restart receipt case subscribes before creation, pins the verified
key, sends a real follow-up with an image and releases the upload. The SDK
observer reports the outage once and follows the same bounded message window
on the replacement daemon. Both session locators read the serialized receipt
handle. Exact retries leave the runtime inactive,
and the same request ID rejects changed text or attachments before resolving
uploads. A new request resumes the same native thread on its current saved
profile and sends one model prompt.

The opt-in `external_writer` test needs a Codex build with
`thread/queue/add` and a shared native queue. Run it separately from the
pinned Linux cases with the same isolated home, SDK CLI and Codex executable
settings. One app server holds the first model turn open while the daemon
submits the same request ID twice through another server. The test checks
queue admission before releasing the first turn and observes a single
follow-up in both the model requests and the SDK timeline.

A delayed-history case uses a loopback Codex JSON-RPC fixture to control when
the rollout becomes visible to the real daemon. The SDK observes an accepted
first message before shutdown. After a restart, the subscriber receives the
verified key through its event stream without requesting a snapshot. The
passive receipt remains recoverable and the first message is sent once.

The Codex app tool case registers a namespaced function for one thread. A
sibling on the same runtime does not see it. The app reconnects, recovers
the observed call and exact response receipt, and supplies text that reaches
the model once. After a daemon restart, the same native thread recovers the
tool, and the retired observation cannot answer its new call. The SDK event
stream identifies the exact thread when a call arrives, is reserved for a
response, or retires on interruption. The app reads pending calls separately.
Reattaching through the SDK while a call is held keeps the same native thread,
runtime instance and pending call without replaying input.
The fixture checks event scope and keeps app callbacks separate from human
interaction hints. Interrupting a held call sends no further model input.
Codex config and project files are unchanged.

The live binding recovery case uses the same pinned Codex through the production
adapter and runtime coordinator. A test-owned event forwarder withholds one
sequenced hint for an outstanding app callback. The coordinator requires a fresh
baseline for each exact binding. Recovering the original thread preserves the
native callback and delivers its result once without resuming the thread or
replaying its input. The sibling must recover its own binding separately.

The coordinator overflow case uses separate event queues for the coordinator
and interaction service. It fills only the coordinator queue in one scheduler
turn and observes its lag. Both live bindings become unavailable for writes
while their ownership leases remain held. Recovery verifies the target thread
is still resident in the same Codex process. Its original callback completes
once while the sibling remains suspended.

```sh
TOKN_SDK_ARTIFACTS_DIR=target/sdk-test-artifacts \
TOKN_SDK_OPENCODE_BIN=/path/to/linux/opencode \
TOKN_SDK_CODEX_PACKAGE=/path/to/matching/codex-package-linux-musl.tar.gz \
  scripts/test-sdk-docker.sh
```

The Linux ARM64 ZCode queue case holds one native model response open while
the SDK queues an input hiding `Read` and `WebFetch`. It verifies exact receipt
recovery and a same-request conflict with changed tool names. The queued model
request omits only those two tools, and the next ordinary input sees both again
on the same native session.

A ZCode creation case hides `WebFetch` and `WebSearch` on the first prompt. A
same-runtime sibling and the new session's child see both tools, and the next
ordinary parent input sees them again. The fixture verifies the saved native
`Read` denial by attempting a local read in each scope. It matches the exact
native Queue admission, restarts the daemon, and recovers the saved receipt
with the original mask without sending another prompt.

The ZCode MCP creation case installs a local stdio replacement when creating a
session. Its same-runtime sibling retains both inherited servers. The fixture
waits for real `tools/list` responses and checks each model's catalog without
calling an MCP tool. The replacement survives a daemon restart on the same
native session. Saving inheritance leaves the live catalog intact, then a cold
attachment restores both configured servers. Native user and project settings
remain byte-identical.

The ZCode live MCP case explicitly applies the saved configuration to an idle
resident session. It refuses a busy target while a turn is held and a follow-up
is queued, then replaces and restores the target's catalog without restarting
the shared app-server. The target advances one native generation per apply,
and its sibling keeps its generation and inherited tools. A reconnected SDK
client recovers and retries the exact receipt without sending a model prompt.

The ZCode coordinator overflow case uses a pinned app-server and the private
SDK's saved MCP configuration. It overflows only the coordinator's event
queue, recovers the original loaded generation and catalog with different
saved settings, and verifies the sibling requires its own recovery. Applying
an explicit clear creates the inherited generation. A second overflow
preserves that generation and both inherited servers. Recovery sends no model
input and starts no further runtime.

The ZCode version recovery case delays the first version probe using a
test-only launcher. The original pinned app-server starts once and the
daemon verifies its version again before publishing capabilities. The
fixture then checks hidden-tool and MCP apply support on that runtime,
including the exact masked and restored native model catalogs and one
in-place activation that restores MCP inheritance without sending a prompt.

The ZCode form case uses an isolated stdio server and one-time approval
before each tool call. The SDK preserves field types, enum labels, and
optional defaults in the form, then sends exact accept, decline, and cancel
actions. The test verifies that an absent optional value stays absent,
receipts survive a client reconnect, a sibling cannot answer, and stopping
the native turn retires the form even if ZCode reannounces it.

The ZCode child control case holds two native background model streams under
an idle parent and verifies that a separate root cannot see or stop either
child. After Stop closes the first stream, native `SendMessage` resumes the
same child under a different execution ID. The test verifies that the old
receipt replays without stopping the new execution, an unused old observation
is rejected, and the new exact handle stops only the resumed stream. The
sibling completes normally on the original runtime and native generation.

The ZCode profile case launches a custom reviewer and a same-name Explore
replacement, and checks the independent stock general-purpose model
override. Two sibling sessions exercise a warm revision, rejection of a
stale write, and the distinction between native disk inheritance and
built-in-only mode. After a daemon restart it recovers both original
sessions without activating them, attaches them, and verifies the saved
profiles. It then clears built-in-only mode and verifies the original disk
profile on the same native session after another cold attachment. Native
files stay unchanged.

The Grok, Codex and ZCode MCP cases also inspect session capabilities before
and after runtime teardown. The checks verify the provider's available MCP
operations and confirm that discovery leaves model and MCP traffic unchanged
and keeps detached runtimes stopped.

Build the headless fixture from ZCode source revision
`a4b4445141eb7d3b3e99eada9292775383bfc44e` (`vendor/zcode`) on the host using
Node.js 24.14.0 and pnpm 10.33.2. Copy the source to a
disposable directory and use the upstream lockfile.

```sh
pnpm --filter '@zcode/cli...' install --frozen-lockfile --ignore-scripts
pnpm --filter '@zcode/cli...' build
```

Put the Linux Node executable at `bin/node` and copy `zcode.cjs`, `provider/`
and `THIRD-PARTY-NOTICES.md` from `apps/zcode-cli/packages/cli/dist/` to `agent/`
in the fixture, alongside the upstream license. Copy `koffi`,
`playwright-core`, `@napi-rs/keyring`, and `@napi-rs/keyring-linux-arm64-gnu`
from the installed dependencies into `agent/node_modules/`, preserving scope
directories and resolving package links. On ARM64 macOS, build the portable JS
with host dependencies, then extract the four runtime packages from their
lockfile-pinned tarballs. Verify the Linux ARM64 Node archive and npm tarball
integrities before packaging. Archive `bin/` and `agent/` at the
root of a gzip-compressed tarball. The runner checks both version banners and
records the supplied archive SHA-256 in the run evidence.

```sh
TOKN_SDK_ARTIFACTS_DIR=target/sdk-test-artifacts \
TOKN_SDK_OPENCODE_BIN=/path/to/linux/opencode \
TOKN_SDK_ZCODE_PACKAGE=/path/to/zcode-app-server-0.18.0-linux-arm64.tar.gz \
  scripts/test-sdk-docker.sh
```

See `scripts/test-sdk-docker.sh --help` for fixture and image settings. The
runner records the test image, native fixture and SDK executable identities
with the acceptance log under `target/sdk-docker`.

## Capture and replay

```sh
scripts/test-real-rpc.sh all --capture
cargo test -p tokn-interaction-tests
```

Capture is opt-in (`TOKN_CAPTURE_RPC_FIXTURES=1`). Review fixture changes before
committing. Paths, local endpoint addresses and Pi's entropy/timing fields are
normalized while preserving reference equality. Codex also replaces its
temporary home aliases and machine hostname. Native fields are retained;
authorization headers are never stored by the HTTP/WebSocket recording proxy.
String credential values exposed by native metadata are redacted as well.
Fixtures identify the native revision and scenario, with provider-specific
provenance beside each capture.

Network recordings reserve HTTP exchanges at request ingress and fill responses
in place so events cannot move before the mutation that caused them. Replay
matches native requests and gates events behind preceding mutations; every
captured mutation must be consumed. Observational polling may repeat. Pi and Codex use
an ordered bidirectional JSONL transcript and verifies request shape/order.

Real-process tests are explicitly ignored in ordinary Cargo runs: they require
prepared upstream builds or the documented Codex executable, and selecting them without their prerequisites fails
clearly. Replay runs in the normal workspace CI. The private test crate is not
published or included in crate-archive verification.
