# SSH connections

In Tokn Desktop, open **Machines → Add SSH machine**, enter an alias, and
choose **Connect**. The desktop remembers the alias after a successful
connection. Use the same alias from the CLI.

```sh
tokn-session runtime --ssh build-server list
tokn-session runtime --ssh build-server start "Project agent"
tokn-session runtime --ssh build-server stop <instance-id>
```

SSH connections use system OpenSSH on Unix. Verify the alias in OpenSSH first
and configure key or agent authentication for a non-interactive connection.
The remote account needs a compatible `tokn-viewer-api` on its
non-interactive SSH PATH and permission to forward to its own loopback interface.
To install the binary from a Tokn checkout on the remote machine, run
`cargo install --path crates/viewer-api --locked` and make sure the install
directory is on that account’s SSH PATH. Tokn invokes the binary to start or
reuse a user-owned service.

The service holds an exclusive publication lock for the default workspace and
publishes a private authenticated viewer endpoint. The SSH client forwards that
endpoint to a private local socket. The viewer and CLI share the versioned
HTTP command and SSE event contract. Saved machine identity follows the alias
across tunnel reconnects. The viewer refreshes subscriptions when the live
stream recovers. Interrupted commands require an explicit retry.

A registered desktop or default headless API serves SSH from its existing
supervisor. With a cold host, SSH starts a separate user process that owns its
runtimes until it exits. Closing the local tunnel releases the connection.
The remote operating system's login and service policies govern how long a
user process can remain active after logout.
