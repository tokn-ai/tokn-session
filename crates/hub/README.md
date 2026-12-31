# tokn-session-hub

Run a single-owner Hub for your session hosts. The owner manages passkeys,
enrolled machines and trusted viewing devices at `/admin`. One approval lets
a viewer open every machine on the Hub. Each host enforces its own input and
runtime permissions.

```sh
cargo install tokn-session-hub --version 0.1.1 --locked
tokn-session-hub serve --web-root /path/to/viewer/dist --public-url https://hub.example.com
```

Forward HTTPS and WebSocket requests to the loopback listener. Build the
matching Viewer separately, or use `serve --api-only` with your own UI host.
Follow the setup link in the server log and create an owner passkey.

On a host, obtain a single-use host code from the owner and run
`tokn-session-hub connect --daemon --hub https://hub.example.com`.
Plain `connect` uses a standalone loopback Viewer API. The installed `client`
opens a local browser endpoint and accepts a viewer code.

Run `tokn-session-hub qr` to open the saved Hub on your phone. The QR code
contains only the public HTTPS URL. Sign in on the phone with your owner
passkey or a viewer code.

Default state lives in `~/.tokn/sessions/hub/`. The server uses `state.sqlite`
and desktop clients have a separate `desktop-client/` profile. Use fresh
state when moving from a shared account Hub. See the
[Hub guide](https://github.com/tokn-ai/tokn-session/blob/main/docs/hub.md)
and [host enrollment](https://github.com/tokn-ai/tokn-session/blob/main/docs/hub-enrollment.md).
