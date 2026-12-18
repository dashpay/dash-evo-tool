#!/usr/bin/env bash
# Cheap selftest for session.sh: a private session with no app, refusals, no leftovers.
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SESSION=$SCRIPT_DIR/session.sh

if ! "$SESSION" check; then echo "selftest: SKIPPED (tools missing, see above)"; exit 0; fi

WORK=$(mktemp -d "${TMPDIR:-/tmp}/det-gui-selftest.XXXXXX")
export GUI_SESSION_ROOT=$WORK
N=st$$
PASS=0
fail() { echo "FAIL: $*" >&2; exit 1; }
ok() { PASS=$((PASS + 1)); echo "ok: $*"; }
expect_fail() { # description, command...
  local d=$1; shift
  if "$@" >/dev/null 2>&1; then fail "$d: expected a refusal"; fi
  ok "$d"
}
cleanup() {
  local rc=$?
  trap - EXIT
  "$SESSION" stop --session "$N" >/dev/null 2>&1 || true
  # Only what this test created: its own work dir and data dirs listed in it.
  [ -f "$WORK/datadirs" ] && while read -r d; do rm -rf -- "$d"; done <"$WORK/datadirs"
  rm -rf -- "$WORK"
  exit "$rc"
}
trap cleanup EXIT

# Refusals that need no session.
expect_fail "start without a name" "$SESSION" start
expect_fail "start with a bad name" "$SESSION" start --name '../x'
expect_fail "run without --session" "$SESSION" run -- true
expect_fail "unknown session" "$SESSION" status --session nope
expect_fail "bad size" "$SESSION" start --name "$N" --size 10x10

"$SESSION" start --name "$N" >/dev/null
S=$WORK/det-gui-session-$N
[ -d "$S" ] || fail "session dir missing"
ok "start"
expect_fail "second start with the same name" "$SESSION" start --name "$N"
STATUS=$("$SESSION" status --session "$N")
grep -q '^xvfb .* running' <<<"$STATUS" || fail "xvfb not recorded as running"
DISP=$(<"$S/display")
[ "$DISP" != 99 ] || fail "display :99 used"
ok "private display :$DISP, not :99"
mapfile -t PIDS < <(awk '{print $2}' "$S/pids")
[ "${#PIDS[@]}" -eq 3 ] || fail "expected 3 recorded processes, got ${#PIDS[@]}"

# Environment isolation: desktop variables never reach the session.
ENVOUT=$(DISPLAY=:0 WAYLAND_DISPLAY=wayland-9 DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent \
  XDG_SESSION_ID=77 AT_SPI_BUS_ADDRESS=x SECRET_TOKEN=hunter2 \
  "$SESSION" run --session "$N" -- env)
grep -qx "DISPLAY=:$DISP" <<<"$ENVOUT" || fail "DISPLAY not the session's"
grep -qx "DBUS_SESSION_BUS_ADDRESS=unix:path=$S/runtime/bus" <<<"$ENVOUT" || fail "bus not the session's"
grep -qx "HOME=$S/home" <<<"$ENVOUT" || fail "HOME not private"
for v in WAYLAND_DISPLAY XDG_SESSION_ID AT_SPI_BUS_ADDRESS SECRET_TOKEN; do
  if grep -q "^$v=" <<<"$ENVOUT"; then fail "$v leaked into the session"; fi
done
ok "caller environment scrubbed"
expect_fail "run --env DISPLAY" "$SESSION" run --session "$N" --env DISPLAY=:0 -- true
expect_fail "run --env DBUS_*" "$SESSION" run --session "$N" --env DBUS_SESSION_BUS_ADDRESS=x -- true

# The session's own display, bus and window manager work.
"$SESSION" run --session "$N" -- xdpyinfo >/dev/null || fail "xdpyinfo failed"
WMCHK=$("$SESSION" run --session "$N" -- xprop -root _NET_SUPPORTING_WM_CHECK)
grep -q "window id" <<<"$WMCHK" || fail "no window manager"
"$SESSION" run --session "$N" -- gdbus call --session --dest org.freedesktop.DBus \
  --object-path /org/freedesktop/DBus --method org.freedesktop.DBus.GetId >/dev/null || fail "bus unreachable"
ok "display, window manager and bus"
if "$SESSION" a11y --session "$N" >/dev/null 2>&1; then ok "a11y bus enabled"; else echo "skip: a11y (at-spi2-core missing)"; fi

# Launch refusals (a fake det-cli and a fake app; nothing real runs).
expect_fail "launch without a profile" "$SESSION" launch --session "$N" --bin /bin/true --det-cli /bin/true
D=$("$SESSION" prepare-profile --session "$N")
echo "$D" >"$WORK/datadirs"
[ -f "$D/.env" ] || fail "profile has no .env"
expect_fail "second prepare-profile" "$SESSION" prepare-profile --session "$N"
expect_fail "launch --expect-net mainnet" "$SESSION" launch --session "$N" --bin /bin/true --det-cli /bin/true --expect-net mainnet
expect_fail "launch without det-cli" "$SESSION" launch --session "$N" --bin /bin/true
printf '#!/bin/sh\necho "{\\"active\\": \\"mainnet\\"}"\n' >"$WORK/det-mainnet"
printf '#!/bin/sh\necho "{\\"active\\": \\"testnet\\"}"\n' >"$WORK/det-testnet"
printf '#!/bin/sh\nexit 3\n' >"$WORK/app-exit"
chmod +x "$WORK"/det-* "$WORK"/app-exit
expect_fail "launch when the active network is mainnet" "$SESSION" launch --session "$N" --bin "$WORK/app-exit" --det-cli "$WORK/det-mainnet"
if "$SESSION" launch --session "$N" --bin "$WORK/app-exit" --det-cli "$WORK/det-testnet" --timeout 10 >/dev/null 2>&1; then
  fail "launch of an app that exits early must fail"
fi
ok "launch of an app that exits early fails"
STATUS=$("$SESSION" status --session "$N")
if grep -q '^app .* running' <<<"$STATUS"; then fail "app left running"; fi
if XTERM=$(command -v xterm); then # a real window: launch, place, close with Alt+F4, exit status 0
  "$SESSION" launch --session "$N" --bin "$XTERM" --det-cli "$WORK/det-testnet" --timeout 30 >/dev/null || fail "launch of a windowed app"
  # One Alt+F4 per call; under host load the key can land before the window takes focus, so allow one more call.
  "$SESSION" stop-gui --session "$N" --timeout 15 || "$SESSION" stop-gui --session "$N" --timeout 30 || fail "graceful close"
  ok "launch and graceful close of a windowed app"
else echo "skip: windowed launch (xterm missing)"; fi
"$SESSION" scan-logs --session "$N" >/dev/null || fail "scan-logs on clean logs"
echo 'thread main panicked at src/x.rs:1' >"$D/det.log"
expect_fail "scan-logs finds a panic marker" "$SESSION" scan-logs --session "$N"

# A recorded pid with another start time is never killed.
sleep 300 & SLEEPER=$!
# shellcheck source=/dev/null
( . "$SESSION"
  if terminate_recorded "$SLEEPER" 1 1; then :; fi
  kill -0 "$SLEEPER" ) || fail "pid with a mismatched start time was killed"
ok "mismatched start time is not killed"
kill "$SLEEPER"; wait "$SLEEPER" 2>/dev/null || true

# Stop: recorded processes gone, session dir and X socket removed, data dir kept.
"$SESSION" stop --session "$N" >/dev/null
for p in "${PIDS[@]}"; do if kill -0 "$p" 2>/dev/null; then fail "pid $p still alive after stop"; fi; done
[ ! -e "$S" ] || fail "session dir left behind"
[ ! -e "/tmp/.X11-unix/X$DISP" ] || fail "X socket left behind"
[ -f "$D/.env" ] || fail "data dir was removed by stop"
ok "stop leaves no process, session dir or X socket; the data dir is kept"
expect_fail "stop of an already stopped session" "$SESSION" stop --session "$N"
for f in "$WORK"/*; do case $f in */det-*|*/datadirs) ;; *) fail "unexpected file in the test root: $f" ;; esac; done
echo "selftest: $PASS checks passed"
