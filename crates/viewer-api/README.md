# tokn-viewer-api

HTTP and SSE adapter for `tokn-viewer-core`, with optional static
hosting of the shared browser viewer. The package includes a Rust library and
the `tokn-viewer-api` executable.

```sh
cargo install tokn-viewer-api --version 0.1.1 --locked
tokn-viewer-api --api-only
```

The default API binds to `127.0.0.1:5558`. Non-loopback bindings require a
Bearer token through `TOKN_VIEWER_TOKEN` or `--token`; exact browser origins can
be allowed with `--allow-origin`. `--local` reads provider history without a
managed Relay child.

Frontend assets are built separately and are not embedded in the crate. Pass
`--web-root /path/to/viewer/dist` to serve a compiled viewer, or `--api-only`
to expose only the API. See the project's
[viewer guide](https://github.com/tokn-ai/tokn-session/blob/main/apps/viewer/README.md)
for the frontend build and local development commands.

On Unix, Tokn's SSH client can provision `tokn-viewer-api` from its own release.
`tokn-viewer-api ssh-info` prints the supported viewer protocol without starting
the service. `tokn-viewer-api ssh-bootstrap` reuses the default workspace's
registered supervisor or starts it with an authenticated loopback API. Clients
check the running supervisor's protocol before sending viewer commands. The
supervisor lives independently of the SSH connection. When Desktop or the CLI
has already started the per-user daemon, SSH uses that daemon's supervisor.
Host policies that
terminate user processes at logout can still stop it.

The default-index HTTP server registers the same supervisor for SSH access.
It retains its configured HTTP listener and credentials, and publishes a
separate private endpoint for SSH. A second default-index server reports the
existing owner. An explicit separate `--index-path` starts an isolated server.
