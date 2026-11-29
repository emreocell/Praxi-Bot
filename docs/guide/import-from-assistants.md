# Import from other assistants

Praxi can read setups you already have in Claude, Cursor, VS Code, Codex,
OpenClaw, Hermes, or a folder you choose, and copy what is safe into Praxi
(nothing is sent to the network during the scan).

## Open the import screen

- **Settings → General → Start-up and shortcuts → Import from other
  assistants** (card with **Look for setups**).
- First-run wizard: link at the bottom of an early step.
- **New bot → Import from file** imports a single exported profile instead; see
  [Bots and profiles](bots-and-profiles.md).

The import screen explains what it reads, shows which apps it found, and lets you
tick what to bring over. **Import** applies the choices through the local daemon;
`bot import detect` and `bot import run` do the same from the terminal (see
[`bot import`](cli-reference.md#bot-import)).

Praxi never overwrites bots or keys without asking. Secrets can stay in the other
app's store unless you choose to move them.

## From the terminal (`bot import`)

`bot import detect` scans **your** home folder (the `HOME` of the process that
runs the command) and writes nothing. `bot import run` shows the same kind of
preview, but `--yes` applies imports **through the daemon**, which scans **that
service's** home (on a server: the `praxi` user, not your SSH login). Use
`--server` only when you mean the paired host's files. Compare the paths in the
preview before you confirm.

The preview may say that secret values will go to the secret store. That happens
only when you confirm each value on a terminal, or when you pass **`--move-secrets`**
with `--yes`. In a script (no TTY), secrets named in MCP configs are left out
unless you add `--move-secrets`; the command then lists what was skipped.

Imported MCP servers arrive **switched off**. Chats, sign-ins and API keys are
never copied. Skills rated higher than low risk are skipped with an install hint;
see [`bot import`](cli-reference.md#bot-import).