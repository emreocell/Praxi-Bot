# Bots and profiles

A **bot** is a named assistant with its own persona, model choice, tool set and
permission rules. You can have many: for example a cautious "Researcher" that
only browses, and a "Operator" that may touch files. Each bot has its own chats
and its own "always allow" grants.

A bot is defined by a **profile**: a small TOML file (or the same structure as
JSON).

## Create a bot

```sh
bot bots add mira.toml
# bot created: 3f1c... (Mira)
bot bots list
```

`bot bots add` sends the file to the running daemon (`bot serve` must be up).
The desktop app has a bot form that writes the same structure.

![The New bot window](images/en/new-bot.webp)

Edit a bot from its panel with the pencil button. Everything is on one page; the section list on the left jumps to each part:

![The bot editor: identity, instructions, model, where it runs, access, tools and apps, memory, spending limits and advanced options on one page](images/en/bot-editor.webp)

The bot panel shows what the bot is doing now and keeps its Activity, Automation, Library and Tools in tabs:

![A bot's panel: its status, New chat, and the Activity, Automation, Library and Tools tabs](images/en/bot-panel-activity.webp)

## Saved browser sessions

Open a bot's **Tools** tab and choose **Sign in manually**. A separate managed
browser opens on the computer running the bot. Navigate to the site and sign in
there, then choose **Done signing in**. Praxi has no password form and disables
the browser's password-saving feature. During manual sign-in, this bot's browser
tools are paused and its browser live view is detached.

Cookies and site data stay in this bot's profile across browser restarts and
headed/headless mode changes. Profiles are never shared between bots. On
signed-in sites the bot can act as you; existing approval rules still apply.
The Balanced-mode shortcut for anonymous browsing does not cover saved accounts.

The tab shows profile size and domains with saved cookies. A cookie is not proof
of a current login, and sites using only local storage may not appear. **Forget
this site** clears that domain and its saved subdomains in the default profile;
**Forget everything** deletes the bot's entire browser profile, including named
profiles. Both close its browser first. Forgetting data never changes approvals.

Persistent browsers retain Chromium's native OS cookie protection. On Windows,
Praxi also attempts EFS encryption of the profile directory and existing files;
unsupported Windows editions or filesystems may refuse. The tab only reports
directory encryption when it can confirm it. Other site data can remain
unencrypted when filesystem encryption is unavailable. Existing old `headed/`
profiles are not migrated into the default profile; sign in again to use one
profile in both modes. For a bot using a paired server's browser, manage sign-in
on that server; local profile management refuses rather than changing an unused
profile on this computer.

## A complete profile

```toml
[bot]
id = "mira"                       # slug
name = "Mira"                     # display name
persona = "You are Mira, a careful research assistant. Cite your sources."
language = "en"                   # optional preferred language code

[models]
executor   = "gemini/gemini-2.5-flash-lite"   # required: the model that runs the loop
planner    = "gemini/gemini-3.1-pro-preview"  # optional, informational for now
classifier = "gemini/gemini-2.5-flash-lite"   # optional: fast routing model (K3)
fallback   = ["ollama/llama3.2"]              # optional: alternate models on failure
# light    = "provider/your-light-model"     # optional: opt-in model tiering

[permissions]
preset = "approve-destructive"    # read-only | read-and-draft | approve-destructive | full

[permissions.categories.shell.level]   # optional per-category overrides
level = "deny"

[permissions.categories.fs.level]
level = "allow"

[tools]
allow   = ["fs_*", "browser_*"]   # empty = every tool
exclude = ["fs_delete"]           # always removed, even if allowed

[router]
enabled = true                    # run the decision ladder before the main model
k3 = true                         # use the classifier model (default on if one is set)
```

Only `[bot]` (with `id` and `name`) and `[models]` with an `executor` are
required. Everything else is optional.

### Model references

A model is written `provider/model`, where the provider is the id you configured
(see [Providers and models](providers-and-models.md)), for example
`gemini/gemini-2.5-flash-lite` or `anthropic/<model-id>`.

The `planner` field is informational. The `classifier` is used by the decision
ladder when `[router]` allows it. The loop starts with `executor` and tries
`fallback` models after retryable errors or missing capabilities. An optional
`light` model enables [model tiering](model-tiering.md) for simple first turns;
all setup presets leave it unset.

### Permissions in a profile

- Bots created by `bot setup` with the General preset get `mcp:*` in
  `[tools] allow`, so they can reach MCP servers. This only makes the tools
  visible: MCP tools still ask for approval under the default policy. Profiles
  saved earlier are not changed; add `"mcp:*"` to a bot's `[tools] allow` list
  to give it the same reach. Which servers a bot may use is set on the server
  (`bots`), see the MCP servers guide.
- Email is not on by default. The `email_list_folders`, `email_search` and
  `email_read` tools only read, so they run without a prompt, and together with
  `web_*` a malicious page could make the bot read your mailbox into a web
  search. To opt in a bot, add `"email_*"` to its `[tools] allow` list (sending
  with `email_send` still asks) and keep that bot's web tools off or on ask.
- `preset` picks a starting policy. The four presets are explained in
  [Chatting and approvals](chatting-and-approvals.md#permission-levels).
- `[permissions.categories.<name>.level]` then overrides single categories
  (note the doubled `level`: the table is called `level` and holds a key
  `level`). A level is `deny`, `ask`, `allow`, or `allow_with_limits`
  (intended as allowed within limits such as an hourly cap or path patterns;
  in the current resolver it behaves like `allow`).
  Category names: `fs`, `shell`, `desktop`, `browser`, `accounts`, `messaging`,
  `money`, `system`, `remote`, `script` (and the internal `meta`, always
  allowed).
- A rule can also differ by who started the run, using `by_initiator`
  (initiator kinds: `human`, `schedule`, `routine`, `channel`, `subagent`; for
  example `[permissions.categories.fs.by_initiator.schedule]` with
  `level = "deny"`). A scheduled run follows the `human` setting unless you give
  `schedule` its own.
- If a profile has no `[permissions]` at all, the **global default policy**
  applies (initially "Approve destructive"). That policy can be changed through
  the API (`GET`/`PUT /v1/policy`) and the desktop app.

### Tool filters

Tool names are the built-in names, for example `fs_read`, `fs_write`,
`shell_run`, `browser_open`, `desktop_click`, `script_run`. Use `*` and `?`
wildcards. The built-in tool groups:

| Group | Tools |
| --- | --- |
| Files | `fs_read`, `fs_list`, `fs_search`, `fs_write`, `fs_edit`, `fs_move`, `fs_delete`, `checkpoint_list`, `checkpoint_restore` |
| Shell | `shell_run`, `shell_interactive` |
| Browser | `browser_open`, `browser_snapshot`, `browser_click`, `browser_fill`, `browser_select`, `browser_press`, `browser_scroll`, `browser_hover`, `browser_select_text`, `browser_dismiss_consent`, `browser_wait`, `browser_back`, `browser_forward`, `browser_reload`, `browser_tabs`, `browser_screenshot`, `browser_pointer`, `browser_upload`, `browser_downloads`, `browser_attach`, `browser_eval` |
| Web (read-only, no browser) | `web_search`, `web_extract`, `web_feed`, `web_sitemap`, `web_metadata`, `web_research`, `web_research_report` (see [Web tools](web.md#research-reports)) |
| Schedules (General preset only) | `schedule_list`, `schedule_create`, `schedule_update`, `schedule_pause`, `schedule_resume`, `schedule_delete` (see [Scheduled tasks](scheduled-tasks.md)) |
| Desktop (Windows) | `desktop_list_apps`, `desktop_launch`, `desktop_open`, `desktop_get_state`, `desktop_click`, `desktop_type`, `desktop_set_value`, `desktop_key`, `desktop_scroll`, `desktop_drag` |
| Scripts | `script_run` |
| Agent-internal | `ask_user`, `todo_write`, `spawn_subagent` |
| Skills and workflows | `skill_list`, `skill_read`, `skill_write`, `skill_hint`, `workflow_list`, `workflow_run` |

### How the browser moves

The assistant's own browser can move like a person, so that you can follow it in the
live view and so that menus that only open while the pointer is over them can open:

- `browser_hover` moves the pointer over an element and rests there; the result shows what appeared (read-like, like `browser_scroll`).
- `browser_dismiss_consent` closes a cookie or consent dialog by clicking its privacy-preserving button (reject / necessary only; accept only when nothing narrower is offered). It never follows a link or clicks inside another site's frame, and asks like `browser_click`.
- `browser_open` of the page that is already open does not reload it (typed input is kept); `reload: true` forces a reload.
- `browser_select_text` marks a sentence, a word (double click) or a paragraph (triple click) with the mouse (input-like, asks like `browser_click`, and is only allowed on the page you approved it for).
- `browser_scroll` can go by screens (`pages`), to the top or bottom (`to`), or bring an element into view (`ref` with `into_view`), and says where on the page you are now. A longer scroll is made of small steps with short pauses.
- Clicks glide the pointer to the element and pause briefly before and while pressing; typing into a field is still set in one step on the approved field (so a page cannot steal what is typed), after a short pause.

### The bot's own pointer

While the assistant uses the computer it draws a pointer of its own, like the computer-use apps do, so you can see where it is about to click. It is a coloured arrow with a ripple where it clicks, and it never looks like your own pointer. Your real pointer is never moved by it (the browser is driven through the debugging protocol, which does not move it).

- **In the assistant's browser** the arrow is drawn inside the page itself, by a small overlay that cannot be clicked, never takes the keyboard focus, is hidden from screen readers and from the page snapshot, and carries nothing but coordinates. It glides from the previous point to the next one and is taken away completely when you take over (`browser_handover`, **Take control** in the live view) or the browser closes. It is part of the page picture, so the live view and `browser_screenshot` show it too.
- **On the desktop** a transparent window follows the assistant's pointer over the real screen, with a ripple at every click. It does not take clicks or focus, and it disappears when the assistant stops or you take control. With the desktop app, the app's own overlay windows (the same ones that outline the control about to be used) draw it. A bot started without the app (`bot serve` on Windows, or an X11 session on Linux) draws it with a small window of its own; the app tells the bot it has an overlay by setting `BOT_APP_OVERLAY=1` for the bot it starts, so you never get two.
- **In the live view** the arrow is drawn over the remote screen at the last place the assistant pointed, with a ripple for each click. While you hold control, only your own pointer is shown.

Turn it off in **Settings > Computer > Show the bot's pointer**: it disappears from all three places at once. This only changes what is drawn, never what the assistant may do.

Before it clicks by position, the assistant also checks what is under the point: if another element (browser) or another window (desktop) has come on top since the screenshot, nothing is pressed and the result says what is there now. Clicking an element scrolls it into view first, smoothly while somebody can watch (see `human_like` below).

### When there is nothing to click by name

Most controls are clicked by the reference the page snapshot gives them (`browser_click`, `browser_fill`). Some have none: a checkbox inside another site's frame (an "Are you human?" box), a canvas, a toggle drawn without a role. For those the assistant takes a screenshot, picks a point and acts there:

- `browser_screenshot` saves the picture, says its size and lists the frames and canvases on screen with their boxes. A model that can see images is shown the picture itself for the next step (one picture at a time, only that step; a text-only model works from the description and the page text).
- `browser_pointer` clicks, double-clicks, right-clicks, moves, drags, scrolls the wheel, types into the focused field or presses a key, at a point of that picture. It asks like `browser_click` and goes through the same checks: it refuses to type into a password, one-time-code or card field, and the result names what the browser found under the point and ends with a fresh screenshot. A stored secret is still typed only with `browser_fill`.
- `desktop_click` and `desktop_drag` take screen points for the desktop in the same way (screenshot with `desktop_get_state`, then points inside the observed window).

No CAPTCHA is solved. A single "I'm not a robot" checkbox may be clicked like any checkbox, at most twice; an image, tile, slider or press-and-hold puzzle goes to you (`browser_handover`), and a run that you are not there for is told to report the item as blocked and move on instead of retrying.

### Files and tabs

For sign-ups and forms the assistant can also move files and tabs. None of this reaches your own files or your own browser beyond what the file tools already allow.

- `browser_upload` puts a file into a page's file input (`ref` from the snapshot, `path` of the file; `paths` for an input that takes several). The path is judged exactly like `fs_read` (the bot's folders, never the Praxi data folder or a credential file, never another bot's workspace), must be a plain file of at most 50 MB, and is refused when it looks like a secret: a `.env`, a key or certificate (`id_rsa`, `.pem`, `.key`, `.p12`, also behind a second extension such as `key.pem.txt`), a password store or any database (`.kdbx`, `.sqlite`, `.db`), a file named like passwords, secrets, tokens or credentials, a file in `.ssh` / `.aws` / `.gnupg` / `.git`, or any file that holds a private key, cloud access keys or a service token. This refusal is never lifted, at any level. The file is only set on the input; the form is submitted with a separate `browser_click`. It asks, except on the Full level: there a run you started yourself uploads without a card, but only into a page of a site you named or approved. A stranger's site, a browser profile that may be signed in, a run a schedule, a mail, a webhook or a mission started, a helper bot, and every other level still ask. Full never waives the rest: the file is checked again right before the browser takes it (a file that changed in between is not uploaded), and every upload is written to the audit log with the file name, its size and SHA-256, and the site it went to.
- Downloads are no longer all refused. A bot that has a workspace keeps the files its browser downloads in **one** folder of it, `browser-downloads`, under a plain name (the page's suggested name with any folder part removed; a type that a double click could run gets a `.download` suffix), up to 100 MB per file and 100 files; anything larger is cancelled while it arrives and never kept. The browser names the files itself while they arrive, so a page cannot choose a path. `browser_downloads` lists the finished files (name, size, type guessed from the extension, full path, the site it came from) and what was not kept. Nothing is ever opened for the assistant, and the folder is recorded as outside content: reading a download counts as reading untrusted text. A bot without a workspace, and the browser you attached with `browser_attach`, keep refusing downloads.
- `browser_tabs` lists the tabs, switches with `switch_to`, opens one with `new: true` (with `url`, the same public web addresses and the same site rules and approvals as `browser_open`) and closes one with `close`. The first tab (the one the live view follows) and the last tab stay open, and in your own browser only a tab the assistant opened itself can be closed.
- `browser_reload` loads the current page again and `browser_forward` goes forward after `browser_back`. Both are allowed after a page was read like `browser_back` is.

### When a step fails

A failed click or fill keeps the page: the error is followed by what the browser shows now (the controls with their values, a screenshot) and by the ways to carry on without a reload. The assistant is told not to open the same address again (that empties the form) and to repair the one step in place; the same step failing three times in a row makes it stop and tell you. `browser_open` with `reload: true` is still there for a page that is really broken.

### Using the browser you already have open

Tell the assistant "use this browser" and it calls `browser_attach` instead of starting a browser of its own. It connects to a Chrome or Edge on **this computer** that was started with remote debugging (`chrome --remote-debugging-port=9222`, or switch remote debugging on in `chrome://inspect`) and drives the tab you are looking at. Each attach asks you to confirm, because that browser holds your signed-in sessions; what it shows counts as your private data for the rest of the run, so the safety rules for private data apply. A debugging port on another machine is never connected to. While attached, every browser result says that it came from your own browser. `browser_attach` with `detach: true` goes back to the assistant's own browser; your browser keeps running either way. The attach belongs to the run that asked for it: the next run (a schedule, a webhook, another chat) never reuses it, and it ends when the browser is closed for being idle. The list of your open tabs shows addresses without their query strings. Pointer clicks, typing and key presses are checked against the page or frame that actually receives them, so a frame from another site inside an allowed page is judged by its own site.

If the page reader (see Settings > Safety) cannot summarise a heavy page, the assistant gets the page's controls and addresses instead and carries on in the interactive browser. It no longer stops to ask you. A `web_extract` that a site refuses (LinkedIn answers scripts with an error, or only a login wall) is followed by the same advice: open the address with `browser_open`.

The setting is `human_like` and has three values: `off` (instant, no pauses), `auto` (the default: natural movement only while somebody can watch, that is a visible browser window or an open live view) and `high` (slower and more deliberate, always, for demos and recordings). Set it in `host.toml` (`[browser]` `human_like = "auto"`) or with `BOT_BROWSER_HUMAN_LIKE`; the environment wins.
This is for a watchable, demo-quality feel. It does not hide that the browser is automated and is not a way around bot detection.

When many tools are registered (more than 40) the model sees a small discovery
interface (`find_tool`, `get_tool_details`, `use_tool`) instead of the whole list.

## Managing bots

| Task | How |
| --- | --- |
| List bots | `bot bots list` |
| Inspect one, including its effective policy | `GET /v1/bots/{id}` (API; desktop app) |
| Replace a profile | `PUT /v1/bots/{id}` with the `expected_version` from the profile being replaced; missing precondition is `428 precondition_required`, stale is `409 version_conflict` with the current bot. Legacy callers must reload and explicitly retry; the server never upgrades a stale full document automatically |
| Change single fields safely | `PATCH /v1/bots/{id}` with `expected_version` and `ops` (`set` / `unset` on JSON Pointer paths such as `/models/planner` or `/permissions/categories/fs/level`); a stale version is a `409` that returns the current bot. `GET` and list return profile + `version` in one storage snapshot. Successful profile writes and skill assignment changes advance the same bot revision in their write transaction. The edit modal saves with this. At most 128 operations, 32 path segments / resulting JSON levels, 4096 path bytes and a conservative 1 MiB escaped JSON budget; excessive input is refused before applying it |
| Delete a bot, with its chats and runs | Desktop app: the bot's edit page, Advanced, "Delete this bot": a list of what goes and what stays, then you type the bot's name. API: `GET /v1/bots/{id}/delete-preview` (counts, mailboxes, channels), then `DELETE /v1/bots/{id}` (owner key; `?delete_inbox=true` also deletes an AgentMail inbox only this bot used). See [Deleting a bot](#deleting-a-bot) |
| See or revoke its "always allow" grants | `bot grants list <bot-id>`, `bot grants revoke ...` |

The CLI has no command for editing or deleting bots yet; use the desktop app or
the HTTP API (see `docs/api/openapi.json`).

### Deleting a bot

The owner can delete any bot, also one with chats and runs. It cannot be undone, so the app
shows what goes first, then asks for the bot's name. Make an
[encrypted backup](backup.md) first if you may want the chats or memory later.

- **Deleted with the bot:** its chats and messages (and their search entries), runs, steps and
  approvals, schedules and triggers, missions, incoming webhooks (and their signing secrets),
  memories only this bot knew, skill assignment, spend limits, workspace size limits, knowledge
  index and grants, the Telegram and Discord chats set to it, and its browser slot.
- **Stays:** files the bot wrote into your folders (and its workspace folder), memories shared
  with your other bots, and the activity log, which only grows: it gets a `bot.deleted` entry.
- **Refused while the bot is working:** a run in progress, a running mission, or a mission
  waiting for a timer, a mail or a webhook (it would start again on its own) answers `409`, and
  nothing is deleted. Stop or cancel it first: the dialog offers a button. The last bot can be
  deleted too: the app then shows its "create a bot" start screen.
- **In this order:** first the bot is locked, so no new chat, run, schedule or webhook run,
  mission or mailbox share starts for it. Then, in one step, the daemon checks that nothing of
  it is alive and deletes its rows; that is the point of no return, and if anything is alive
  or fails there, nothing at all is deleted. Only then go the parts outside the database
  (memories, knowledge index, run logs and attachments, webhook secrets, schedules, app links),
  and last the mailboxes. Files are removed without following links: a folder or file that is
  a link is left alone and reported.
- **If a cleanup step fails** after the bot is gone, the app says which and offers "Try again"
  (`DELETE /v1/bots/{id}` again does the same; the report lists it in `cleanup_pending`).
  The daemon also tries once more by itself the next time it starts.
- **Mailboxes:** an account only this bot used is removed from the app with its stored
  password or key. An account other bots share is not removed: it passes to the first of
  them and keeps the same sharing, minus the deleted bot. The AgentMail inbox itself is kept
  unless you tick "Also delete the inbox": mail in it is lost for good. It is deleted last,
  after the bot is gone, and only if it is still this bot's alone at that moment (no other bot
  shares it or uses it as its default). If AgentMail refuses, the bot is still deleted; the
  account stays in Settings › Email (no bot can use it) and "Try again" retries the inbox.
- A bot cannot do this to another bot: the bot-management tool a bot may call refuses a bot
  that has chats or runs, a bot with more rights than its maker, and always shows you an
  approval card first, on the Full level too. Deleting with history needs the owner key.

### Main bot and bot order (desktop app)

On a fresh desktop setup, the first-run wizard defaults to creating a bot named
**Praxi** with the white ghost avatar. It starts first in the left rail as your
**main bot** (the default bot when the app opens or starts a new chat).

Each computer keeps its own separate bot order and main bot—**This computer**
and each paired host store their own list locally in desktop settings, so
switching computers or changing the main bot on a paired host never changes the
main bot on any other computer.

When you have more than one bot on the selected computer:

- To make another bot the main bot in one click, open its right-hand **bot
  panel** (click the bot chip in the title bar) and press the star button
  (**Make main bot**) next to the bot's name in the panel header. It moves to
  the top of that computer's list and keeps every other bot in order.
- The computer card in the bot panel also shows the current main bot with a star
  icon alongside its status (**Online**, **Working**, or **Offline**).
- You can also drag a bot's grip handle in the left rail (or focus the handle
  and press the Up/Down arrow keys) to reorder that computer's list.

### Bot avatars (desktop app)

In the desktop app (**New bot**, **Edit bot**, or the first-run wizard), each
bot can have either:

- **One of 16 procedural vector characters** (`pebble`, `cube`, `diamond`,
  `cloud`, `tri`, `flower`, `gem`, `drop`, `star`, `ghost`, `capsule`, `ears`,
  `gumdrop`, `heart`, `clover`, `boulder`) paired with a colour swatch. They
  render as satin-matte SVGs with layered shading, living eyes (blinking and
  cursor tracking on larger avatars), and motion states for idle, thinking,
  working, waiting for approval, and error. Ambient breathing and gaze motion
  stop automatically when your OS **reduced motion** preference is enabled.
- **A custom uploaded image or GIF**.

Avatars are purely visual metadata in the desktop UI and do not affect model
calls, permissions, or CLI/Telegram behaviour.

## Subagents

A bot can start a **subagent** (`spawn_subagent`) for a focused sub-task. A
subagent is the same bot: same persona, same permission rules and grants, and a
tool set that can only be narrower than the parent's. It can never be more
permissive than the bot that started it.

## Planned

The design documents describe things that are not part of the profile yet:
runtime selection (which computer a bot controls), memory settings and per-bot
connector accounts.

## Sharing a bot: profile files and the template gallery

A bot's **shareable profile** is one JSON file (`*.praxi-bot.json`,
`"format": "praxi-bot-profile"`, `"format_version": 1`). It carries the name,
the instructions (persona), the model preference, the tool selection
(`allow` / `exclude`), the permission level and per-category rules, the skills
the bot expects (name and version only) and, optionally, scheduled-task ideas.

**Never in the file:** API keys and other secrets, vault entries, "always
allow" grants, the egress waiver (`allow_egress_after_reads`), memory,
knowledge sources, chats, connected apps and accounts (`mcp:*` tools), trusted
or other folders, CLI engine settings, the computer target, paired devices and
the avatar. The file is built from an allow-list, not by deleting fields, and
an export is refused when the persona looks like it holds a secret.

- Export: the **Export profile** button in the bot's settings, or
  `bot profile export <BOT_ID> [--out FILE] [--schedules]`. Owner only.
- Import: **New bot → Import from file** or
  `bot profile import FILE [--level LEVEL] [--model provider/model] [--yes]`.
  Import first shows a **preview**: the level the file asked for and the level
  the bot will get, every category, whether it could run shell commands, use
  files, the desktop, a browser or scripts, the tools, the skills it expects,
  what was left out, and the full persona text. Nothing is created until you
  confirm.
- **A ceiling, not a request.** You choose the highest permission level the
  new bot may get (default `read-only`). The file's level and every category or
  per-initiator rule are lowered to it, never raised. Unknown tools, app
  bindings and command-line engines are dropped with a note; an emptied tool
  list never turns into "every tool". File access starts at "no folders" until
  you allow the whole computer or choose folders. Skills are only listed
  (nothing is installed or trusted by an import), and scheduled-task ideas are
  shown but never created.
- Strictness: files over 64 KiB, unknown fields, a newer `format_version`,
  control or bidirectional-override characters, path-like skill names and
  secret-looking text are refused. Importing never reads a path or fetches a
  URL named in the file.
- **Template gallery.** The new-bot dialog offers built-in templates
  (Researcher, Inbox triage, Daily briefing, Coder, Family helper) with English,
  Turkish and German names. They are data files in
  `crates/daemon-api/templates/` in the same format; a test checks that every
  template parses and imports under a ceiling. Picking one and pressing
  **Create** imports it under the access level shown in the dialog (a template
  never gets more than it asks for); **See what it comes with** opens the same
  preview first.

Export and import are written to the audit log (`profile.export`,
`profile.import`). Paired devices cannot reach these routes.


### Computer target

A profile's `[runtime]` section accepts `computer = "auto"`, `"pc"`, `"host"`,
`"browser"`, `"off"`, `node:<canonical peer public key>`, or
`server:<server key>` (default: `auto`). `local` is a legacy alias for `pc`.
`node:<canonical peer public key>` selects a specific paired desktop-capable
node; display names and differently cased keys are never used for lookup.

- **`server:<key>` (browser only)**: keeps the bot, its model providers and
  keys, file tools, shell commands, and approval prompts on **this** computer,
  and routes only `browser_*` tools to the paired always-on server identified
  by `<key>` (letters, digits, `-`, `_`, `.`, up to 128 characters; see
  `bot host devices` or your paired host list). Each bot gets its own isolated
  browser process and profile on the server (up to 8 open at once). Desktop
  tools (`desktop_*`) do not reach the server, and `browser_eval` (page
  scripts) is disabled there. It fails closed: if `<key>` is unknown, unpaired,
  or offline, the run has no computer tools and never falls back to this
  computer's browser or another server. The desktop Edit bot screen shows
  `"Paired server (browser only)"` read-only; set `server:<key>` in the TOML
  profile or via the API. See
  [Using a paired server as a bot's browser computer](remote-host.md#using-a-paired-server-as-a-bots-browser-computer).

`pc` selects a connected peer with the `desktop` role, or the local desktop on a
standalone PC. Server nodes are available only by explicit key. `auto` prefers a
PC, then the host desktop, then a browser. An explicit `host` requires a local
desktop; a missing display fails the run with a reason. Explicit `pc` fails if
peer networking is disabled and no local PC desktop is available.

Remote PC runs expose desktop tools only. Browser tools and browser workflow
steps are disabled because the browser driver runs on the daemon computer.
Choose `browser` for a browser on the daemon, or `host` for its desktop and
browser. Local PC runs can use their local browser. Headed and headless browser
sessions have separate session keys and profile directories, so they do not
share cookies or logins, and a run that switches launch mode does not reuse the
managed profile of the other mode.

The local computer id stored on grants and runs is this daemon's identity-key
fingerprint. The display name stays "Local computer". The word `local` is not
an identity: a grant or run written as `local` on one machine does not become
valid on another machine that receives `bot.db`.

Every run records `computer_target`, `computer_node`, and `computer_node_name`.
A resumed run uses its original PC key, including after a profile edit. A paused
run from before computer targets were stored has no target; resuming it binds
this daemon's own computer and does not follow `auto` onto a paired PC. If a
stored PC is offline (or the provider has not been installed yet), the run pauses
with `waiting_for_pc`; another PC or the host desktop cannot take over. A legacy
PC run without a recoverable node key also pauses rather than guessing. Runs that
have never selected a PC can bind their first PC when it arrives. Waiting expires
after 24 hours measured from `paused_at_ms`, independent of other row updates.
When `auto` has a paired PC that is not reachable and falls through to the host
or the browser, the run records that choice.

Computer approvals include the target kind, name, and key. Desktop/browser
"always allow" and "this chat" grants apply only to that concrete target
(including `server:<key>`). Old unscoped computer grants stay visible and
authorize nothing. API bot updates that omit `runtime` preserve its stored
value; conflicting runtime declarations in the request and profile are
rejected.
