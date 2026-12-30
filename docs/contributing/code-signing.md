# Windows code signing (provider-neutral pipeline and rehearsal)

> **Status: Windows releases are still unsigned.** No code-signing provider has been chosen yet,
> and no production signing credentials or certificates exist in the repository or CI. Users should
> continue to verify downloaded installers with `SHA256SUMS.txt` and SLSA build provenance
> ([Check that your Windows download is genuine](../guide/verify-download.md)).

This page explains the provider-neutral Windows Authenticode code-signing infrastructure in
[`.github/workflows/installer.yml`](../../.github/workflows/installer.yml), how non-tag CI runs
rehearse signing and verification without secrets, and what maintainers must change before any real
signing credential is introduced.

## What is in place today

- **Mode resolver and config guard**
  ([`scripts/release/windows_codesign.py`](../../scripts/release/windows_codesign.py)):
  runs before the Rust build so misconfiguration fails fast.
  - `check-config` verifies [`apps/desktop/tauri.conf.json`](../../apps/desktop/tauri.conf.json)
    keeps `bundle.windows.certificateThumbprint` set to `null`, keeps `signCommand` out of the
    checked-in config, pins `digestAlgorithm` to `sha256`, and validates any `timestampUrl`.
  - `resolve` computes `PRAXI_CODESIGN_MODE` from `GITHUB_REF_TYPE`, `GITHUB_EVENT_NAME`, and the
    repository variable `WINDOWS_CODE_SIGNING`.
- **Per-file signing hook (rehearsal-only)**
  ([`scripts/release/sign-windows.ps1`](../../scripts/release/sign-windows.ps1)):
  signs PE files with Windows SDK `signtool.exe` in `-Mode rehearsal` using an ephemeral
  self-signed certificate in `Cert:\CurrentUser\My`. `-Mode release` and `-Mode off` fail closed on
  purpose until a production provider is selected.
- **Authenticode verifier**
  ([`scripts/release/verify-windows-signing.ps1`](../../scripts/release/verify-windows-signing.ps1)):
  checks PE files for Authenticode validity, SHA-256+ PKCS#7 digest algorithm (rejecting SHA-1),
  certificate identity, and timestamping, or verifies an expected unsigned state (`-ExpectUnsigned`).
- **Split build and bundle in `installer.yml`**:
  `Build desktop binary` runs `pnpm build:desktop --no-bundle --config ...` without any signing
  configuration or signing certificate in scope. `Bundle NSIS installer` runs
  `pnpm exec tauri bundle --bundles nsis --config ...` as a separate step.
- **ARM64 out of scope**:
  experimental Windows ARM64 builds (`.github/workflows/windows-arm64.yml`) are intentionally
  untouched and excluded from release code signing.

The unused `WINDOWS_CERTIFICATE` / `WINDOWS_CERTIFICATE_PASSWORD` PFX secret stub has been removed.
The repository variable switch `WINDOWS_CODE_SIGNING` is retained so production signing stays
explicitly opt-in.

## Mode resolution (`PRAXI_CODESIGN_MODE`)

| Trigger / ref | `vars.WINDOWS_CODE_SIGNING` | Resolved mode | Behaviour |
| --- | --- | --- | --- |
| Pull request, weekly schedule, or manual run on a branch (`ref_type != tag`) | unset, `false`, or `true` | `rehearsal` | Creates an ephemeral self-signed certificate (`CN=Praxi-Bot Rehearsal (UNTRUSTED)`), signs during bundling, removes the certificate, and verifies all four installed/packaged PE binaries. Never touches real credentials. |
| Tag build (`ref_type == tag`, `push` or `workflow_dispatch`) | unset or `false` | `off` | Builds and publishes an unsigned installer (current behaviour), logs a notice in the job summary, and verifies with `-ExpectUnsigned` that no rehearsal certificate leaked onto the release. |
| Tag build (`ref_type == tag`) | `true` | **refused (exit 1)** | Fails closed before installing Rust because no production signing provider is wired yet. |
| Any run | anything else (e.g. `yes`, `1`, typo) | **refused (exit 1)** | Fails closed so a typo cannot silently ship an unsigned release. |

## What gets signed, verified, and in what order

A signed Windows release must cover every executable a user runs or installs:

1. `Praxi-Bot_<version>_x64-setup.exe` (NSIS installer)
2. `bot-desktop.exe` (desktop shell)
3. `bot.exe` (bundled daemon sidecar, which must remain byte-for-byte identical to the standalone
   `bot-x86_64-pc-windows-msvc.exe` asset attested for users)
4. `uninstall.exe` (generated during NSIS compilation via `!uninstfinalize` in
   [`apps/desktop/nsis/installer.nsi`](../../apps/desktop/nsis/installer.nsi))

During rehearsal, `Bundle NSIS installer` explicitly signs the staged
`apps/desktop/binaries/bot-<triple>.exe` before invoking `tauri bundle` with a temporary runtime
`signCommand` overlay. That guarantees both the attested standalone sidecar and the installed
`bot.exe` carry the signature and remain byte-identical even if a bundler version does not sign
`externalBin` entries directly.

### Critical release ordering

Authenticode signing modifies the PE bytes of every executable it signs. Therefore, the release
pipeline must always preserve this order:

1. **Build** unsigned `bot-<triple>.exe` and `bot-desktop.exe` (`tauri build --no-bundle`).
2. **Authenticode-sign** the inner binaries, uninstaller, and final `*-setup.exe`.
3. **Verify Authenticode signatures** (`verify-windows-signing.ps1`) and run the silent install /
   sidecar hash / uninstall smoke tests.
4. **Sign the installer for the in-app updater** (`tauri signer sign` -> `*.sig` and `latest.json`),
   so the minisign signature covers the final Authenticode-signed installer bytes.
5. **Compute `SHA256SUMS.txt` and attest SLSA provenance** (`actions/attest-build-provenance`) over
   the final shipped files.

### Verification checks

- **Strict mode (default, for future signed releases):** requires `Get-AuthenticodeSignature`
  status `Valid` against the Windows trust store, an embedded PKCS#7 primary digest of SHA-256 (or
  stronger; SHA-1 is rejected), an RFC 3161 / Authenticode timestamp, and exact match against any
  `-ExpectedThumbprint` or `-ExpectedSubject`.
- **Rehearsal mode (`-AllowUntrustedRoot`):** requires `-ExpectedThumbprint` explicitly so only the
  ephemeral certificate created for the run is accepted. Checks that `X509Chain` (with Code Signing
  EKU `1.3.6.1.5.5.7.3.3`) fails only with `UntrustedRoot`, validates certificate dates, checks
  SHA-256+ digest OID, and still fails on `NotSigned` or `HashMismatch` (tampered bytes).
  Rehearsal uses `-AllowNoTimestamp` so PR and weekly runs stay hermetic and do not flake on
  external timestamp servers.
- **Unsigned mode (`-ExpectUnsigned`):** asserts every target binary is `NotSigned` with no signer
  certificate.

## Why `signCommand` does not assume synchronous signing

No production provider is selected yet (options under consideration include synchronous cloud
signing such as Azure Artifact Signing / Trusted Signing and asynchronous batch signing such as
SignPath). Accordingly, this repository intentionally avoids a provider abstraction layer and does
not check a `signCommand` into `tauri.conf.json`:

- **Synchronous per-file providers** (for example, `signtool.exe` with a Trusted Signing dlib or
  similar CLI) can plug into `tauri bundle` through a runtime `--config` overlay setting
  `bundle.windows.signCommand`, just as rehearsal does today. Note that NSIS `!uninstfinalize` passes
  the temporary uninstaller with a `.tmp` extension: `signtool.exe` accepts `.tmp` PE files
  directly, whereas some third-party signing CLIs require a temporary `.exe` copy.
- **Asynchronous / batch providers (for example, SignPath)** do **not** fit synchronous per-file
  `signCommand` callbacks. Submitting an asynchronous request (possibly waiting on approval queues)
  inside `makensis`'s `!uninstfinalize` hook or separately for each NSIS plugin DLL is fragile and
  slow. Instead, an async batch provider uses the split build/bundle boundary directly in a
  **two-batch** flow:
  1. *Batch 1:* submit the compiled `bot-desktop.exe` and `bot-<triple>.exe` (plus any extracted
     uninstaller if signed outside NSIS) as a single signing batch and download the signed binaries.
  2. *Bundle:* run `tauri bundle --bundles nsis --no-binary-patching` **without** `signCommand` to
     pack the signed binaries into `*-setup.exe`. By default the bundler rewrites `bot-desktop.exe`
     to record the bundle type, which would invalidate the Batch 1 signature.
  3. *Batch 2:* submit `*-setup.exe` for signing, download the signed installer, then run smoke
     tests, strict `verify-windows-signing.ps1`, updater minisign signing, `SHA256SUMS.txt`, and
     attestation.

Note the **SignPath two-batch complexity trade-off**: signing `uninstall.exe` cleanly in an
asynchronous two-batch flow either depends on SignPath's installer/NSIS policy handling inner
executables or requires a two-pass NSIS template flow (first pass exports unsigned `uninstall.exe`
for Batch 1; second pass packs the pre-signed `uninstall.exe` instead of `WriteUninstaller`), which
would add template complexity to [`apps/desktop/nsis/installer.nsi`](../../apps/desktop/nsis/installer.nsi).
If SignPath is chosen, evaluate that uninstaller path explicitly before implementation.

## Before adding any real signing credential

> **Hard security prerequisite:** Do **not** add any production code-signing secret, API token, or
> cloud OIDC federation trust to the current `windows-installer` job.

Splitting build and bundle inside the single `windows-installer` job is safe for PR 1 only because
**no code-signing credentials exist** (rehearsal generates a throwaway untrusted self-signed cert).
`windows-installer` runs on pull requests, weekly schedules, and manual branch runs as well as tags.

Before introducing any real signing credential:

1. **Move signing into a dedicated tag-only job** (for example, `sign-windows-release`) that runs
   only on `github.repository == 'emreocell/Praxi-Bot' && github.event.repository.fork != true &&
   github.ref_type == 'tag'` (and never on `pull_request` or `schedule`), consuming the unsigned
   build artifact produced by the unprivileged build job.
2. **Gate that job with a protected GitHub Environment** restricted to `v*` deployment tags (and,
   for final releases, required reviewer approval matching
   [Fork safety](MAINTAINING.md#fork-safety-read-once) and the tag-only environment pattern in
   [In-app updates](../updates.md#optional-keep-the-signing-key-out-of-reach-of-other-workflow-runs)).
3. **Store real signing credentials or OIDC audience configuration only in that environment**, never
   as repository-wide secrets reachable from PR/branch jobs.
4. **Update `verify-windows-signing.ps1` invocation** on signed tag builds to strict mode (no
   `-AllowUntrustedRoot`, no `-AllowNoTimestamp`, with expected publisher identity) and update
   `scripts/tests/test_windows_release.py` and `scripts/tests/test_windows_codesign.py` to enforce
   the new job boundary and permissions.
5. **Update user-facing docs** (`docs/guide/verify-download.md`, `docs/guide/install-windows.md`,
   `scripts/release/verify-windows.ps1`) only **after** a real signed release has shipped and been
   verified end-to-end.

## Running the fast tests locally

```powershell
python -B -m unittest discover -s scripts/tests -p test_windows_codesign.py -v
python -B -m unittest discover -s scripts/tests -p test_windows_release.py -v
python -B scripts/release/windows_codesign.py check-config --config apps/desktop/tauri.conf.json
```

On Windows machines with the Windows SDK (`signtool.exe`) and `.NET Framework` (`csc.exe`),
[`scripts/tests/test_windows_codesign.py`](../../scripts/tests/test_windows_codesign.py) also runs
a real ephemeral self-signed Authenticode roundtrip (including `.tmp` uninstaller signing,
post-cleanup verification, SHA-1 rejection, and tamper detection) and deletes the temporary
certificate automatically in test cleanup.

See also [Releasing Praxi-Bot](releasing.md#windows-installer) and
[The Windows installer](installer.md).
