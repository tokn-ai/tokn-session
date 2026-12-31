# Open WSL sessions in Windows Desktop

In Windows Desktop, open **Machines → WSL distributions** and choose **Open**
next to a distribution. **Refresh** updates the list. Desktop reopens the
last successfully connected machine at startup. **Disconnect** returns to
Machines and leaves the Linux host running.

Use matching Tokn builds on Windows and Linux. In the distribution, install
the CLI for its default Linux user. From a source checkout run

```sh
cargo install --locked --path crates/cli
```

Desktop starts the daemon on demand with `tokn-session daemon start`.
The launcher checks `~/.local/bin`, `~/.cargo/bin` and the non-interactive
Linux `PATH`. To use a development binary or your shell's environment, start
the daemon yourself from the WSL checkout before opening the distribution.

```sh
cargo run --locked -p tokn-session-cli -- daemon start
```

One supervisor owns the default workspace. Desktop reuses the registered
Viewer endpoint of a running daemon or standalone Viewer API. The Linux
daemon owns the session index, history, provider connections and actions.
With the same Linux user and Codex home, the [shared Codex profile](viewer-rpc-runtimes.md#codex-cli-daemon)
lets Tokn and ordinary `codex` commands use the same Codex app-server.
The Linux host automatically joins active threads on that daemon for
streaming events and leaves the subscription when the turn settles.
Windows shows **Following** for native history without a control binding.
Opening saved history uses read-only turn pages. The Windows connection uses
the hosted Viewer permissions. [Private Codex command review](viewer-rpc-runtimes.md#private-codex-command-review)
requires a trusted Desktop process on the Linux host.

## Connection and recovery

Desktop lists installed distributions with `wsl.exe --list --quiet`.
Opening one runs a fixed bootstrap as that distribution's default user.
Only the distribution name is saved. The native Windows client reads the
private Viewer registration, verifies each IPv4 loopback connection before
sending its bearer, and checks the instance and Viewer protocol. It uses
the [hosted HTTP commands and SSE events](viewer-api.md). No Hub account,
SSH server, public listener or provider socket forwarding is required.

If the stream drops, Desktop rediscovers the host and refreshes subscriptions.
Check the outcome of interrupted commands before retrying. If a host fails
to open, check the distribution name in PowerShell, run `tokn-session daemon
start` inside it, and check [WSL localhost forwarding](https://learn.microsoft.com/en-us/windows/wsl/networking).
An older supervisor may lack the connection identity check. Finish active
work before stopping it and starting the matching host.
