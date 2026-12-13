# CLI reference

The command is `bot`. This page follows the command definitions in
`apps/cli/src/main.rs`; `bot --help` and `bot <command> --help` always show the
exact build you have.

```
bot [GLOBAL OPTIONS] <COMMAND>
```

Running `bot` with no command prints a hint to run `bot setup`.

## Global options

| Option | Env var | Default | Meaning |
| --- | --- | --- | --- |
| `--data-dir <PATH>` | `BOT_DATA_DIR` | OS app-data dir | Data directory |
| `--catalog-dir <PATH>` | `BOT_CATALOG_DIR` | built-in set | Directory of provider catalog `*.toml` files |
| `--secrets-backend <auto\|keyring\|file>` | `BOT_SECRETS_BACKEND` | `auto` | `auto` = an existing encrypted file, else the OS keychain (the file backend is chosen automatically only if `BOT_SECRETS_PASSPHRASE` is set; otherwise pass `--secrets-backend file`). The file passphrase comes from `BOT_SECRETS_PASSPHRASE` or a prompt |
| `--json` | | off | Machine-readable output (JSON, or NDJSON for `chat`) for `status`, `chat`, `bots`, `answer`, `approve`, `grants`, `schedules`, `email`, `mcp add`, `doctor`, `serve`, `backup`, `restore`, `providers list`, `secrets list`, `skills list`, and `channels telegram pair` / `status`. `host status`, `devices`, `revoke`, `standby`, `activate`, and `workflow` already print JSON; `--json` makes `host invite` print JSON instead of a QR. Errors always go to stderr as text |
| `--port <PORT>` | `BOT_PORT` | `47821` | Port `serve` binds on `127.0.0.1`; clients connect to it |
| `--url <URL>` | `BOT_URL` | | Full daemon URL for client commands (overrides `--port`) |
| `--allow-insecure-http` | | | Allow sending the API token over unencrypted HTTP to a non-loopback daemon |
| `--remote <ENDPOINT>` | | | Peer endpoint ID of a paired daemon (iroh). Conflicts with `--url` |
| `--version`, `--help` | | | |

`keychain` is accepted as an alias of `keyring` for `--secrets-backend`.

Commands that talk to a running daemon (`status`, `chat`, `bots`, `answer`,
`approvals`, `approve`, `grants`, `schedules`, `workflow`, `email`, `mcp add`, `token`,
`channels telegram pair`, and every `host` command except `join`) read the
API token from `BOT_API_TOKEN` when that variable is set, otherwise from
`<data dir>/api-token`. Use the same data directory as `bot serve`.
`--remote` reaches a paired daemon for `status`, `proxy`, `chat`, `bots`,
`answer`, `approvals`, `approve`, `grants`, `schedules`, `workflow`, `email`,
`channels telegram pair`, and `host invite`, `status`, `devices`, `revoke`,
`standby` and `activate`.
`bot --remote <ENDPOINT> proxy` opens the tunnel, prints its loopback `url` and `token` and keeps it
open until Ctrl-C (used by the [link measurement guide](../design/live-view-link-measurement.md)).
`host join`, `screen`, `admin`, `add`, `repair`, `upgrade` and `remove`,
plus `token`, `mcp`, `doctor` and `setup`, stay on this machine.
`screen`, `admin` and the SSH host commands still use the local daemon.

## Exit codes

Documented in `bot --help` and stable across client commands:

| Code | Meaning |
| --- | --- |
| 0 | OK |
| 1 | General error (also returned by `bot doctor` when any check fails) |
| 2 | Usage error |
| 3 | Daemon unreachable |
| 4 | Authentication rejected (or missing API token, or Host/Origin refused) |
| 5 | Not found |
| 6 | Request rejected (invalid input, conflict, `setup_required`, or a failing `bot email test` or `bot ha test`) |
| 7 | The run ended with an error or was cancelled |

## Commands

### `bot setup`

Interactive first-run setup (language, provider, key, model, first bot,
permission preset), or scripted when `--provider` is given.

| Option | Meaning |
| --- | --- |
| `--provider <ID>` | Provider id (`openai`, `cli:codex`, …); switches to non-interactive mode |
| `--base-url <URL>` | Makes `--provider` a custom OpenAI-compatible provider (requires `--provider`) |
| `--key-env <VAR>` | Environment variable holding the API key (API providers only; not used for `cli:<engine>`) |
| `--model <MODEL>` | Default model (first listed when omitted; requires `--provider`) |
| `-y`, `--yes` | Never prompt (required with `--provider`) |
| `--lang <en\|tr>` | Language of messages saved with the bot (default `en`) |
| `--bot-preset <general\|browser\|desktop>` | First bot preset (default `general`) |
| `--bot-name <NAME>` | First bot name |
| `--permission <read-only\|read-and-draft\|approve-destructive\|full>` | Default permission preset (default `approve-destructive`) |

### `bot serve`

Run the local daemon API on `127.0.0.1` until Ctrl-C or SIGTERM. Starts even
before a provider is configured, reporting `setup_required` until you run
`bot setup` or `bot providers add <ID>`.

| Option | Meaning |
| --- | --- |
| `--host` | Run as an always-on host (peer networking defaults on) |
| `--peer` | Enable paired remote API access over iroh |
| `--shutdown-grace <SECONDS>` | Time running tool steps get to finish on shutdown (default 10); then live runs are paused for the next start |
| `--owner-key-stdin` | Read the owner key (one line) from standard input, so it never appears in argv, a file or the environment |
| `--safe` (alias `--safe-mode`, or env `BOT_SAFE_MODE=1`) | Safe mode: chat answers without tools; tools, schedules, channels, MCP servers, apps, memory work, desktop and peer networking stay off. Nothing is deleted or changed. Cannot be combined with `--host` or `--peer`. See [Safe mode](troubleshooting.md#safe-mode-start-with-everything-off) |
| `--fake-provider` | Only in builds with the `fake-provider` feature: use a built-in echo provider (demos, tests) |

### `bot logs`

Read this computer's recent redacted operational logs, even while the daemon is stopped.
Output is always JSON lines. No network connection or secret-store access is needed.
Use the same `--data-dir` as the service. See [Troubleshooting](troubleshooting.md#recent-logs-and-a-support-bundle).

| Option | Meaning |
| --- | --- |
| `--follow` | Wait for new records; stop with Ctrl-C |
| `--level <trace\|debug\|info\|warn\|error>` | Show only this level |
| `--since <TIME>` | UTC Unix milliseconds, or an age such as `15m`, `2h`, `1d` |

### `bot doctor`

Check installation health (data dir writability and free disk space, config,
providers, daemon, browser, and more). Never prompts. Exits 1 when any check
fails.

| Option | Meaning |
| --- | --- |
| `--online` | Also test provider connections and peer relay reachability over the network |
| `--report <FILE>` | Write a redacted diagnostic bundle (JSON, no secrets) to this file |
| `--time-url <HTTPS_URL>` | Compare this computer's clock with the `Date` header of this https address and warn about a large difference (more than 2 minutes). Off by default: without it no request is made. If the address cannot be reached the check is skipped and never fails the doctor |

`--json` prints the checks as JSON.

### `bot browser install`

Download a checksum-verified Chrome for Testing into the data directory and start it once to
prove it runs. For a Linux computer with no browser the bot can use (a server, or Ubuntu where the
only Chromium is the snap package, which cannot run under the hardened service). The archive comes
from `storage.googleapis.com` over https and is pinned by version and SHA-256; nothing is unpacked
before it matches. It needs about 1 GB of free disk space and no root. The bot uses this browser
only when no Chrome, Chromium or Edge is installed on the system. Chrome for Testing does not
update itself; a newer Praxi ships a newer pin. On a host set up with `install-linux.sh`, run it as
the service's user: `sudo praxi browser install`. Settings > Diagnostics has the same action as an
**Install browser** button. `--json` prints `{"installed", "path", "already_there"}`.

### `bot cli status | install | login`

The coding CLIs (Claude Code, Codex, Antigravity, ...) **of the user that runs the command**: they
are looked up in that user's home folder and search path, which is what the app and the daemon do
too. On a server the user must be the one Praxi runs as, so use the installer's command, which
switches to it: `sudo praxi cli status`. Run as anybody else the command says so (*You are ubuntu,
but Praxi runs as praxi*) and shows the form to use.

| Command | Meaning |
| --- | --- |
| `bot cli status` | The user and home folder it looked up, then each CLI: installed or not, version, where it was found, signed in, not signed in, or "sign-in file found (not checked)". `--json` prints the same as JSON. It never reads a sign-in file, only whether it exists |
| `bot cli install <ENGINE>` | Run the engine's fixed installer as this user (the one the app's **Install on server** runs). An npm package installs with the npm on `PATH` (on a server set up by the installer: its Node.js in `/opt/praxi-nodejs`, global prefix `/var/lib/praxi/.npm-global`, no root); only when there is no npm at all, Node.js is fetched into the data folder first. Engines with only a copy-and-run command say so |
| `bot cli login <ENGINE>` | Start the CLI's own sign-in in this terminal (`claude auth login`, `codex login`, `agy`, `vibe --setup`, ...), with its answers and the link it prints, as this user |

`<ENGINE>` is the id shown by `bot cli status` (`claude`, `codex`, `cursor`, `opencode`, `agy`,
`qwen`, `copilot`, `kiro`, `kimi`, `qoder`, `vibe`, `goose`). See
[Coding CLIs on a server](remote-host.md#coding-clis-on-a-server-claude-code-codex-antigravity-).

### `bot backup create | verify | restore`

`bot backup create <FILE>` writes one passphrase-encrypted file with your bots, chats,
memory, skills, workflows, schedules and provider settings. It never overwrites an existing
file. `verify` decrypts and checks the file without touching the data directory. `restore`
unpacks it into this installation; stop the daemon first (it refuses while `bot serve` holds
the data directory or a daemon answers on `--port`). See
[Encrypted backup and restore](backup.md).

The passphrase comes from a hidden prompt, `--passphrase-file <FILE>` or
`--passphrase-env <VAR>` (the variable name); it is never a command-line value.

| Option | Commands | Meaning |
| --- | --- | --- |
| `--passphrase-file <FILE>` | all | Read the passphrase from the first line of a file |
| `--passphrase-env <VAR>` | all | Read the passphrase from this environment variable |
| `--include-secrets` | `create` | Also store API keys and tokens (encrypted) in the backup |
| `--include-secrets` | `restore` | Write the backup's API keys into the secret store (default: skip) |
| `--replace` | `restore` | Swap existing bots and chats for the backup (the old state goes to a `backup-*` folder) |
| `--allow-policy-relaxation` | `restore` | Accept a backup whose permission policy is more permissive |

### `bot restore <FILE>`

Restore a plaintext archive made by an older version. Stop the daemon first;
it refuses while `bot serve` holds the data directory or a daemon answers on
`--port`. Encrypted backups use `bot backup restore`. See
[Restoring older plaintext backups](backup-and-restore.md).

| Option | Meaning |
| --- | --- |
| `--replace` | Swap existing bots and chats for the backup; the old state goes to a `backup-*` folder inside the data directory |
| `--allow-policy-relaxation` | Accept a backup whose permission policy is more permissive than the current one |

### `bot status`

Show daemon health and version, uptime, and the number of pending approvals, and
verify the API token. Before a provider is configured, `bot status` reports
`setup required` and prints the next command to run (`bot setup` or
`bot providers add <id>`).

### `bot proxy`

Open a loopback HTTP proxy tunnel to a paired remote daemon and keep it open
until `Ctrl-C`. Requires `--remote <ENDPOINT>` (conflicts with `--url`):

```sh
bot --remote <ENDPOINT> proxy
```

`bot proxy` waits up to 20 seconds for the iroh tunnel to connect, then prints
the loopback `url:` and `token:`. **Security:** the printed token grants
desktop-role access to the paired host on every route (including `/v1/secrets`);
do not share or log it, pass it to tools via `BOT_API_TOKEN` rather than a
command-line argument, and press `Ctrl-C` as soon as you finish. Used by the
[live-view link measurement guide](../design/live-view-link-measurement.md)
(`BOT_API_TOKEN=<token> node scripts/tools/measure-live-link.mjs --url <url> --seconds 30`).

### `bot chat <BOT_ID> <MESSAGE>`

Send a message and stream the answer. `<BOT_ID>` is a bot UUID or its exact name
from `bot bots list` (names are case-sensitive).

| Option | Meaning |
| --- | --- |
| `--chat <CHAT_ID>` | Continue an existing chat instead of starting one |
| `--mode <steer\|queue>` | What to do if the chat has a running turn (default `queue`) |

### `bot chats`

List and export saved chats. Export is owner-only and uses the same Markdown
and JSON files as the desktop app.

| Subcommand | Meaning |
| --- | --- |
| `bot chats list [--bot <BOT_ID>]` | List chats (`<BOT_ID>` = UUID or exact name); `--json` prints the API array |
| `bot chats export <CHAT_ID>` | Write one chat to stdout. Options: `--format md\|json` (default `md`; global `--json` forces JSON), `-o, --output <FILE>` writes a private file (mode `0600` on Unix; an existing path or a symlink is refused) and `--force` replaces an existing regular file |
| `bot chats import <FILE> --bot <BOT_ID>` | Create a new chat from a version-1 JSON export (`<BOT_ID>` = UUID or exact name). Imported messages are untrusted history; tool steps and approvals are never executed |

Imported messages keep their `user` or `assistant` role but are marked with the
`imported` source and stored as untrusted content, so later egress and tool
use still ask. A file's tool steps and approvals are listed in one inert
`imported_note` message; they never enter the run or approval tables. Import
only accepts `format_version: 1`; malformed, newer or oversized files fail
with exit code 6.

### `bot bots`

| Subcommand | Meaning |
| --- | --- |
| `bot bots list` | List bots |
| `bot bots add <FILE>` | Create a bot from a profile TOML file |
| `bot bots engine <BOT> --mode native\|governed [--level LEVEL] [--workspace DIR] [--yes]` | Choose who runs the bot's file and shell actions (owner only) |

`bot bots engine` is the terminal version of the desktop's engine settings. `--mode governed`
(the default for every bot) lets Praxi run files and shell with its own tools and ask per
action. `--mode native` hands them to the bot's coding CLI (a `cli:<engine>` model): the CLI
changes files and runs commands itself in the workspace folder (`--workspace`, otherwise a
folder Praxi makes for the bot), at the approval level you pick with `--level` (`ask`,
`accept_edits`, `auto` or `full`), and Praxi does not see or control those actions. The command
prints that risk first and needs `--yes` before it changes anything. Codex always needs native
mode: a turn on a Codex bot that is still governed fails with `engine_needs_native`, whose message
names this command.

The owner-only actions (this one, creating a bot with a permission preset, tool list or CLI
model, deleting a bot, approvals) need this data directory's owner key. `bot` sends it for you
when it may read it: the daemon is the verified `bot serve` (or service) of this data directory,
run by your account, and the `owner-key` file is a regular file of yours that nobody else can
read. A daemon started by the desktop app keeps its owner key in memory only, so use the app for
those actions; against a daemon on another machine, run the command there. The key is never
printed or logged.

### `bot profile`

Share a bot as one file without secrets (see
[Bots and profiles](bots-and-profiles.md#sharing-a-bot-profile-files-and-the-template-gallery)).

| Subcommand | Meaning |
| --- | --- |
| `bot profile export <BOT_ID> [--out FILE] [--schedules]` | Write the bot's shareable profile (never overwrites a file) |
| `bot profile import <FILE> [--level LEVEL] [--model M] [--name N] [--computer-files] [--yes]` | Show what the profile may do; with `--yes` create the bot, never above `--level` (default `read-only`) |

### `bot import`

Bring MCP servers, skills and instructions from Claude Desktop and Claude Code, Cursor, VS Code,
Codex, OpenClaw, Hermes or a plain folder of skill and prompt markdown. A preview (will import /
skipped and why) always comes first. Servers arrive switched off; a secret value goes to the
secret store only after you confirm that one value (asked per value on a terminal, or
`--move-secrets`), and is never written as plaintext into a config. Only skills the scanner rates
low-risk are imported; others are left for `bot skills install`. `CLAUDE.md` / `AGENTS.md` are
added to a bot's instructions only with `--bot`. Chats, notes, API keys and sign-ins are never
copied. The desktop app has the same flow under Settings. `run` is done by the daemon, so with
`--server` it imports from the server's own files. The preview shows a server's whole command
line or URL (cut with `…` when very long) and only the size of an instruction file. `--folder`
may be any folder of that machine, but not `/proc`, `/sys`, `/dev` or a device path; links
inside it are not followed and very large files are not read.

| Subcommand | Meaning |
| --- | --- |
| `bot import detect [--from APP] [--folder DIR]` | Look for other apps' setups and show the preview; writes nothing. With a running daemon it shows exactly what `bot import run` would import (the daemon's own home folder, named in the first line); without one it scans this shell's home folder and says so |
| `bot import run [--from APP] [--folder DIR] [--yes] [--move-secrets] [--bot BOT_ID]` | Show the preview; with `--yes` import it through the daemon. `APP` is `claude`, `cursor`, `vscode`, `codex`, `openclaw`, `hermes` or `folder` |

### `bot approvals`

List pending tool approvals (call id, bot name, tool, short summary). `--json`
prints the same fields as a JSON array.

### `bot approve <TOOL_CALL_ID>`

Approve or deny a pending tool call.

| Option | Meaning |
| --- | --- |
| `--scope <once\|this_chat\|always\|always_category\|run_control>` | How far the approval reaches (default `once`); `run_control` only where the card offers it |
| `--deny` | Deny instead of approving |
| `--reason <TEXT>` | Reason given to the model; only with `--deny` |

### `bot answer <CALL_ID> <TEXT>`

Answer a pending question card.

### `bot grants`

| Subcommand | Meaning |
| --- | --- |
| `bot grants list <BOT_ID>` | List a bot's persisted "always allow" grants |
| `bot grants revoke <BOT_ID> --tool <NAME>` | Remove the grant of one tool |
| `bot grants revoke <BOT_ID> --category <NAME>` | Remove the grant of a permission category (`fs`, `shell`, ...) |

`--tool` and `--category` are alternatives; give exactly one.

### `bot usage`

Paid web calls (Firecrawl Cloud) whose settlement was never recorded, for example after
a crash, keep counting at their estimate until their spending window ends. Both
subcommands are owner-only.

| Subcommand | Meaning |
| --- | --- |
| `bot usage pending` | List those calls: call id, service, estimate, run |
| `bot usage reconcile <CALL_ID> --yes` | Clear one after checking the service's records show it was not billed. Adds a `usage` row with `cost_usd: 0` and `cost_source: reconciled`; the original rows stay. A settled call, an unknown id or a call of a run that is still active is refused |

### `bot schedules`

| Subcommand | Meaning |
| --- | --- |
| `bot schedules list` | List schedules |
| `bot schedules add <BOT_ID> <WHEN> <PROMPT>` | Add a schedule. `<WHEN>` is a phrase such as "every 15 minutes", "in 2 hours" or "her gün 09:00" (English or Turkish, parsed by the daemon). Options: `--name <NAME>` (default: the start of the prompt), `--tz <IANA_TZ>` (default UTC), `--chat <CHAT_ID>` (default: a chat named after the schedule) |
| `bot schedules rm <ID>` | Delete a schedule |
| `bot schedules run-now <ID>` | Fire a schedule now, in the background |

### `bot email`

Manage the e-mail accounts of the running daemon (see [email](email.md)). Changes apply to the next tool call.

| Subcommand | Meaning |
| --- | --- |
| `bot email list` | List accounts (never shows passwords) |
| `bot email add <NAME> <ADDRESS>` | Add an account (`--provider` defaults to `imap_smtp`). The name may instead be `--name <NAME>` (not both). Options: `--preset gmail\|outlook\|yahoo\|icloud`, `--imap-host` (port 993, TLS), `--imap-port`, `--smtp-host`, `--smtp-port` (465 with implicit TLS, 587 with `start_tls`), `--smtp-security implicit\|start_tls`, `--username` (when the login differs from the address), `--bot <NAME_OR_ID>` (only this bot) or `--all-bots` (one of the two is required), `--allowed-sender <ADDR>` (repeatable), `--password-env <VAR>` (hidden prompt when omitted) |
| `bot email add --provider agentmail --name <NAME> --bot <NAME_OR_ID>\|--all-bots` | Create an AgentMail inbox with **your own** AgentMail API key and add it as an account. Options: `--name-hint <TEXT>` (part before the `@`; default: the account name), `--domain <VERIFIED_DOMAIN>` (default: the shared `agentmail.to`), `--allowed-sender`, `--api-key-env <VAR>` (hidden prompt when omitted; the key is never an argument) |
| `bot email rm <NAME>` | Remove an account and its stored password or key. `--delete-inbox` also deletes the inbox at AgentMail (irreversible; off by default) |
| `bot email test <NAME>` | IMAP login and SMTP authentication, or the AgentMail key. Nothing is sent. Exit 6 when the check does not pass |

### `bot ha`

Set up Home Assistant on the running daemon (see [Home Assistant](home-assistant.md)). Owner-only; changes apply to the next tool call.

| Subcommand | Meaning |
| --- | --- |
| `bot ha status` | Show whether it is set up, the address, which bots may use it and the services allowed without asking (never the token) |
| `bot ha setup --url <URL>` | Check the address and the long-lived token against Home Assistant, save only if it accepts, and print the entity count. Options: `--token-env <VAR>` (hidden prompt when omitted; the token is never an argument), `--keep-token` (keep the stored token; only for the same address), `--allow <DOMAIN.SERVICE>` (repeatable: no card for that service) |
| `bot ha test` | Check the saved setup. `--url <URL>` with `--token-env <VAR>` tries an address that is not saved. Exit 6 when Home Assistant does not accept |
| `bot ha access` | Choose which bots may use it: `--all`, or `--bot <NAME_OR_ID>` (repeatable); with neither, no bot |
| `bot ha remove` | Remove the setup and the stored token |

### `bot providers`

| Subcommand | Meaning |
| --- | --- |
| `bot providers list` | List configured providers (`*` = global default). `--json`: array of `{id, default, enabled, kind: "api"\|"cli", model, key}` (`key` is the secret's name, never its value) |
| `bot providers detect-local` | Look for a local model server (Ollama, LM Studio, llama.cpp) on loopback and print what it found as JSON. Contacts only `127.0.0.1` |
| `bot providers add <ID>` | Add or update a provider. Built-in catalog IDs: `anthropic`, `deepseek`, `gemini`, `gemini-openai-compat`, `lmstudio`, `ollama`, `openrouter`. Options: `--base-url <URL>` (custom OpenAI-compatible provider), `--key-env <VAR>`, `--model <MODEL>`, `--no-test`; `--json` prints `{id, default, enabled, kind, model, key, tested}` and never the key |
| `bot providers test [ID]` | Test a provider's connection (the default provider when omitted); `--json` prints `{id, ok, models}` |
| `bot providers default <ID>` | Set the global default provider. Option: `--model <MODEL>`; `--json` prints `{default, model}` |

### `bot catalog`

Validate the curated model catalog, check its freshness, or compare it with a
provider model list (see [model catalog](model-catalog.md)). Offline by
default; `--live` and `update` are the only network calls (`--live` is opt-in; `update` fetches a signed catalog from a fixed https address and sends nothing about you).

| Subcommand | Meaning |
| --- | --- |
| `bot catalog check` | Validate `model_metadata.json`, the provider catalog entries, and optionally the docs table. Options: `--metadata <FILE>`, `--docs <FILE>`, `--max-age-days <DAYS>` (default 90), `--strict` (exit non-zero when stale) |
| `bot catalog diff <PROVIDER> [SNAPSHOT]` | Compare the committed catalog for a provider with a JSON or TOML model-list snapshot. Options: `--live` (query the configured provider with its stored key), `--metadata <FILE>` |
| `bot catalog update` | Download the signed, newer model catalog and install it if its signature is valid and it is not older than what you have. Option: `--check` (only report, install nothing) |
| `bot catalog auto-update on\|off\|status` | Switch the automatic daily update (default on) or show its state. `BOT_CATALOG_UPDATES=off` also disables it |
| `bot catalog render-docs` | Print the Markdown provider table generated from `model_metadata.json`. Option: `--metadata <FILE>` |

### `bot secrets`

| Subcommand | Meaning |
| --- | --- |
| `bot secrets list` | List secret names (never values). `--json`: array of names |
| `bot secrets set <NAME>` | Store a secret; value from `--value-env <VAR>` or a hidden prompt, never from the command line |
| `bot secrets delete <NAME>` | Delete a secret |

### `bot channels telegram`

| Subcommand | Meaning |
| --- | --- |
| `setup [--token-env <VAR>]` | Store the BotFather token (hidden prompt) and enable the channel; `--json` prints `{channel, configured, enabled, restart_required}` |
| `pair` | Print a one-time 6-digit pairing code (valid 10 minutes) from the running daemon |
| `status` | Show whether the channel is configured, running, and how many users are paired |
| `disable` | Turn the channel off (the token stays stored); `--json` prints `{channel, enabled, restart_required}` |

### `bot channels discord`

| Subcommand | Meaning |
| --- | --- |
| `setup [--token-env <VAR>] [--lang en\|tr\|de]` | Explain the steps, store the Discord bot token (hidden prompt), enable the channel and test the token; `--json` prints `{channel, configured, enabled, restart_required}` and the test result |
| `test` | Check the stored token with Discord and say in plain words what is wrong |
| `pair` | Print a one-time 6-digit pairing code (valid 10 minutes); send `!pair <code>` to the bot in a private message |
| `status` | Show whether the channel is configured, running, and whether an owner is paired |
| `disable` | Turn the channel off (the token stays stored) |

### `bot completions <SHELL>`

Print a completion script to standard output for `bash`, `zsh`, `fish`,
`powershell`, or `elvish`. After installing the script, open a new shell session,
type `bot` followed by a space, and press Tab.

#### Bash

```bash
mkdir -p "$HOME/.local/share/bot"
bot completions bash > "$HOME/.local/share/bot/bot.bash"
```

Add this line to `~/.bashrc`. If you use a login shell, make sure your login
profile sources `~/.bashrc`.

```bash
. "$HOME/.local/share/bot/bot.bash"
```

#### Zsh

```zsh
mkdir -p "$HOME/.zfunc"
bot completions zsh > "$HOME/.zfunc/_bot"
```

Add `fpath=("$HOME/.zfunc" "${fpath[@]}")` to `~/.zshrc` before `compinit`
runs. If your configuration does not yet initialize completions, add these
lines after setting `fpath`.

```zsh
autoload -Uz compinit
compinit
```

#### Fish

Fish loads `bot.fish` on demand from its completions directory. If you set
`XDG_CONFIG_HOME`, use `$XDG_CONFIG_HOME/fish/completions` in both commands.

```fish
mkdir -p ~/.config/fish/completions
bot completions fish > ~/.config/fish/completions/bot.fish
```

#### PowerShell

```powershell
$profileDir = Split-Path -Parent $PROFILE
New-Item -ItemType Directory -Force -Path $profileDir | Out-Null
bot completions powershell | Set-Content -Encoding utf8 (Join-Path $profileDir 'bot-completions.ps1')
```

Open the file at `$PROFILE` in your editor, creating it if needed, and add this
line.

```powershell
. (Join-Path (Split-Path -Parent $PROFILE) 'bot-completions.ps1')
```

#### Elvish

```elvish
bot completions elvish > ~/.bot-completions.elv
```

Add this line to your `rc.elv`. For its location, see the
[Elvish startup file reference](https://elv.sh/ref/command.html#rc-file).

```elvish
eval (slurp < ~/.bot-completions.elv)
```

### `bot man-pages <OUTPUT_DIR>`

Generate section 1 manual pages for `bot` and its visible subcommands, including
nested commands. Command names are joined with hyphens, as in
`bot-channels-telegram-setup.1`.

```sh
bot man-pages target/man
man -l target/man/bot-channels-telegram-setup.1
```

On macOS, use `man ./target/man/bot-channels-telegram-setup.1` to preview the file.

When building from source, run `cargo run -p cli -- man-pages target/man` from
the repository root to generate the same pages. For a package, set `DESTDIR`
to your staging directory and install the files under `usr/share/man/man1`.

```sh
install -d "${DESTDIR:?Set DESTDIR to the package staging directory}/usr/share/man/man1"
install -m 0644 target/man/*.1 "$DESTDIR/usr/share/man/man1/"
```

Once the package is installed, open the pages with `man 1 bot` or
`man 1 bot-channels-telegram-setup`.

### `bot skills`

Review, install and manage skills. These are local, explicit commands on this
machine; they are not daemon commands and never agent tools, so a bot cannot
install a skill.

| Subcommand | Meaning |
| --- | --- |
| `bot skills review <NAME>` | Print every file in full and its review fingerprint. Option: `--bot-id <BOT_ID>` |
| `bot skills trust <NAME> --reviewed <FINGERPRINT>` | Trust exactly the content `review` printed. Option: `--bot-id <BOT_ID>`. A later change needs another review |
| `bot skills install <SOURCE>` | Install from an `https://`/`ssh://` git URL, an https index (`--name <SKILL>`) or a local folder. Prints the risk report first. Options: `--rev`, `--subdir`, `--name`, `--accept <FINGERPRINT>` |
| `bot skills update [NAME]` | Re-fetch hub-installed skills, show what changed (new findings, risk, commit) and ask before replacing. `--accept <FINGERPRINT>` with a NAME |
| `bot skills uninstall <NAME>` | Remove the skill folder, its lock entry and its usage counters |
| `bot skills list` | Name, version, source, pinned commit, risk, usage; flags missing or locally modified skills. `--json`: array of `{name, version, source, commit, risk, used, state: "ok"\|"missing"\|"modified"}` |
| `bot skills sync` | Reinstall locked skills whose folder is missing, verifying the locked hash |
| `bot skills index validate <SOURCE>` | Check an index file or https URL against the [index format](../skills-index.md); non-zero exit on errors. Option: `--check-content` (fetches every entry, never installs, and compares its `sha256`) |

See [Skills: install a skill](skills.md#install-a-skill).

### `bot token`

Create or revoke scoped MCP credentials on the local daemon (see
[MCP server](mcp-server.md)). Prints JSON. Not available with `--remote`.

| Subcommand | Meaning |
| --- | --- |
| `bot token create --bot <UUID>[,UUID...]` | Store a credential and print its public id (never the bearer). `--bot` is required (comma-separated). `--scope <mcp:tasks\|mcp:computer>[,...]` (default `mcp:tasks`). `--ttl <DURATION>` (default `30d`; for example `12h` or `600s`; from 60 seconds to 30 days) |
| `bot token revoke <ID>` | Revoke a credential and cancel its running tasks |

### `bot mcp`

Manage the daemon's MCP servers (see [MCP servers](mcp-servers.md) and
[MCP server](mcp-server.md)).

| Subcommand | Meaning |
| --- | --- |
| `bot mcp add [OPTIONS] <PASTE>...` | Add servers from a paste: a server URL, a `claude mcp add ...` line, an `npx` / `uvx` command line, or MCP JSON (`{"mcpServers": ...}`). Quote the paste, or pass `-` to read it from stdin. Values in the paste (`-e KEY=value`, headers, `env`) go to the secret store, never the config. Put flags before the paste. `--name <NAME>` (default: derived from the URL or package). `--dry-run` shows what would be added and contacts nothing |
| `bot mcp serve --bot <UUID>` | Expose that bot as a scoped Praxi MCP server on stdio, using a token from `bot token create`. Loopback daemon only (not `--remote`). `--allow <tasks\|computer>[,...]` (default `tasks`; `computer` must be requested explicitly). `--token-id <UUID>` is the public id from `token create` when more than one credential matches (never a bearer token) |

### `bot host`

Manage the active host and paired devices (see [remote host](remote-host.md)
and [host operations](host-operations.md)).

| Subcommand | Meaning |
| --- | --- |
| `bot host join <TICKET>` | Pair this fresh installation with a desktop before starting the service. Local only |
| `bot host invite --role <phone\|desktop\|node\|host> [--ttl-secs <1-1800>] [--ticket-only]` | Create a single-use invite and print its QR and confirmation code. `--role` is required. `--ttl-secs` sets how long the invite stays valid (1 to 1800 seconds). `--ticket-only` prints only the pairing ticket, for scripts such as the one-command server setup |
| `bot host status` | Show host status (JSON) |
| `bot host devices` | List paired devices (JSON) |
| `bot host revoke <KEY>` | Revoke a paired device |
| `bot host standby` | Stop automatic components and persist standby ownership |
| `bot host activate` | Take ownership with an epoch above every known epoch. `--force` uses this installation's last local data; the command warns that newer changes on the other leader may be missing and that missed schedules can duplicate actions |
| `bot host screen [KEY]` | Let a paired desktop watch, and take over, this host's screen. Run it on the host; the grant survives restarts. Give a device key from `bot host devices`, or `--all-desktops` (exactly one of the two). `--view-only` watches without takeover or input. `--revoke` removes the grant |
| `bot host admin [KEY]` | Let a paired desktop send model keys, bots and settings to this host. Run it on the host. Give a device key, or `--all-desktops`. `--revoke` withdraws it. New desktop invites already grant this |
| `bot host add <TARGET>` | Install Praxi on your own Ubuntu/Debian server over SSH and pair it with this computer (idempotent; run it again to resume). `<TARGET>` is `user@server` or a saved name. `--ssh-port <PORT>` (default 22; not the daemon `--port`). `--key <FILE>` (otherwise the ssh-agent; passwords are not supported). `--name <NAME>` (default: derived from the address). `--yes` accepts a new host key without asking; a changed key is never accepted. `--no-desktop` skips the virtual display and desktop session |
| `bot host repair <TARGET>` | Re-run the install, migrating a plain `bot serve` install to host mode in place (data is kept and snapshotted first). Same target options as `add`: `--ssh-port <PORT>`, `--key <FILE>`, `--name <NAME>`, `--yes`, `--no-desktop` |
| `bot host upgrade <TARGET>` | Install this app's version on a server that runs an older one. Same target options as `add`: `--ssh-port <PORT>`, `--key <FILE>`, `--name <NAME>`, `--yes`, `--no-desktop` |
| `bot host remove <NAME>` | Forget a server and revoke this computer on it. `<NAME>` is a saved name or `user@server`. `--uninstall` also uninstalls Praxi on the server and keeps its data. `--purge` uninstalls and deletes the server's data, config and praxi user (conflicts with `--uninstall`); `--yes` skips the typed confirmation for `--purge`. `--ssh-port` and `--key` are the same as on `add` |

`add`, `repair`, `upgrade` and `remove` run in this terminal over SSH. They are
not daemon subcommands of their own, and `--remote` does not apply to them.

### `bot workflow`

Record, review, save, and replay workflows from successful runs (see
[workflows](workflows.md)). Prints JSON.

| Subcommand | Meaning |
| --- | --- |
| `bot workflow list --bot <BOT_ID>` | List saved workflows for a bot |
| `bot workflow show <NAME> --bot <BOT_ID>` | Show every step and parameter of a saved workflow |
| `bot workflow propose <RUN_ID>` | Print an unsaved workflow proposal from a completed run for review |
| `bot workflow save <FILE>` | Save a reviewed proposal JSON file (`--name <NAME>`, `--description <TEXT>`) |
| `bot workflow delete <NAME> --bot <BOT_ID>` | Delete a saved workflow |
| `bot workflow run <NAME> --chat <CHAT_ID>` | Replay a saved workflow in an existing chat (`--params-stdin` reads a JSON parameter object from stdin) |

### `bot self-update`

Update the Linux installation. Restart is separate; this command does not
restart a service. On other operating systems it prints a note to use the
platform installer and exits 0.

| Option | Meaning |
| --- | --- |
| `--check` | Show the available release without downloading or installing it. Conflicts with `--rollback` |
| `--version <TAG>` | Release tag (a leading `v` is optional). Conflicts with `--rollback` |
| `--rollback` | Switch to the previously installed version |
| `--prefix <PATH>` | Installation prefix (normally inferred from the installed executable) |

## Other binaries

- `bot-node`: the node-agent for controlling another machine (experimental, see
  the [FAQ](faq.md)). Commands: `join <bot-pair:...> [--name]`, `run`, `devices`;
  global `--data-dir`, `--relay <default|none|URL>` (default `default`) and
  `--display <X11>` (for example `:99`).
- `bot-desktop`: the Windows desktop app.
- `bot-eval`: offline and live evaluation runner (`crates/evals`, subcommands
  `run`, `compare`, `report`, `list`), including the
  [prompt-injection evaluation pack](security.md#prompt-injection-evaluation-pack)
  (`bot-eval run --tier 1 --filter inj- --repeat 3`; see
  [`evals/baselines/README.md`](../../evals/baselines/README.md)).

## The HTTP API

Everything the CLI and desktop app do goes through the daemon's HTTP API. The
OpenAPI description is in [`docs/api/openapi.json`](../api/openapi.json). Notable
routes without a CLI command: policy (`/v1/policy`), usage and cost
(`/v1/usage`), run control (`/v1/runs/{id}/cancel`, `/resume`, `/remember`),
provider reload, bot update/delete, and schedule update.
