# Tokn session daemon

This library provides the per-user host for managed agent processes, attached
connections, session bindings, pending interactions, and Viewer events. Both
the CLI and native Desktop executable include it. Each can start a headless
instance by relaunching its own executable with the `daemon` argument. An
existing daemon can serve clients launched from either installation. On Unix
it also publishes a dedicated Viewer endpoint for SSH and Windows WSL clients.

```sh
tokn-session runtime list
tokn-session daemon start
tokn-session daemon
tokn-session daemon stop
```

`daemon start` starts or reuses the background daemon and returns once it
is ready. `runtime list` also starts it on demand. To supervise
the host yourself, run `tokn-session daemon` in the foreground before
connecting clients. A single per-user lock fences competing hosts. Background
launches start a separate Unix session or a detached Windows process with
its own process group and closed terminal streams. Quitting a client leaves
the host available to other clients. A Windows launcher inside a job that
terminates its children on close can start the daemon when that job permits
breakaway. For job hierarchies that require all descendants to terminate
together, start the daemon outside the managed job. [Windows job lifetimes](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)

The private registration under `~/.tokn/sessions/viewer/daemon-control.json`
contains the current loopback port and credential. Clients verify a challenge
before using that credential. The Hub connector uses a separate listener and
token. Each Codex human-command decision travels through an OS-verified
channel to the focused native Desktop window.

`tokn-session daemon stop` requests an orderly shutdown and waits for the
endpoint to retire after the host releases managed runtimes and connections.
