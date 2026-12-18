#!/usr/bin/env bash
# Cheap selftest for session.sh: private sessions with fake apps, refusals, no leftovers.
# shellcheck disable=SC1090,SC2016  # session.sh is sourced for its helpers; bash -c bodies expand later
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
# refuse DESCRIPTION PATTERN CMD...: must exit non-zero and say PATTERN (and never echo a secret value).
refuse() {
  local d=$1 pat=$2 out rc=0; shift 2
  out=$("$@" 2>&1) || rc=$?
  [ "$rc" -ne 0 ] || fail "$d: expected a refusal"
  grep -q -- "$pat" <<<"$out" || fail "$d: refused with the wrong message: $out"
  if grep -q hunter2 <<<"$out"; then fail "$d: the message echoed a value"; fi
  ok "$d"
}
cleanup() {
  local rc=$?
  trap - EXIT
  "$SESSION" stop --session "$N" >/dev/null 2>&1 || true
  if [ -f "$WORK/datadirs" ]; then while read -r d; do rm -rf -- "$d"; done <"$WORK/datadirs"; fi
  rm -rf -- "$WORK"
  exit "$rc"
}
trap cleanup EXIT
env_of() { tr '\0' '\n' <"/proc/$1/environ"; }
# stop-gui, retried once only on status 1 (still running): one Alt+F4 per call can land before the window has focus.
close_app() {
  local rc=0
  "$SESSION" stop-gui --session "$N" --timeout 15 >/dev/null 2>&1 || rc=$?
  if [ "$rc" -eq 1 ]; then rc=0; "$SESSION" stop-gui --session "$N" --timeout 30 >/dev/null 2>&1 || rc=$?; fi
  return "$rc"
}

# Fake apps: they open a real window (xterm) so launch and Alt+F4 are exercised end to end.
printf '#!/bin/sh\necho "{\\"active\\": \\"mainnet\\"}"\n' >"$WORK/fake-det-mainnet"
printf '#!/bin/sh\necho "{\\"active\\": \\"testnet\\"}"\n' >"$WORK/fake-det-testnet"
printf '#!/bin/sh\nexit 3\n' >"$WORK/fake-app-exit"
printf '#!/bin/sh\nenv >%s/app.env\nexec xterm\n' "$WORK" >"$WORK/fake-app"
chmod +x "$WORK"/fake-*
HAVE_XTERM=; if command -v xterm >/dev/null; then HAVE_XTERM=1; fi

# Declarative guards.
( . "$SESSION"; p=$(packages); [[ " $p " == *" xvfb "* && " $p " == *" openbox "* ]] ) || fail "packages() must list xvfb and openbox"
ok "package list from release-qa/setup.sh contains xvfb and openbox"
refuse "display :99 is refused" "reserved" bash -c '. "$1"; check_display_number 99' _ "$SESSION"
refuse "non-numeric display is refused" "unexpected" bash -c '. "$1"; check_display_number x' _ "$SESSION"
( . "$SESSION"; check_display_number 0 ) || fail "display :0 must be accepted"

# Refusals that need no session.
refuse "start without a name" "--name is required" "$SESSION" start
refuse "start with a bad name" "session name must match" "$SESSION" start --name '../x'
refuse "run without --session" "--session NAME is required" "$SESSION" run -- true
refuse "unknown session" "no session named" "$SESSION" status --session nope
refuse "bad size" "bad --size" "$SESSION" start --name "$N" --size 10x10
refuse "size with a leading zero" "bad --size" "$SESSION" start --name "$N" --size 0800x600
refuse "timeout with a leading zero" "bad --timeout" "$SESSION" launch --session "$N" --timeout 08
refuse "other networks than testnet" "only testnet" "$SESSION" launch --session "$N" --expect-net mainnet
refuse "bad --env echoes no value" "bad --env" "$SESSION" run --session "$N" --env 'bad=hunter2' -- true
LONG=$WORK/long-$(printf 'x%.0s' $(seq 80)); mkdir "$LONG"
refuse "session path too long for the bus socket" "too long" env GUI_SESSION_ROOT="$LONG" "$SESSION" start --name "$N"

# A session started from a polluted caller environment.
SECRET_TOKEN=hunter2 WAYLAND_DISPLAY=wayland-9 DISPLAY=:77 XDG_SESSION_ID=77 AT_SPI_BUS_ADDRESS=x \
  "$SESSION" start --name "$N" >/dev/null
S=$WORK/det-gui-session-$N
[ -d "$S" ] || fail "session dir missing"
ok "start"
refuse "second start with the same name" "already exists" "$SESSION" start --name "$N"
DISP=$(<"$S/display")
[ "$DISP" != 99 ] || fail "display :99 used"
mapfile -t PIDS < <(awk '{print $2}' "$S/pids")
[ "${#PIDS[@]}" -eq 3 ] || fail "expected 3 recorded processes, got ${#PIDS[@]}"
for p in "${PIDS[@]}"; do
  if env_of "$p" | grep -qE '^(SECRET_TOKEN|WAYLAND_DISPLAY|XDG_SESSION_ID|AT_SPI_BUS_ADDRESS)=|^DISPLAY=:77$'; then
    fail "caller environment leaked into session process $p"
  fi
done
ok "private display :$DISP; Xvfb, bus and window manager started with a scrubbed environment"

ENVOUT=$(DISPLAY=:77 WAYLAND_DISPLAY=wayland-9 DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent XDG_SESSION_ID=77 \
  SECRET_TOKEN=hunter2 "$SESSION" run --session "$N" -- env)
grep -qx "DISPLAY=:$DISP" <<<"$ENVOUT" || fail "DISPLAY not the session's"
grep -qx "DBUS_SESSION_BUS_ADDRESS=unix:path=$S/runtime/bus" <<<"$ENVOUT" || fail "bus not the session's"
grep -qx "HOME=$S/home" <<<"$ENVOUT" || fail "HOME not private"
if grep -qE '^(WAYLAND_DISPLAY|XDG_SESSION_ID|SECRET_TOKEN)=' <<<"$ENVOUT"; then fail "caller variable leaked through run"; fi
ok "run scrubs the caller environment"
refuse "run --env DISPLAY" "owned by the session" "$SESSION" run --session "$N" --env DISPLAY=:0 -- true
refuse "run --env DBUS_*" "owned by the session" "$SESSION" run --session "$N" --env DBUS_SESSION_BUS_ADDRESS=x -- true
refuse "run with an assignment as the command" "may not start" "$SESSION" run --session "$N" -- DISPLAY=:0 env
refuse "run with an env option as the command" "may not start" "$SESSION" run --session "$N" -- -i env

WMCHK=$("$SESSION" run --session "$N" -- xprop -root _NET_SUPPORTING_WM_CHECK)
grep -q "window id" <<<"$WMCHK" || fail "no window manager"
"$SESSION" run --session "$N" -- xdpyinfo >/dev/null || fail "xdpyinfo failed"
"$SESSION" run --session "$N" -- gdbus call --session --dest org.freedesktop.DBus \
  --object-path /org/freedesktop/DBus --method org.freedesktop.DBus.GetId >/dev/null || fail "bus unreachable"
ok "display, window manager and bus"
if "$SESSION" a11y --session "$N" >/dev/null 2>&1; then ok "a11y bus enabled"; else echo "skip: a11y (at-spi2-core missing)"; fi

# Fail closed when the session's processes are gone (simulated by a wrong recorded start time).
cp "$S/pids" "$S/pids.bak"; sed -i 's/^xvfb \([0-9]*\) .*/xvfb \1 1/' "$S/pids"
refuse "run on a dead session" "is not running" "$SESSION" run --session "$N" -- true
refuse "a11y on a dead session" "is not running" "$SESSION" a11y --session "$N"
mv "$S/pids.bak" "$S/pids"

# Launch refusals (fake det-cli and fake apps; nothing real runs).
refuse "launch without a profile" "no prepared data directory" "$SESSION" launch --session "$N" --bin /bin/true --det-cli /bin/true
D=$("$SESSION" prepare-profile --session "$N")
echo "$D" >"$WORK/datadirs"
[ -f "$D/.env" ] || fail "profile has no .env"
refuse "second prepare-profile" "already has a profile" "$SESSION" prepare-profile --session "$N"
refuse "scan-logs with no logs" "nothing was scanned" "$SESSION" scan-logs --session "$N"
refuse "launch without det-cli" "--det-cli must be" "$SESSION" launch --session "$N" --bin /bin/true
refuse "launch when the active network is mainnet" "active network is not testnet" \
  "$SESSION" launch --session "$N" --bin "$WORK/fake-app-exit" --det-cli "$WORK/fake-det-mainnet"
refuse "launch of an app that exits early" "app exited" \
  "$SESSION" launch --session "$N" --bin "$WORK/fake-app-exit" --det-cli "$WORK/fake-det-testnet" --timeout 10
STATUS=$("$SESSION" status --session "$N")
if grep -q '^app .* running' <<<"$STATUS"; then fail "app left running"; fi

# An incomplete launch (wrapper alive, no app recorded) blocks launch and keeps its state.
sleep 300 & SLEEPER=$!
echo "wrap $SLEEPER $(. "$SESSION"; proc_start "$SLEEPER")" >>"$S/pids"
refuse "launch with a live wrapper record" "already running" \
  "$SESSION" launch --session "$N" --bin "$WORK/fake-app-exit" --det-cli "$WORK/fake-det-testnet"
refuse "stop-gui with an incomplete launch" "incomplete" "$SESSION" stop-gui --session "$N"
grep -q "^wrap $SLEEPER " "$S/pids" || fail "incomplete launch state was dropped"
kill "$SLEEPER"; wait "$SLEEPER" 2>/dev/null || true
"$SESSION" stop-gui --session "$N" >/dev/null || fail "stale wrapper record must be pruned"
ok "incomplete launch state is kept while the wrapper lives and pruned after"

# A recorded pid with another start time is never killed.
sleep 300 & SLEEPER=$!
( . "$SESSION"; terminate_recorded "$SLEEPER" 1 1; kill -0 "$SLEEPER" ) || fail "pid with a mismatched start time was killed"
ok "mismatched start time is not killed"
kill "$SLEEPER"; wait "$SLEEPER" 2>/dev/null || true

if [ -n "$HAVE_XTERM" ]; then
  # The app sees only the session's environment, and a11y state set earlier is honored by launch.
  WID=$(SECRET_TOKEN=hunter2 WAYLAND_DISPLAY=wayland-9 DISPLAY=:77 XDG_SESSION_ID=77 \
    "$SESSION" launch --session "$N" --bin "$WORK/fake-app" --det-cli "$WORK/fake-det-testnet" --timeout 30 2>/dev/null)
  [[ $WID =~ ^[0-9]+$ ]] || fail "launch must print only the window id on stdout, got: $WID"
  [ "$("$SESSION" window --session "$N")" = "$WID" ] || fail "window must print the launched window id"
  grep -qx "DISPLAY=:$DISP" "$WORK/app.env" || fail "app DISPLAY is not the session's"
  grep -qx "HOME=$S/home" "$WORK/app.env" || fail "app HOME is not private"
  if grep -qE '^(SECRET_TOKEN|WAYLAND_DISPLAY|XDG_SESSION_ID)=' "$WORK/app.env"; then fail "caller environment leaked into the app"; fi
  if [ -f "$S/a11y" ]; then grep -qx "DASH_EVO_TOOL_ACCESSIBILITY=1" "$WORK/app.env" || fail "launch ignored the a11y state"; fi
  refuse "second launch while the app runs" "already running" \
    "$SESSION" launch --session "$N" --bin "$WORK/fake-app" --det-cli "$WORK/fake-det-testnet"
  "$SESSION" scan-logs --session "$N" >/dev/null || fail "scan-logs on clean logs"
  close_app || fail "graceful close of a windowed app"
  ok "launch prints the window id, the app environment is scrubbed, graceful close works"
else echo "skip: windowed launch (xterm missing)"; fi
echo 'thread main panicked at src/x.rs:1' >"$D/det.log"
refuse "scan-logs finds a panic marker" "panic or crash markers" "$SESSION" scan-logs --session "$N"

# stop keeps a non-zero app exit status (2) and still tears the session down.
# Simulated state: an app that exited with status 3 (xterm itself always exits 0).
sleep 0.5 & DEAD=$!
echo "app $DEAD $(. "$SESSION"; proc_start "$DEAD")" >>"$S/pids"
wait "$DEAD"; echo 3 >"$S/app.exit"
mapfile -t PIDS < <(awk '{print $2}' "$S/pids")
RC=0; "$SESSION" stop --session "$N" >/dev/null 2>&1 || RC=$?
[ "$RC" -eq 2 ] || fail "stop must exit 2 for an app that exited 3, got $RC"
for p in "${PIDS[@]}"; do if kill -0 "$p" 2>/dev/null; then fail "pid $p still alive after stop"; fi; done
[ ! -e "$S" ] || fail "session dir left behind"
[ ! -e "/tmp/.X11-unix/X$DISP" ] || fail "X socket left behind"
[ -f "$D/.env" ] || fail "data dir was removed by stop"
ok "stop preserves the app status, leaves no process, session dir or X socket; the data dir is kept"
refuse "stop of an already stopped session" "no session named" "$SESSION" stop --session "$N"
for f in "$WORK"/*; do
  case ${f##*/} in fake-*|long-*|datadirs|app.env) ;; *) fail "unexpected file in the test root: $f" ;; esac
done
echo "selftest: $PASS checks passed"
