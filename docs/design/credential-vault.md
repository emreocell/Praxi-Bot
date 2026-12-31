# Credential vault: threat model, data model and boundaries

Status: **proposed**, not agreed. Tracks
[#218](https://github.com/emreocell/Praxi-Bot/issues/218).
Checked against `main` at `1bcf56ddb65d1fbc591d6ec5f5a696e08835e9a7`.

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
| **Host administrator desktop** | Treated as owner for vault management on a host (`peer.rs`), but blocked from `POST /v1/fill-secrets/reveal` (`admin_desktop_never` + `actor.local`). Vault export must stay local-only like reveal. |
| **CLI providers** | Treated as model context. Values must not enter prompts, arguments, environment variables or tool results. |
| **MCP and tools** | Untrusted for values. Only reviewed built-in tools may receive a value, inside the daemon. MCP configuration cannot reference `fill/`. |
| **Model context** | May receive an entry name, kind, allowed places and a result code. Never a value. |
| **OS secret backend** | Trusted to protect data at rest within the OS account's limits. |
| **Destination site or program** | Receives the value by design. Praxi cannot control what it does next. |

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

### 3.3 Storage format

Proposed metadata version 3:

```text
Entry {
  kind
  payload_version        # absent or 0 = existing raw value
  site_name, login_id?, owner_comment
  origins[], programs[], bot_ids[]
  mode                   # ask | remembered
  fields_present[]       # names only
  created_by, created_at_ms, updated_at_ms
}

Grant {
  id, entry, bot_id, origin, kind
  created_at_ms, expires_at_ms?
}
```

- Existing raw values stay readable. The daemon uses `payload_version` and
never
  guesses the format from the value.
- A typed entry is one versioned payload, so its fields change together.
- Until migrated, a TOTP seed stays under `fill/__totp/<name>`.
- Unknown kinds, payload versions and metadata versions fail closed.
- Size limits are checked against the active backend before any write.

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

A use needs two linked records because the log is append-only:

| Event | When |
|---|---|
| `vault.use_authorized` | Before the value is read; a failed write blocks the use |
| `vault.use_finished` | After delivery, with outcome `used` or `failed` |
| `vault.use_refused` | A rule or the owner refused; no value was read |

Fields: `use_id`, bot ID, run ID, entry name, field kind, tool, exact origin or
program identity, authority (`card`, grant ID, or a Full-mode policy waiver),
outcome and reason code.

The waiver value covers fills that `Full` mode allows without a card. Today
those are recorded as `approval.auto_allowed`, usually with reason
`mode.full.policy`, or `mode.full.own_signup` for some fills of a bot's own
sign-up accounts.

Update `kind_of` in `crates/daemon-api/src/audit_routes.rs` so `vault.*`,
`fill_secret.*` and `fill_grant.*` match a consistent category (or dedicated
`vault` filter) before generic substring checks such as `update` and
`authorized`; otherwise `vault.use_authorized` falls under `approval` while
`vault.use_finished` and `vault.use_refused` fall under `other`. A new `vault`
filter must also be added to `KINDS` in that file and to the `kind` description
of the audit API query.

Never record a value, code, username, URL path, query, page title or raw
error.
Use the key `entry`, not `secret`, so the viewer does not redact the name.

If the daemon stops between the two records, the viewer shows "outcome
unknown". If
only the final write fails, the delivery cannot be undone. The run must report
the
audit failure and stop further vault use.

Repeated identical refusals in one run may be combined into a count.

Management events keep their current names and "no record, no change" rule.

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
| [#219](https://github.com/emreocell/Praxi-Bot/issues/219) entry types | Kinds, secret fields, versioned payload, migration, bot-scoped grants | Windows storage for large values; username visibility; whether SSH is in the first release |
| [#222](https://github.com/emreocell/Praxi-Bot/issues/222) audit log | Two linked records, fields, fail-closed rule, reuse of `/v1/audit` | Retention, given that `audit_log` cannot delete rows |
| [#223](https://github.com/emreocell/Praxi-Bot/issues/223) role-based autofill | Use sequence, places, leak channels, refusal when masking is impossible | Tool shape; desktop screenshot policy; whether TOTP is a later step |
| [#224](https://github.com/emreocell/Praxi-Bot/issues/224) import and export | Safe defaults, encrypted-only export, restore rules | First formats; KeePass dependency; relationship to `bot backup` |

Notes for each issue:

- **#219** should start with `login`, `api_key` and `note`. Owner-created TOTP
can
  reuse the existing code. SSH should be separate because it needs an agent,
remote
  verification and a Windows design.
- **#222** should extend the current audit viewer with a vault filter. A
second log
  and route are not needed unless retention requires them.
- **#223** can reuse existing sensitive-field detection and the browser
capture
  block. It still needs username roles, a multi-step login and desktop
masking.
- **#224** should harden the existing CSV import before adding formats.

Suggested order:

1. Fix the Windows size limit. The direct Win32 probe is done; end-to-end
   validation through Praxi and the replacement backend remains.
2. Add metadata version 3 and typed entries.
3. Add the vault audit records.
4. Add owner-created TOTP and harden CSV import.
5. Add role-based autofill.
6. Add encrypted export and more import formats.
7. Design SSH agent support separately.

## 5. Recommendations and open questions

### 5.1 Recommendations

1. Evolve fill secrets. Do not create a second vault.
2. Never return TOTP codes to the model, even as a per-entry option.
3. Keep payment cards out of scope and remove card wording from `other`.
4. Show the username to an allowed bot by default, with a "username is secret"
option.
5. Bind each remembered choice to one bot, entry and origin, with an optional
expiry.
6. Keep desktop programs and TOTP on ask-every-time.
7. Refuse `fill/` names in `bot secrets set` and `delete`, or route those
commands
   through the vault service.
8. Write vault metadata with owner-only permissions and sync it to disk.
9. Refuse a desktop screenshot when a filled value cannot be reliably masked.

### 5.2 Open questions for the maintainer

The recommendations below are proposals, not agreed decisions. The validation
tests are proposed and have not been run for this document. Tests named in full
already exist on `main`.

1. **Windows storage:** split large values across credentials, or keep a
random key
   in Credential Manager and encrypt the vault in a file?
   - **Recommended:** on Windows, keep a random 256-bit key in Credential
     Manager and encrypt vault values in one versioned file. The size limit
     in section 1.8 is confirmed by the direct Win32 probe; end-to-end
     validation through Praxi and the replacement backend remains. The file
     must not be called `secrets.enc`, because `auto` mode would select it as
     the main store. It needs owner-only permissions and a synced, atomic
     replace. If the key is missing or decryption fails, refuse use and never
     start a new empty vault over the old file.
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
   - **Proposed validation:** on Windows with generated values, repeat the
     direct-probe cases end to end through Praxi and the replacement backend:
     a 2,560-byte credential, a value just over that, a large `__index__`
     entry and a 64 KiB vault value. Stop the process at each write step and
     confirm that either the old or the new value survives intact. Remove the
     key and confirm that use is refused and the file is unchanged. Migrate
     existing values and confirm that each old copy is deleted only after the
     new one has been read back and the rollback window has ended. Roll back
     both before and after that deletion, and confirm that the older build can
     read every migrated value, after a write-back in the second case. Delete
     one entry and change another before rolling back, and confirm that neither
     old value is readable.
2. **Audit retention:** keep vault records indefinitely, or use a separate
table
   with a fixed retention period?
   - **Recommended:** keep vault records in the existing `audit_log`, with no
     automatic deletion, in the first release. Review this once real growth has
     been measured. Tell the owner that deleting an entry does not delete its
     history.
   - **Security trade-offs:** there is one log to protect, and nobody can use a
     retention rule to hide misuse. The log keeps growing, and entry names,
     origins and bot IDs stay readable after an entry is deleted.
   - **Rejected alternatives:** a separate table with fixed retention, because
     it needs its own viewer, export and integrity check and could discard the
     evidence of a compromise found late; removing the delete trigger so rows
     can be pruned, because that weakens every audit record; recording failures
     only, because a successful misuse would leave no trace.
   - **Proposed validation:** confirm that updating or deleting a vault row
     fails and that `/v1/audit/verify` still passes. Write a large generated
     batch and measure database size and viewer speed. Repeat one refused call
     many times in a run and confirm that the number of rows stays bounded.
     Scan every vault row for the canary value.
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
   allowed at migration time?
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
6. **SSH:** first release or a separate RFC?
   - **Recommended:** a separate RFC. Until it is agreed, refuse the `ssh_key`
     kind everywhere.
   - **Security trade-offs:** the first release stays smaller and adds no
     signing path before remote host checks and the Windows agent are designed.
     Owners keep using their current SSH agent. Some may store a private key as
     `other`, which can be typed into an allowed page, so the UI should warn
     against it.
   - **Rejected alternatives:** storing SSH keys now and adding signing later,
     because it collects high-value keys that nothing can use safely; typing a
     key into a terminal or writing it to a temporary file, because sections
     3.1 and 6 forbid these; signing without checking the remote host.
   - **Proposed validation:** in the first release, confirm that the API
     refuses `ssh_key`, that import skips and counts SSH items, and that a
     stored record of that kind fails closed. The RFC should require tests that
     each signature is tied to a named key and a verified host, that a changed
     host key is refused, and that the private key reaches no canary channel.
7. **MCP server mode:** `mcp:computer` already exports `browser_fill`,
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

## 6. Security notes

Plaintext must never reach these places:

| Place | Rule |
|---|---|
| **Logs** | Log names and fixed codes only. Never log request bodies, raw backend errors or parsed import rows. |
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
question.
- [ ] Agreement is recorded in #218.
- [ ] #219, #222, #223 and #224 match the agreed names, schema and scope.
- [ ] Every in-scope leak channel maps to a test or tracked gap in #220.
- [ ] The Windows size limit has an agreed fix and end-to-end backend
  validation. The direct Win32 probe is done.
