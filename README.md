# tokn-session

Tokn is a session engine for reading and following agent conversations. The
[Viewer](#desktop-viewer) puts Pi, Codex, OpenCode, ZCode, Qoder, Grok Build,
WorkBuddy and DeepSeek Harness sessions in one inbox. Open a conversation,
follow the current turn, expand tools and earlier work on demand, or inspect
the source observations behind a reply.

Tokn can join a [shared provider daemon](docs/session-architecture.md).
Open a conversation started in another client without taking over its
runtime. The [source](crates/session-source/README.md) reads saved records
or an existing native stream. The [engine](crates/session-engine/README.md)
turns observations into immutable revisions. The
[session service](crates/session-service/README.md) shares history across the
Viewer, [Rust SDK](crates/sdk/README.md) and [CLI](crates/cli/README.md)
and handles explicit actions through verified connections. Read earlier
turns without losing the live edge. Use `show --format jsonl` to export
individual source observations.

The [pet supervisor](apps/pet/README.md), [terminal companion](apps/terminal-pet/README.md)
and [Discord publisher](apps/discord-pet/README.md) use the local daemon
through the same SDK. For a custom consumer, subscribe with the SDK and
read committed windows by session key. See the [session architecture](docs/session-architecture.md).

This development branch changes the wire formats. Build the Viewer, host and
SDK from the same checkout. See [performance measurements](docs/viewer-performance.md)
for what has been measured and where full reads are still needed.

## Installation

Version **0.1.1 is being prepared**. After it is published, install the CLI with
Rust 1.95 or newer and a C/C++ build toolchain:

```sh
cargo install tokn-session-cli --version 0.1.1 --locked
tokn-session list --source codex --limit 5
```

The package is named `tokn-session-cli`; its executable is `tokn-session`.
Optional services are installed separately:

```sh
cargo install tokn-session-hub --version 0.1.1 --locked
cargo install tokn-viewer-api --version 0.1.1 --locked
```

The Hub also needs OpenSSL development libraries and `pkg-config` on Linux
(`libssl-dev` and `pkg-config` on Debian/Ubuntu). Browser assets are built
separately. First install their Rust/WASM prerequisites:

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.126 --locked
cd apps/viewer
pnpm install --frozen-lockfile
pnpm run build
```

Pass the resulting `dist` directory through `--web-root`,
or use `tokn-session-hub serve --api-only` / `tokn-viewer-api --api-only`.
The desktop viewer is distributed separately from crates.io.

See [release preparation](docs/releasing.md) for package validation and the
publication procedure. From a source checkout, run:

```sh
cargo run -p tokn-session-cli -- list --source codex --limit 5
cargo run -p tokn-session-cli -- show --source pi <session-id>
cargo run -p tokn-session-cli -- resume --source dsh
cargo run -p tokn-session-cli -- list --source zcode --limit 5
cargo run -p tokn-session-cli -- list --source qoder --limit 5
cargo run -p tokn-session-cli -- create --source qoder --executor qoder "Summarize this project"
cargo run -p tokn-session-cli -- list --source grok --limit 5
cargo run -p tokn-session-cli -- create --source grok "Summarize this project"
cargo run -p tokn-session-cli -- create --source zcode --executor zcode "Summarize this project"
cargo run -p tokn-session-cli -- list --source workbuddy --limit 5
```

Desktop and `tokn-session runtime` share an on-demand per-user daemon. Managed
agents keep running when a client exits. Use `tokn-session runtime list` to find
an instance, `tokn-session runtime status <instance-id>` to inspect its sessions,
and `tokn-session daemon stop` to shut down the local host.

Rust applications can use the [Tokn Session SDK](crates/sdk/README.md) to
connect to that daemon, browse projects and session history, create and recover
sessions, and respond to native questions and permission requests.

Steer and Edit reuse a daemon-bound session. For standalone control, specify
the owning Codex App Server endpoint or edit the verified saved ZCode session.

```sh
tokn-session steer --source codex --endpoint unix:///path/to/codex.sock <session-id> "Focus on the failing test"
tokn-session edit --source zcode <session-id> "Summarize this project in three bullets"
```

The same actions are available in the `resume` screen. See the
[CLI guide](crates/cli/README.md) for the keys and runtime requirements.

## Native interaction libraries

Rust interaction contracts and native Codex, Pi, OpenCode V2, ZCode, Qoder ACP, Grok Build ACP, and DSH
adapters support managed runtimes. Attachment, model catalogs, delivery modes,
cancellation, and live interactions depend on the provider.
The core owns runtime identity and bounded receipts; native protocols remain
provider-specific. See [live interaction](docs/interaction-core.md) for usage,
capabilities, and current viewer integration.

## Desktop viewer

On Windows, open **Machines → WSL distributions** to browse and control
sessions in a Linux distribution. See [WSL setup](docs/wsl-connections.md)
for host installation and connection details.

`apps/viewer` is a Tauri and browser app that presents root sessions from all
eight providers in one searchable interface. It reuses the Rust session crates
directly rather than parsing CLI output and safely renders conversational
Markdown without allowing provider content to navigate the WebView. A local,
metadata-only index keeps its sidebar current without writing provider data.
Its message composer can send through the selected machine’s supported runtime.
ZCode uses the native Agent CLI for desktop creation and continuation of root
sessions.
Qoder and Grok Build use their native CLIs' Agent Client Protocol (ACP).

```sh
cd apps/viewer
pnpm install
pnpm run check
pnpm tauri dev
```

See [apps/viewer/README.md](apps/viewer/README.md) for build instructions and
architecture, and [docs/handoff.md](docs/handoff.md) for detailed current
implementation status.

## Remote hosts through a Hub

Run `tokn-session-hub serve` to [set up a Hub](docs/hub.md#set-up-the-hub).
Enroll each [host](docs/hub-enrollment.md) once. Use the owner passkey or
a single-use viewer code to open all your machines from a trusted device.
Run `tokn-session hub qr` to [open the Hub on a phone](docs/hub.md#open-the-hub-on-a-phone).
The Hub, connector and installed client share the default directory
`~/.tokn/sessions/hub/`. Viewer traffic is [encrypted](docs/hub-e2ee.md).
