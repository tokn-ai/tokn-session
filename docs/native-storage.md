# Native storage

The desktop, CLI, and native services share one default root:

```text
~/.tokn/sessions/
  index.sqlite
  hub/
    host.json
    host-enrollment.json
    client.json
    client-hosts.json
    client-noise.key
    host-access.json
    host-enrollment.key
    host-noise.key
    state.sqlite
    desktop-client/
      client-hosts.json
      client-noise.key
  viewer/
    preferences.json
    machines.json
    reader.json
    rpc-runtimes.json
    rpc-leases/
    session-leases/
    managed-sessions.json
    session-creations.json
    session-creation-routes.json
    managed-pi-<request-id>.lease
    import-state.json
```

Files appear only when their owner needs them. `index.sqlite` stays in its
existing location with its SQLite and indexer siblings. Host state, the CLI
client, and the desktop client retain separate identities and trust records. Display replicas remain in memory and reading markers stay
in WebView/browser storage. Provider session histories remain at provider-owned
locations. Browser preferences and bookmarks stay origin-local browser storage.

`tokn-session-storage::SessionPaths` defines native defaults. Explicit CLI
`--state-dir`, `--state-path`, `--index-path`, and key-file options still take
precedence. Deployments using `/var/lib/...` keep their configured paths.

## Desktop preferences

Desktop bootstraps native viewer preferences and machine bookmarks before the
workspace starts. Existing native files win over WebView imports. Missing files
import recognized legacy preferences once, or receive versioned defaults.
An import marker prevents a later deleted native file from resurrecting old
WebView choices; after successful import, missing files receive defaults.
Malformed, unsupported, oversized, or unsafe native files produce an error and
are retained. Writes are bounded, locked, private, and atomic. Pending edits stay
visible if saving fails, with an explicit Retry action.
Native preference events synchronize windows in the same app process.
Revision and write IDs distinguish delayed local save responses from later
writes by another window, even when both writes contain identical values.
Independent dev/installed processes read the shared files at startup; this change
does not watch preference files for live updates between those processes.

Reader settings default to native inspection off when `reader.json` is missing.

## Hub profiles

`serve` stores the owner, public origin, machine registrations and device
grants in `hub/state.sqlite`. `host-code` uses that same database.
`--state-path` selects another database for either command.

`register` and `connect` store a version 2 host profile, two private keys,
a Hub enrollment receipt and the version 3 runtime policy. The installed
`client` keeps its own address, machine pins and device identity. The desktop
client uses `hub/desktop-client/`. Machine display names and current access
come from the Hub’s roster. A saved pin prevents undetected key changes.

Use `--state-dir` to run a separate connector or client profile. Back up each
directory as a unit with services stopped. Old shared databases, machine
pairings and paths outside the current default are never imported. Start
with a new directory and [enroll again](hub-enrollment.md) when retiring a
shared installation.
