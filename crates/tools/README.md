# Host tools

Use **Settings → Tools** in the local desktop viewer or run:

```sh
tokn-session tools list
tokn-session tools list --json
tokn-session tools install codex
tokn-session tools update codex
tokn-session tools remove codex
```

The inventory has three groups. **Tokn** contains the session CLI and relay.
**Agents** contains provider executables such as Codex and Pi. **Common tools**
contains Node.js, npm, Git, ripgrep, additional utilities and registered MCP
endpoints. Within each group, executable copies are labeled by their source.

| Copy | Where it comes from | How to change it |
| --- | --- | --- |
| Bundled | Executable packaged in Tokn’s tool resources | Update the Tokn distribution |
| Managed | A verified copy installed by Tokn in the host’s private tool store | Update or remove it in Tools or the CLI |
| External | An executable found on PATH, explicitly configured, or supplied by another app | Use its original installer |

Each executable has a path and, when available from package metadata, a version.
For Node.js, Tokn reads the version from the Windows executable, a runtime
manifest that names the binary, or the release header in its installation.
Copies without matching metadata show an unknown version.
The default for new automatic launches follows the provider executable override,
managed copy, bundled copy, then PATH order. Codex can also use the CLI
inside ChatGPT on macOS. A saved runtime profile or explicit CLI executor can
select a different launcher. Desktop reads the daemon's inventory, including its saved profile paths, executable
overrides, and PATH. The CLI lists tools in its own shell environment.
Discovery reads local files without starting agents.

**Install with Tokn** adds a separate copy even when an external or bundled
copy already exists. The platform catalog provides native Codex and OpenCode
releases and Pi and DSH npm installations on supported hosts. The npm recipes require Node.js
and npm. After replacing the Node installation used by Pi or DSH, update its
Tokn copy to rebuild its launcher with the current Node path. Tokn checks the upstream artifact digest and the executable version
before activating a new generation under `~/.tokn/sessions/tools`. A failed
update preserves the current generation. Running tools retain the generation
they started with until their lease ends.

## Additional utilities and MCP servers

For commands outside the built-in catalog, the local host can declare a command
name or absolute executable path in `~/.tokn/sessions/external-tools.json`
(mode `0600` on Unix). Multiple entries can share an ID. Remote MCP endpoints
appear as read-only inventory entries. Listing an endpoint does not contact it
or register it with an agent.

```json
{
  "commands": [
    { "id": "example-mcp", "name": "Example MCP", "command": "example-mcp" }
  ],
  "endpoints": [
    { "name": "Example service", "url": "https://example.invalid/mcp" }
  ]
}
```
