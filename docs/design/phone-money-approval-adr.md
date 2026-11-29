# ADR: Approving money asks from the phone

Status: accepted. Builds on [Telegram approval cards](telegram-approval-cards-adr.md) and the
[threat model](threat-model.md). Code: `crates/daemon-api/src/phone_approval.rs`,
`crates/agent-core/src/approval.rs` (money flag and checkout facts),
`crates/builtin-tools/src/browser/payment.rs` (checkout facts),
`crates/channel-telegram/src/bridge.rs` (the link on the money card).
Guide: [Telegram](../guide/telegram.md#approving-a-payment-from-your-phone).

## Context

Money is the one thing the Full level still asks about. The Telegram card for a money ask
has no buttons (it is "high risk"), so when the owner is away from the desktop a mission item
that reaches a checkout waits until it is parked. The owner wants to decide from the phone.

A Telegram chat is a weak credential: the account can be stolen, the chat can be read by
someone holding the phone unlocked, a card can be forwarded, and Telegram's servers see
everything. The Telegram ADR therefore keeps every high-risk decision on the desktop. This ADR
adds a path for money that keeps that property: **what Telegram carries is never enough to
approve a payment.**

## Assets

- The owner's money (a card on file, a payment account, a crypto wallet).
- The decision on one specific pending money ask (`call_id`), and nothing wider.
- What the checkout page shows (merchant, amount, possibly a delivery address).

## Actors and what they hold

| Actor | Holds | Must not be able to |
| --- | --- | --- |
| Owner at the desktop | owner key (app) | (decides as today) |
| Owner on the phone | the link from Telegram + the phone-approval PIN | approve anything but the one ask the link names |
| Thief of the Telegram account / reader of the chat / Telegram itself | the link (nonce) | approve, or see the checkout screenshot |
| Someone who can reach the tunnel address | nothing, or a leaked link | guess a nonce, brute-force the PIN |
| The bot / a web page it reads | can write text into the card (merchant, amount) | mint links, choose the PIN, reach the page's decision with a forged form |
| A token-only API caller (CLI engine, MCP client) | the general API token | mint links, read or change the PIN |
| A paired device (desktop peer, phone, node, host) | its peer role | anything under `/v1/phone-approval` (refused like incoming webhooks) |
| An administrator desktop of a host | the host's administration role | set or change the PIN or the tunnel address, mint a link or open the page (it may read the settings and turn phone approval off: that only takes the phone path away) |
| A checkout page | the DOM, page script | get a phone approval of one amount or merchant spent on another (the approval is bound to what the page showed, re-checked right before paying) |

## Decision

1. **Second factor: a PIN, mandatory.** The owner turns phone approval on in the app (Settings
   > Notifications) with a 6 to 12 digit PIN and the public address of a tunnel they choose.
   **Only the person at the host's own app sets or changes the PIN and the address**: the
   route is an owner route, and both the peer guard (`admin_desktop_never`) and the handler
   (`Actor::local`) refuse every paired device, the host's administrator desktop included. A
   desktop that could choose them could set its own PIN, reach a link through the owner's
   tunnel and approve with it. The PIN is stored only as an Argon2id hash (random salt) in
   `phone-approval.json` in the data dir. Without a PIN the feature is off and money stays on the desktop exactly as before.
   The PIN never travels through Telegram: the owner types it on the page. Passkeys are a
   follow-up (they need an https origin and a registration ceremony); a code shown in the app
   was rejected because the owner it helps is away from the app.
2. **Telegram alone cannot approve money: enforced in layers.**
   - The agent loop never labels a money card `risk: low`, and the Telegram and Discord
     bridges give a card with `money_movement` no button whatever its label says.
   - The Telegram card for a money ask still has no callback buttons. It shows a link to the
     page and says the PIN is needed. A forged or replayed callback for a money `call_id` finds
     no pending entry in the bridge and is refused (existing rule). Discord keeps "decide in
     the app" for money (no link yet; it would reuse the same endpoint).
   - The daemon refuses `approve` on `POST /v1/approvals/{call_id}` for a money ask when the
     request says it comes from a chat channel (`x-praxi-channel`, set by the Telegram and
     Discord clients): `403 phone_approval_required`. This is defence in depth against a
     future bridge bug, not a boundary against code that already runs in the daemon with the
     owner key (out of scope: such code can do anything the owner can).
   - The page itself never accepts a decision without the PIN in the same flow.
3. **The link is a one-time nonce, bound to the exact ask, 10-minute TTL.**
   - Only the owner key can mint (`POST /v1/phone-approval/links`, owner route; the Telegram
     bridge holds the owner key). A link is minted only for a pending approval whose card is
     a money ask (`money_movement`) **bound to its checkout** (`checkout.bound`, decision 6),
     never for any other card (`422 phone_approval_unbound`; the card says "decide in the app").
   - **Settings generation.** Every change of the settings (on, new PIN or address, off) bumps
     a generation and drops every link. Minting reads the settings and their generation, and
     stores the link only if, under the same lock, the generation is unchanged and phone
     approval is still on (`409 phone_approval_changed` otherwise). Every link carries its
     generation and is dead in any other one, so a link minted across a change, or before a
     turn-off and turn-on, never works.
   - The nonce is 32 random bytes (base64url). The daemon keeps only its SHA-256, the
     `call_id`, a SHA-256 digest of the ask (`call_id`, tool, summary, input, details), the
     expiry (mint time + 10 minutes) and the attempt count. Minting again for the same ask
     replaces the old link.
   - Every use re-reads the pending ask and recomputes the digest; a different digest, a
     decided or expired ask, or a past expiry refuses and burns the link.
   - **Single use.** The decision step removes the entry under the lock *before* it calls the
     agent loop, so a replayed or concurrent POST finds nothing. A failed decision does not
     put it back.
   - **Revocation cannot race a decision.** The decision's last check (same settings
     generation, phone approval still on, not locked, not expired) and its commit to the agent
     loop run under the settings lock, the one every settings change takes to bump the
     generation. A change of the PIN or the address, or turning phone approval off, lands
     either before the check (the decision is refused, the ask keeps waiting for the app) or
     after the commit; never in between.
   - Links live in memory: a restart drops them (pending asks do not survive a restart either).
4. **The page.** Served by the daemon on the loopback listener, reached through the owner's
   tunnel (like [incoming webhooks](../guide/incoming-webhooks.md)): no new port, the Host
   check stays loopback-only, so the tunnel must rewrite `Host`.
   - `GET /v1/phone-approval/p/{nonce}`: merchant, domain, amount (as the page states them,
     labelled so) and a PIN field. No screenshot yet.
   - `POST …/{nonce}/unlock` (form `pin`): a right PIN marks the link unlocked and returns the
     full page: the checkout screenshot, the facts and **Approve** / **Deny**, each carrying a
     fresh 32-byte confirm value that only this response contains. The screenshot is never
     shown before the PIN, so a Telegram thief cannot read the checkout page either.
   - `POST …/{nonce}/decide` (form `confirm`, `decision`): needs the unlocked link and the
     matching confirm value (constant-time compare); approves **once** (never a standing
     grant) or denies, then the link is gone.
   - Headers: `Cache-Control: no-store`, `Referrer-Policy: same-origin`, a CSP without
     scripts (`default-src 'none'; img-src data:; style-src 'unsafe-inline'; form-action 'self';
     frame-ancestors 'none'`), `X-Frame-Options: DENY`. The page has no JavaScript.
   - A browser POST carries `Origin`. The app's origin check stays; on these three paths only,
     an `Origin` equal to the configured public address's origin is also accepted.
5. **Brute force.** A wrong PIN costs the link one of 3 attempts (then it is burned) and counts
   towards a daemon-wide limit: 5 wrong PINs within 15 minutes lock phone approval for 15
   minutes (the app shows the lock). With a 6-digit PIN that is at most 480 guesses a day.
   Both budgets are taken **before** the PIN is checked, under one lock: the link's attempt
   and one slot of the daemon-wide budget (wrong PINs in the window plus checks still running
   never exceed 5). A guess with no slot left is not checked (`429`, "try again in a moment")
   and does not cost the link an attempt; a check whose request is dropped gives its slot back.
   So guesses sent at once through many links get at most 5 PINs checked before the lock.
   Unknown or expired nonces get the same "this link no longer works" page as burned ones.
6. **Checkout facts, bound to the payment.** When a money ask comes from the managed browser,
   the browser tool reads the page right before the card is built: domain (from the browser's
   own URL), merchant (the page's `og:site_name` or title), amount (the explicitly
   labelled final total, see "The final total" below) and a viewport screenshot. Text facts go into the card's details (shown in
   the app too, capped and sanitised); the screenshot stays in memory in the agent loop next
   to the pending ask and is dropped when the ask closes. **Merchant, amount and the
   screenshot come from the page and can lie**; the page says "as the checkout page shows
   it". The domain is the browser's.
   - **The binding.** On a Full bot every payment action in the managed browser carries a
     payment token, and the tool runs only if the page still has that token right before it
     acts (`PaymentApproval::Approved`, checked before every step of a batch). The token is
     the document (capture epoch and URL, which carries a hosted checkout's session: the
     transaction) **and the merchant and amount the page shows**. So once approved, a change
     of the page, of its amount or of its merchant on the same document withholds the payment
     ("not the one the owner approved"): nothing is paid, and the model has to ask again,
     which builds a new card from the page as it is now.
   - The card's facts carry the token they were read for (`CheckoutFacts::binding`), set only
     if the page held still while they were read (same document, URL and claims before and
     after the screenshot). The loop marks the card `checkout.bound` only when that token is
     the one the call runs with and the domain and amount are known. Then the facts and the
     screenshot the owner approves are exactly what the tool re-checks.
   - **The final total.** The amount is read only from rows the page labels as the final
     total (`Total`, `Order total`, `Grand total`, `Amount due`, `Toplam`, `Ödenecek tutar`,
     ...). Rows of parts of it (`Subtotal`, `Ara toplam`, `Shipping`, `Tax`, `Discount`,
     `Total savings`) and guesses (`Estimated total`) are never read as the total, and there
     is no fallback to other money on the page. Every final-total row must show exactly one
     amount with exactly one currency, and all of them the same amount (the summary and the
     footer may repeat it). Anything else (no labelled total, two totals, two currencies, a
     converted amount next to it, a row that also shows a subtotal) leaves the amount unread:
     the card is not bound and is decided in the app. A total that changes while the subtotal
     stays changes the token.
   - **Not bound, no phone.** A money ask that is not a browser checkout (a payment CLI, a
     payment app action, a script of the model's own), a checkout below the Full level (no
     payment token), a page without a document identity, without an unambiguous final total,
     or one that changed while it was read is never offered on the phone; it is decided in
     the app as before.
   - **What the phone may approve: one guarded click (second security review).** The page can
     change between any check and the action, and for typing, a key, a script, a batch or a
     card form the browser has no single moment where the amount is checked and the payment
     committed. So a phone link is minted only for a card the daemon can enforce, and the
     card's binding is kept only then:
     - the call is one `browser_click` (not a batch step) on an element whose label is a pay
       button (`Place order`, `Pay now`, `Ödeme yap`, `Siparişi ver`, ...);
     - the page is the merchant's own (not a payment provider's hosted page such as
       `checkout.stripe.com`) and shows no card field or payment provider frame (those pay
       through the provider's API from the page, whose amount the daemon cannot check);
     - the final total is unambiguous (above).
     Anything else (fill, select, press, eval, a batch, another element) is decided in the app.
   - **How a phone approval runs.** The agent loop takes a decision from the phone page only
     for a pending card it marked bound itself (`AgentLoop::approve_from_phone`; any other card
     keeps waiting for the app), and hands the tool `PaymentApproval::Remote(token)`, never
     `Approved`. The browser tool then turns the block of requests to payment APIs **on**
     and keeps it on (an approval in the app lifts it for the approved action; one from the
     phone never does), re-reads the page and checks the token, and clicks with
     `Runtime.callFunctionOn` on the pay button: one page task that compares the page (address,
     merchant and every total row) with what was read for the approval, clicks, and compares
     again after the click handlers ran. No timer, network response or other actor of the page
     runs inside a task, so the page cannot change between the last check and the click. If
     the click handler itself changed the checkout or the address, the navigation it started
     is stopped (`window.stop()`) and the tool fails ("do not retry"). Any other tool, a click
     on another element or in a batch, a desktop payment window, or a script's call approved
     from the phone is refused ("decide it in the app").
7. **Audit.** Every mint, unlock failure, lock-out, approval and denial from the phone is an
   audit row (`phone_approval.*`) with the `call_id`, never the nonce or the PIN.
8. **What stays as it is.** The owner key, its owner-route table and the paired-device rules
   are unchanged; the new owner routes are added to the table. Ordinary peers are refused the
   whole `/v1/phone-approval` tree; an administrator desktop may read the settings and turn
   phone approval off, but is refused setting or changing the PIN or the address, minting a
   link and the page (`admin_desktop_never`, and the settings handler itself). Low-risk Telegram
   buttons, the desktop card and the 10-minute Telegram card TTL do not change.

## Residual risks

- **Phishing.** Someone who controls the chat can send a fake link to a look-alike page and ask
  for the PIN. The guide tells the owner to check the address; passkeys (origin-bound) would
  close this and are the follow-up.
- **A leaked PIN plus the chat.** Both factors together approve one payment. Change the PIN in
  the app (it drops every open link) or turn phone approval off.
- **The tunnel.** The tunnel provider sees the nonce in the path and the PIN in the POST
  body unless the tunnel is end-to-end TLS to a host the owner controls. The nonce alone is
  useless; the PIN is the owner's to protect. Use an https tunnel.
- **Lying pages.** A checkout page can show a different amount than it charges, and page script
  can keep showing the approved amount while it charges another: the binding is to what the
  page shows, as the browser reads it, not to the payment processor's record (the daemon has
  none). That is true on the desktop card too; the domain is the reliable fact.
- **The last moment.** For an approval in the app, the page is re-checked right before each
  action, not atomically with it: a page that changes in the milliseconds between the check
  and the action is not caught. For a phone approval the check and the click are one page
  task (decision 6), so this gap is closed there; what the page's own script does after the
  click (a timer that changes the order and submits it again, a request to the merchant's
  server with another amount) is the "lying pages" risk above: the daemon cannot see what
  the merchant's server charges. Requests to known payment APIs stay refused after a phone
  approval, so a page cannot tokenise a card through them afterwards.
- **Narrow on purpose.** Card forms, payment providers' pages and multi-step checkouts are
  not approved from the phone. A trusted payment transaction boundary (a payment API the
  daemon drives itself, with the amount in the request) would be needed for them; until
  then they are decided in the app.
- **Code inside the daemon with the owner key** (an unrestricted shell on the same OS account)
  can approve anything already; this ADR does not change that standing.

## Alternatives rejected

- **Telegram buttons plus a PIN typed into the chat.** The PIN would sit in the chat history,
  on Telegram's servers.
- **Making the phone a paired device.** Pairing grants a standing role; a money decision should
  be one ask at a time, and the paired-device rules were to stay unchanged.
- **Long-lived or reusable links.** Replay and forwarding risk.
- **Showing the screenshot before the PIN.** It would hand the checkout page (address, name) to
  whoever reads the chat.
