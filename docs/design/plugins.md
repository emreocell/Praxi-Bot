# Plugin system design (RFC)

Issue: #213.
Status: **proposed (documents-only RFC)**. No plugin runtime code exists yet;
`crates/plugin-host` remains a reserved placeholder with no dependencies or
tests. Code citations match upstream `main` (`9d383e6d`). Since `1bcf56dd` the only tree change is `docs/design/credential-vault.md`, which is proposed and not agreed. `crates/plugin-host` is still a placeholder with no dependencies and no tests.

Any future prototype built from this document is **experimental**, gated behind
an opt-in Cargo feature that is off by default, and carries no API stability
promise before 1.0.

## 1. Summary

Praxi already has several extension mechanisms (MCP servers, markdown skills,
declarative provider presets, recorded workflows, and the `script_run` sandbox).
Adding a general plugin system across every extension kind would duplicate
existing machinery and widen the attack surface for no gain.

This RFC proposes:

- **One plugin kind first: messaging channels (`kind = "channel"`).** Tools stay
  on MCP (`crates/mcp-bridge`); model providers stay declarative
  (`providers/catalog/*.toml`); skills, workflows, and sandboxed scripts stay as
  they are. The host, manifest, and permission model are structured so future
  kinds (such as external coding-CLI engines) could be added later under a new
  review without weakening trust boundaries.
- **Fake-channel prototype first (Deliverable 2).** Rather than introducing a
  parallel tool-plugin mechanism even as a prototype, the first implementation
  slice exercises an out-of-process fake channel implementing
  `crates/channel-api` over stdio JSON-RPC, proving manifest fail-closed
  loading, supervision, untrusted-transport handling, and denied-capability
  refusal with zero real credentials.
- **Fail-closed manifest as a ceiling, never a grant.** Unknown fields, kinds,
  capabilities, or newer `api_version` values refuse to load. Effective
  authority is always the intersection of manifest ceiling, bot policy, and the
  per-call permission engine.
- **Strict authority separation.** Paired human messages and approval callbacks
  arriving through a channel plugin qualify as channel-transport actions only
  when the host independently verifies per-event proof bound to the paired
  account and event content with replay protection (never on a plugin-supplied
  sender ID alone). Any channel plugin event lacking such proof — and any
  plugin-originated action — is treated as plugin-originated / untrusted, never
  inherits human or paired-channel authority, never auto-approves, and gets no
  standing grants in v1.
- **Honest isolation boundaries.** Native out-of-process execution provides
  fault isolation and clean lifecycle management, **not** a security sandbox on
  its own without enforceable OS containment. Platform limits and brokered
  egress boundaries are stated explicitly.
- **Secrets deferred to `#218`.** Secret-slot provisioning depends on the
  credential-vault design (`#218`); no plaintext or env-var interim is allowed,
  and the prototype uses no real credentials.

### Non-goals (out of scope for v1)

- A plugin marketplace, remote index, or desktop/CLI management UI.
- A tool-plugin API parallel to MCP.
- A WASM plugin runtime in v1.
- Stabilising the plugin manifest or RPC wire protocol before 1.0.
- Claiming that spawning a native child process contains a malicious binary on
  platforms without enforceable OS sandboxing.

## 2. Which extension kinds need a code plugin?

| Kind | Verdict | Reasoning |
| --- | --- | --- |
| **Tools** | **None — use MCP** | `crates/mcp-bridge` already runs out-of-process tool servers with tool-definition pinning (`docs/design/mcp-tool-pinning-adr.md`), OAuth, and diagnostics. A tool plugin would create a second, overlapping tool mechanism. |
| **Model providers** | **None — declarative** | `providers/catalog/*.toml` and `crates/provider-catalog` cover OpenAI-compatible and HTTP providers without shipping code. A code provider would only be justified by a concrete provider requiring non-HTTP transport or non-standard authentication; none is currently scoped. |
| **Skills, workflows, scripts** | **None** | Markdown skills (`crates/skills`), recorded workflows (`crates/workflow-replay`), and the `script_run` sandbox (`crates/script-runtime`) already cover prompt-level and sandboxed-code extensions. |
| **Channels** | **Yes — the real gap** | A messaging channel is long-lived, inbound, and stateful: connection supervision, per-chat routing, pairing, interactive approval cards, in-place streaming edits, and outbound secret redaction. MCP is request/response tool invocation, and a markdown skill cannot hold a network connection. With `crates/channel-api` extracted (`#196`, alongside built-in `channel-telegram` and `channel-discord`), a channel plugin lets third parties ship adapters such as Signal, Matrix, or WhatsApp without forking Praxi. |
| **Coding-CLI engines** | **Not yet** | `crates/cli-provider` now has an internal adapter trait and conformance suite (`#205`). External engine plugins touch login flows and host credentials, making them the highest-risk kind; defer until the channel host is proven. |
| **Inbound triggers / webhooks** | **Deferred** | Praxi already has HMAC-signed incoming webhooks and triggers. If third-party push sources later need custom code, they can be evaluated against the channel host rather than designed separately now. |

## 3. Manifest (`plugin.toml`) and fail-closed loading

Each installed plugin lives in its own directory containing `plugin.toml` at the
root. The host parses the manifest with strict schema validation
(`#[serde(deny_unknown_fields)]` or equivalent).

```toml
[plugin]
id = "org.example.fake-channel"  # reverse-DNS, lowercase ASCII, unique, immutable
name = "Example Channel"         # human-readable label (sanitised on cards/UI)
version = "0.1.0"                # SemVer 2.0.0
kind = "channel"                 # only "channel" is accepted in v1
min_praxi = "0.1.0"              # minimum compatible Praxi daemon version
api_version = 1                  # positive integer plugin RPC protocol version

[entry]
command = ["./fake-channel"]     # argv array, executed directly (never via a shell)
platforms = ["windows", "linux", "macos"]  # optional; omit means all platforms

[capabilities]
# Declared ceiling only — never a grant.
messaging = ["receive", "send"]  # allowed values: "receive", "send", "edit", "callbacks"
network = []                     # egress allowlist hostnames (no schemes/paths/wildcards)
fs = ["data"]                    # only "data" (plugin-private data dir) is valid in v1
secrets = []                     # logical secret-slot names (wired only after #218)
```

### Fail-closed manifest rules

Every rule below causes the host to **refuse load** and record a diagnostic
reason; there is no partial load and no permissive fallback:

1. **Unknown fields, kinds, or capabilities:** Any unrecognised TOML table/key,
   any `kind` other than `"channel"`, any unknown capability name or sub-action,
   or any `api_version` newer than the host supports is rejected.
2. **Forbidden permission categories:** A plugin manifest may never declare
   `meta` (`PermissionCategory::Meta` is always allowed by the resolver),
   `money`, `system`, or any owner-only daemon route (`crates/daemon-api/src/owner.rs`).
   In v1, `shell`, `desktop`, `browser`, `accounts`, `remote`, and `script` are
   not declarable at all.
3. **Entry-point confinement:** `[entry].command` must be non-empty. Its
   executable (`command[0]`) must be a relative path inside the plugin
   directory, must not contain `..` or drive/root prefixes, and must
   canonicalise strictly inside the installed plugin directory root (blocking
   symlink and junction escapes). No shell interpolation is used (`Command::new`
   with explicit `args`).
4. **Immutable identity and version hygiene:** `id` must match a strict
   reverse-DNS pattern (preventing path traversal and display spoofing); `name`
   is stripped of control and bidirectional/invisible Unicode characters before
   appearing in logs or approval cards (matching `docs/design/threat-model.md`).
5. **Fingerprint coverage:** The exact bytes of `plugin.toml` are included in
   the plugin's SHA-256 tree fingerprint (Section 7). Editing the manifest on
   disk invalidates the lockfile hash and refuses load until re-accepted.

## 4. Process model, isolation limits, network egress, and supervision

### 4.1 Transport and process lifecycle

- **Out-of-process stdio JSON-RPC:** Each enabled plugin runs as its own child
  process speaking newline-delimited JSON-RPC 2.0 over `stdin`/`stdout` (the
  same transport pattern used by `crates/mcp-bridge`).
- **Stream discipline:** `stdout` carries framed JSON-RPC messages only; any
  non-protocol bytes fail the framing check and terminate the instance. `stderr`
  is captured into a bounded, redacted host log buffer (never exposed directly
  to models).
- **Working directory and environment:** The child starts with `cwd` set to its
  plugin-private data directory (`<data_dir>/plugin-data/<id>/`), never the
  user's home directory or the daemon data root. Mutable plugin data lives
  **outside** the fingerprinted installed tree (`<data_dir>/plugins/<id>/`),
  outside `.txn/` staging/previous trees, and outside the tree fingerprint:
  writing data never changes the installed-tree hash, and install, update,
  rollback, and transaction cleanup must never rename, replace, or delete
  `<data_dir>/plugin-data/<id>/`. A `data/` directory inside a plugin package
  is ordinary fingerprinted package content, never the writable data
  directory. The child environment is scrubbed to a minimal OS allowlist (no
  inherited API keys, bearer tokens, proxy credentials, or
  `x-praxi-owner-key`).
- **Supervision:** One supervisor owns each plugin process. Start, health
  check, and graceful shutdown (RPC `shutdown` request with bounded grace
  timeout, followed by forced termination and descendant reaping) are handled by
  the host. A plugin crash marks the channel `down`, logs a diagnostic event,
  and applies bounded exponential backoff with a circuit breaker; **a plugin
  crash must never crash the daemon**. Disable, uninstall, and daemon exit
  always terminate the plugin and its process tree.
- **Protocol and resource caps:** The host enforces maximum JSON-RPC frame
  size, maximum pending request count, inbound/outbound message rate limits, and
  OS memory/process-tree caps where supported.

### 4.2 Honest isolation boundaries and platform limitations

**Native process separation is NOT a security boundary without enforceable OS
containment.** Running a plugin in a child process under the same OS user
account provides fault isolation, clean supervision, and accidental-leak
hygiene (scrubbed environment, separate working directory). It does **not**
prevent a malicious native binary from reading other files owned by the same OS
user, opening arbitrary network sockets, or talking to local services unless the
operating system enforces confinement on that process.

Current platform reality in Praxi:

| Platform | Daemon-side protection & containment available today | What is NOT enforced today |
| --- | --- | --- |
| **Windows** | `crates/process-guard` restricts the daemon's own process DACL against same-user memory reads and handle duplication (`Outcome::Applied`). `crates/process-guard::supervision` contains children in a kill-on-close job object without breakaway (`docs/design/sidecar-lifecycle.md`). That job sets `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` only. It does not set a committed-memory cap. `memory_limit_bytes` belongs to the unwired `windows-sandbox` spike, not to this job. `crates/windows-sandbox-spike` demonstrates an experimental LPAC/AppContainer runner (`docs/design/windows-sandbox.md`). | `windows-sandbox-spike` is experimental, opt-in, and not wired into the daemon. Its ACL confinement is not a VM, `allow_network: true` grants broad Internet client access rather than a per-host allowlist, and hosted Windows CI runners hit `STATUS_DLL_INIT_FAILED` on desktop/profile setup. |
| **Linux** | Process-group / `PR_SET_PDEATHSIG` cleanup and `rlimit` caps can bound descendants and memory. | `crates/process-guard` currently reports `Outcome::Skipped` on Linux (`PR_SET_DUMPABLE=0` breaks `/proc/<pid>/fd` desktop listener discovery until moved to a handshake/`SO_PEERCRED`). No cgroup v2, namespace, Landlock, or seccomp sandbox is wired into the daemon yet. |
| **macOS** | Process-group teardown and `rlimit` caps. | `crates/process-guard` reports `Outcome::NotSupported`. No OS sandbox profile is wired into the daemon yet. |

Consequences for this design:

- Docs, risk reports, and future UI copy must state plainly that native plugins
  are **local executable code reviewed and pinned by the owner**, not
  untrusted code running inside a VM.
- Wherever an OS containment policy is explicitly required (for example, a
  future strict-sandbox mode or a platform requirement on a plugin class),
  setup failure must **fail closed** (refuse to start the plugin; never fall
  back to running it unrestricted).

### 4.3 Network limits and brokered egress

`[capabilities].network` declares the exact hostnames a channel plugin needs to
reach (for example, `["matrix.example.org"]`), or `[]` when no network access
is needed (including the local fake-channel prototype).

- **Brokered egress (design target):** The host provides a brokered egress RPC
  or local proxy capability so plugins send outbound HTTP/WebSocket traffic
  through the daemon rather than managing raw outbound connections themselves.
  At the broker, the host enforces:
  1. **Strict host allowlist:** Requests to any host not listed in
     `[capabilities].network` are refused and audit-logged (fail closed).
  2. **Private-address / SSRF blocking:** Redirects and DNS resolutions pointing
     to loopback, link-local, or private/RFC 1918 addresses are refused unless
     explicitly configured for a local test fixture.
  3. **Outbound secret redaction:** Each outbound payload passes through Praxi's
     single-input redactor (`crates/secret-store/src/redact.rs`) before leaving
     the host (subject to the per-write redaction limit in Section 5.2).
- **Honest enforcement limit:** Until OS-level network confinement removes
  direct socket access from the child process (forcing all egress through the
  host broker or a no-network sandbox), a native plugin can bypass the broker
  and dial the network directly. Therefore:
  - Broker enforcement stops accidental/buggy egress, enforces policy on
    well-behaved plugins, and gives a verifiable denied-capability boundary in
    tests.
  - True confinement of hostile binaries against direct egress requires pairing
    brokered egress with OS network isolation (e.g., zero-network LPAC on
    Windows, network namespaces on Linux) in a follow-up — and failing closed if
    that isolation is configured as required but unavailable.

## 5. Capabilities, permissions, and authority boundaries

### 5.1 Manifest is a ceiling, never a grant

Declaring a capability in `plugin.toml` only establishes the upper bound of
what the plugin is allowed to ask the host for:

```text
effective permission = manifest ceiling ∩ bot policy ∩ per-call permission-engine decision
```

- A manifest declaration can only **narrow** authority; it can never widen a
  bot's policy, override a `Deny`, waive the money floor, bypass the
  never-list, or clear untrusted-content taint (`docs/design/threat-model.md`).
- **Owner-only routes:** `OWNER_ROUTES` (`crates/daemon-api/src/owner.rs`) and
  the daemon owner key (`x-praxi-owner-key`) are never exposed to any plugin
  under any capability. Plugins have no bearer token to the daemon HTTP API;
  their sole interface to Praxi is the typed stdio JSON-RPC bridge.
- **Denied-capability enforcement (fail closed):** If a plugin issues an RPC
  requiring a capability not declared in `plugin.toml` (for example, calling
  `channel.send` when only `messaging = ["receive"]` is declared, requesting an
  unlisted egress host, or requesting an unlisted secret slot), the host
  refuses the call immediately and writes an audit record — even if the bot's
  policy would allow that action for a human.

### 5.2 Separating paired human actions from plugin-originated actions

As `crates/channel-api/src/lib.rs` already states, *receiving an event does not
authorize a daemon action: pairing, allowlists, owner authentication and
permission checks still apply at the bridge.*

A channel plugin is **untrusted transport**:

- **Pairing and per-event authentication stay in the host.** The host owns
  one-time pairing invites, brute-force lockout (`crates/channel-api/src/pairing.rs`),
  and durable paired-user storage. A sender identifier supplied by the adapter
  or plugin is only a **claim**, not proof: a compromised plugin can attach or
  replay a stored paired sender ID onto a message or approval callback it
  fabricated itself, so matching that ID against host storage does not prove
  the paired user sent the event. To classify an inbound event (message or
  approval callback) as a paired-human channel action (`InitiatorKind::Channel`),
  the host must independently verify **per-event proof** that the plugin can
  transport but cannot forge or assert:
  - **Bound to the paired account:** verified directly by the host against key
    material or a trust anchor held by the host, where the account-to-key
    binding itself was authenticated independently of the plugin through a
    host-held trust anchor the plugin cannot observe or supply (for example, a
    key the owner provisions or pins out of band on a trusted surface, or a
    provider-signed event envelope verified against a host-pinned provider
    public key or host-only webhook secret not held by the plugin). A key
    registered or accepted through a relayed one-time pairing invite/code does
    **not** qualify: a plugin that relays the invite can observe it and could
    register its own key, so relayed pairing may bind a sender-ID claim for
    allowlist purposes but never establishes cryptographic per-event proof.
  - **Bound to the event content:** covers the canonical event payload (sender
    identity, chat/target scope, event kind, message body or approval
    callback payload/card ID, and the `forwarded` and `edited` flags) so a
    valid proof cannot be spliced onto altered text, a different action, or a
    message whose origin or edit status changed. The host must derive
    `forwarded` and `edited` from that authenticated data; plugin-supplied
    flags alone must never clear either flag. An event whose flags cannot be
    authenticated must not be classified as a paired-human action or reach
    command dispatch as the paired user's own unedited words.
  - **Replay-resistant:** bound to a host-tracked monotonic sequence number,
    single-use host challenge/nonce, or bounded timestamp plus seen-event ID
    cache so replaying a previously authentic event is rejected.
  Where a channel protocol or plugin cannot provide such host-verifiable proof,
  its events — **messages and approval callbacks alike** — must be classified
  as **plugin-originated / untrusted**, never as paired-human channel actions.
  Note that the current `IncomingMessage` contract in
  `crates/channel-api/src/lib.rs` supplies the sender through the adapter
  without an independent event-proof field or host verifier (and its
  `forwarded` / `edited` flags are adapter-supplied); extending
  `channel-api` and the plugin RPC contract to carry an explicit event-proof
  envelope and verifying it in the host bridge is therefore a prerequisite
  before *any* channel plugin event may be classified as a paired-human
  `InitiatorKind::Channel` action.
- **A plugin cannot assert owner identity or approve its own request.** A
  plugin cannot mint a pairing, cannot mark a message as `InitiatorKind::Human`,
  and can **never** approve a request it originated (approvals for
  plugin-originated actions, plugin install/update, money, vault management, and
  owner-only actions must be confirmed on an independent trusted surface such
  as the desktop app with the owner key or out-of-band phone PIN approval,
  never routed back through the requesting plugin). Be explicit about the
  transport limit too: if an ordinary chat approval card is rendered through a
  channel plugin, that plugin sees the outgoing `callback_data` and could spoof
  a button press on a card it relayed. Without host-verifiable per-event proof
  on the callback itself (bound to the paired account, card/action payload, and
  replay protection), a channel-plugin callback is classified as
  plugin-originated / untrusted and cannot satisfy *any* human approval card;
  even with per-event proof, channel-plugin callbacks are never treated as
  owner-key authority, and high-trust/money/plugin-self approvals must not be
  satisfied solely over an untrusted channel plugin.
- **Outbound redaction happens in the host bridge — with a single-write limit.**
  Even though built-in adapters redact before sending, the host's
  `ChannelPluginBridge` runs Praxi's redactor
  (`crates/secret-store/src/redact.rs`) on each outgoing text payload and
  callback acknowledgement *before* writing it to the plugin's `stdin`.
  However, `crates/secret-store/src/redact.rs` matches registered secrets within
  a **single text input**. Per-message / per-write redaction is therefore only a
  defence-in-depth guard against accidental whole-secret leakage in one write;
  it **cannot** prevent reconstruction across multiple writes (for example,
  secret fragments split across separate messages or streaming edits combining
  into a registered secret, or encoded/transformed outputs), and this RFC does
  **not** claim that registered secrets can never cross into the plugin process.
  Consequently, the host must keep secret values out of model-visible and
  plugin-bound streams at the source (never interpolating raw secrets into
  prompts, tool outputs, error strings, or channel payloads, and never handing
  vault values to plugins ahead of an agreed `#218` amendment). Any stronger
  cross-write guarantee would require future stateful cross-write controls —
  such as rolling-window stream inspection across chunked writes and edits or
  taint-tracked secret isolation blocking untrusted egress before formatting —
  none of which exist today or are claimed by this RFC.

This creates a hard split between two distinct classes of action:

| Action class | Trigger | Initiator & authority | Standing grants in v1 |
| --- | --- | --- | --- |
| **Paired human action via channel plugin** | An inbound message or approval callback whose host-verifiable per-event proof (bound to the paired account and event content, with replay protection) passes host verification (requires the `IncomingMessage` / RPC proof extension). | Runs as `InitiatorKind::Channel` (never `Human`). Subject to existing channel policy, taint gates, and owner-only restrictions (`pc_*`, `ask_bot`, `mission_create` remain denied). | Follows existing channel approval rules (detailed cards never offer standing grants per `crates/channel-api/src/approval.rs`). |
| **Plugin-originated / untrusted action** | Any action initiated by the plugin itself, or any inbound message or approval callback from a channel plugin without valid host-verifiable per-event proof (including channels that cannot supply proof, spoofed/replayed sender IDs, autonomous plugin events, or host capability requests). | **Never inherits human or paired-channel authority.** Forced `Decision::ask()` (never auto-approves, even on Full policy). Approval card names `<plugin.id>@<plugin.version>`. Cannot satisfy human approval cards. | **None (`ApprovalScope::Once` only)**, matching `ExternalAgent` today. |

### 5.3 Dedicated `InitiatorKind::Plugin` vs. reusing `InitiatorKind::ExternalAgent`

`crates/protocol/src/initiator.rs` already defines `InitiatorKind::ExternalAgent`
("A separately scoped external MCP agent. Never inherits human authority.") and
`crates/agent-core` enforces a strict safety floor across it (`approval.rs`,
`exec.rs`, `cli.rs`, `agent.rs`, `router.rs`, `shared.rs`):

- Policy evaluation cannot relax a `Human` deny and also checks any deny on the
  external initiator itself (`is_external_initiator`).
- Every allowed call is downgraded to forced `Decision::ask()` and clamped to
  `ApprovalScope::Once` (`[External agent: approve once only]`).
- Requires a fresh chat, skips memory recall, wraps first message as untrusted
  text, denies `SPAWN_SUBAGENT`, `ASK_BOT`, `pc_*`, `MISSION_CREATE`, and
  native CLI sessions, and disables auto-continue.

Comparing the two options for plugin-originated actions:

| Dimension | Option A: Dedicated `InitiatorKind::Plugin` (Recommended) | Option B: Reuse `InitiatorKind::ExternalAgent` |
| --- | --- | --- |
| **Audit & attribution** | Distinct `plugin` initiator class in audit logs and run records (paired with `plugin_id` + `version`). | Recorded as `external_agent`, conflating local plugins with remote MCP-server clients. |
| **Approval card clarity** | Card clearly identifies the plugin (`[Plugin <id> <version>: approve once only]`). | Card says `[External agent: approve once only]`, which is misleading when no external MCP agent is connected. |
| **Per-initiator policy (`by_initiator`)** | Owners and bot policies can set distinct rules for `plugin` vs. `external_agent` (for example, denying plugin-originated runs while keeping a scoped MCP client working). | Both share one `by_initiator` bucket. |
| **Protocol & schema surface** | Adds a variant to `protocol::InitiatorKind`, updating `crates/protocol/src/schema_snapshot.rs` and exhaustive match sites. | Zero changes to `protocol::InitiatorKind` or JSON schema snapshots. |
| **Risk of missed guard sites** | Must be added to `is_external_initiator(...)` and every `ExternalAgent` guard in `agent-core`. Mitigated by routing all guards through shared helpers (`is_external_initiator`) and extending the exhaustive initiator tests in `full_mode_tests.rs`, `auto_continue_tests.rs`, and `bot_offer_tests.rs`. | Inherits every existing `ExternalAgent` guard automatically, including MCP-specific limits (such as the 2-active-run credential admission rationale). |

**Recommendation:** Introduce a dedicated `InitiatorKind::Plugin` that shares
the exact `is_external_initiator` safety floor as `ExternalAgent` (with
compile-time exhaustive matching and mirrored guard tests so no path can
accidentally treat `Plugin` like `Human` or `Channel`). If the maintainer
prefers zero protocol-schema churn during the initial fake-channel prototype
(which stays self-contained in `crates/plugin-host` and does not wire plugin
events into daemon agent runs yet), the prototype can keep `InitiatorKind`
unchanged while exercising the transport bridge, per-event proof rejection of
unproven events, and denied-capability enforcement, and land
`InitiatorKind::Plugin` before any unproven plugin event can trigger a daemon
run (and the `IncomingMessage` proof extension before any channel-plugin event
can be classified as a paired-human `Channel` action).

## 6. Secrets and dependency on `#218` (credential vault)

Real channel plugins eventually need service credentials (such as a bot token
or bridge key). Handling those secrets is **explicitly dependent on the `#218`
credential-vault design (`docs/design/credential-vault.md`)**:

- **Manifest declares slot names only:** `[capabilities].secrets` lists logical
  slot names (e.g., `["bridge-token"]`), never secret values, file paths, or
  environment variable names.
- **No plaintext or env-var interim:** Plugins will not read credentials from
  `plugin.toml`, plaintext sidecar files, command-line arguments, or inherited
  environment variables, and will not invent a parallel secret store ahead of
  `#218`.
- **No plugin value handoff until `#218` is agreed.** `docs/design/credential-vault.md` is already on `main` and says it is proposed, not agreed. This RFC does not add a second store and does not treat that document as accepted. The vault RFC makes the daemon the only component that resolves a value, allows a value only to reviewed built-in tools inside the daemon, and treats MCP as untrusted for values. It does not name a plugin process. Until an amendment to that RFC is agreed, plugins declare slot names only, the prototype keeps `secrets = []`, and every slot request is refused and audit-logged. An agreed amendment would have to name the plugin process as a destination program, forbid env, argv, and plaintext files, register any delivered value with `crates/secret-store/src/redact.rs`, and add the `#220` leak channels before any value crosses stdio. A plugin would then receive only its own bound slots, never another plugin's slots, never bot or provider keys, and never the daemon owner key.
- **Prototype rule:** The Deliverable 2 fake-channel prototype uses **no real
  credentials** (`secrets = []` in the fixture manifest, plus a unit test
  verifying that requesting an undeclared or unprovisioned slot is refused).

## 7. Install, review, update, and uninstall

Plugin installation reuses the proven staged-preview and lockfile model in
`crates/skills/src/hub/` (`mod.rs`, `lock.rs`), hardened for executable code:

1. **Sources in v1:** Local directory and pinned Git repository (exact commit
   hash via `GitPin`) only. No marketplace or remote index in v1.
2. **Stage and validate:** Before creating any staging directory, write the
   pending transaction record described in item 4 (`phase = "staging"`,
   `target_hash = null`); only then copy or clone the source into
   `.txn/<id>.staging`. Reject symlinks, special files, oversized trees,
   invalid manifests, or entry points escaping the plugin root. Compute a
   SHA-256 content hash over the entire staged tree (including `plugin.toml`
   and the entry executable). An interruption during staging or owner preview
   is therefore always recoverable from the record (item 4) instead of leaving
   an unrecorded staging tree that would refuse load of the existing plugin.
3. **Preview and risk report:** Present the owner with a structured report
   before anything is installed or executed:
   - `plugin.id`, `version`, `kind`, `api_version`, and provenance (`source` /
     pinned commit).
   - Exact `[entry].command` and executable SHA-256 hash.
   - Declared capabilities (`messaging`, `network` hosts, `fs`, `secrets`) plus
     a plain warning that native plugins run as local processes with the
     platform's documented isolation limits.
   - Overall tree fingerprint.
4. **Fingerprint-bound acceptance and recoverable commit:** Acceptance succeeds
   **only** when the owner passes back the exact preview fingerprint and the
   host re-verifies the staged tree hash against it. Unlike low-risk markdown
   skills, executable plugins do **not** offer a `trust_local` bypass. When
   daemon API routes are added later, every plugin install/update/uninstall
   route belongs in `OWNER_ROUTES`. Because replacing the plugin directory tree
   and updating `plugins.lock.json` are separate filesystem operations (not a
   single atomic commit across tree and lockfile), installation and update use
   a recoverable transaction under the plugins root:
   - **Transaction state:** Under a host-reserved `.txn/` directory on the same
     filesystem under the plugins root (avoiding collision with reverse-DNS
     plugin IDs), keep the staged tree in `.txn/<id>.staging`, retain any
     existing installed tree in `.txn/<id>.prev` until the lockfile commit
     completes, and persist a pending transaction record `.txn/<id>.json`
     (single-file temp-write, fsync, and rename) containing `plugin_id`,
     `operation` (`install` or `update`), `phase` (`staging` or `commit`),
     `target_hash` (`null` until the owner accepts the preview fingerprint),
     and `prev_hash` (`null` on first install). The record is written and
     fsynced **before** `.txn/<id>.staging` is created, so no interruption
     point creates a staged tree without a record. Mutable plugin data
     (`<data_dir>/plugin-data/<id>/`, Section 4.1) is outside the plugins root
     trees entirely: no transaction step renames or deletes it, and cleanup of
     `.txn/<id>.prev` can never delete it.
   - **Commit order:** (a) write and fsync `.txn/<id>.json` with
     `phase = "staging"` and `target_hash = null` (temp-write, fsync, rename,
     then fsync the `.txn/` directory so the record itself is durable), then
     create `.txn/<id>.staging`, stage, hash, and preview; on
     fingerprint-bound acceptance, re-verify the staged tree and update the
     record to `phase = "commit"` with `target_hash` set by the same
     temp-write, fsync, rename, and directory-fsync sequence, before any
     rename; (b) on
     update, rename active `<id>` to `.txn/<id>.prev`, then rename
     `.txn/<id>.staging` to `<id>` (on first install with no old tree, rename
     `.txn/<id>.staging` to `<id>`); (c) commit `plugins.lock.json` with
     `hash = target_hash` via a single-file temp-write, fsync, and rename;
     (d) clean up `.txn/<id>.prev` (if present), any leftover
     `.txn/<id>.staging`, and finally `.txn/<id>.json` — the record is always
     removed last, in cleanup and in every recovery branch, so an interruption
     during cleanup still leaves a record recovery can reconcile.
   - **Startup recovery (before loading or spawning any plugin):** Reconcile
     any `.txn/<id>.json`, `.txn/<id>.prev`, or `.txn/<id>.staging` against
     `plugins.lock.json`:
     - *Interrupted during staging or preview* (`phase = "staging"`,
       `target_hash = null`, lockfile still holds `prev_hash` or has no entry
       on first install, `<id>` untouched and matching `prev_hash` on update or
       absent on first install, no `.txn/<id>.prev`): roll back by removing
       `.txn/<id>.staging` (if present — it may not have been created yet) and
       `.txn/<id>.json`; the existing plugin then loads normally, and a first
       install simply remains uninstalled. Plugin data is untouched.
     - *Interrupted before rename* (`phase = "commit"`, lockfile still holds
       `prev_hash`, or has no entry on first install; `<id>` is untouched or absent on first install,
       no `.txn/<id>.prev`): roll back by removing `.txn/<id>.staging` (if
       present) and `.txn/<id>.json` (verifying `<id>` matches `prev_hash` on
       update).
     - *Interrupted mid-swap on update* (lockfile holds `prev_hash`, `<id>` is
       absent, `.txn/<id>.prev` matches `prev_hash`): roll back by renaming
       `.txn/<id>.prev` back to `<id>`, then removing `.txn/<id>.staging` (if
       present) and `.txn/<id>.json`.
     - *Interrupted after rename, before lockfile write* (lockfile still holds
       `prev_hash`, or has no entry on first install, while `<id>` holds
       `target_hash`): do **not** promote the uncommitted tree. On update,
       first verify `.txn/<id>.prev` hashes to `prev_hash` and `<id>` hashes to
       `target_hash`, then remove uncommitted `<id>`, rename `.txn/<id>.prev`
       back to `<id>`, and remove `.txn/<id>.json`. On first install (no old
       tree and no lockfile entry), verify `<id>` hashes to `target_hash`, then
       remove uncommitted `<id>` and `.txn/<id>.json`, leaving the plugin
       uninstalled.
     - *Interrupted after lockfile write, before cleanup* (lockfile holds
       `target_hash` and `<id>` hashes to `target_hash`): roll forward by
       removing `.txn/<id>.prev` (if present), `.txn/<id>.staging` (if
       present), and `.txn/<id>.json`.
     - *Ambiguous or inconsistent state* (for example, malformed
       `.txn/<id>.json`, stray `.txn/<id>.prev`/`.txn/<id>.staging` with no
       pending record, a `phase = "staging"` record with a `.txn/<id>.prev`
       present (no rename may have started), missing `.txn/<id>.prev` when
       rollback is required, or any hash disagreement with
       `plugins.lock.json`): **fail closed** —
       refuse to load the plugin and record a diagnostic rather than guessing.
       Recovery must never spawn a tree whose SHA-256 hash does not match
       `plugins.lock.json`.
5. **Lockfile (`plugins.lock.json`):** Mirrors `skills.lock.json` (`LOCK_VERSION
   = 1`): schema `version`, `plugin_id`, `version`, `api_version`, `source`,
   `pin`, `hash` (tree SHA-256), `risk`, `installed_at`, `updated_at`.
   Single-file writes use temp-file + fsync + rename; newer lockfile schema
   versions fail closed on load. At startup, after running transaction recovery
   (item 4), the host verifies the installed tree hash matches the lockfile
   before spawning the plugin (refusing tampered or unrecovered trees).
6. **Updates always re-ask:** Any update that changes the tree fingerprint
   requires a fresh preview and explicit fingerprint acceptance — **even if the
   declared capabilities narrowed**. Because native binaries are not fully
   sandboxed against direct egress or same-user reads, new code is always new
   code.
7. **Uninstall:** Stop and kill the supervised process and its process tree,
   remove the plugin directory and lockfile entry, and either retain or delete
   the plugin-private data directory (`<data_dir>/plugin-data/<id>/`) only
   according to explicit owner choice. Update and rollback never delete it.

## 8. Compatibility, versioning, testing, and Deliverable 2 prototype

### 8.1 Versioning and compatibility

- `api_version` is a positive integer declared in `plugin.toml` and echoed in
  the stdio `initialize` handshake.
- The host **refuses** any plugin whose `api_version` is higher than supported
  (fail closed) or whose `min_praxi` exceeds the running daemon version.
- During alpha (pre-1.0), the host may support `N-1` only when explicitly
  maintained; there is **no wire or manifest stability guarantee** until a
  post-1.0 stabilisation RFC. All docs and feature flags label the plugin host
  as **experimental**.

### 8.2 Conformance suite

Following the pattern of `crates/channel-api/src/conformance.rs` and `#205`,
every channel plugin (starting with the fake-channel fixture) is tested against
a deterministic, offline conformance suite (no live accounts, no external
network, no real credentials):

1. **Manifest fail-closed tests:** Reject unknown fields, unknown `kind`
   (including `"tool"` in v1), forbidden categories (`meta`, `money`, `system`,
   `shell`, etc.), invalid `id`, newer `api_version`, and entry-point path
   traversal or symlink escape.
2. **Handshake and framing tests:** Verify `initialize` / `api_version`
   negotiation, rejection of non-JSON stdout noise, malformed JSON-RPC refusal,
   oversized frame rejection, and clean `shutdown`.
3. **Channel transport conformance:** Configure the fake-channel fixture with
   `messaging = ["receive", "send", "edit", "callbacks"]` so it advertises both
   `message_editing` and `inline_buttons` capabilities through
   `ChannelPluginBridge`. Assert both `message_editing` and `inline_buttons`
   capability flags explicitly *before* calling
   `channel_api::conformance::assert_transport` (which otherwise skips message
   editing and callback acknowledgement), and require at least one expected
   receive event (`assert!(!expected.is_empty())` or equivalent) before the
   call, since the helper only polls the receive stream inside its loop over
   `expected` and an empty fixture would pass without receiving anything.
   This ensures receive, send, edit
   preserving message id, and callback acknowledgement are all exercised, plus
   single-write host-side outbound redaction verification.
4. **Denied-capability test (acceptance centrepiece):** Configure the fake
   channel with a narrow manifest (for example, `messaging = ["receive"]` only,
   `network = []`, `secrets = []`). Have the plugin attempt an undeclared
   `send`, an undeclared egress host, and an undeclared secret slot; prove each
   is refused by the host and audit-logged even when bot policy is permissive.
5. **Untrusted-transport and authority tests:** Prove that a message from an
   unpaired sender is not authorised; that a spoofed or replayed paired sender
   ID arriving without valid host-verifiable per-event proof (including a
   replayed earlier valid proof or a proof spliced onto altered message or
   callback content) is **not** authorised as a paired human
   (`InitiatorKind::Channel`) and is classified as plugin-originated /
   untrusted (and cannot satisfy a human approval card); that flipping
   `forwarded` or `edited` to `false` on an otherwise validly proved event,
   or supplying those flags without authenticated proof, is likewise not
   authorised as the paired user's own unedited words and does not reach
   command dispatch; that a plugin which relays a one-time pairing invite and
   registers its own key cannot thereby mint paired-human proof; that a
   plugin cannot claim `Human` authority or self-approve a pending approval card; and that
   any plugin-originated action is forced to approve-once-only (never
   auto-approved).
6. **Supervision and crash tests:** Start, stop, forced crash (channel marked
   down, daemon unaffected, bounded restart/backoff), and verification that no
   orphan child process survives shutdown.
7. **Install/update recovery and integrity tests:** Simulate interruption at
   each transaction point (after the `phase = "staging"` record but before the
   staging directory exists, during staging/preview before any commit record,
   before rename, mid-swap, after rename before lockfile write, after lockfile
   write before cleanup, and interrupted first install with no old tree) and
   prove deterministic startup recovery (the pre-update plugin loads again
   after a staging/preview interruption; rollback before lockfile commit;
   roll-forward cleanup after lockfile commit). Prove a sentinel file in
   `<data_dir>/plugin-data/<id>/` survives update, rollback, and `.prev`
   cleanup byte-for-byte and that writing it does not change the installed
   tree fingerprint. Prove that tampered trees and ambiguous recovery states (such as a malformed
   pending record, stray `.prev`/`.staging` without a pending record, or any
   hash mismatch against `plugins.lock.json`) refuse load with a diagnostic and
   never spawn the plugin.

### 8.3 Deliverable 2 prototype slice (fake channel, no parallel tool system)

After maintainers agree on this design, Deliverable 2 implements the smallest
end-to-end slice inside `crates/plugin-host`:

- Gated behind an opt-in Cargo feature (proposed: `experimental-plugin-host`),
  **off by default**, with **zero behaviour change** when the feature is off.
- Contains:
  - Strict `plugin.toml` parser and path/hash validator.
  - Supervised stdio JSON-RPC host process runner with framing/size caps and
    graceful/forced teardown.
  - `ChannelPluginBridge` implementing `channel_api::Channel` with capability
    ceiling enforcement, audit hooks, and per-write host-side redaction.
  - An offline **fake-channel** test binary/fixture speaking the v1 channel
    stdio protocol with `network = []` and `secrets = []` (advertising
    `message_editing` and `inline_buttons` in transport conformance runs, and
    run with a narrowed manifest in denied-capability tests; no real
    credentials, no tool-registry exposure).
- Acceptance verification: `cargo test -p plugin-host` (default and with
  `--features experimental-plugin-host`) and `clippy` pass cleanly. Wiring
  plugin management routes into `daemon-api` or desktop UI remains a separate
  follow-up after the prototype is reviewed.

## 9. Rejected alternatives

1. **Tool plugins alongside MCP (including as the Deliverable 2 prototype).**
   `crates/mcp-bridge` already covers out-of-process tools with pinning, OAuth,
   and diagnostics. Building a tool-plugin mechanism — even a throwaway
   experimental one — duplicates MCP, invites confusion over which mechanism
   contributors should use, and does not exercise the long-lived inbound
   lifecycle that motivates plugins in the first place.
2. **WASM-first runtime in v1.**
   Messaging channels require persistent TLS sockets, push/polling loops, and
   often native protocol libraries. Adopting a WASM/WASI runtime in v1 adds a
   large dependency and ABI burden without solving the channel use case. WASM
   can be revisited later only if a future pure-compute plugin kind warrants
   in-process sandboxing.
3. **In-process native dynamic libraries (`dlopen` / `cdylib` Rust traits).**
   Rust has no stable ABI across compiler versions, loading dynamic libraries
   requires `unsafe` (forbidden by `[workspace.lints.rust] unsafe_code = "deny"`),
   and a plugin panic or memory bug crashes the daemon and exposes in-process
   memory (including the owner key and vault secrets).
4. **Manifest as capability grant (widening policy).**
   Allowing `plugin.toml` to grant permissions would let third-party packages
   bypass bot policies, approval cards, or never-lists. The manifest must only
   ever act as an upper-bound ceiling.
5. **Plaintext or environment-variable secret delivery ahead of `#218`.**
   Passing credentials via environment variables, CLI flags, or plaintext files
   risks leakage via process listings, crash dumps, and logs, and creates a
   second secret path to migrate away from. Secret slots remain blocked on the
   `#218` vault design, and the prototype uses no real credentials.
6. **Claiming native process isolation is a security boundary.**
   Without enforceable OS sandboxing on every supported platform, presenting
   `Command::spawn` as a sandbox misleads owners about the risk of installing
   third-party binaries. Honest platform-limit documentation and fail-closed
   behaviour are mandatory.
7. **Plugin marketplace and management UI in v1.**
   Explicitly out of scope for `#213`; local and pinned-git installs validate
   the security model before any discovery index or UI is designed.

## 10. Open questions for maintainer review

1. **Initiator enum timing and event-proof contract:** Confirm dedicated
   `InitiatorKind::Plugin` (recommended, sharing the `is_external_initiator`
   safety floor) vs. keeping `InitiatorKind` unchanged during the offline
   Deliverable 2 `crates/plugin-host` prototype and adding
   `InitiatorKind::Plugin` before any unproven plugin event can trigger a
   daemon run; and confirm the `IncomingMessage` / RPC per-event proof envelope
   design required before any channel plugin event may be classified as a
   paired-human `InitiatorKind::Channel` action.
2. **Brokered egress scope in Deliverable 2:** Confirm that the fake-channel
   prototype validates the manifest host-allowlist check and denied-host refusal
   against an offline/local stub (`network = []` by default) while deferring
   OS-enforced network confinement to a follow-up aligned with
   `windows-sandbox-spike` and Linux/macOS containment work.
3. **Model providers:** Confirm there is no concrete provider needing code
   today (keeping providers declarative in `providers/catalog/*.toml`).
4. **Prototype feature name and daemon wiring:** Confirm
   `experimental-plugin-host` as the Cargo feature name and confirm that
   Deliverable 2 stays self-contained in `crates/plugin-host` (deferring
   `daemon-api` wiring and owner-only management routes to a follow-up PR).
