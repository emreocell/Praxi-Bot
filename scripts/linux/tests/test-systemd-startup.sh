#!/usr/bin/env bash
# Real-systemd test of a slow `Type=notify` start: a start longer than TimeoutStartSec= survives
# while it keeps making progress (EXTEND_TIMEOUT_USEC=), and is killed at the timeout when it stalls
# or when nothing extends it. The stand-in daemon is crates/liveness/examples/slow_start.rs, which
# runs the daemon's own startup extension (liveness::notify::extend_startup).
#
#   cargo build -p liveness --example slow_start
#   sudo scripts/linux/tests/test-systemd-startup.sh [path/to/slow_start]
#
# Needs root and systemd as PID 1 (a transient unit is started for each case). Without them it says
# so and exits 0: it cannot run in the hermetic CI job of test-packaging.sh.

set -euo pipefail

if [[ "${OSTYPE:-}" != linux* ]] || [[ ! -d /run/systemd/system ]] || [[ "$(id -u)" -ne 0 ]]; then
  echo "SKIP: test-systemd-startup.sh needs root on a Linux host booted with systemd" >&2
  exit 0
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
BIN="${1:-${CARGO_TARGET_DIR:-${REPO_ROOT}/target}/debug/examples/slow_start}"
[[ -x "${BIN}" ]] || { echo "build it first: cargo build -p liveness --example slow_start (${BIN})" >&2; exit 1; }

# systemd-run starts the unit as root with a clean environment: copy the binary somewhere it can run.
WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
install -m 0755 "${BIN}" "${WORK}/slow_start"

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
pass() { printf 'PASS: %s\n' "$*"; }

# run_case <name> <TimeoutStartSec> <slow_start args...>  -> prints "<result> <seconds>"
run_case() {
  local name="$1" timeout="$2"; shift 2
  local unit="praxi-startup-test-${name}-$$" out started ended result
  started="$(date +%s)"
  out="$(systemd-run --quiet --wait --collect --pipe --unit="${unit}" \
    -p Type=notify -p NotifyAccess=main -p "TimeoutStartSec=${timeout}" \
    "${WORK}/slow_start" "$@" 2>&1 || true)"
  ended="$(date +%s)"
  result="$(systemctl show -p Result "${unit}" 2>/dev/null | sed -n 's/^Result=//p')"
  # --collect removes the unit once it is done: the result is then in systemd-run's own output.
  [[ -n "${result}" ]] || result="$(printf '%s\n' "${out}" | sed -n 's/.*Finished with result: //p' | tail -n 1)"
  echo "${result:-unknown} $((ended - started))"
}

# 1. A start of 12 s with a 4 s TimeoutStartSec that advances all along: extended until ready.
read -r result seconds < <(run_case slow 4 12 12 extend)
[[ "${result}" == "success" ]] || fail "a slow start that makes progress ended with '${result}' after ${seconds}s"
[[ "${seconds}" -ge 10 ]] || fail "the slow start finished after ${seconds}s: it did not run for its full length"
pass "a start of 12s survives TimeoutStartSec=4 while it makes progress (${seconds}s)"

# 2. Control: the same start without the extension is killed at the timeout.
read -r result seconds < <(run_case plain 4 12 12 no-extend)
[[ "${result}" == "timeout" ]] || fail "the control start ended with '${result}' (expected a timeout)"
[[ "${seconds}" -le 8 ]] || fail "the control start was killed after ${seconds}s, expected about 4"
pass "without the extension the same start is killed at the timeout (${seconds}s)"

# 3. A start that stops advancing after 2 s is not extended for ever: killed well before 12 s.
read -r result seconds < <(run_case stuck 4 30 2 extend)
[[ "${result}" == "timeout" ]] || fail "a stalled start ended with '${result}' (expected a timeout)"
[[ "${seconds}" -le 14 ]] || fail "a stalled start lived ${seconds}s: it kept being extended"
pass "a start that stops advancing is killed by the timeout (${seconds}s)"
