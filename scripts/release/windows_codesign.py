#!/usr/bin/env python3
"""Provider-neutral Windows code-signing mode resolver and configuration check.

Decides how the Windows Installer workflow handles Authenticode code signing before the long Rust
build starts, and checks that checked-in Tauri configuration keeps signing credentials and
provider-specific hooks out of the repository:

* ``check-config`` checks ``bundle.windows`` in ``apps/desktop/tauri.conf.json``:
                   ``certificateThumbprint`` stays ``null``, no ``signCommand`` is checked in,
                   ``digestAlgorithm`` is ``sha256``, and any ``timestampUrl`` is http(s).
* ``resolve``      resolves the signing mode for a workflow run from ``GITHUB_REF_TYPE``,
                   ``GITHUB_EVENT_NAME``, and the repository variable ``WINDOWS_CODE_SIGNING``:
                   - non-tag runs (PRs, weekly schedule, manual branch runs): ``rehearsal``
                     (ephemeral self-signed certificate, never touches real credentials);
                   - tag runs with ``WINDOWS_CODE_SIGNING`` empty or ``false``: ``off``
                     (published unsigned with a plain notice);
                   - tag runs with ``WINDOWS_CODE_SIGNING=true``: refused (fail closed) until a
                     signing provider is chosen and wired in a dedicated tag-only job behind a
                     protected environment;
                   - any other ``WINDOWS_CODE_SIGNING`` value: refused (fail closed) so a typo
                     cannot silently ship an unsigned release.

Only the Python standard library is used. Exit status 0 means ok, 1 means refused (a plain message
explains why), 2 is a usage error. See docs/contributing/code-signing.md.
"""

from __future__ import annotations

import argparse
import json
import sys
from dataclasses import asdict, dataclass
from pathlib import Path
from urllib.parse import urlparse

DOCS_REF = "docs/contributing/code-signing.md"
ALLOWED_DIGEST_ALGORITHMS = {"sha256"}


class Refused(Exception):
    """A plain-language reason why a code-signing mode or config is not acceptable."""


@dataclass(frozen=True)
class ModeDecision:
    mode: str
    reason: str
    warning: str | None = None


def parse_switch(value: str | None) -> bool:
    """Parse the WINDOWS_CODE_SIGNING repository variable strictly (fail closed on typos)."""
    normalized = (value or "").strip().lower()
    if normalized in ("", "false"):
        return False
    if normalized == "true":
        return True
    raise Refused(
        f"WINDOWS_CODE_SIGNING must be 'true', 'false', or unset; got {value!r}. "
        f"Refusing to guess so a typo cannot silently change release signing ({DOCS_REF})."
    )


def resolve_mode(*, ref_type: str, event_name: str, enabled: str | None) -> ModeDecision:
    """Resolve the Windows code-signing mode without assuming a production provider."""
    switch = parse_switch(enabled)
    clean_ref_type = (ref_type or "").strip().lower()
    clean_event = (event_name or "").strip().lower()

    # Pull requests and non-tag runs never touch real credentials and always rehearse the
    # split build/bundle/verify pipeline with an ephemeral self-signed certificate.
    if clean_event == "pull_request" or clean_ref_type != "tag":
        return ModeDecision(
            mode="rehearsal",
            reason=(
                "non-tag run: rehearsing split build, bundle, self-signed Authenticode signing, "
                "and signature verification (no real signing credentials)"
            ),
        )

    if not switch:
        return ModeDecision(
            mode="off",
            reason="tag build with WINDOWS_CODE_SIGNING disabled: building unsigned installer",
            warning=(
                "Windows code signing is disabled (WINDOWS_CODE_SIGNING is not 'true'). "
                f"This release is built and published unsigned; see {DOCS_REF}."
            ),
        )

    raise Refused(
        "WINDOWS_CODE_SIGNING is 'true' on a tag build, but no production Windows code-signing "
        "provider is wired yet. Keep WINDOWS_CODE_SIGNING unset or 'false' to publish unsigned, "
        "or wire the chosen provider in a dedicated tag-only job behind a protected environment "
        f"before enabling it ({DOCS_REF})."
    )


def check_config(config: object) -> None:
    """Verify apps/desktop/tauri.conf.json keeps code-signing config provider-neutral and safe."""
    if not isinstance(config, dict):
        raise Refused("tauri.conf.json must be a JSON object")
    bundle = config.get("bundle")
    windows = bundle.get("windows") if isinstance(bundle, dict) else None
    if not isinstance(windows, dict):
        raise Refused("tauri.conf.json has no bundle.windows section")

    if windows.get("certificateThumbprint") is not None:
        raise Refused(
            "bundle.windows.certificateThumbprint must stay null in checked-in tauri.conf.json "
            f"(do not hardcode signing certificate identities; see {DOCS_REF})"
        )

    for key in ("signCommand", "sign_command"):
        if key in windows and windows[key] is not None:
            raise Refused(
                f"bundle.windows.{key} must not be checked into tauri.conf.json; inject signing "
                "hooks only at bundle time when active so unsigned builds and asynchronous batch "
                f"providers stay unencumbered ({DOCS_REF})"
            )

    digest = windows.get("digestAlgorithm")
    if not isinstance(digest, str) or digest.strip().lower() not in ALLOWED_DIGEST_ALGORITHMS:
        raise Refused(
            f"bundle.windows.digestAlgorithm must be 'sha256', got {digest!r}"
        )

    timestamp_url = windows.get("timestampUrl")
    if timestamp_url is not None:
        if not isinstance(timestamp_url, str) or not timestamp_url.strip():
            raise Refused("bundle.windows.timestampUrl must be a non-empty http(s) URL or null")
        parsed = urlparse(timestamp_url.strip())
        if parsed.scheme not in ("http", "https") or not parsed.netloc:
            raise Refused(
                f"bundle.windows.timestampUrl must be an http(s) URL with a host, got {timestamp_url!r}"
            )


def _append_utf8(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8", newline="\n") as handle:
        handle.write(text)


def cmd_check_config(args: argparse.Namespace) -> None:
    try:
        config = json.loads(Path(args.config).read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise Refused(f"cannot read {args.config}: {error}") from None
    check_config(config)
    print(f"{args.config}: Windows code-signing configuration ok")


def cmd_resolve(args: argparse.Namespace) -> None:
    decision = resolve_mode(
        ref_type=args.ref_type,
        event_name=args.event_name,
        enabled=args.enabled,
    )
    if args.github_env:
        _append_utf8(Path(args.github_env), f"PRAXI_CODESIGN_MODE={decision.mode}\n")
    if args.summary and decision.warning:
        _append_utf8(
            Path(args.summary),
            f"### Windows code signing disabled\n{decision.warning}\n\n",
        )
    if args.json:
        print(json.dumps(asdict(decision), indent=2))
        return
    if decision.warning:
        print(f"::notice title=Windows code signing disabled::{decision.warning}")
    print(f"PRAXI_CODESIGN_MODE={decision.mode}")


def parser() -> argparse.ArgumentParser:
    root = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    commands = root.add_subparsers(dest="command", required=True)

    cfg = commands.add_parser(
        "check-config", help="check bundle.windows code-signing settings in tauri.conf.json"
    )
    cfg.add_argument("--config", required=True, help="path to apps/desktop/tauri.conf.json")
    cfg.set_defaults(run=cmd_check_config)

    res = commands.add_parser(
        "resolve", help="resolve PRAXI_CODESIGN_MODE for a workflow run"
    )
    res.add_argument(
        "--ref-type", nargs="?", const="", default="", help="GITHUB_REF_TYPE (e.g. tag, branch)"
    )
    res.add_argument(
        "--event-name",
        nargs="?",
        const="",
        default="",
        help="GITHUB_EVENT_NAME (e.g. push, pull_request)",
    )
    res.add_argument(
        "--enabled",
        nargs="?",
        const="",
        default="",
        help="value of repository variable WINDOWS_CODE_SIGNING",
    )
    res.add_argument("--github-env", help="optional GITHUB_ENV file to append PRAXI_CODESIGN_MODE to")
    res.add_argument("--summary", help="optional GITHUB_STEP_SUMMARY file for disabled-signing notices")
    res.add_argument("--json", action="store_true", help="print the decision as JSON")
    res.set_defaults(run=cmd_resolve)
    return root


def main(argv: list[str] | None = None) -> int:
    args = parser().parse_args(argv)
    try:
        args.run(args)
    except Refused as reason:
        print(f"refused: {reason}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
