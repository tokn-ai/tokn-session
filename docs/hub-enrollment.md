# Host enrollment

An enrolled computer accepts viewers that the [Hub owner](hub.md) trusts.
The connector owns the host’s keys, local endpoint and permission settings.
Viewers receive access to current and future machines through one device
approval. A trusted viewer never needs a separate machine code.

## Host from the desktop app

Open **Machines → This machine → Host this computer**. Enter the Hub URL,
display name and a single-use host enrollment code from `/admin`. Accept the
suggested machine name or supply 1–63 lowercase letters, digits or internal
hyphens. Enable **Allow remote agent input and file previews** to send messages
and [preview referenced project files](../apps/viewer/README.md#previewing-project-files)
from another device. Select **Start hosting**.

The app shares the connector identity with the CLI and takes an exclusive
ownership lock. Stop any existing connector first. A running external
connector is reported separately. On macOS the app can stop or remove a
verified background registration. Quitting the app stops app-owned hosting and
leaves the local session daemon running. To host again, use the quick switch.

## Host from the terminal

Start the per-user daemon and enter the host code at the prompt.

```sh
tokn-session daemon start
tokn-session-hub connect --daemon --hub https://hub.example.com \
  --name "Build computer" --machine build --allow-control
```

`--daemon` binds to the daemon’s authenticated hosted API. The connector
waits for the daemon if necessary and rebinds when the daemon restarts.
For a standalone `tokn-viewer-api --api-only`, omit `--daemon` and set
`--viewer-url` to a numeric loopback HTTP address if different from
`http://127.0.0.1:5558`. Supply the API’s `TOKN_VIEWER_TOKEN` to the connector
as well. That local token stays on the host.

For unattended setup the server’s OS user may issue a **host-only** code
after owner setup. This example enrolls a connector on the Hub machine.

```sh
tokn-session-hub host-code | tokn-session-hub register \
  --hub https://hub.example.com --machine build --enrollment-code-stdin
tokn-session-hub connect --daemon --allow-control
```

For separate machines, pipe the code through a private channel to
`register` or `connect` with `--enrollment-code-stdin`. Keep it out of
arguments and logs. `register` exits after saving the enrollment receipt.
Host codes expire after five minutes. The optional `--hub-ip` on the
connector lets a LAN host override DNS while keeping the HTTPS hostname.
Supply it on each run where needed.

## Reconnect and control access

`tokn-session-hub connect --daemon` reuses the saved Hub and permissions
under `~/.tokn/sessions/hub/`. Use `--state-dir` for a separate connector
profile. Changing the Hub of an enrolled profile is rejected. Protect the
entire [state directory](native-storage.md) and back it up as a unit.

- New connectors are view-only unless you specify `--allow-control`.
  Restart with `--allow-control=false` to disable agent input and live file previews.
- Runtime administration requires a current device grant, agent control and
  the host’s **Remote runtime management** setting. Inspect it locally with
  `tokn-session-hub runtime-management`. Change it with `--enable` or
  `--disable`. This permission allows configuring and launching executables.
- To withdraw device access, revoke the viewer in Hub administration. To stop
  sharing a host temporarily, stop its connector. Revoking a host permanently
  retires its registration.

## Open a machine

Use the owner passkey on Machines in a browser or obtain a **viewer code**
from the owner. In Desktop or Apell, select the Hub and enter your device
name and viewer code. For the installed local client, run
`tokn-session-hub client --hub https://hub.example.com --web-root /path/to/dist`
and open the local connection link it prints. Keep the link private. The
client remembers the selected host and can reopen it on the next run.

Only currently authorized machines appear. The display name and
`private:build` address label the machine. The viewer pins its UUID and
encryption key. A changed key blocks the connection. See
[encrypted Hub access](hub-e2ee.md) for transport and trust details.
