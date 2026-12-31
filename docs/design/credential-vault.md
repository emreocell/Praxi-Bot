# Credential vault: threat model, data model and boundaries

Status: **proposed**, not agreed. Tracks
[#218](https://github.com/emreocell/Praxi-Bot/issues/218).
Checked against `main` at `1bcf56ddb65d1fbc591d6ec5f5a696e08835e9a7`.

Decision record: on 31 Dec 2026 the maintainer agreed the #219 first
tranche as three separate PRs, subject to the decisions recorded in
sections 3.1, 3.2, 3.3, 4 and 5.2 (questions 1, 4, 6 and 7 in
part; question 4 is only the no-silent-widening constraint),
from the maintainer's #219 comment of 31 Dec 2026.
That is not blanket approval of every proposal in this document. The
maintainer will review this RFC update and the Windows storage PR
before approving the later implementation slices, so the status above
stays **proposed**, not agreed, until that review is done.

Related: [secret-request.md](secret-request.md),
[threat-model.md](threat-model.md),
[secret-detection.md](secret-detection.md), [security
guide](../guide/security.md).

## Summary

The vault lets a bot *use* a credential without the model *seeing* it. This
document extends the existing fill-secret design. It does not replace it.

- "Vault entry" is the user-facing term. `fill/<name>`, `fill-secrets.json`
and
  the `/v1/fill-*` routes keep their names.
- The model handles entry names and result codes, never values.
- The daemon enforces every rule. Neither the model nor the UI is trusted to.
- If a rule, origin, program, backend or required audit write cannot be
checked,
  the use is refused.

"Must" below is a proposed requirement unless the text says it exists today.

## 1. Current state on main

### 1.1 Storage (`crates/secret-store`)

| Backend | Behaviour |
|---|---|
| `KeyringStore` | Windows Credential Manager, macOS Keychain or Linux Secret Service, through the `keyring` crate |
| `EncryptedFileStore` | `secrets.enc`; ChaCha20-Poly1305 with an Argon2id key (19 MiB, 2 passes, 1 lane); new salt and nonce on every write |
| `MemoryStore` | Tests |

In `auto` mode an existing `secrets.enc` wins, then a working keychain. If the
keychain probe fails, the file store is used only when
`BOT_SECRETS_PASSPHRASE`
is set. Otherwise opening the store fails. It does not silently create a file.

The keychain cannot list entries, so names are kept in an `__index__` entry
with
a recovery copy, `__index__.bak`.

### 1.2 Entries and metadata (`fill.rs`)

- Values are stored under `fill/<name>`.
- Metadata is stored in `fill-secrets.json`, version 2. It holds no passwords
or
  seeds, but does hold login identifiers and owner notes in plaintext.
- `VaultKind` is `login` or `other`. It groups entries in the UI and does not
  affect security.
- Each entry has exact origins, verified desktop programs, `bot_ids` and
  `ask_before_use`. An empty bot list means no bot.
- Version 1 metadata migrates with an empty bot list.
- Limits: 1,024 entries, 256 bot-made entries per bot, 64 KiB per value.

Logins currently have three shapes:

| Source | Shape |
|---|---|
| Vault screen and CSV import | One secret (password) plus plaintext `login_id` metadata |
| `secret_request` login | Two secrets: `<name>/username` and `<name>/password` |
| `account_register` | One secret plus nested account metadata |

### 1.3 Use

- `browser_fill`, `desktop_type` and `desktop_set_value` take a `secret` name.
- Browser use checks both the field's frame origin and the top-level origin,
and
  checks again before insertion.
- Desktop use needs a verified program identity on the entry's list.
- Outside `Full` autonomy mode, every use asks the owner except when a standing
  grant covers that exact secret on that exact browser origin (with matching
  frame and top-level origins). Desktop programs and TOTP never have standing
  grants.
- On `Full` autonomy mode, the default `full_access_lane` (`approval.rs`)
  currently converts `always_ask` into an allow for owner-started runs,
  owner-authored scheduled/trigger runs and webhook or inbound-mail runs the
  owner set up, because `browser_fill`, `desktop_type` and
  `desktop_set_value` do not override `full_access_asks_for`. In addition,
  `Full` mode has explicit waivers for a bot's own registered accounts and their
  TOTP codes (`full_signup_waives`, `full_totp_waives`).
- A standing grant does not waive the extra approval for a run that has read
  untrusted content. Externally started and delegated runs cannot use one.
- After a browser fill, the filled fields are masked and page captures are
refused
  until navigation. Live view also stops sending frames.
- Recorded workflow replay (`crates/workflow-replay`) types `fill/` secrets into
  browser fields through the same origin checks, and refuses desktop secret
  steps. MCP server mode (`mcp:computer` in `mcp_server.rs`) currently exports
  `browser_fill`, `desktop_type` and `desktop_set_value` (always asking via an
  owner card, because external runs cannot use standing grants).

### 1.4 TOTP

- Supports SHA-1, SHA-256 and SHA-512, 6 to 8 digits, and periods of 1 to 300
  seconds.
- Accepts a base32 key or an `otpauth://` address.
- The seed is stored separately under `fill/__totp/<name>`.
- `totp:<name>` types the current code into an allowed web page. The code is
not
  returned to the model.
- Only accounts registered by a bot can have a seed. Owner-created entries
cannot.

### 1.5 Routes

| Route | Access and behaviour |
|---|---|
| `GET`, `POST /v1/fill-secrets` | Owner; list or create; no value returned |
| `PUT`, `DELETE /v1/fill-secrets/{name}` | Owner; update or delete |
| `POST /v1/fill-secrets/reveal` | Owner at this computer only; needs `confirm: true`; audited before the read; `Cache-Control: no-store` |
| `GET`, `POST /v1/fill-grants` | Owner; list or create standing grants |
| `DELETE /v1/fill-grants/{id}` | Owner; revoke |
| `POST /v1/secret-requests/{call_id}` | Owner; answer a request once |
| `POST /v1/secret-requests/{call_id}/cancel` | Owner; cancel |
| `GET /v1/audit` | Owner; filtered, paged and redacted |
| `GET /v1/audit/export` | Owner; redacted CSV or JSON, up to 10,000 rows |
| `GET /v1/audit/verify` | Owner; checks append-only triggers and ID gaps; the log is not hash-chained |

Today the three `/v1/audit*` routes accept any `Owner` caller (including a
remote host administrator desktop). Under the proposed #222 rules (pending #218
review), reading or exporting vault audit metadata across `GET /v1/audit`,
`GET /v1/audit/export` and any other audit read or stream path must be
restricted initially to the local owner at this computer (`actor.local` and
`admin_desktop_never`, matching reveal and vault export), excluding bots,
token-only clients, ordinary paired devices and remote host administrator
desktops. Remote host administrator desktops keep existing access to non-vault
audit records, with all vault-related metadata excluded from remote queries
and exports; explicit vault queries (such as `kind=vault` or vault-filtered
queries) must return `403`. Counts, pagination, `GET /v1/audit/verify`
responses (aggregate integrity and ID-gap status only) and other read or
stream paths must not indirectly expose restricted vault metadata.

### 1.6 Audit

Management changes, reveals and secret-request submissions write an audit
record
first. If that write fails, the action stops.

Use is less consistent:

- Standing-grant use writes `secret.standing_grant_used`, but ignores a failed
write.
- Card approvals write a generic `approval.approved` record with no explicit
  vault-entry field, and also ignore a failed write.
- There is no common record for a refused or failed vault use.
- `audit_log` rejects updates and deletes through database triggers.

### 1.7 Import, export and backup

- The desktop app imports Chrome and Bitwarden CSV files. Imported entries
default
  to no bots and ask-every-time.
- The CSV preview shows the first 20 rows. It has no per-row selection,
explicit
  size limit or all-or-nothing write.
- `bot backup` creates an encrypted, chunked container (Argon2id at 64 MiB and
3
  passes, ChaCha20-Poly1305).
- `--include-secrets` does not include vault entries. The state bundle skips
  `fill/` because it does not carry the vault metadata.
- There is no vault export.

### 1.8 Known gaps

1. **Windows size limit.** Credential Manager allows 2,560 bytes per
credential,
   stored as UTF-16: about 1,280 characters. The vault's own limit is 64 KiB.
The
   name index has the same limit and covers every secret in the service, not
only
   vault entries. A direct Win32 probe on Windows 11 confirmed the limit:
   2,560 bytes passed, 2,561 and 2,562 bytes failed with error 1783, the
   `__index__` data failed at 52 entries (2,602 UTF-16LE bytes) and a 64 KiB
   value failed. The probe did not go through Praxi's `KeyringStore`, and
   end-to-end validation of a replacement backend has not been run.
2. **Metadata durability.** `fill-secrets.json` is replaced by rename, but the
   writer does not sync the file or explicitly set owner-only permissions, as
the
   encrypted store does on Unix.
3. **CLI bypass.** `bot secrets set` and `delete` do not refuse `fill/` names,
so
   they can change a value without vault rules or vault audit.
4. **Audit display.** The viewer redacts any field whose key contains `secret`.
   `fill_grant.create` uses that key for the entry *name*, so the name is
   hidden. Separately, `kind_of` in `audit_routes.rs` categorises
   `fill_secret.update` as `update` instead of `permission`.
5. **Existence oracle on refusal.** Today, a known entry disallowed for a bot
   (`FillError::NotAllowed`) and an unknown entry (`FillError::Unknown`) return
   different messages.

## 2. Threat model

### 2.1 Assets

1. Secret values: passwords, API keys, TOTP seeds and codes, private keys and
   secure-note bodies.
2. The backend passphrase, derived keys and export passphrases.
3. Rules and grants, because changing them can redirect a secret.
4. Private metadata: sites, usernames, notes and which bot uses what.
5. Audit integrity.

### 2.2 Attackers

| Attacker | Can do | In scope |
|---|---|---|
| Prompt-injected page, mail, file or tool result | Steer the model; build a lookalike page; echo typed text | Yes |
| Model or model provider | See everything in model context; request any tool call | Yes |
| Another bot | Ask for or guess entry names | Yes |
| Malicious MCP server, skill or tool | Return hostile text; ask for secrets | Yes, through Praxi's interfaces |
| CLI provider process | See its prompt, tool results, arguments and environment | Yes, for what Praxi passes to it |
| Paired device or channel user | Call peer routes; send messages | Yes |
| Hostile import file | Exploit parsing, size, names or origins | Yes |
| Someone with a copied data directory | Read files offline | Yes; protection depends on the backend and passphrase |
| Process running as the same OS user | Read what the user can read | No |
| Administrator, kernel or physical access to an unlocked machine | Full control | No |

### 2.3 Trust boundaries

| Boundary | Rule |
|---|---|
| **Daemon** | The only component that resolves a value for use. It checks bot, place, approval and audit. |
| **Desktop UI** | Trusted for owner input and deliberate reveal. It must not store values. JavaScript strings cannot be reliably wiped. |
| **Host administrator desktop** | Treated as owner for vault management on a host (`peer.rs`), but blocked from `POST /v1/fill-secrets/reveal` (`admin_desktop_never` + `actor.local`). Vault export and (initially, pending #218 review) vault audit metadata reads and exports must stay local-owner-only like reveal; remote host admin access to non-vault audit records is preserved with vault metadata excluded and explicit vault queries returning `403`. |
| **CLI providers** | Treated as model context. Values must not enter prompts, arguments, environment variables or tool results. |
| **MCP and tools** | Untrusted for values. Only reviewed built-in tools may receive a value, inside the daemon. MCP configuration cannot reference `fill/`. |
| **Model context** | May receive an entry name, kind, allowed places and a result code. Never a value. |
| **OS secret backend** | Trusted to protect data at rest within the OS account's limits. |
| **Destination site or program** | Receives the value by design. Praxi cannot control what it does next. |

Initially (pending #218 review), reading or exporting vault audit metadata
across `GET /v1/audit`, `GET /v1/audit/export` and any other audit read or
stream path is restricted to the local owner at this computer (`actor.local`
and `admin_desktop_never`). Bots, token-only clients, ordinary paired devices
and remote host administrator desktops cannot read or export vault audit
metadata. Remote host administrator desktops keep existing access to non-vault
audit records, with all vault-related metadata excluded from remote queries
and exports and explicit vault queries returning `403`. Counts, pagination,
`/v1/audit/verify` responses and other read paths must not indirectly expose
restricted vault metadata.

### 2.4 Leak channels

"Tested" means the canary suite from #220 covers the channel today.

| Channel | Scope | Status at the checked commit |
|---|---|---|
| Provider requests and tool results | In | Tested: `crates/agent-core/src/tests/fill_secret/vault_leak.rs` |
| Events and SSE source | In | Tested: `crates/agent-core/src/tests/fill_secret/vault_leak.rs` |
| Run journal, chat history and stored steps | In | Tested: `crates/agent-core/src/tests/fill_secret/vault_leak.rs` |
| Approval cards and audit rows | In | Tested: `crates/agent-core/src/tests/fill_secret/vault_leak.rs`; see also `crates/daemon-api/src/tests/fill_secrets.rs` |
| `tracing` logs | In | Tested: `crates/agent-core/src/tests/fill_secret/vault_leak.rs` |
| Page snapshots and desktop accessibility tree | In | Tested: `crates/agent-core/src/tests/fill_secret/vault_leak.rs` |
| Data-directory files | In | Tested by disk scan: `crates/agent-core/src/tests/fill_secret/vault_leak.rs` |
| Browser screenshots and live view | In | Blocked after a fill: `crates/browser-cdp/src/live_view.rs`, `secret_latch_suppresses_screenshots_fresh_and_repeated_frames`; not in the canary suite |
| Desktop screenshots | In | Gap: needs a rule and a test; tracked gap #223 |
| Memory and knowledge stores | In | Disk scan only; no scripted write; tracked gap #220 |
| Telegram, Discord and other channels | In | Gap: no canary test; tracked gap #220 |
| MCP server mode | In | Gap: no canary test; tracked gap #220 |
| Import, export and backups | In | Needs tests with #224; tracked gap #224 |
| Clipboard | In for bot tools | Bot clipboard tools refuse secrets; an owner copy is cleared after 30 seconds; no canary test; tracked gap #220 |
| Crash dumps and swap | Out | Documented limit |

### 2.5 Out of scope

- Protection from malware or a shell running as the same OS user.
- Protecting a value after the destination receives it.
- Payment card numbers, CVVs and PINs.
- Passkeys and hardware keys.
- CAPTCHA solving or bot-detection bypass.
- Cloud sync, sharing between people and a browser extension.
- Replacing a general-purpose password manager.

## 3. Data model and boundaries

### 3.1 Entry types

| Kind | Secret material | Metadata | Allowed use |
|---|---|---|---|
| `login` | Password; optionally username and TOTP seed | Site label, username if not marked secret | Allowed web fields and programs |
| `api_key` | Key | Service label | Allowed web fields and programs; no HTTP injection in this version |
| `ssh_key` | Private key and its passphrase | Public key, fingerprint, comment | Signing only; never typed or returned |
| `note` | Note body | Title | Owner reveal only; no bot use |
| `other` | Existing single value | Existing metadata | Existing fill behaviour |

TOTP is part of a login, not a separate kind. `other` stays for compatibility,
but the Rust/OpenAPI schema descriptions (and any UI copy) should stop
suggesting it for payment card data or PINs.

First tranche (#219, decided 31 Dec 2026): `login`, `api_key` and `note`,
plus `other` for compatibility. Owner-created TOTP and SSH stay outside
that tranche. An unsupported `ssh_key` entry must be refused rather than
partially implemented, and the new entry types stay unavailable in MCP
server mode until #220 has the relevant canary coverage. The `ssh_key`
row above is future design only, not first-tranche scope.

Once `note` and `ssh_key` exist, kind becomes a security property. The daemon
must
check it in every read path, not only in the UI.

### 3.2 Metadata and secret material

Metadata may contain:

- name, kind, label, exact origins, program identities and bot IDs;
- use mode, creator and timestamps;
- *whether* a field exists, such as `has_password` or `has_totp`;
- a public SSH key and fingerprint.

These are always secret material:

- passwords, API keys, TOTP seeds, generated codes and private keys;
- secure-note bodies;
- a username the owner marks as secret;
- a hash, length, prefix or strength score derived from a secret.

The existing `note` metadata field remains a plaintext owner comment. The UI
must
say so and must not present it as a secure note.

Username visibility is decided for the first tranche: a username is shown
to an authorised bot by default, with an explicit per-entry
**username is secret** setting. A secret-marked username is secret
material (above) and must never appear in model-visible outputs or logs.

### 3.3 Storage format

Metadata version 3 is decided for the first tranche. Proposed shape:

```text
Entry {
  kind
  payload_version        # absent or 0 = existing raw value
  entry_id               # opaque, immutable; section 3.7
  site_name, login_id?, owner_comment
  origins[], programs[], bot_ids[]
  mode                   # ask | remembered
  fields_present[]       # names only
  created_by, created_at_ms, updated_at_ms
}

Grant {
  id, entry, bot_id, verified_origin_or_program, kind
  created_at_ms, expires_at_ms?
}
```

- Existing raw values stay readable. The daemon uses `payload_version` and
never
  guesses the format from the value. Payload versions are explicit.
- A typed entry is one versioned payload, so its fields change together.
- Until migrated, a TOTP seed stays under `fill/__totp/<name>`.
- Unknown kinds, payload versions and metadata versions are rejected and
  fail closed.
- Size limits are checked against the active backend before any write.
- An empty `bot_ids` list means no bot has access.
- Ask-every-time is the default. A remembered approval must be scoped to
  one specific bot, entry, verified origin or program, and an expiry. It
  must not bypass the additional approval required after untrusted
  content, and existing standing grants must not silently widen to other
  bots.
- That expiry is required on any remembered approval, including one stored
  as a browser-origin Grant. `expires_at_ms` stays optional in the Grant
  shape only so that this decision does not invent an expiry for a
  standing grant that already exists. Question 4 still chooses what
  happens to those. A program as
  `verified_origin_or_program` is not settled while section 5.1 item 6
  and section 1.3 keep desktop programs off standing grants.

Windows storage is decided for the first tranche and comes first, before
typed entries: a randomly generated 256-bit key protected by Windows
Credential Manager, with vault values in a separate versioned encrypted
file (not `secrets.enc`), owner-only permissions and durable atomic
replacement. A missing key, an invalid file or a decryption failure must
fail closed without replacing the vault with an empty one. The actual
Praxi backend must be validated end to end with generated values,
including migration, interrupted writes, key loss and rollback, before
moving on to typed entries; the direct Win32 probe in section 1.8 alone
is not sufficient.

### 3.4 Migration and rollback

1. Migrations go forward only, and an entry gains no access from one.
2. Existing entries keep their names, values, places, bots and ask setting.
3. Existing grants do not record a bot. They must not silently become grants
for
   every bot added later.
4. `<name>/username` and `<name>/password` pairs are not merged automatically.
The
   owner may be offered a merge.
5. Version 2 metadata is saved before version 3 is written.
6. An older build refuses newer metadata, so rollback means restoring the saved
   file. Entries created after the upgrade are then unavailable. If a migration
   also moves values to a new backend, restoring the metadata is not enough: the
   old copies must stay readable by the older build until the owner ends the
   rollback window, or be written back to the old store first. Changing or
   deleting an entry during that window must also delete its old copy, so that a
   rollback never brings back a deleted or replaced value.
7. Any new field that affects security requires a metadata version bump. An
older
   build of the same version could otherwise drop it when saving.

### 3.5 Unlock and lock lifecycle

Today there is no separate vault lock. The vault is usable while its backend
is.

| State | Meaning | Behaviour |
|---|---|---|
| `Unavailable` | Backend or metadata cannot be opened | Refuse all use; show the reason without backend text |
| `Ready` | Backend is open | Apply normal rules |
| `Locked` (proposed) | Owner paused vault use | Refuse resolve, reveal, import and export |

- With the encrypted file, the daemon keeps the passphrase in memory while it
runs
  and derives the key for each operation.
- With the keychain, unlocking follows the OS session.
- `Locked` would be a policy stop. It must not be described as encryption
unless
  the backend key is also discarded.
- Locking must cancel pending vault approvals and prevent later reads.
- Headless hosts must not unlock through chat, a model tool or a paired phone.

### 3.6 Use sequence

1. The model names an entry and a target.
2. The daemon checks kind, bot, exact origin or program, and lock state.
3. The normal approval and untrusted-content rules run.
4. The daemon writes the "authorised" audit record. If that fails, it stops.
5. It checks the live target and the lock state again.
6. It reads the value into memory and registers it with the redactor.
7. It delivers the value, then wipes its own copy.
8. It writes the outcome and returns a fixed result code.

Workflow replay must pass through this same sequence (kind, bot, origin or
program, lock state, approval and both audit records).

### 3.7 Audit events

Vault uses share the existing append-only `audit_log` store (keeping the
no-update and `audit_log_no_delete` triggers intact). Every execution path —
interactive runs, standing grants, MCP server mode (`mcp:computer`) and
workflow replay — must emit through the same vault audit path. A use needs two
linked records because the log is append-only:

| Event | When |
|---|---|
| `vault.use_authorized` | Before the value is read; a failed write blocks the use |
| `vault.use_finished` | After delivery, linked by `use_id`, with outcome `used` or `failed` |
| `vault.use_refused` | First refusal for a distinct key admitted before the per-run cap (rule, check, unknown/invalid name or owner denial); written immediately; no value read. A distinct key first seen after the cap trips has no individual row |
| `vault.use_refused_summary` | Append-only periodic and run-end / clean-shutdown flush for repeated identical refusals of a key that already has a `vault.use_refused` row in that run |
| `vault.use_refused_overflow` | Written immediately when the per-run distinct-key cap first trips. Counts suppressed attempts and distinct suppressed keys (integers only; the keys are not written). Later suppressed attempts flush append-only on the same bounds |

Fields (strict allow-list): `use_id`, UTC timestamp (`first_at` and `last_at`
on summary and overflow rows), `bot_id`, `run_id`, opaque `entry_id`
(immutable identifier generated in #219 metadata version 3, never derived from
user text), `field_kind` (fixed enum), `tool`, `place`, `authority` (`card`,
grant ID, or a Full-mode policy waiver), `outcome` (fixed enum) and
`reason_code` (fixed closed-set code), plus bounded summary/overflow
counters (`count`, `suppressed_count`, `suppressed_distinct_keys`,
`distinct_key_cap` and optional crash-gap flag `counts_may_be_incomplete`).
An overflow row records those integers only and does not record the
suppressed keys.

The waiver value covers fills that `Full` mode allows without a card. Today
those are recorded as `approval.auto_allowed`, usually with reason
`mode.full.policy`, or `mode.full.own_signup` for some fills of a bot's own
sign-up accounts.

Opaque entry identifiers: store `entry_id` under the key `entry_id`, not
`secret`, so the audit redactor preserves the opaque ID. Rows written from
the metadata version 3 migration onward must not persist user-chosen or
sensitive entry names. Historical pre-v3 rows stay as stored, including
existing `fill_secret.create` names and origins (the management-record rule
below). The viewer must resolve the display label from live vault metadata
at read time, and render a non-identifying placeholder plus the opaque
`entry_id` when an entry has been deleted or when the row has no live label.
Unknown or invalid-name refusals must record the fixed sentinel `none` and a
fixed closed-set `reason_code`, never echoing raw model input.
Model-facing refusals stay uniform across unknown and disallowed entries (no
existence oracle; see gap 5 in section 1.8), while the local-owner-only audit
row records the specific closed-set `reason_code`.

Place and verified program identity: for web fills, `place` must record the
exact origin only (`scheme://host[:port]`). For desktop fills, `place` must
record only an opaque verified program identifier backed by platform-verified
identity (such as publisher or code-signature with executable hash, or an
OS-verified app ID registered in entry metadata). A basename alone must not
establish trust and is never logged.

From the metadata version 3 migration onward, do not record secret values,
usernames, TOTP seeds or generated codes, user-chosen entry names, URL path,
query or fragment, page title or content, program filesystem paths,
command-line arguments, window titles, raw errors or raw invalid model input
in new audit rows. API responses and CSV/JSON exports must not return those
fields. Historical pre-v3 rows are not rewritten to meet this rule. How reads
and exports treat names and origins already stored on those rows is stated
with the management-record rule below.

Proposed filter changes (not yet implemented): update `kind_of` in
`crates/daemon-api/src/audit_routes.rs` so `vault.*`, `fill_secret.*`,
`fill_grant.*`, `secret_request.*` and legacy `secret.standing_grant_used`
match `vault` ahead of generic substring checks such as `update` and
`authorized`. Otherwise `vault.use_authorized` falls under `approval` while
`vault.use_finished` and `vault.use_refused` fall under `other`, and a
`secret_request.*` action also falls under `other`. The existing actions,
each with a `name` payload, are `secret_request.requested`,
`secret_request.submit`, `secret_request.cancelled`,
`secret_request.refused`, `secret_request.expired`,
`secret_request.parked` and `secret_request.stored`.
`secret_request.requested` and `secret_request.submit` also carry `origin`.
Classifying the whole `secret_request.*` prefix, not only
`secret_request.requested` and `secret_request.submit`, keeps every current
`secret_request.*` row inside `kind=vault`. Leaving one of those actions as
`other` would show its name, and for the two actions that carry `origin`
that origin as well, to a remote host administrator desktop under the
local-owner-only rule. Add `vault` to `KINDS` in that file and to the `kind`
query parameter description in the OpenAPI schema, and add optional
`entry_id` and `outcome` query parameters on `GET /v1/audit`.

Fail-closed writes and interrupted runs: every audit write failure must fail
closed. If writing `vault.use_authorized` fails, the daemon must not read the
value and must return a fixed refusal. If writing `vault.use_finished` fails
after delivery, delivery cannot be undone; the daemon must visibly surface the
audit failure to the local owner and block all further vault use for the rest
of that run. If writing `vault.use_refused`, `vault.use_refused_summary` or
`vault.use_refused_overflow` fails, the refusal still stands, the audit failure
must be visibly surfaced to the local owner, and all further vault use for the
rest of that run must be blocked so probing cannot continue unrecorded. While
audit storage remains unhealthy, any subsequent run also fails closed at
`vault.use_authorized`. If the daemon stops or crashes between
`vault.use_authorized` and `vault.use_finished`, the orphaned authorised row
must never be hidden or dropped; the API and viewer must display it explicitly
as `outcome unknown`.

Bounded refusal aggregation, crash-loss visibility and overflow (no `UPDATE`):
a full `vault.use_refused` row is written only for a distinct key admitted
before the per-run cap. The key is
`(bot_id, entry_id_or_sentinel, place, reason_code)`. The cap (for example,
64) is the maximum number of distinct keys in one run that receive that full
row. A key within that maximum is admitted: its first refusal is written
immediately, so a crash cannot erase the fact of the refusal for an admitted
key. The next distinct key, the one that would exceed the cap, trips the cap,
is not admitted, gets no individual row, and is represented only by
append-only `vault.use_refused_overflow` aggregates. A distinct key first
seen after the cap has already tripped is treated the same way.
Subsequent identical refusals of an admitted key increment an
in-memory counter and flush as append-only `vault.use_refused_summary`
rows on small count and time bounds
(for example, 25 repeats or 10 seconds) and on run end or clean daemon
shutdown. Because in-memory counts accumulated since the last flush are lost
on an unclean shutdown or crash, the daemon must flag interrupted runs that
did not complete a clean run-end flush, and the viewer must visibly mark
those runs' repeat counts as possibly incomplete, never exact. When the cap
trips, the daemon must write an append-only `vault.use_refused_overflow` row
immediately, rather than waiting for the repeat-flush bound. That first
overflow row counts the tripping attempt. Further suppressed attempts (later
attempts on keys that were not admitted, including repeats of those keys)
flush as additional append-only `vault.use_refused_overflow` rows on the same
count, time and run-end bounds. Each overflow row counts suppressed attempts
(`suppressed_count`) and the number of distinct suppressed keys
(`suppressed_distinct_keys`), each as the increase since the previous
overflow row. Recognising a repeat uses process memory only, and the key is
not written on the overflow row. That memory is bounded (for example, 1,024
suppressed keys per run). Past the bound, attempts are still counted but new
keys are not, and the viewer shows a distinct total that has reached the
bound as "at least" that number.
A crash after the cap trips still leaves that first
overflow row. Only the unflushed delta (suppressed attempts not yet flushed,
and distinct suppressed keys not yet included in a flushed count) is
disclosed as possibly incomplete. Rows already written are never
updated, so the API and viewer derive the `counts_may_be_incomplete` flag at
read time for the summary and overflow rows of an interrupted run. The viewer
must highlight overflow, show those counts, and mark an unflushed crash delta
as possibly incomplete rather than exact. Enforcement still refuses every
attempt, including an attempt that has no individual row.

Access control and export hygiene: initially (pending #218 review), reading or
exporting vault audit metadata across `GET /v1/audit`, `GET /v1/audit/export`
and any other audit read or stream path is restricted to the local owner
(`actor.local` and `admin_desktop_never`), excluding bots, token-only clients,
ordinary paired devices and remote host administrator desktops. Remote host
administrator desktops keep existing access to non-vault audit records, with
all vault-related metadata excluded from remote queries and exports, and
explicit vault queries (such as `kind=vault` or vault-filtered queries)
returning `403`. The exclusion covers historical pre-v3 vault rows.
It also covers every `secret_request.*` row, because `kind_of` classifies
that prefix as `vault`. Counts, pagination, `/v1/audit/verify` responses
and other read paths must not indirectly expose restricted vault metadata.
`GET /v1/audit/export` keeps spreadsheet formula-prefix escaping (`csv_escape`).
Exports carry opaque `entry_id` where the row has one. They do not carry
user-chosen entry names or raw historical name or origin fields. Because
exact places, bot IDs and timestamps remain sensitive operational metadata,
exports must be treated as sensitive and the UI and security guide should
warn owners accordingly.

Management events keep their current names and "no record, no change" rule.
New `fill_secret.*` and `fill_grant.*` management audit records must migrate
to opaque `entry_id` values alongside metadata version 3. Historical pre-v3
records remain untouched to preserve append-only integrity, including
existing `fill_secret.create` rows, which contain entry names and origins.
Stored rows are not rewritten. API responses and CSV/JSON exports must not
return those raw name or origin fields; redact or suppress them. The same
applies to any program filesystem path stored on a historical row. The
local-owner viewer may show only a live-resolved label or the
non-identifying placeholder. An export carries opaque `entry_id` where the
row has one, and no raw name. Remote host administrator desktops remain
excluded from all vault metadata, including those historical rows.

### 3.8 Import and export constraints

Import:

- Only the owner can start one. No bot tool, MCP tool, channel or paired
device can.
- Only the local owner at this computer can import or restore. Administrator
  desktops are refused unless the maintainer agrees otherwise.
- Files have size, row and field limits. Unknown formats fail closed.
- The owner reviews names and sites, and chooses entries. Passwords are not
shown.
- Entries start with no bots and ask-every-time.
- Origins are exact. Wildcards are refused, and `http://` origins need a
warning.
- Cards, identities, attachments and passkeys are skipped and counted.
- The app never makes a plaintext temporary copy.
- A partial failure must be reversible or clearly resumable without
duplicates.

Export:

- Only the local owner at this computer can export, enforced both in the handler
  with `actor.local` and in `admin_desktop_never`.
- Only an encrypted export is supported. There is no plaintext CSV or JSON
export.
- It includes entries and rules. Standing grants are excluded by default.
- It reuses the backup container construction with a different file
identifier.
- The passphrase is read with hidden input and never passed as an argument.
- Restore shows additions and conflicts before changing anything.
- Bot IDs that do not exist on the target are dropped, never remapped by name.
- Start and finish are audited with counts, not entry contents.

## 4. Follow-up issues

| Issue | What this design settles | Decision still needed |
|---|---|---|
| [#219](https://github.com/emreocell/Praxi-Bot/issues/219) entry types | Three-PR first tranche decided 31 Dec 2026: (1) Windows storage (random 256-bit Credential Manager key, separate versioned encrypted file, fail closed, end-to-end backend validation), (2) metadata v3 with `login`/`api_key`/`note` plus `other`, explicit payload versions, username shown by default with a per-entry secret setting, (3) per-entry rules (empty `bot_ids` means nobody, ask-every-time default, remembered approval scoped to bot, entry, verified origin/program and expiry, never bypassing the extra approval after untrusted content). TOTP and SSH are outside the tranche, `ssh_key` is refused, and new types stay out of MCP server mode until the #220 canary exists | Maintainer review of this RFC update and of the Windows storage PR before the later slices are approved; remaining trade-offs in section 5.4 |
| [#222](https://github.com/emreocell/Praxi-Bot/issues/222) audit log | Two linked records, opaque `entry_id` (including new `fill_secret.*` and `fill_grant.*` management records alongside metadata v3, historical rows untouched), fail-closed writes, bounded refusal aggregation with crash-loss and overflow handling, verified program IDs (no paths, args, window titles or basename-only trust), local-owner-only vault audit read/export initially (preserving remote host admin access to non-vault audit records, excluding vault metadata, returning `403` on explicit vault queries and preventing indirect metadata leaks via counts, pagination, verify or other read paths), indefinite first-release retention in `audit_log`, proposed `vault` filters | Formal #218 RFC review and agreement before implementation (no remaining #222 design open questions; archive or rotation only after measuring real growth) |
| [#223](https://github.com/emreocell/Praxi-Bot/issues/223) role-based autofill | Use sequence, places, leak channels, refusal when masking is impossible | Tool shape; desktop screenshot policy; whether TOTP is a later step |
| [#224](https://github.com/emreocell/Praxi-Bot/issues/224) import and export | Safe defaults, encrypted-only export, restore rules | First formats; KeePass dependency; relationship to `bot backup` |

Notes for each issue:

- **#219** first tranche is the three separate, reviewable PRs above, in
  that order, each with migration, failure and leakage tests. Owner-created
  TOTP can reuse the existing code later. SSH should be separate because it
  needs an agent, remote verification and a Windows design. The later
  slices are not approved until the maintainer has reviewed this RFC
  update and the Windows storage PR.
- **#222** reuses `audit_log` and extends the audit routes and viewer with a
  `vault` filter rather than adding a second log. No implementation starts
  before the #218 RFC is reviewed and agreed; once agreed, #222 lands in two
  slices: (1) audit records (including `entry_id` on new `fill_secret.*` and
  `fill_grant.*` rows), bounded refusal aggregation and overflow, `vault`
  filters, local-owner-only vault audit access control (with non-vault remote
  admin access preserved) and validation tests first; (2) the Vault activity
  UI screen (coordinating with #221) after.
- **#223** can reuse existing sensitive-field detection and the browser
capture
  block. It still needs username roles, a multi-step login and desktop
masking.
- **#224** should harden the existing CSV import before adding formats.

Suggested order:

1. Fix the Windows size limit (#219 slice 1). The direct Win32 probe is
   done; end-to-end validation through the actual Praxi backend, including
   migration, interrupted writes, key loss and rollback, is part of that
   PR and must pass before typed entries.
2. Add metadata version 3 and typed entries (#219 slice 2), then per-entry
   rules (#219 slice 3), once the maintainer has reviewed this RFC update
   and the Windows storage PR.
3. Add the vault audit records, filters, local-owner access control and tests
   (#222 slice 1), followed by the Vault activity UI screen (#222 slice 2),
   once the #218 RFC is reviewed and agreed.
4. Add owner-created TOTP and harden CSV import.
5. Add role-based autofill.
6. Add encrypted export and more import formats.
7. Design SSH agent support separately.

## 5. Recommendations and open questions

### 5.1 Recommendations

1. Evolve fill secrets. Do not create a second vault.
2. Never return TOTP codes to the model, even as a per-entry option.
3. Keep payment cards out of scope and remove card wording from `other`.
4. Show the username to an authorised bot by default, with a
   "username is secret" option. Decided for #219 (31 Dec 2026); a
   secret-marked username must never appear in model-visible outputs or
   logs.
5. Bind each remembered choice to one bot, entry and verified origin or
   program, with an expiry. Decided for #219 (31 Dec 2026); it must not
   bypass the additional approval required after untrusted content.
6. TOTP is outside this tranche (section 3.1), so this item does not
   decide it. Desktop programs are not reconciled: section 1.3 says they
   never have standing grants, while item 5 records a remembered approval
   for a verified program. Do not implement that program scope until the
   maintainer says which rule wins (section 5.4).
7. Refuse `fill/` names in `bot secrets set` and `delete`, or route those
commands
   through the vault service.
8. Write vault metadata with owner-only permissions and sync it to disk.
9. Refuse a desktop screenshot when a filled value cannot be reliably masked.

### 5.2 Open questions for the maintainer

The recommendations below are proposals, not agreed decisions, except where
a question records a maintainer decision for the #219 first tranche
(31 Dec 2026, questions 1, 4, 6 and 7 in part). Question 4 is only the
no-silent-widening constraint; its mechanism stays open. Those decisions
do not settle the other questions. The maintainer will review this RFC
update and the Windows storage PR before approving the later #219
slices. The validation tests are proposed and
have not been run for this document. Tests named in full already exist on
`main`.

1. **Windows storage (decided for #219, 31 Dec 2026):** keep a random key
   in Credential Manager and encrypt the vault in a file; do not split
   large values across credentials.
   - **Decision:** on Windows, use a randomly generated 256-bit key
     protected by Credential Manager and encrypt vault values in one
     separate versioned file. The size limit in section 1.8 is confirmed by
     the direct Win32 probe, but that probe alone is not sufficient: the
     actual Praxi backend must be validated end to end with generated
     values, including migration, interrupted writes, key loss and
     rollback, before typed entries. The file must not be called
     `secrets.enc`, because `auto` mode would select it as the main store.
     It needs owner-only permissions and durable atomic replacement. A
     missing key, an invalid file or a decryption failure must fail closed
     and never start a new empty vault over the old file.
   - **Security trade-offs:** a copied file is unreadable without the key, each
     write is all-or-nothing, and vault names no longer fill the shared name
     index. In return, one key protects every entry, losing it loses the vault,
     and someone who can replace the file could put back an older copy
     unnoticed. Software running as the same OS user stays out of scope
     (section 2.2).
   - **Rejected alternatives:** splitting a value across credentials, because a
     crash can leave it half-written and the extra names make the index problem
     worse; lowering the vault limit to fit one credential, because long keys
     and notes would be refused and the index would still overflow; an
     unencrypted file.
   - **Required validation (Windows storage PR):** on Windows with
     generated values, repeat the direct-probe cases end to end through the
     actual Praxi backend and the replacement storage:
     a 2,560-byte credential, a value just over that, a large `__index__`
     entry and a 64 KiB vault value. Stop the process at each write step and
     confirm that either the old or the new value survives intact. Remove the
     key and confirm that use is refused and the file is unchanged. Confirm
     the same refusal, with the file unchanged, for an invalid or truncated
     file and for a decryption failure. Migrate
     existing values and confirm that each old copy is deleted only after the
     new one has been read back and the rollback window has ended. Roll back
     both before and after that deletion, and confirm that the older build can
     read every migrated value, after a write-back in the second case. Delete
     one entry and change another before rolling back, and confirm that neither
     old value is readable.
2. **Audit retention:** keep vault records indefinitely, or use a separate
table
   with a fixed retention period?
   - **Recommended:** keep vault records indefinitely in the existing
     append-only `audit_log`, with no automatic deletion, as the first-release
     option (preserving `audit_log_no_delete`, `/v1/audit/verify` ID-gap
     checks and compatibility with hash-chaining work in #1098). Measure real
     storage growth and query latency before deciding whether a later release
     needs archive or rotation. Tell the owner that deleting an entry does not
     erase its historical audit metadata. For rows created from metadata
     version 3 onward, persist opaque `entry_id` values rather than
     user-chosen entry names (section 3.7). Migrate new `fill_secret.*` and
     `fill_grant.*` management audit records to opaque `entry_id` values
     alongside metadata version 3. Leave historical records untouched,
     including existing `fill_secret.create` rows that contain entry names
     and origins, to preserve append-only integrity. Do not return those raw
     historical name or origin fields in API responses or CSV/JSON exports;
     redact or suppress them. The local-owner viewer may show only a
     live-resolved label or the non-identifying placeholder. An export
     carries opaque `entry_id` where the row has one, and no raw name.
     Remote host administrator desktops remain excluded from all vault
     metadata, including historical rows. Keep vault audit
     metadata local-owner-only initially across all read and export paths
     pending #218 RFC review: preserve existing remote host administrator
     desktop access to non-vault audit records while excluding all
     vault-related metadata from remote queries and exports, return `403` on
     explicit vault queries, and ensure counts, pagination, `/v1/audit/verify`
     responses and other read paths cannot indirectly expose restricted vault
     metadata.
   - **Security and privacy trade-offs:** there is one append-only log to
     protect, and nobody can use a retention rule to hide misuse. In return,
     the log grows monotonically over time (bounded refusal aggregation and the
     per-run distinct-key overflow cap limit pathological flooding growth), and
     metadata (`timestamp`, `bot_id`, `run_id`, opaque `entry_id`, exact web
     origin or opaque verified program ID, `outcome` and `reason_code`)
     persists on disk after an entry is deleted. For rows created from
     metadata version 3 onward, storing opaque `entry_id`s instead of
     user-chosen entry names — and prohibiting URL paths, queries,
     fragments, page titles, program paths, arguments and window titles —
     reduces long-term privacy exposure while keeping forensic traceability.
     Historical pre-v3 rows stay as stored. The reduction applies to new
     rows and to what responses and exports return, not to a rewrite of
     old rows.
   - **Rejected alternatives:** a separate table with fixed retention, because
     it needs its own viewer, export and integrity check and could discard the
     evidence of a compromise found late; removing the delete trigger so rows
     can be pruned, because that weakens every audit record; recording failures
     only, because a successful misuse would leave no trace.
   - **Proposed validation:**
     - *Leak and redaction canaries:* confirm that generated canary secret
       values, usernames, TOTP seeds and codes, URL paths, queries and
       fragments, page titles, program filesystem paths, command-line
       arguments, window titles and raw invalid model input appear in zero
       audit rows created after the metadata version 3 migration, and in zero
       audit API responses or CSV/JSON exports. User-chosen entry
       names are scoped separately, because existing `fill_secret.create`
       rows already store names and origins and historical rows stay
       untouched. Confirm zero user-chosen entry names in rows created
       after the metadata version 3 migration, and zero raw historical
       names or origins in API responses or CSV/JSON exports. Confirm the
       stored `fill_secret.create` rows are unchanged. Responses and
       exports redact or suppress those raw fields. The local-owner viewer
       may show only a live-resolved label or the non-identifying
       placeholder. An export carries opaque `entry_id` where the row has
       one, and no raw name. Confirm a remote host administrator desktop
       remains excluded from all vault metadata, including those historical
       rows. Confirm CSV formula-prefix escaping (`csv_escape`).
     - *Write failures, crash handling and `outcome unknown`:* confirm that a
       failed `vault.use_authorized` write blocks reading the value with a
       fixed refusal; that a failed `vault.use_finished`, `vault.use_refused`,
       `vault.use_refused_summary` or `vault.use_refused_overflow` write
       visibly surfaces an audit failure to the local owner and blocks further
       vault use for the rest of the run; that an orphaned
       `vault.use_authorized` row displays `outcome unknown`; that a simulated
       crash mid-refusal-buffer retains the immediately written
       `vault.use_refused` row for a key admitted before the cap, and marks
       the interrupted run's repeat counts as possibly incomplete; and that a
       simulated crash after the distinct-key cap trips still retains the
       immediately written `vault.use_refused_overflow` row, with only the
       unflushed suppressed-attempt and suppressed-distinct-key delta
       disclosed as possibly incomplete. Confirm that an admitted key keeps
       its individual row and that a distinct key first seen after the cap
       trips has no individual row.
     - *Refusal flooding, overflow and integrity:* confirm that repeated
       identical refusals of a key admitted before the cap coalesce into
       bounded append-only `vault.use_refused_summary` rows without `UPDATE`;
       that cycling distinct targets or names writes individual
       `vault.use_refused` rows only for keys admitted before the per-run
       cap; that each distinct key first seen after the cap trips has no
       individual row and is represented only by visible
       `vault.use_refused_overflow` rows; that those rows count suppressed
       attempts and distinct suppressed keys and do not store the keys; that
       a crash after the cap trips keeps the first overflow row and discloses
       only the unflushed delta as possibly incomplete; and that enforcement
       still refuses every attempt; that updating or deleting a vault row
       fails (`audit_log_no_delete` and no-update triggers) and
       `/v1/audit/verify` still passes; and write a large generated batch to
       measure database size and viewer speed.
     - *Local-owner-only access control:* confirm that bots, token-only
       clients, ordinary paired devices and remote host administrator desktops
       cannot read or export vault audit metadata across `GET /v1/audit`,
       `GET /v1/audit/export` or any other read or stream path, and that the
       local owner succeeds; confirm that remote host administrator desktops
       keep existing access to non-vault audit records with all vault-related
       metadata, including historical rows, excluded from remote queries and
       exports, that explicit vault queries return `403`, and that counts,
       pagination, `/v1/audit/verify` responses and other read paths do not
       indirectly expose restricted vault metadata.
     - *Filters, UI and schema:* verify `kind=vault` (covering `vault.*`,
       `fill_secret.*`, `fill_grant.*`, `secret_request.*` and legacy
       `secret.standing_grant_used`) ahead of generic substring checks.
       For each existing `secret_request.*` type
       (`secret_request.requested`, `secret_request.submit`,
       `secret_request.cancelled`, `secret_request.refused`,
       `secret_request.expired`, `secret_request.parked` and
       `secret_request.stored`), confirm the row is included in `kind=vault`,
       the local owner succeeds in reading it, and a remote host administrator
       desktop is excluded: an explicit vault query returns `403`, and counts,
       pagination, `/v1/audit/verify` and export do not leak it indirectly.
       Also verify `entry_id`, `outcome` and time filters; new `fill_secret.*`
       and `fill_grant.*` management audit records writing opaque `entry_id`
       values alongside metadata version 3, with historical pre-v3 rows
       untouched and their raw names and origins absent from responses and
       exports; live display-label resolution and deleted-entry
       non-identifying placeholder plus opaque-ID fallback; `outcome
       unknown`, audit-failure, crash-gap and overflow UI states; mock mode,
       EN/TR i18n, accessibility, OpenAPI snapshot and generated UI schema.
3. **Vault lock:** is an owner "pause vault" control needed in the first
release?
   - **Recommended:** yes. Include a simple pause as a policy stop, and do not
     describe it as encryption. It takes effect at once, cancels pending vault
     approvals and survives a restart. Only the local owner at this computer
     can resume; on a headless host, that means a command run on the host
     itself. If the saved state cannot be read, treat the vault as paused.
     Redaction must keep working while the vault is paused.
   - **Security trade-offs:** the owner gets one quick stop when something
     looks wrong, without editing every entry or grant. Scheduled work that
     needs a credential fails until the owner resumes. A pause does not protect
     against someone who can already read the storage backend.
   - **Rejected alternatives:** leaving it out, because the owner would have to
     disable bots or revoke grants one by one; starting with an idle timer or
     passphrase prompt, because it stops unattended work and needs a separate
     design for discarding the key; allowing resume from chat or a paired
     phone, because section 3.5 already bars both on headless hosts.
   - **Proposed validation:** pause while a card is open, and again between
     approval and the read; in both cases no value is read and the refusal is
     recorded. Restart and confirm the vault is still paused. Confirm that
     chat, a model tool, an MCP client, a paired phone and an administrator
     desktop cannot resume it. Confirm that reveal, import and export are
     refused, and that a canary registered before the pause is still masked.
4. **Existing grants:** ask the owner to renew them, or bind each one to the
bots
   allowed at migration time? The #219 decision settles only the
   constraint: existing standing grants must not silently widen to other
   bots, and migrations must never broaden access. Which mechanism below
   meets that constraint is still open.
   - **Recommended:** ask the owner to renew them. Migration makes old grants
     inactive, so the affected entries return to ask-every-time. In `Full` mode
     that holds only once question 9 is settled as recommended: until then the
     current lane can still turn the ask into an allow (section 1.3). One review
     screen lists each entry, origin and currently allowed bot, and each choice
     creates a new grant for one bot.
   - **Security trade-offs:** no bot keeps a standing permission the owner did
     not choose for it by name. Unattended runs that relied on an old grant
     stop at a card until it is renewed, so the upgrade notice must say so.
   - **Rejected alternatives:** binding each grant to the bots allowed at
     migration, because it avoids interruption but guesses the owner's intent
     and can include bots added after the grant was made; keeping grants with
     no bot, because they would cover every bot added later; removing them
     without notice.
   - **Proposed validation:** migrate version 2 metadata with grants on entries
     that allow no bots, one bot and several bots. Confirm that no old grant is
     honoured and every affected use asks, including in `Full` mode once
     question 9 is implemented. Renew for one bot and confirm that the others,
     and a bot added later, still ask. Restore the saved version 2 file and
     confirm that an older build can read it.
5. **Reveal:** is the existing local-owner reveal a permanent feature? It
differs
   from the original write-only description.
   - **Recommended:** yes, keep it, with today's limits: the local owner at
     this computer, explicit confirmation, an audit record before the read, and
     `no-store`. Never reveal TOTP seeds or SSH private keys. Correct the
     write-only wording at the top of `crates/daemon-api/src/fill_routes.rs`.
   - **Security trade-offs:** secure notes need reveal to be useful, and owners
     have less reason to keep a second plaintext copy. A revealed value is
     visible on screen and in UI memory that cannot be reliably wiped, and
     anyone at an unlocked session could confirm the prompt. An
     operating-system sign-in check could be added later.
   - **Rejected alternatives:** a strictly write-only vault, because notes
     could not be read back; reveal on an administrator desktop or paired
     device, because the value would leave this computer; reveal through chat
     or a bot tool, because it would enter model context.
   - **Proposed validation:** keep
     `the_admin_desktop_cannot_reveal_a_stored_secret` and
     `vault_bot_scope_ask_toggle_and_confirmed_owner_reveal` passing. Add cases
     showing that a missing confirmation, a paused vault and a failed audit
     write each return no value; that TOTP seeds and SSH keys are refused; and
     that a revealed canary reaches no log, event or audit row.
6. **SSH (decided for the #219 first tranche, 31 Dec 2026):** a separate
   RFC, outside the first tranche.
   - **Decision:** keep SSH outside the first tranche and refuse
     unsupported `ssh_key` entries rather than partially implementing them,
     until the separate RFC is agreed.
   - **Security trade-offs:** the first release stays smaller and adds no
     signing path before remote host checks and the Windows agent are designed.
     Owners keep using their current SSH agent. Some may store a private key as
     `other`, which can be typed into an allowed page, so the UI should warn
     against it.
   - **Rejected alternatives:** storing SSH keys now and adding signing later,
     because it collects high-value keys that nothing can use safely; typing a
     key into a terminal or writing it to a temporary file, because sections
     3.1 and 6 forbid these; signing without checking the remote host.
   - **Required validation (first tranche):** confirm that the API refuses
     `ssh_key` and that a stored record of that kind fails closed.
   - **Proposed validation (import, #224):** confirm that import skips and
     counts SSH items.
   - **Proposed validation (separate SSH RFC):** tests that each signature
     is tied to a named key and a verified host, that a changed host key is
     refused, and that the private key reaches no canary channel.
7. **MCP server mode (decided in part for #219, 31 Dec 2026):** the new
   entry types stay unavailable in MCP server mode until #220 has the
   relevant canary coverage. Whether existing vault fills stay allowed
   there is still open. `mcp:computer` already exports `browser_fill`,
   `desktop_type` and `desktop_set_value` (asking via an owner card because
   external runs cannot use standing grants). Should vault fills stay allowed
   there with an owner card, or be refused in MCP server mode?
   - **Recommended:** allow them only with a one-time owner card for every use.
     No standing grant, remembered choice or `Full` mode waiver may apply. The
     card should name the external client, the entry and the exact origin or
     program. Add the missing MCP canary test from #220 before new entry types
     can be used there. If that test fails, refuse the `secret` parameter in
     MCP server mode until it passes.
   - **Security trade-offs:** an external agent can complete a sign-in without
     seeing the value, and the owner decides each time. The owner must judge
     requests from a client Praxi does not control, and repeated cards can
     cause approval fatigue.
   - **Rejected alternatives:** refusing all vault fills there, which is the
     safer fallback but removes existing behaviour and may push owners to paste
     passwords into the external agent; allowing standing grants for external
     runs; returning a value or TOTP code to the client.
   - **Proposed validation:** with default settings and a bot in `Full` mode,
     call each of the three tools with a `secret` and confirm that every call
     shows a card, even when a matching grant exists. Confirm that denial,
     timeout and client disconnect read no value. Confirm that an entry the bot
     may not use is refused. Scan every MCP response, error and notification
     for the canary value.
8. **Backup:** should `bot backup` be able to include the vault, or should
vault
   export stay separate?
   - **Recommended:** keep vault export separate. `bot backup` continues to
     leave the vault out, including with `--include-secrets`, and says so when
     it creates or restores a backup.
   - **Security trade-offs:** the vault cannot leave through a routine or
     scripted backup, and the local-only rule in section 3.8 applies to every
     vault export. The owner has a second file and passphrase to look after,
     and someone who keeps only a `bot backup` loses the vault if the computer
     is lost.
   - **Rejected alternatives:** making `--include-secrets` cover the vault,
     because existing scripts would start copying it without a new decision;
     adding a separate vault flag to `bot backup` in the first release, because
     the export rules should be proven first; backing up values without their
     rules, because restored entries would lose their origin and bot limits.
   - **Proposed validation:** keep
     `a_vault_fill_secret_never_travels_in_a_none_or_all_bundle` passing, and
     scan a full `bot backup --include-secrets` file for the canary value and
     vault metadata. Confirm that each restore command refuses the other's
     file. Export and restore a generated vault, then confirm that origins and
     known bots are kept, unknown bots are dropped and no standing grant
     returns.
9. **Full autonomy mode:** should owner-created vault entries, desktop fills
   and TOTP always require an approval card or a standing grant even in `Full`
   mode, or should `Full` mode keep waiving cards for allowed entries?
   - **Recommended:** always require an approval card or a valid standing
     grant, including in `Full` mode. Desktop fills and TOTP always need a
     card. Webhook, mail and external runs also always need a card, because
     they cannot use standing grants. Make `browser_fill`, `desktop_type` and
     `desktop_set_value` require approval through `full_access_asks_for`, and
     review `full_totp_waives` and `full_signup_waives` separately so they
     cannot override that rule. If nobody answers the card, refuse the use.
   - **Security trade-offs:** a prompt-injected page or mail cannot use a
     credential without the owner's decision. Unattended runs in `Full` mode
     stop at a card unless a valid grant covers the use, and more cards can
     cause approval fatigue.
   - **Rejected alternatives:** keeping the current default waiver for all
     fills, because text the owner did not write could then steer a
     credential use that nobody approved.
   - **Proposed validation:** with default settings and a bot in `Full` mode,
     confirm that owner and scheduled browser fills show a card or use a valid
     grant, and that desktop, TOTP, webhook, mail and external fills always
     show a card. Confirm that a denied or unanswered card reads no value and
     that desktop replay of a secret is still refused.

### 5.3 Rejected alternatives

| Alternative | Reason |
|---|---|
| Give the value to the model with instructions not to repeat it | Model behaviour is not a security boundary |
| Put values in environment variables or command arguments | Other processes and tools may read them |
| Allow wildcard origins | One unsafe subdomain would receive the credential |
| Store everything as `other` | Rules for notes and SSH keys could not be enforced |
| Offer plaintext export | It creates an unprotected copy of the whole vault |
| Add a second secret store | Two sets of rules, migrations and leak paths |

### 5.4 Remaining trade-offs from the #219 decisions

Recording the decisions above does not settle these points. They stay open
for the maintainer's review of this update and of each slice PR:

- **Key loss and replay:** losing the Credential Manager key loses the
  vault, and nothing yet detects an older copy of the encrypted file being
  put back. Key rotation, re-keying and any recovery path are unspecified,
  and encrypted export (#224) does not exist yet, so there is no second
  copy to fall back on.
- **One key, whole vault:** one key protects every entry and each write is
  all-or-nothing. That is simpler than splitting values across
  credentials, but a single key or file failure affects every entry.
- **Metadata exposure:** entry names, origins, programs and bot IDs stay in
  plaintext metadata. Owner-only metadata permissions (section 5.1,
  item 8) are still a recommendation, not a #219 decision.
- **Username default:** showing usernames to authorised bots by default is
  usable but exposes an identifier the owner may not expect to be visible.
  The per-entry secret setting only helps owners who find and set it, and
  every model-visible output and log path must honour it.
- **Remembered approvals:** expiry length and renewal are unspecified.
  Section 3.7 already defines a verified program for audit place
  (platform-verified identity; a basename does not establish trust).
  Whether a remembered approval uses that definition is not decided.
  Section 5.1 item 6 and section 1.3 still keep desktop programs off
  standing grants, which is stricter than item 5; one of the two must
  give. Do not treat `expires_at_ms` as required on every Grant; that
  would decide question 4 for existing grants.
- **Grants and Full mode:** how existing grants migrate (question 4) and
  whether `Full` mode may waive cards (question 9) are still open, and
  both interact with the ask-every-time default.
- **Deferred types:** with TOTP and SSH outside the tranche, owners may
  store seeds or private keys as `other` or in a login password field,
  where the kind rules cannot protect them. The UI warning in question 6
  matters more, not less.
- **MCP gap:** keeping new types out of MCP server mode until the #220
  canary exists is safer, but may push owners to paste values into an
  external agent in the meantime.
- **Platform split:** Windows gets the new backend first. Other platforms
  keep today's keychain behaviour and limits, so size limits and failure
  modes differ by platform until they are aligned.
- **Migration window:** rollback needs old copies to stay readable until
  the owner ends the window (section 3.4), so migration temporarily keeps
  two readable copies and must propagate changes and deletions to both.

## 6. Security notes

Plaintext must never reach these places:

| Place | Rule |
|---|---|
| **Logs** | For rows created from the metadata version 3 migration onward, log opaque entry IDs in `audit_log` and fixed codes only, not user-chosen entry names, program paths, arguments, window titles or raw invalid model input. Historical pre-v3 rows stay untouched and may already contain names or origins; API responses and CSV/JSON exports must not return those raw fields (section 3.7). Never log request bodies, raw backend errors or parsed import rows. |
| **Chat** | Never ask for a secret in chat. Use the secure request form. Channel notices contain a link only. |
| **Model context** | Never include values, codes or seeds in prompts, tool input, tool results, snapshots or images. |
| **Temporary files** | Never write plaintext to a temporary file. Encrypt before the first disk write. |

Further rules:

- Redaction is a backup control, not the main one. Values shorter than six
bytes are
  not registered, and #220 records split and truncated values as a redactor
gap.
- Values are held only for the operation and wiped where Rust controls the
memory.
  Browser, OS and JavaScript copies cannot be guaranteed wiped.
- Refusals must not reveal whether an entry unavailable to that bot exists (see
  gap 5 in section 1.8).
- `Debug` output for secret-bearing types is redacted.
- A reveal needs the local owner, confirmation, an audit record and
`no-store`.
- Every new output path must be added to the #220 leak suite before release.
- Tests use generated canary values, never real credentials.
- Suspected vulnerabilities follow [SECURITY.md](../../SECURITY.md), not a
public issue.

## Acceptance checklist

- [ ] The maintainer has answered section 5.2, or explicitly deferred each
question. Questions 1, 6 and 7 (in part), and the question 4
no-silent-widening constraint, are decided for the #219 first tranche.
Question 4's mechanism, and every other question, remain open.
- [ ] Agreement is recorded in #218. The #219 decisions are recorded in
this update, pending the maintainer's review of it.
- [ ] #219, #222, #223 and #224 match the agreed names, schema and scope.
- [ ] Every in-scope leak channel maps to a test or tracked gap in #220.
- [ ] The Windows size limit has an agreed fix and end-to-end backend
  validation. The fix is agreed for #219 and the direct Win32 probe is
  done; end-to-end validation through the actual Praxi backend remains
  part of the Windows storage PR.
