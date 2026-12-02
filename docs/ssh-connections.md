# SSH connections

In Tokn Desktop, open **Machines → Add SSH machine**, enter an alias, and
choose **Connect**. The desktop remembers the alias after a successful
connection. Use the same alias from the CLI.

```sh
tokn-session runtime --ssh build-server list
tokn-session runtime --ssh build-server start "Project agent"
tokn-session runtime --ssh build-server stop <instance-id>
```

SSH connections use system OpenSSH on Unix. Verify the host key in OpenSSH
before connecting. Desktop shows the login prompts, and the CLI uses the
terminal for passwords, private-key passphrases, and keyboard-interactive
challenges. Tokn keeps your responses in memory for the current prompt.
Unattended CLI commands and automatic reconnects use non-interactive login.
If a Desktop connection needs sign-in again, choose **Reconnect** from its
connection settings.

Tokn first checks for a running supervisor or a compatible executable on the
remote account. For a clean host, the client downloads the SSH server asset
from its exact Tokn release, verifies its size and SHA-256, and transfers it
through the authenticated SSH connection. The host verifies the bytes before
publishing the executable under `~/.tokn/sessions/viewer/ssh/<release>/`.
Tokn launches it by absolute path. The remote account needs exclusive write
access to its home and Tokn directories, `sha256sum` or `shasum`, and permission
to forward to its own loopback interface.

Prebuilt hosts support macOS 13 or later and GNU/Linux with glibc 2.35 or
later on x86_64 and arm64. An existing compatible service can still
be used on a host without a prebuilt package. Source builds can reuse a
compatible `tokn-viewer-api` built from a checkout and available on the
remote SSH account’s `PATH`. `tokn-viewer-api ssh-info` prints the protocol
number without starting the supervisor.

The service holds an exclusive publication lock for the default workspace and
publishes a private authenticated viewer endpoint. The SSH client forwards that
endpoint to a private local socket. The viewer and CLI share the versioned
HTTP command and SSE event contract. Saved machine identity follows the alias
across tunnel reconnects. The viewer refreshes subscriptions when the live
stream recovers. Interrupted commands require an explicit retry.

A client can use a different Tokn release when its wire protocol matches the
running supervisor. A protocol mismatch reports both numbers and leaves the
supervisor running. Use a compatible client, or finish active work before
stopping the old supervisor and reconnecting to provision the desired release.

When the per-user daemon is running, SSH reaches the same runtime inventory
as Desktop and the local CLI through its own authenticated listener. An existing
default headless API can also serve SSH. With a cold host, SSH starts a headless
supervisor that owns the default workspace until it exits. To switch that workspace
to the daemon, finish active work and stop the headless supervisor first.
Closing the local tunnel releases the connection.
The remote operating system's login and service policies govern how long a
user process can remain active after logout.
