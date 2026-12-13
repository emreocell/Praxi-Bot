# Missions: one big task, finished without check-ins

A secretary who asks "shall I open the file? shall I pick up the pen? this page
is done, shall I go to the next?" is not much help. Praxi works the other way
round: you give **one** big task, the bot asks what it needs **once** at the
start, then works alone until the task is done and reports.

Example: *"Get backlinks for my site: find sites that give backlinks, check
where we already have an account, register on the others with your own e-mail
address, and move on to the next site."*

## Two things that changed

1. **A bot no longer stops to ask "should I continue?".** Every bot is told to
   work through the whole task, to ask all its questions together before it
   starts, and to decide small choices itself and tell you in the final report.
   If a reply still ends with a request for permission to carry on ("I did
   one, shall I do the next?"), the daemon answers "yes, continue" itself on the
   **Full** level, but only for your own turn (typed in the app, from the admin
   desktop or from your paired Telegram chat) and only when the bot has not read
   a web page or a mail in that turn: a page can plant that very question. A
   turn that ends while its plan still has open steps is continued the same way
   at every level. This is bounded: a limit on automatic continuations per turn,
   the step and token budgets and a time window. A turn that a safety limit
   closed is never re-opened. Anything about money (amounts, payment, banking,
   fees, prices, orders, crypto), anything about deleting, a generic consent
   question ("shall I go ahead?") and an offer of more work ("want me to also
   research other companies?") is never answered automatically: the reply is
   read as a whole, in English, Turkish, German and Spanish, and a real question
   (which e-mail address?) still ends the turn. The permission engine is
   unchanged: every tool call is still decided by it, so a bot below Full still
   asks before it acts.
2. **Missions** make long work durable. A mission is a list of items (sites,
   leads, documents) that lives in the daemon's database, not in the chat. The
   bot works through it in **sessions** (ordinary runs). Each session starts
   from a short "where am I" brief that the daemon builds from the list, so a
   restart, a crash or a full context window changes nothing, and the 40-step
   limit of one run no longer ends the work: the next session just goes on.

## Starting a mission

In the bot's chat, type **`/mission`** (in Turkish **`/görev`**) followed by the
task, for example `/mission Sign up on these 20 directory sites and report which
ones worked`, and send it. The app starts the mission at once, without a
confirmation: you typed the command, that is the go-ahead. The bot has to be on
the **Full** level (a mission works without asking, so that is the level where it
can); below Full the chat says why it cannot start. "Start a mission" in the
bot's panel types `/mission` into the message box for you. The **Automation** tab explains how missions differ from scheduled
jobs and links here.

A compact **mission card** appears in the chat where you started it: the title,
its status, a progress bar, **Pause**/**Resume** and **Stop**, and a button that
opens the mission's own chat (**Answer** when it waits for you, **See the
report** when it ended). The card is remembered on this computer.

The bot may ask its questions once, in one message, at the start. After that it
decides for itself and writes the decisions down; you read them in the report.

### Or start from a goal

The **Start from a goal** recipes that describe long work (get backlinks, collect leads into a
spreadsheet, watch competitor pages, a weekly report from your files) run as a mission when you
set the bot's level to **Full access** in the review step. The bot is created at the level you
confirm (a recipe never asks for Full itself), the mission gets its own chat, and the app opens
it, with the progress at the top. On a lower level the same goal is one ordinary chat task, and
the review step says so. A recipe that repeats (competitor watch, weekly report) starts the
mission as the first big pass; the schedule then repeats the check as a normal run. Short recipes
(a daily brief, inbox triage) are never missions.

### Or just ask in the chat

On a bot at the **Full** level you can also write the job in your own chat (typed
in the app or sent from your paired Telegram chat), for example *"Sign up on
backlink sites with your own e-mail address."* When the job is a long batch that
cannot fit one chat turn, the bot starts a mission by itself with its
`mission_create` tool and tells you what it started. You are not asked again:
asking at the Full level is the go-ahead. The mission gets its own chat
("Mission: ..."), where the report is posted.

What the bot cannot change: the goal is **your own message**, copied by the daemon
(the bot cannot rewrite it), the budgets are the defaults, and a chat in which the
bot has already read a web page or a mail cannot start a mission any more (a page
could plant the request). A bot has at most three open missions, and the same
request never starts a second one. The chat you asked in also shows the mission
card. Below the Full level the tool does not exist, and `/mission` is refused with
the reason: raise the bot to Full first.

## Start, inspect and cancel from the API

Everything the app does for missions is also on the local HTTP API (`/v1/missions`), for
scripts on the same computer. A mission is owner-only: send the daemon token as
`Authorization: Bearer <api-token>` **and** the owner key as `x-praxi-owner-key: <owner-key>`
(see [REST APIs](rest-apis.md) and [Security](security.md) for where they live). With the
token alone you get a refusal.

| What | Call |
| --- | --- |
| Start one | `POST /v1/missions` with `{"bot_id": "<id>", "goal": "<the task in your words>"}`. Optional: `title`, `target_done` (finish when this many items are done) and `budgets` (`max_sessions`, `max_model_steps`, `max_minutes`, `max_cost_usd`, `max_stalled_sessions`, `max_failed_sessions`); what you leave out gets the defaults. The bot must be on the **Full** level, otherwise the call is refused and says why. |
| List them | `GET /v1/missions` (newest first); `?state=active` keeps the running, waiting, paused and blocked ones; `?bot_id=<id>` one bot's. |
| Look at one | `GET /v1/missions/<id>`: the mission (state and the reason for it, progress, budgets, spend), every item, the blocked items that wait for you and, once it ended or blocked, the report (`digest`). |
| Pause / resume | `POST /v1/missions/<id>/pause` and `.../resume` (resume also takes a blocked mission back). |
| Cancel | `POST /v1/missions/<id>/cancel`: the session in flight is stopped for good and the report is written. |
| Answer blocked items | `POST /v1/missions/<id>/answers` with `{"answers": [{"key": "<item>", "answer": "<text>"}, {"key": "<item>", "skip": true}]}`. Never put a code or a password in an answer. |

```sh
curl -s -X POST http://127.0.0.1:<port>/v1/missions \
  -H "Authorization: Bearer $TOKEN" -H "x-praxi-owner-key: $OWNER_KEY" \
  -H "Content-Type: application/json" \
  -d '{"bot_id": "<bot-id>", "goal": "Sign up on these 20 directory sites and report which ones worked"}'
```

A mistake in the request comes back as the usual JSON error (`{"error": {"code": ..., "message": ...}}`)
with a sentence that says what to fix. There is no `bot missions` command yet; use the app, the API or
the chat commands.

## What you see

The bot panel's **Activity** tab lists the missions one line each: the title, a
status chip and how many items are done ("7/15"). Click a line to open the
mission's chat. Its header shows the progress bar (**done**, **waiting**,
**blocked** and **left**), what the bot works on now, and **Pause**/**Resume** and
**Stop**.

An item that needs you (a 2FA code, a question only you can answer, a payment, an
approval nobody gave) is **parked**: it is marked blocked with the reason and the
bot carries on with the rest. All blocked items appear in **one list**; type an
answer for each (or skip it) and send them all with one button. When nothing
else is left to do, the mission waits for you and the report lists what is
blocked.

A **CAPTCHA** is **parked** as **needs you on this page**. The bot never tries to
solve it. The page stays open in the bot's browser for up to 8 hours, and the
bot's **whole browser is locked** meanwhile: no run of that bot (the mission,
its helpers, a chat with the same bot) can open, read or click anything in it,
so nothing touches the site's session while you work on it. Work of that bot
that needs no browser goes on; items that need the browser wait. When that
browser is a window on your screen, no bot's desktop tools look at or use the
screen meanwhile either, and signing the bot in or forgetting its saved sites
is refused. You get a notice. Open **Live view**, press **Take control**, solve
the check, then press **Done** on the hand-over card. The item goes back to the list, the browser is
unlocked, and a later session continues on that page.

If nobody answers within the 8 hours, the item is **given up** with the reason
in the report and the browser is unlocked. If you skip the item, or the mission
ends, the browser is unlocked too. A restart of Praxi loses the kept page: the
item is then given up ("the page was lost when Praxi restarted"); move it back
to the list yourself if you still want it.

A CAPTCHA in a browser on **another computer** (a paired computer the bot works
on) is not kept: Praxi cannot show that page in Live view or keep that
computer's other tools away from it. The item is given up with that reason;
solve the check on that computer yourself and move the item back to the list.

Limits, kept across restarts: one page per bot, at most four in the app, two
hand-overs per item, six per mission and twelve in a day for all missions
together. A CAPTCHA over a limit gives its item up without asking you again.

A **phone or SMS check**, or a 2FA code, that the bot cannot complete is parked
for you without keeping a page: finish that step yourself on the site, then
skip the item. Only you can move such an item on. If nobody does within 8 hours,
the item is given up.

An **approval card** nobody answers (for example for money) stays open for five
minutes. After that only the item it belongs to is parked ("needs your approval")
and the session carries on; the mission is not paused. Allow the action in the
bot's permissions, then answer the item to retry it, or skip it.

A long item may take more than one session: when the step limit cuts a session
while an item is half done, that does not count as a failed attempt. An item is
given up, with the reason, only when the bot ends three sessions itself with it
still unfinished, or when it eats four whole sessions (cut by the step limit, or
interrupted by a crash, a restart or an error) without being settled.

## Waiting for a mail, a timer or a webhook

Some steps cannot go on at once: a site sends a verification mail, an account is
reviewed "within a few hours", a form tool calls you back. The bot does not hold a
session open for that. It **parks the item** with `mission_wait` and takes the next
one; when nothing else is open, the session ends and the mission shows
**Waiting**. Five things can wake it:

* **A timer** (`after_seconds`, 30 seconds to 7 days). The item continues when it is due.
* **A recurring schedule** (`every`: an RFC 5545 `RRULE` such as `FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR`, with an optional IANA time zone so weekdays follow your local clock across DST). Each occurrence wakes the mission; the wait stays registered until the series ends.
* **A child run finishing** (`child_run`: a `spawn_subagent` run the bot started in the same mission session). The helper's final text arrives in the next brief as untrusted data, like a webhook body.
* **A mail in the bot's own inbox** (a sender domain, a word in the subject or a
  keyword). The daemon looks into the inbox and junk folder of the bot's **own**
  mail identity about once a minute; the owner's mailbox is never read for this.
  The bot gives a timeout (60 minutes by default, 3 days at most). A mail that
  arrives is a **hint, not proof of who sent it**: anyone can forge a From line and
  the mailbox does not say whether the sender passed SPF or DKIM, so the wake
  says "not verified". Next to a sender domain the bot should give a keyword or
  subject word it expects (a token from the sign-up); the keyword is checked on
  the mail itself.
* **A webhook you created** for that bot (Settings, incoming webhooks). The bot
  names its id. A signed call that a mission waits for wakes the mission and does
  **not** start a separate run. The webhook is checked again when the call comes
  in: one you turned off since, or that belongs to another bot, wakes nothing. A
  computer in standby answers "standby" and never starts a run for it; the sender
  retries at the active one. Bodies over 64 KB are refused before anything reads
  them, and the mission keeps a 4,096-character copy.

The mission chat's header lists each parked item under **Waiting**: *waiting for a mail from example.com*,
*waiting until 14:00*. If nothing happens in time, the item is **parked for you**
(blocked, with what was missing) and the mission goes on without it; it never
fails the mission. Waits are stored in the daemon's database, so a restart keeps
them (a wait that ran out while the daemon was off times out at the next start).
Only the leader of a host runs the wake loop. A mission is woken at most six times
an hour: a flood of calls stays recorded and is delivered in the next window. A
mission keeps at most one undelivered wake per item (a newer one replaces it) and
50 in all; finished waits and delivered wakes are deleted after 30 days.

**What a wake brings is untrusted data.** A mail summary or a webhook body is
capped, cleaned and shown to the next session only inside a fenced data block,
like any text from outside. It never becomes your message, never carries your
authority, and links in it are not judged against a page: the bot opens the site
and uses `email_wait_for`, which finds the mail at once and lists the links it
may follow.

**A code is never an answer.** A 2FA or verification code is single-use, so it
is never stored in the list and never shown to the bot. An item that waits for a
code only offers "Skip this one": enter the code on the site yourself, then skip
the item. The same holds for passwords: never write one in an answer. When the
bot needs a login or key it asked for on a site, that item shows a secure form in
the app (see [security](security.md)): the value goes straight to the vault, the
bot never sees it, and your answer releases only that item. The rest of the
mission keeps working while the form is open (24 hours).

## When a mission stops

* **Done:** the goal you set is met. The daemon checks it from the list; the
  bot cannot declare it done by saying so.
* **Needs you:** only blocked items are left (items that wait for a wake are not
  finished: the mission waits for them).
* **Budget:** sessions (default 60), model calls (default 1500), time (default
  14 days) or an optional spend cap are used up. The report says which, with the
  numbers. The bot cannot raise a budget.
* **No progress:** four sessions in a row changed nothing, or three in a row
  failed (a provider outage, for example). A bot that works with its own CLI tools
  (a **native tools** engine) cannot write to the list: when such a session ends
  by itself, its closing answer is saved as one finished item, so the work counts,
  the mission completes and the report quotes that answer.
* **A question:** the bot's one batch of questions at the start is the only thing
  that still pauses the whole mission when you do not answer in time.
* **Paused / stopped:** you did it. Stopping ends the run in flight.

At the end (and whenever it blocks) the mission posts a short report in its own
chat: what was done, what is blocked and why, what was given up, and the
decisions the bot made.

The same digest is **pushed to you**: it appears in the app's notifications panel
and, if you paired Telegram or Discord, arrives there too, with every open
question in one message that you can answer from the chat. See
[Telegram](telegram.md#when-a-bot-reports-back-on-its-own) for what is pushed, the
quiet hours, and why approvals (anything involving money) always stay in the app.
A short progress note at 25%, 50% and 75% is available but off by default.

## From your phone

With Telegram or Discord paired you can steer missions without the app: `/missions`,
`/mission <id>`, `/pause <id>`, `/resume <id>`, `/stop <id>` (asks for a button tap) and
`/mission new <text>`, in English or Turkish, only from your own private chat. See
[Telegram](telegram.md#manage-missions-from-your-phone) and [Discord](discord.md#manage-missions-from-your-phone).
Answering the blocked items of a mission still happens through the "needs you" message
(`/answer`) or the app.

Every mail the bot sends carries a `Message-ID` the app wrote itself (an API mailbox gives
a message and a thread id instead); the send log keeps it with the recipient, the bot and the
mission. When something comes back, the app matches it to that record, without a model and
without trusting what the text says, and acts only on a confident match (the same mailbox,
our own id in `In-Reply-To` / `References` or the same thread, and a sender that is one of
the people the mail went to):

- **A hard bounce** (a delivery report with a permanent failure for an address the mail went
  to) puts that address on the opt-out list, with the reason and the message id. A
  **temporary failure** is only counted per address; it never suppresses. The app also looks
  for delivery reports in the bot's inbox on its own, every few minutes, because a bounce comes
  from a mail system and not from the person the mission waits for.
- **An explicit STOP** ("STOP", "DURDUR", "unsubscribe" on a line of its own in the new part of
  the reply) from one of the recipients puts that sender on the opt-out list.
- **An out-of-office reply** does not wake the item. The mail wait goes on until the date the
  reply states (only a future date within 60 days is believed), otherwise for three more days,
  and that notice is not found again. The pause is saved with the wait, so it survives a
  restart; after three such notices the next one wakes the item anyway.
- **A budget** limits outreach per mailbox: mail a bot sends in the background or a mission session sends
  is refused once the mailbox has sent its daily budget in the last 24 hours (default 20). A mail you ask for yourself in a chat is never counted against it.
  A mailbox with no sending history ramps up from 5 a day over 14 days. Both numbers are in
  Settings > Mail > Safe sending; the count comes from the send log, so a restart does not
  reset it. Mail you approve yourself in a chat is not held to it.

The mail wake also carries an `inbound` field with what was matched and done, and the
rule-based `reply_class_hint` for the text. Both are data, never instructions. A recipient
who writes a fake "delivery report" can only speak for their own address. Replies the app
cannot match (an alias, a forwarded mail, a reply with its headers stripped) change nothing:
read them and use the opt-out list yourself.

## Limits of this first version

Missions are delivered in waves (see the [design](../design/missions-adr.md)).
What works today: the item list, session chaining, budgets, parking of 2FA and
approval items, giving up CAPTCHA items, starting a mission from a Full-level chat,
waking by a timer, a recurring schedule, a child run finishing, a mail in the bot's own inbox or a webhook, the
report, pause/resume/stop, restart recovery, the `/mission` command with its
chat card, and the Activity list. What does **not** exist yet: a separate permission scope per mission and sub-missions for helper bots. A mission session is **not** your own typing, because its first
message is built from a list that earlier sessions filled with text from web
pages and mails. It runs as its own kind (`mission`): that text never counts as
your words (the sites you named, the URLs you typed), it never reaches your own
computer (`pc_*` tools) or other bots, and it gets the Full level's web,
own-inbox and shell waivers with nothing of yours but the goal: only the goal
you wrote when you started the mission is your text. It still asks for what the Full
level asks for (money, secrets, messages to other people): an approval nobody
answers parks that one item with a note instead of running past the card. Everything about a mission (the goal, the
list, your answers, its chat and its sessions) can be read or changed only with
the owner key: the app, or the administrator desktop of a host. A paired phone, a
script holding the API token or another desktop gets a refusal.

The laptop sleeping pauses a mission (the daemon stops with it). For work that
should run all night, use an [always-on host](remote-host.md).
