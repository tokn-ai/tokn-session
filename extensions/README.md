# Provider input extensions

This directory contains optional provider-side bridges for sending user input
to an already-running agent session.

Each provider owns its extension implementation and lifecycle:

- `pi/` contains the Pi session bridge.
- `codex/` contains an isolated cross-platform experiment for the Codex App
  private IPC router. It is not connected to Terminal Pet yet and requires
  callers to pass an explicit Unix-socket or Windows-pipe endpoint.

Provider wire contracts shared with clients live below the provider directory's
`lib/` folder so Pi does not mistake them for standalone extension entry points.

These experiments run independently of Tokn's session reader. Terminal Pet
sends through the daemon SDK. A provider extension can expose a local input
endpoint for the process that loaded it, with a session-scoped descriptor
identifying the owning process.

These extensions are opt-in. They run inside the provider process with that
process's permissions, so only load code you trust.
