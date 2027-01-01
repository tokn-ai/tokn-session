# Pet Supervisor

`@tokn/pet` shares one local Tokn daemon connection across an interactive
terminal worker and any number of Discord workers. Rules route individual
`PetEvent` values into bounded queues in the same Bun process.

## Session access

The private [Rust client](client/src/main.rs) uses the [SDK](../../crates/sdk/README.md)
to connect to the user's daemon. It starts Tokn if needed. Simply observing
a conversation never starts or resumes a provider. The default launch builds
the client and CLI with Cargo. To use prebuilt binaries, pass both paths.

```sh
bun run start -- --client-bin /path/to/tokn-pet-client --session-bin /path/to/tokn-session
```

The client subscribes before reading active sessions. It reads committed
windows when the daemon reports changes, emits visible observations and
reports current running and input state. A fresh connection establishes a
baseline. Old conversations and messages accumulated during a disconnect
are not published. An undated event needs an observed append boundary or
a newly created session. The client remembers up to 128 recent sessions.
This is live activity with bounded deduplication, not an archival export.
Use `tokn-session show --format jsonl` for a historical export.

Only the terminal worker requests input access. The selected opaque key
is passed back to the daemon on Send. Stopping a pet leaves the daemon and
provider sessions running. If the daemon stops, the pet passively waits for
it to return. Host storage paths and runtime settings belong to the daemon.

## Initial configuration

The three apps and their shared client form a Bun workspace. Running
`bun install --frozen-lockfile` from this directory installs the entire
pet workspace using `apps/bun.lock`.

Copy the checked-in example:

```sh
mkdir -p ~/.tokn/pet
cp pet.example.yaml ~/.tokn/pet/pet.yaml
```

The example routes:

- all visible activity and session state to the terminal worker, preserving its full state model
- root user messages and final assistant messages to Discord only when
  `session.project.repository_name` matches `volty*`

Configure Discord first if needed:

```sh
cd ../discord-pet
bun install --frozen-lockfile
bun run login
```

Then run the supervisor:

```sh
cd ../pet
bun install --frozen-lockfile
bun run start
```

Use `q` or Escape in the terminal worker to stop the whole supervisor.

## Configuration

The default file is `~/.tokn/pet/pet.yaml`:

```yaml
version: 1

workers:
  terminal:
    type: terminal

  discord_volty:
    type: discord
    config: ~/.tokn/pet/discord.yaml

rules:
  - forward_to: [terminal]

  - forward_to: [discord_volty]
    when:
      root_only: true
      repository_names: ["volty*"]
      event_types: [message]
      roles: [user]

  - forward_to: [discord_volty]
    when:
      root_only: true
      repository_names: ["volty*"]
      event_types: [message]
      roles: [assistant]
      deliveries: [final]
```

All fields inside `when` are ANDed. Values in one array are ORed. Every
matching rule forwards, and each target receives an event at most once even
when several rules match. An event with no matching rules is dropped.

Supported match fields:

- `providers`
- `event_types`
- `roles`
- `deliveries`
- `repository_names`, with case-insensitive `*` and `?` globs
- `root_only`

Repository routing uses the recorded Codex repository name for the exact
admitted session. A missing name never matches a repository rule. A checkout
folder name or an arbitrary remote URL cannot enable forwarding.

Multiple Discord destinations are separate workers:

```yaml
workers:
  terminal:
    type: terminal
  discord_team:
    type: discord
    config: ~/.tokn/pet/discord-team.yaml
  discord_private:
    type: discord
    config: ~/.tokn/pet/discord-private.yaml
```

Each Discord config provides its own credentials, channel, and persistent
thread map. The default `discord.yaml` retains `discord-state.json`; custom
files such as `discord-team.yaml` use `discord-team-state.json`.

## Worker behavior

Each worker has `start`, `handle`, and `stop` lifecycle methods. Events are
processed serially per worker, while different workers progress independently.
Each worker can queue 256 events by default. When a queue fills, the
supervisor waits for space before accepting the next event. Terminal input
receipts can still arrive while a worker is busy. A handler failure
is reported and isolated so later events can still be processed.

Override the queue size with:

```sh
bun run start -- --queue-capacity 512
```

## Verify

```sh
bun run check
bun run start -- --help
bun run test:daemon
```

The Unix daemon smoke test uses a temporary home, synthetic Pi and Codex
sessions and a fake Discord API. It also stops and restarts the test daemon
to verify that reconnecting never publishes old messages.
