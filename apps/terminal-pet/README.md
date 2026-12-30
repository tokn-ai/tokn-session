# Terminal Pet

`@tokn/terminal-pet` turns live activity from the local Tokn daemon into
an animated terminal companion. It shares the [pet SDK client](../pet/README.md#session-access)
with the supervisor and Discord worker.

It follows the Codex pet state vocabulary:

- `running`
- `needs_input`
- `ready`
- `blocked`
- `idle` when no current state lease is active

The pet keeps one state per observed daemon session. Its roster shows every active session
that fits, followed by sessions inferred Ready during the last five minutes.
The highest-priority session drives the large pet in automatic mode. Priority
is `needs_input`, `blocked`, `ready`, then `running`; overflow is reported
explicitly instead of silently disappearing. A manually selected session
remains visible when the roster overflows and drives the pet until automatic
focus is restored.

## Run

From this directory:

```sh
bun install
bun run start
```

The app builds the Rust pet client and session CLI with Cargo, then joins
the local daemon. To use prebuilt binaries, specify both paths.

```sh
bun run start -- --client-bin /path/to/tokn-pet-client --session-bin /path/to/tokn-session
```

- `q` or Escape quits the pet and leaves the daemon running.
- Up/Down or `j`/`k` selects a session, including recently completed work.
- `a` returns to automatic highest-priority focus.
- `c` clears the selected session's notification locally.
- Enter opens the composer for an observed session. Press Enter again to send
  or Escape to cancel. A focus change keeps the draft pinned to its original key.

Send checks the daemon's current input capability for that key. An explicit
request may start or resume the provider through the session service. The
terminal has no provider socket, bridge or fallback command. The host decides
which sessions are writable. A missing acknowledgement triggers one receipt
lookup with the same request ID. Check the conversation before trying again
when delivery remains unknown.

For fast art and animation iteration:

```sh
bun run dev
bun run snapshot
```

`dev` cycles through every state with multiple active and recent demo sessions,
then reloads when TypeScript changes.

## Rendering

The app automatically uses Kitty graphics in Kitty, Ghostty, and WezTerm, and
the Kitty local-file protocol in iTerm2 3.6 or newer. It falls back to truecolor
ANSI half-block pixels elsewhere. Image output is disabled inside tmux and
Zellij; the explicit Kitty overrides do not bypass that safety fallback.

Wide terminals use one graphical pet beside a focused-session detail panel and
the session roster. The panel shows why the focused session is in its current
state, the latest structured detail (such as a command, question, or error),
the activity age, and its working directory when available. Narrow
terminals suppress the artwork and spend the available rows on the roster.
Each row includes a state glyph, compact provider badge, session identity,
latest activity, and age, so the display remains useful without color. The
glyph carries the row state; the focus panel retains the full state wording
and explanation. Project labels use the working folder or recorded repository name.

Override detection with:

```sh
bun run start -- --protocol ansi
bun run start -- --protocol kitty
bun run start -- --protocol kitty_file
```

## Activity

The engine reports running state and outstanding questions. The terminal
uses normalized messages, tool calls, reasoning and errors for activity
labels and local notification timing. Recent completions remain visible for
five minutes or until `c` acknowledges the selected notification. Startup
and reconnect establish a baseline without restoring old notifications.

## Artwork

The checked-in Hachiware artwork is prototype-only fan art generated for local
iteration. Hachiware and Chiikawa belong to their respective rights holders.
Replace these frames with an original character before publishing or
distributing this project.
