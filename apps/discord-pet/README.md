# Discord Pet

`@tokn/discord-pet` uses the [pet SDK client](../pet/README.md#session-access)
to mirror new messages from root sessions on the local Tokn daemon. It
creates one public thread per daemon session key. Only visible, finished user
messages and final assistant replies are published. Startup and reconnect
establish a baseline without reposting old conversations.

By default this standalone worker sees all providers on the machine. To
limit publishing to particular repositories or providers, use the
[supervisor's routing rules](../pet/README.md#configuration).

Commentary, reasoning, tool activity, and child sessions are not published.
The app uses Discord's REST API, so it requires no privileged gateway intents.

## Configure

From this directory:

```sh
bun install
bun run login
```

Login first walks through installing the application to the target server and
waits until the bot appears in the server member list. It then explains where
to obtain the bot token, server ID, and channel ID, hides the token while
typing, validates the installed bot and destination through Discord, and writes
`~/.tokn/pet/discord.yaml` with owner-only permissions. It asks before
replacing an existing configuration.

The installation phase uses the Developer Portal's **Installation** page:

1. Enable **Guild Install**.
2. Select **Discord Provided Link**.
3. Add the `bot` scope to the Guild Install defaults.
4. Grant the permissions listed below and save the changes.
5. Open the install link, choose **Add to server**, and select your server.

The resulting file has this shape:

```yaml
bot_token: "replace-with-the-bot-token"
guild_id: "123456789012345678"
channel_id: "234567890123456789"
bot_username: "validated-bot-name"
```

`bot_username` records the identity returned by Discord during login. Older
configuration files without it remain valid.

Use a custom location when needed:

```sh
bun run login -- --config /path/to/discord.yaml
```

The bot needs these permissions in the target text channel:

- View Channel
- Send Messages
- Create Public Threads
- Send Messages in Threads
- Read Message History
- Embed Links

## Run

```sh
bun run start
```

The default launch builds the Rust client and CLI with Cargo and joins the
local daemon in read-only mode. To use prebuilt executables or a custom file,
supply their paths.

```sh
bun run start -- --client-bin /path/to/tokn-pet-client --session-bin /path/to/tokn-session
bun run start -- --config /path/to/discord.yaml
```

Thread mappings are stored beside the configuration, so later turns continue
in the same Discord thread after a restart. The default `discord.yaml` uses
`discord-state.json`; named configs such as `discord-team.yaml` use
`discord-team-state.json`. Long messages are split using Discord's UTF-16
limits, all mentions are disabled, and transient API errors and rate limits
are retried.

## Verify

```sh
bun run check
bun run start -- --help
bun run login -- --help
```
