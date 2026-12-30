"""Windows Authenticode code-signing mode resolver, scripts, and rehearsal policy tests.

Fast and hermetic: no network, no Cargo, no external timestamp server. On Windows hosts with the
Windows SDK `signtool.exe` and `.NET Framework csc.exe` (including `windows-latest` CI runners),
also exercises a real ephemeral self-signed Authenticode roundtrip (including tamper and SHA-1
rejection) and cleans up the temporary CurrentUser certificate immediately.
"""

from __future__ import annotations

import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github" / "workflows" / "installer.yml"
ARM64_WORKFLOW = ROOT / ".github" / "workflows" / "windows-arm64.yml"
TAURI_CONF = ROOT / "apps" / "desktop" / "tauri.conf.json"
RESOLVER_SCRIPT = ROOT / "scripts" / "release" / "windows_codesign.py"
SIGN_SCRIPT = ROOT / "scripts" / "release" / "sign-windows.ps1"
VERIFY_SCRIPT = ROOT / "scripts" / "release" / "verify-windows-signing.ps1"

POWERSHELL = shutil.which("pwsh") or shutil.which("powershell")
CSC_EXE = Path(r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe")


def load_resolver():
    spec = importlib.util.spec_from_file_location("windows_codesign", RESOLVER_SCRIPT)
    module = importlib.util.module_from_spec(spec)
    sys.modules["windows_codesign"] = module
    spec.loader.exec_module(module)
    return module


def find_signtool() -> str | None:
    if os.name != "nt":
        return None
    on_path = shutil.which("signtool.exe")
    if on_path:
        return on_path
    pf86 = os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")
    kits_root = Path(pf86) / "Windows Kits" / "10" / "bin"
    if kits_root.is_dir():
        versions = []
        for entry in kits_root.iterdir():
            if entry.is_dir() and re.fullmatch(r"\d+\.\d+\.\d+\.\d+", entry.name):
                versions.append((tuple(int(p) for p in entry.name.split(".")), entry))
        for _, entry in sorted(versions, reverse=True):
            for arch in ("x64", "x86"):
                candidate = entry / arch / "signtool.exe"
                if candidate.is_file():
                    return str(candidate)
    ack = Path(pf86) / "Windows Kits" / "10" / "App Certification Kit" / "signtool.exe"
    return str(ack) if ack.is_file() else None


SIGNTOOL = find_signtool()


def step_text(workflow_text: str, name: str) -> str:
    body = workflow_text.split(f"- name: {name}\n", 1)[1]
    return re.split(r"\n      (?:- name:|#)", body, maxsplit=1)[0]


def step_script(workflow_text: str, name: str) -> str:
    step = step_text(workflow_text, name)
    script = step.split("        run: |\n", 1)[1]
    return "\n".join(line[10:] for line in script.splitlines())


class CodesignModeResolverTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.mod = load_resolver()

    def test_non_tag_runs_always_rehearse_regardless_of_switch(self):
        cases = (
            ("branch", "pull_request"),
            ("branch", "push"),
            ("branch", "schedule"),
            ("branch", "workflow_dispatch"),
            ("", "pull_request"),
            # Even a hypothetical tag ref on pull_request must never enter the release branch.
            ("tag", "pull_request"),
        )
        for ref_type, event_name in cases:
            for enabled in (None, "", "false", "FALSE", "true", " True "):
                with self.subTest(ref_type=ref_type, event_name=event_name, enabled=enabled):
                    decision = self.mod.resolve_mode(
                        ref_type=ref_type, event_name=event_name, enabled=enabled
                    )
                    self.assertEqual(decision.mode, "rehearsal")
                    self.assertIsNone(decision.warning)

    def test_tag_build_with_switch_disabled_resolves_off_with_notice(self):
        for event_name in ("push", "workflow_dispatch"):
            for enabled in (None, "", "false", " False "):
                with self.subTest(event_name=event_name, enabled=enabled):
                    decision = self.mod.resolve_mode(
                        ref_type="tag", event_name=event_name, enabled=enabled
                    )
                    self.assertEqual(decision.mode, "off")
                    self.assertIsNotNone(decision.warning)
                    self.assertIn("WINDOWS_CODE_SIGNING", decision.warning)
                    self.assertIn("docs/contributing/code-signing.md", decision.warning)

    def test_tag_build_with_switch_true_fails_closed_until_provider_is_wired(self):
        for event_name in ("push", "workflow_dispatch"):
            for enabled in ("true", "TRUE", " true "):
                with self.subTest(event_name=event_name, enabled=enabled):
                    with self.assertRaises(self.mod.Refused) as raised:
                        self.mod.resolve_mode(
                            ref_type="tag", event_name=event_name, enabled=enabled
                        )
                    msg = str(raised.exception)
                    self.assertIn("no production Windows code-signing provider is wired", msg)
                    self.assertIn("tag-only job", msg)
                    self.assertIn("protected environment", msg)

    def test_invalid_switch_values_fail_closed_on_every_run(self):
        for bad in ("yes", "no", "1", "0", "on", "tru", "azure", "signpath"):
            for ref_type, event_name in (("tag", "push"), ("branch", "pull_request")):
                with self.subTest(bad=bad, ref_type=ref_type):
                    with self.assertRaises(self.mod.Refused):
                        self.mod.resolve_mode(
                            ref_type=ref_type, event_name=event_name, enabled=bad
                        )

    def test_cli_resolve_writes_github_env_and_summary(self):
        with tempfile.TemporaryDirectory() as tmp:
            gh_env = Path(tmp) / "github_env.txt"
            summary = Path(tmp) / "summary.md"

            # Tag build, switch empty -> off + notice + summary.
            done = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(RESOLVER_SCRIPT),
                    "resolve",
                    "--ref-type=tag",
                    "--event-name=push",
                    "--enabled=",
                    f"--github-env={gh_env}",
                    f"--summary={summary}",
                ],
                capture_output=True,
                text=True,
                timeout=20,
            )
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            self.assertIn("PRAXI_CODESIGN_MODE=off", done.stdout)
            self.assertIn("::notice title=Windows code signing disabled::", done.stdout)
            self.assertEqual(gh_env.read_text(encoding="utf-8").strip(), "PRAXI_CODESIGN_MODE=off")
            self.assertIn("Windows code signing is disabled", summary.read_text(encoding="utf-8"))

            # Tag build, switch true -> exit 1 and writes nothing new.
            gh_env.unlink()
            summary.unlink()
            refused = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(RESOLVER_SCRIPT),
                    "resolve",
                    "--ref-type=tag",
                    "--event-name=push",
                    "--enabled=true",
                    f"--github-env={gh_env}",
                    f"--summary={summary}",
                ],
                capture_output=True,
                text=True,
                timeout=20,
            )
            self.assertEqual(refused.returncode, 1)
            self.assertIn("refused:", refused.stderr)
            self.assertFalse(gh_env.exists())
            self.assertFalse(summary.exists())

            # Non-tag JSON mode.
            as_json = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(RESOLVER_SCRIPT),
                    "resolve",
                    "--ref-type=branch",
                    "--event-name=pull_request",
                    "--enabled=",
                    "--json",
                ],
                capture_output=True,
                text=True,
                timeout=20,
                check=True,
            )
            payload = json.loads(as_json.stdout)
            self.assertEqual(payload["mode"], "rehearsal")
            self.assertIsNone(payload["warning"])

    def test_checked_in_tauri_config_passes_hygiene_check(self):
        done = subprocess.run(
            [
                sys.executable,
                "-B",
                str(RESOLVER_SCRIPT),
                "check-config",
                "--config",
                str(TAURI_CONF),
            ],
            capture_output=True,
            text=True,
            timeout=20,
        )
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        conf = json.loads(TAURI_CONF.read_text(encoding="utf-8"))
        windows = conf["bundle"]["windows"]
        self.assertIsNone(windows["certificateThumbprint"])
        self.assertNotIn("signCommand", windows)
        self.assertNotIn("sign_command", windows)
        self.assertEqual(windows["digestAlgorithm"], "sha256")

    def test_config_check_rejects_hardcoded_thumbprint_sign_command_weak_digest_or_bad_tsa(self):
        base = json.loads(TAURI_CONF.read_text(encoding="utf-8"))
        bad_cases = (
            ("thumbprint", {"certificateThumbprint": "A" * 40}, "certificateThumbprint must stay null"),
            ("signCommand-str", {"signCommand": "signtool sign %1"}, "signCommand must not be checked into"),
            (
                "signCommand-obj",
                {"signCommand": {"cmd": "pwsh", "args": ["%1"]}},
                "signCommand must not be checked into",
            ),
            ("sign_command", {"sign_command": "signtool sign %1"}, "sign_command must not be checked into"),
            ("sha1", {"digestAlgorithm": "sha1"}, "digestAlgorithm must be 'sha256'"),
            ("bad-tsa", {"timestampUrl": "ftp://timestamp.example.com"}, "http(s) URL"),
            ("empty-tsa", {"timestampUrl": ""}, "non-empty http(s) URL"),
        )
        for label, patch, expected in bad_cases:
            with self.subTest(label=label):
                candidate = json.loads(json.dumps(base))
                candidate["bundle"]["windows"].update(patch)
                with self.assertRaises(self.mod.Refused) as raised:
                    self.mod.check_config(candidate)
                self.assertIn(expected, str(raised.exception))


class CodesignWorkflowPolicyTests(unittest.TestCase):
    def setUp(self):
        self.text = WORKFLOW.read_text(encoding="utf-8")

    def test_unused_windows_certificate_stub_is_removed_and_switch_is_kept(self):
        self.assertNotIn("WINDOWS_CERTIFICATE", self.text)
        self.assertNotIn("Import-PfxCertificate", self.text)
        check_step = step_text(self.text, "Check the Windows code-signing configuration and mode")
        self.assertIn("vars.WINDOWS_CODE_SIGNING", check_step)
        self.assertIn("scripts/release/windows_codesign.py check-config", check_step)
        self.assertIn("scripts/release/windows_codesign.py resolve", check_step)
        self.assertLess(
            self.text.index("- name: Check the Windows code-signing configuration and mode"),
            self.text.index("- name: Install Rust toolchain"),
        )

    def test_build_and_bundle_are_split_with_rehearsal_cert_and_cleanup(self):
        build = step_text(self.text, "Build desktop binary")
        cert = step_text(self.text, "Create a throwaway code-signing certificate (rehearsal, not a release)")
        bundle = step_text(self.text, "Bundle NSIS installer")
        cleanup = step_text(self.text, "Remove throwaway code-signing certificate (rehearsal cleanup)")
        smoke = step_text(self.text, "Smoke test installer")

        self.assertIn("pnpm build:desktop --no-bundle --config", build)
        for forbidden in ("signCommand", "sign-windows.ps1", "PRAXI_REHEARSAL_CERT", "secrets."):
            self.assertNotIn(forbidden, build)

        self.assertIn("if: env.PRAXI_CODESIGN_MODE == 'rehearsal'", cert)
        self.assertIn("CN=Praxi-Bot Rehearsal (UNTRUSTED)", cert)
        self.assertLess(
            self.text.index("- name: Build desktop binary"),
            self.text.index("- name: Create a throwaway code-signing certificate (rehearsal, not a release)"),
        )
        self.assertLess(
            self.text.index("- name: Create a throwaway code-signing certificate (rehearsal, not a release)"),
            self.text.index("- name: Bundle NSIS installer"),
        )
        self.assertIn("pnpm exec tauri bundle --bundles nsis --config", bundle)
        self.assertIn("scripts/release/sign-windows.ps1", bundle)
        self.assertIn("if: always() && env.PRAXI_REHEARSAL_CERT_THUMBPRINT != ''", cleanup)
        self.assertIn("Remove-Item", cleanup)

        self.assertIn("uninstall*.exe", smoke)

        # Every shipped executable is checked, in both modes.
        targets = smoke.split("$signedTargets = @(", 1)[1].split("\n          )\n", 1)[0]
        for target in ("$installer.FullName", '"bot-desktop.exe"', "$sidecar.FullName", "$un.FullName"):
            self.assertIn(target, targets)
        modes = smoke.split("if ($env:PRAXI_CODESIGN_MODE -eq 'rehearsal') {", 1)[1]
        rehearsal, off = modes.split("} elseif ($env:PRAXI_CODESIGN_MODE -eq 'off') {", 1)
        off = off.split("} else {", 1)[0]
        for branch in (rehearsal, off):
            self.assertIn("scripts/release/verify-windows-signing.ps1", branch)
            self.assertIn("@signedTargets", branch)
        self.assertIn("-AllowUntrustedRoot", rehearsal)
        self.assertIn("-ExpectedThumbprint $env:PRAXI_REHEARSAL_CERT_THUMBPRINT", rehearsal)
        self.assertNotIn("-ExpectUnsigned", rehearsal)
        self.assertIn("-ExpectUnsigned", off)
        self.assertNotIn("-AllowUntrustedRoot", off)

    def test_arm64_workflow_has_no_codesigning_changes(self):
        arm = ARM64_WORKFLOW.read_text(encoding="utf-8")
        for token in ("WINDOWS_CODE_SIGNING", "sign-windows.ps1", "verify-windows-signing.ps1", "secrets."):
            self.assertNotIn(token, arm)

    @unittest.skipUnless(POWERSHELL, "PowerShell is not installed")
    def test_bundle_step_injects_sign_command_only_in_rehearsal_and_keeps_tag_version(self):
        script = step_script(self.text, "Bundle NSIS installer")
        stub = """
function pwsh {
    param([Parameter(ValueFromRemainingArguments=$true)][string[]]$ArgsIn)
    Write-Output ('PWSH=' + ($ArgsIn -join '|'))
    $global:LASTEXITCODE = 0
}
function pnpm {
    param([Parameter(ValueFromRemainingArguments=$true)][string[]]$ArgsIn)
    if ($ArgsIn.Count -ne 7 -or $ArgsIn[0] -ne 'exec' -or $ArgsIn[1] -ne 'tauri' -or
        $ArgsIn[2] -ne 'bundle' -or $ArgsIn[3] -ne '--bundles' -or $ArgsIn[4] -ne 'nsis' -or
        $ArgsIn[5] -ne '--config') {
        throw ('Unexpected pnpm args: ' + ($ArgsIn -join ' '))
    }
    $config = Get-Content -Raw -LiteralPath $ArgsIn[6] | ConvertFrom-Json
    Write-Output ('CONFIG=' + ($config | ConvertTo-Json -Compress -Depth 6))
    $global:LASTEXITCODE = 0
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            (work / "scripts" / "release").mkdir(parents=True)
            (work / "scripts" / "release" / "sign-windows.ps1").write_text("# stub\n", encoding="utf-8")
            (work / "apps" / "desktop" / "binaries").mkdir(parents=True)
            (work / "apps" / "desktop" / "binaries" / "bot-x86_64-pc-windows-msvc.exe").write_bytes(b"MZstub")

            # Case 1: Tag build with code signing OFF -> version kept, NO signCommand, NO sidecar sign call.
            env_off = {
                **os.environ,
                "RUNNER_TEMP": tmp,
                "GITHUB_REF_TYPE": "tag",
                "GITHUB_REF_NAME": "v0.1.0-alpha.5",
                "PRAXI_CODESIGN_MODE": "off",
            }
            res_off = subprocess.run(
                [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", stub + script],
                cwd=work,
                env=env_off,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(res_off.returncode, 0, res_off.stdout + res_off.stderr)
            cfg_off = json.loads(
                next(line[7:] for line in res_off.stdout.splitlines() if line.startswith("CONFIG="))
            )
            self.assertEqual(cfg_off["version"], "0.1.0-alpha.5")
            self.assertNotIn("bundle", cfg_off)
            self.assertNotIn("PWSH=", res_off.stdout)

            # Case 2: Non-tag rehearsal -> sidecar signed explicitly + signCommand injected, NO version override.
            env_reh = {
                **os.environ,
                "RUNNER_TEMP": tmp,
                "GITHUB_REF_TYPE": "branch",
                "GITHUB_REF_NAME": "pr-test",
                "PRAXI_CODESIGN_MODE": "rehearsal",
            }
            res_reh = subprocess.run(
                [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", stub + script],
                cwd=work,
                env=env_reh,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(res_reh.returncode, 0, res_reh.stdout + res_reh.stderr)
            cfg_reh = json.loads(
                next(line[7:] for line in res_reh.stdout.splitlines() if line.startswith("CONFIG="))
            )
            self.assertNotIn("version", cfg_reh)
            sign_cmd = cfg_reh["bundle"]["windows"]["signCommand"]
            self.assertEqual(sign_cmd["cmd"], "pwsh")
            self.assertIn("-Mode", sign_cmd["args"])
            self.assertIn("rehearsal", sign_cmd["args"])
            self.assertEqual(sign_cmd["args"][-1], "%1")
            self.assertTrue(any(arg.endswith("sign-windows.ps1") for arg in sign_cmd["args"]))
            pwsh_line = next(line[5:] for line in res_reh.stdout.splitlines() if line.startswith("PWSH="))
            self.assertIn("bot-x86_64-pc-windows-msvc.exe", pwsh_line)


FAKE_SIGNTOOL_CMD = """@echo off
echo %* >> "%FAKE_SIGNTOOL_LOG%"
exit /b %FAKE_SIGNTOOL_EXIT%
"""
FAKE_SIGNTOOL_SH = """#!/bin/sh
echo "$@" >> "$FAKE_SIGNTOOL_LOG"
exit "$FAKE_SIGNTOOL_EXIT"
"""


@unittest.skipUnless(POWERSHELL, "PowerShell is not installed")
class SignWindowsScriptTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        # The GitHub Windows runner's TEMP is an 8.3 short path (RUNNER~1); the scripts report long paths.
        self.dir = Path(self.tmp.name).resolve()
        self.dummy = self.dir / "sample.exe"
        self.dummy.write_bytes(b"MZdummy")
        self.signtool_log = self.dir / "signtool.log"
        if os.name == "nt":
            self.fake_signtool = self.dir / "fake-signtool.cmd"
            self.fake_signtool.write_text(FAKE_SIGNTOOL_CMD, encoding="ascii")
        else:
            self.fake_signtool = self.dir / "fake-signtool.sh"
            self.fake_signtool.write_text(FAKE_SIGNTOOL_SH, encoding="ascii")
            self.fake_signtool.chmod(0o755)
        self.thumb = "0123456789ABCDEF0123456789ABCDEF01234567"

    def run_sign(self, *args, env_extra=None, fake_exit=0):
        env = dict(os.environ)
        for key in ("PRAXI_CODESIGN_MODE", "PRAXI_REHEARSAL_CERT_THUMBPRINT", "PRAXI_CODESIGN_LOG"):
            env.pop(key, None)
        env["FAKE_SIGNTOOL_LOG"] = str(self.signtool_log)
        env["FAKE_SIGNTOOL_EXIT"] = str(fake_exit)
        if env_extra:
            env.update(env_extra)
        return subprocess.run(
            [POWERSHELL, "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", str(SIGN_SCRIPT), *args],
            capture_output=True,
            text=True,
            env=env,
            timeout=30,
        )

    def test_release_off_and_unknown_modes_fail_closed(self):
        rel = self.run_sign("-Mode", "release", str(self.dummy))
        self.assertEqual(rel.returncode, 1)
        self.assertIn("not configured yet", rel.stderr)
        self.assertIn("tag-only job", rel.stderr)

        off = self.run_sign("-Mode", "off", str(self.dummy))
        self.assertEqual(off.returncode, 1)
        self.assertIn("disabled", off.stderr)

        bad = self.run_sign("-Mode", "bogus", str(self.dummy))
        self.assertEqual(bad.returncode, 2)
        self.assertIn("Unsupported -Mode", bad.stderr)

    def test_rehearsal_validates_thumbprint_digest_timestamp_and_target(self):
        no_thumb = self.run_sign("-Mode", "rehearsal", "-SignToolPath", str(self.fake_signtool), str(self.dummy))
        self.assertEqual(no_thumb.returncode, 1)
        self.assertIn("40-character hex", no_thumb.stderr)

        weak = self.run_sign(
            "-Mode", "rehearsal",
            "-CertThumbprint", self.thumb,
            "-DigestAlgorithm", "SHA1",
            "-SignToolPath", str(self.fake_signtool),
            str(self.dummy),
        )
        self.assertEqual(weak.returncode, 2)
        self.assertIn("Unsupported -DigestAlgorithm", weak.stderr)

        bad_tsa = self.run_sign(
            "-Mode", "rehearsal",
            "-CertThumbprint", self.thumb,
            "-TimestampUrl", "/fd",
            "-SignToolPath", str(self.fake_signtool),
            str(self.dummy),
        )
        self.assertEqual(bad_tsa.returncode, 2)
        self.assertIn("Invalid -TimestampUrl", bad_tsa.stderr)

        missing = self.run_sign(
            "-Mode", "rehearsal",
            "-CertThumbprint", self.thumb,
            "-SignToolPath", str(self.fake_signtool),
            str(self.dir / "missing.exe"),
        )
        self.assertEqual(missing.returncode, 1)
        self.assertIn("does not exist", missing.stderr)

    def test_rehearsal_invokes_signtool_with_expected_args_and_logs(self):
        log_file = self.dir / "codesign.log"
        done = self.run_sign(
            "-Mode", "rehearsal",
            "-CertThumbprint", self.thumb,
            "-SignToolPath", str(self.fake_signtool),
            "-LogPath", str(log_file),
            str(self.dummy),
        )
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        invoked = self.signtool_log.read_text(encoding="utf-8")
        self.assertIn(f"sign /sha1 {self.thumb} /s My /fd SHA256", invoked)
        self.assertNotIn("/tr", invoked)
        self.assertIn(str(self.dummy), invoked)
        self.assertIn(f"rehearsal\t{self.dummy}", log_file.read_text(encoding="utf-8"))

        # With explicit TimestampUrl -> passes /tr and /td.
        self.signtool_log.unlink()
        with_tsa = self.run_sign(
            "-Mode", "rehearsal",
            "-CertThumbprint", self.thumb,
            "-TimestampUrl", "http://timestamp.digicert.com",
            "-SignToolPath", str(self.fake_signtool),
            str(self.dummy),
        )
        self.assertEqual(with_tsa.returncode, 0, with_tsa.stdout + with_tsa.stderr)
        invoked_tsa = self.signtool_log.read_text(encoding="utf-8")
        self.assertIn("/tr http://timestamp.digicert.com /td SHA256", invoked_tsa)

        # Non-zero signtool exit fails closed.
        failed = self.run_sign(
            "-Mode", "rehearsal",
            "-CertThumbprint", self.thumb,
            "-SignToolPath", str(self.fake_signtool),
            str(self.dummy),
            fake_exit=1,
        )
        self.assertEqual(failed.returncode, 1)
        self.assertIn("signtool failed", failed.stderr)


@unittest.skipUnless(POWERSHELL, "PowerShell is not installed")
class VerifyWindowsSigningScriptTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name).resolve()

    def run_verify(self, *args):
        return subprocess.run(
            [POWERSHELL, "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", str(VERIFY_SCRIPT), *args],
            capture_output=True,
            text=True,
            timeout=60,
        )

    def test_invalid_flag_combinations_fail_with_usage_error(self):
        dummy = self.dir / "a.exe"
        dummy.write_bytes(b"MZ")

        no_thumb = self.run_verify("-AllowUntrustedRoot", str(dummy))
        self.assertEqual(no_thumb.returncode, 2)
        self.assertIn("requires -ExpectedThumbprint", no_thumb.stderr)

        conflict = self.run_verify(
            "-ExpectUnsigned",
            "-AllowUntrustedRoot",
            "-ExpectedThumbprint",
            "A" * 40,
            str(dummy),
        )
        self.assertEqual(conflict.returncode, 2)
        self.assertIn("cannot be combined", conflict.stderr)

        bad_thumb = self.run_verify("-ExpectedThumbprint", "not-hex", str(dummy))
        self.assertEqual(bad_thumb.returncode, 2)
        self.assertIn("40-character hex", bad_thumb.stderr)

        missing = self.run_verify("-ExpectUnsigned", str(self.dir / "nope.exe"))
        self.assertEqual(missing.returncode, 1)
        self.assertIn("does not exist", missing.stderr)

    @unittest.skipUnless(
        os.name == "nt" and SIGNTOOL is not None and CSC_EXE.is_file(),
        "Real Authenticode roundtrip requires Windows with signtool.exe and csc.exe",
    )
    def test_real_ephemeral_authenticode_sign_and_verify_roundtrip(self):
        src = self.dir / "probe.cs"
        src.write_text("class Probe { static void Main() {} }\n", encoding="utf-8")
        exe = self.dir / "probe.exe"
        subprocess.run(
            [str(CSC_EXE), "/nologo", f"/out:{exe}", str(src)],
            check=True,
            capture_output=True,
            text=True,
            timeout=30,
        )
        uninst_tmp = self.dir / "uninst123.tmp"
        shutil.copyfile(exe, uninst_tmp)
        sha1_copy = self.dir / "sha1-signed.exe"
        shutil.copyfile(exe, sha1_copy)

        # 1. Unsigned PE passes -ExpectUnsigned and fails strict verification.
        self.assertEqual(self.run_verify("-ExpectUnsigned", str(exe)).returncode, 0)
        strict_unsigned = self.run_verify(str(exe))
        self.assertEqual(strict_unsigned.returncode, 1)
        self.assertIn("not Authenticode-signed", strict_unsigned.stderr)

        # 2. Create an ephemeral self-signed code-signing cert and ensure cleanup.
        subject = "CN=Praxi-Bot UnitTest Rehearsal (UNTRUSTED)"
        create_cmd = (
            f"$c = New-SelfSignedCertificate -Type CodeSigningCert -Subject '{subject}' "
            "-CertStoreLocation 'Cert:\\CurrentUser\\My' -KeyAlgorithm RSA -KeyLength 2048 "
            "-HashAlgorithm SHA256 -NotAfter (Get-Date).AddDays(1); "
            "Write-Output $c.Thumbprint"
        )
        created = subprocess.run(
            [POWERSHELL, "-NoProfile", "-NonInteractive", "-Command", create_cmd],
            check=True,
            capture_output=True,
            text=True,
            timeout=30,
        )
        thumb = created.stdout.strip().splitlines()[-1].strip().upper()
        self.assertRegex(thumb, r"^[0-9A-F]{40}$")

        def remove_cert():
            subprocess.run(
                [
                    POWERSHELL,
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    f"Remove-Item -LiteralPath 'Cert:\\CurrentUser\\My\\{thumb}' -Force -ErrorAction SilentlyContinue",
                ],
                capture_output=True,
                timeout=20,
            )

        self.addCleanup(remove_cert)

        # 3. Sign both probe.exe and uninst123.tmp (NSIS !uninstfinalize style) via sign-windows.ps1.
        sign_done = subprocess.run(
            [
                POWERSHELL,
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                str(SIGN_SCRIPT),
                "-Mode",
                "rehearsal",
                "-CertThumbprint",
                thumb,
                "-SignToolPath",
                SIGNTOOL,
                str(exe),
                str(uninst_tmp),
            ],
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(sign_done.returncode, 0, sign_done.stdout + sign_done.stderr)

        # Also sign sha1_copy directly with SHA-1 to verify SHA-1 rejection.
        subprocess.run(
            [SIGNTOOL, "sign", "/sha1", thumb, "/s", "My", "/fd", "SHA1", str(sha1_copy)],
            check=True,
            capture_output=True,
            text=True,
            timeout=30,
        )

        # 4. Delete the cert BEFORE verifying (mirrors installer.yml cleanup ordering).
        remove_cert()

        # 5. Rehearsal verification passes on both .exe and .tmp with exact thumbprint & subject.
        ok = self.run_verify(
            "-AllowUntrustedRoot",
            "-AllowNoTimestamp",
            "-ExpectedThumbprint",
            thumb,
            "-ExpectedSubject",
            subject,
            str(exe),
            str(uninst_tmp),
        )
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)
        self.assertIn("SHA256", ok.stdout)
        self.assertIn("Verified 2 file(s) successfully.", ok.stdout)

        # 6. Strict mode rejects untrusted self-signed cert.
        strict = self.run_verify("-AllowNoTimestamp", str(exe))
        self.assertEqual(strict.returncode, 1)
        self.assertIn("expected 'Valid'", strict.stderr)

        # 7. Missing timestamp fails when -AllowNoTimestamp is omitted.
        no_ts = self.run_verify("-AllowUntrustedRoot", "-ExpectedThumbprint", thumb, str(exe))
        self.assertEqual(no_ts.returncode, 1)
        self.assertIn("missing an RFC 3161", no_ts.stderr)

        # 8. Wrong thumbprint and wrong subject both fail.
        wrong_thumb = "0" * 40 if thumb != "0" * 40 else "1" * 40
        bad_t = self.run_verify(
            "-AllowUntrustedRoot", "-AllowNoTimestamp", "-ExpectedThumbprint", wrong_thumb, str(exe)
        )
        self.assertEqual(bad_t.returncode, 1)
        self.assertIn("does not match expected", bad_t.stderr)

        bad_s = self.run_verify(
            "-AllowUntrustedRoot",
            "-AllowNoTimestamp",
            "-ExpectedThumbprint",
            thumb,
            "-ExpectedSubject",
            "CN=Someone Else",
            str(exe),
        )
        self.assertEqual(bad_s.returncode, 1)
        self.assertIn("subject", bad_s.stderr)

        # 9. -ExpectUnsigned fails on a signed binary.
        expect_unsigned = self.run_verify("-ExpectUnsigned", str(exe))
        self.assertEqual(expect_unsigned.returncode, 1)
        self.assertIn("expected unsigned", expect_unsigned.stderr)

        # 10. SHA-1 signature is rejected even when thumbprint matches.
        sha1_res = self.run_verify(
            "-AllowUntrustedRoot", "-AllowNoTimestamp", "-ExpectedThumbprint", thumb, str(sha1_copy)
        )
        self.assertEqual(sha1_res.returncode, 1)
        self.assertIn("disallowed Authenticode digest OID", sha1_res.stderr)

        # 11. Tampering 1 byte after signing fails with hash mismatch even in rehearsal mode.
        tampered = self.dir / "tampered.exe"
        raw = bytearray(exe.read_bytes())
        raw[0x210] ^= 0xFF
        tampered.write_bytes(raw)
        tamper_res = self.run_verify(
            "-AllowUntrustedRoot", "-AllowNoTimestamp", "-ExpectedThumbprint", thumb, str(tampered)
        )
        self.assertEqual(tamper_res.returncode, 1)
        self.assertIn("hash mismatch", tamper_res.stderr)


if __name__ == "__main__":
    unittest.main()
