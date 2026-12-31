# Tokn viewer connection

Native clients share the hosted Viewer HTTP and event API. On Unix, OpenSSH
bootstraps the remote service and forwards it to a private Unix socket.
On Windows, the WSL client discovers distributions through the system
`wsl.exe`, reads the selected host's private registration and authenticates
each loopback connection. Closing either connection leaves the host and its
agent runtimes running.

To exercise the native Windows transport from WSL, install the Rust
`x86_64-pc-windows-gnu` target and its MinGW linker. Run
`cargo build --locked -p tokn-session-cli` followed by `scripts/test-wsl-viewer.sh`
from the repository root. This stages a sample Codex conversation in a
temporary Linux home, checks passive history, events and reconnection,
then shuts down the test daemon.
