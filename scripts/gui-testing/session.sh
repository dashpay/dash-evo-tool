#!/usr/bin/env bash
# Private X / D-Bus / openbox session for real-app GUI tests (docs/gui-testing/README.md).
# Guards against accidents and same-user collisions, not hostile same-user processes:
# never touches the caller's display, buses or settings; stops only what it recorded.
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/../.." && pwd)
SETUP_SH=$REPO_ROOT/scripts/ci/release-qa/setup.sh
ROOT=${GUI_SESSION_ROOT:-${TMPDIR:-/tmp}}
TOOLS=(Xvfb openbox dbus-daemon gdbus xdpyinfo xprop xdotool scrot python3)

die() { echo "gui-session: $*" >&2; exit 1; }

usage() {
  cat >&2 <<'EOF'
usage: session.sh check | start --name N [--size WxH] | stop|status|a11y|prepare-profile|datadir|scan-logs --session N
       launch --session N --bin B --det-cli C [--a11y] [--timeout S] | stop-gui|window --session N [--timeout S]
       run --session N [--env K=V] -- CMD      (details: docs/gui-testing/README.md)
EOF
  exit 2
}

# ---- option parsing -------------------------------------------------------
parse() {
  NAME=; SIZE=1280x800; BIN=; DET_CLI=; EXPECT_NET=testnet; A11Y=
  WIN_TIMEOUT=120; CLOSE_TIMEOUT=70; EXTRA_ENV=(); REST=()
  while [ $# -gt 0 ]; do
    case $1 in
      --session|--name) [ $# -ge 2 ] || die "$1 needs a value"; NAME=$2; shift 2 ;;
      --size) [ $# -ge 2 ] || die "--size needs a value"; SIZE=$2; shift 2 ;;
      --bin) [ $# -ge 2 ] || die "--bin needs a value"; BIN=$2; shift 2 ;;
      --det-cli) [ $# -ge 2 ] || die "--det-cli needs a value"; DET_CLI=$2; shift 2 ;;
      --expect-net) [ $# -ge 2 ] || die "--expect-net needs a value"; EXPECT_NET=$2; shift 2 ;;
      --timeout) [ $# -ge 2 ] || die "--timeout needs a value"; CLOSE_TIMEOUT=$2; WIN_TIMEOUT=$2; shift 2 ;;
      --a11y) A11Y=1; shift ;;
      --env)
        [ $# -ge 2 ] || die "--env needs K=V"
        [[ $2 =~ ^[A-Z][A-Z0-9_]*=.*$ ]] || die "bad --env argument (expected NAME=value)"
        [[ ${2%%=*} =~ ^(DISPLAY|WAYLAND|DBUS|XDG_|GSETTINGS|AT_SPI|SESSION_MANAGER|HOME$|PATH$|GDK_|WINIT_|BROWSER$|DASH_EVO_DATA_DIR$|RUST_LOG$) ]] \
          && die "--env cannot set ${2%%=*}: owned by the session"
        EXTRA_ENV+=("$2"); shift 2 ;;
      --) shift; REST=("$@"); break ;;
      *) die "unknown or unexpected argument (see usage)" ;;
    esac
  done
  [[ $SIZE =~ ^[1-9][0-9]{2,3}x[1-9][0-9]{2,3}$ ]] || die "bad --size (expected WxH, decimal, no leading zeros)"
  [[ $CLOSE_TIMEOUT =~ ^[1-9][0-9]{0,3}$ && $WIN_TIMEOUT =~ ^[1-9][0-9]{0,3}$ ]] || die "bad --timeout (seconds, decimal, no leading zeros)"
  [ "$EXPECT_NET" = testnet ] || die "--expect-net accepts only testnet: GUI tests never run on another network"
}

# ---- session state --------------------------------------------------------
session_dir() {
  [[ $1 =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,40}$ ]] || die "session name must match [A-Za-z0-9][A-Za-z0-9._-]*"
  [[ $ROOT == /* && -d $ROOT ]] || die "GUI_SESSION_ROOT must be an existing absolute directory"
  echo "$ROOT/det-gui-session-$1"
}

load() {
  [ -n "$NAME" ] || die "--session NAME is required (an explicit name, never a default)"
  S=$(session_dir "$NAME")
  [ -f "$S/.gui-testing-session" ] || die "no session named $NAME"
  build_env
}

build_env() {
  local h=$S/home
  SESSION_ENV=(PATH="$PATH" LANG="${LANG:-C.UTF-8}" HOME="$h" XDG_RUNTIME_DIR="$S/runtime"
    XDG_CONFIG_HOME="$h/.config" XDG_DATA_HOME="$h/.local/share" XDG_CACHE_HOME="$h/.cache"
    XDG_STATE_HOME="$h/.local/state" XDG_SESSION_TYPE=x11 GSETTINGS_BACKEND=memory
    BROWSER=/bin/true GDK_BACKEND=x11 WINIT_UNIX_BACKEND=x11)
  if [ -s "$S/display" ]; then SESSION_ENV+=(DISPLAY=":$(<"$S/display")"); fi
  if [ -e "$S/runtime/bus" ]; then SESSION_ENV+=(DBUS_SESSION_BUS_ADDRESS="unix:path=$S/runtime/bus"); fi
}

# Everything started for the session sees only this environment (env -i).
srun() { env -i "${SESSION_ENV[@]}" "$@"; }

# Process identity = pid + start time (field 22 of /proc/PID/stat), so a reused pid is never killed.
proc_start() {
  local s f
  { s=$(<"/proc/$1/stat"); } 2>/dev/null || return 1
  s=${s##*) }; read -ra f <<<"$s"; echo "${f[19]}"
}
alive_recorded() { [ "$(proc_start "$1" 2>/dev/null || true)" = "$2" ]; }
record() { # role pid
  local st; st=$(proc_start "$2") || die "$1 exited right after start"
  echo "$1 $2 $st" >>"$S/pids"
}
recorded() { # role -> "pid start" of the last record, or nothing
  [ -f "$S/pids" ] || return 0
  awk -v r="$1" '$1==r {p=$2" "$3} END {if (p) print p}' "$S/pids"
}
role_alive() {
  local pa p st; pa=$(recorded "$1"); [ -n "$pa" ] || return 1
  read -r p st <<<"$pa"; alive_recorded "$p" "$st"
}

terminate_recorded() { # pid start grace-seconds: TERM, wait, KILL; only the recorded process
  local pid=$1 st=$2 end=$((SECONDS + $3))
  alive_recorded "$pid" "$st" || return 0
  kill -TERM "$pid" 2>/dev/null || true
  while alive_recorded "$pid" "$st" && [ "$SECONDS" -lt "$end" ]; do sleep 0.2; done
  if alive_recorded "$pid" "$st"; then kill -KILL "$pid" 2>/dev/null || true; fi
}

# Fail closed: a command that touches the display or bus needs the session's own live processes.
session_live() {
  role_alive xvfb && role_alive dbus || return 1
  [ -S "$S/runtime/bus" ] && [ -s "$S/display" ]
}
require_live() { session_live || die "session $NAME is not running (display, bus or their processes are gone)"; }

# A finished launch that was never collected: drop its records and exit status together.
retire_launch() {
  if [ -f "$S/pids" ]; then sed -i '/^\(app\|wrap\) /d' "$S/pids"; fi
  rm -f "$S/app.pid" "$S/app.exit"
}

# Whole seconds left until deadline $1 land in REM; false once it has expired.
budget() { REM=$(($1 - SECONDS)); [ "$REM" -ge 1 ]; }

spawn() { # role log cmd...
  local role=$1 log=$2; shift 2
  setsid env -i "${SESSION_ENV[@]}" "$@" </dev/null >"$log" 2>&1 &
  record "$role" "$!"
}

# ---- check ----------------------------------------------------------------
packages() { # apt packages from the release-QA setup, minus image-analysis libs, plus gdbus
  local out
  out=$(awk '/^[[:space:]]*sudo apt-get install[[:space:]]/ {on=1}
       on {for (i=1;i<=NF;i++) if ($i !~ /^(sudo|apt-get|install|-y|--no-install-recommends|\\|python3-pil|python3-numpy)$/) printf "%s ", $i
           if ($0 !~ /\\$/) exit}' "$SETUP_SH")
  [ -n "$out" ] || { echo "gui-session: no package list found in release-qa/setup.sh" >&2; return 1; }
  echo "$out libglib2.0-bin"
}

cmd_check() {
  local t missing=()
  for t in "${TOOLS[@]}"; do command -v "$t" >/dev/null 2>&1 || missing+=("$t"); done
  [ "${#missing[@]}" -eq 0 ] && return 0
  echo "gui-session: missing tools: ${missing[*]}" >&2
  echo "install them yourself (needs root): sudo apt-get install -y --no-install-recommends $(packages)" >&2
  return 1
}

check_display_number() { # :99 belongs to another tool
  [[ $1 =~ ^[0-9]+$ ]] || die "unexpected display number"
  [ "$1" != 99 ] || die "Xvfb picked :99, reserved for another tool"
}

# ---- start / stop ---------------------------------------------------------
START_OK=
start_cleanup() {
  local rc=$?
  trap - EXIT
  if [ -z "$START_OK" ]; then
    local f
    for f in xvfb dbus wm; do
      if [ -s "$S/$f.log" ]; then echo "--- $f.log" >&2; tail -n 5 "$S/$f.log" >&2; fi
    done
    stop_session || true
  fi
  exit "$rc"
}

cmd_start() {
  parse "$@"; cmd_check
  [ -n "$NAME" ] || die "--name is required"
  S=$(session_dir "$NAME")
  local sock_len; sock_len=$(LC_ALL=C; echo $((${#S} + 12))) # bytes, not characters
  [ "$sock_len" -lt 99 ] || die "session path is too long for the D-Bus socket limit; set GUI_SESSION_ROOT to a shorter directory"
  if [ -e "$S" ]; then die "session $NAME already exists: pick another name (it may belong to another run)"; fi
  mkdir -m 700 "$S"
  trap start_cleanup EXIT
  : >"$S/.gui-testing-session"
  mkdir -m 700 "$S/home" "$S/runtime"
  echo "$SIZE" >"$S/size"
  build_env

  # Display number allocated atomically by Xvfb (-displayfd); no TCP, never :99.
  setsid env -i "${SESSION_ENV[@]}" Xvfb -displayfd 3 -screen 0 "${SIZE}x24" -nolisten tcp \
    3>"$S/display" </dev/null >"$S/xvfb.log" 2>&1 &
  record xvfb "$!"
  for _ in $(seq 50); do [ -s "$S/display" ] && break; sleep 0.1; done
  [ -s "$S/display" ] || die "Xvfb did not report a display"
  check_display_number "$(<"$S/display")"
  build_env
  srun xdpyinfo >/dev/null || die "the session's own display is not reachable"

  spawn dbus "$S/dbus.log" dbus-daemon --session --nofork --nopidfile --address="unix:path=$S/runtime/bus"
  for _ in $(seq 50); do [ -S "$S/runtime/bus" ] && break; sleep 0.1; done
  [ -S "$S/runtime/bus" ] || die "private session bus did not start"
  build_env
  srun gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
    --method org.freedesktop.DBus.GetId >/dev/null || die "private session bus is not reachable"

  spawn wm "$S/wm.log" openbox --sm-disable
  for _ in $(seq 50); do
    srun xprop -root _NET_SUPPORTING_WM_CHECK 2>/dev/null | grep -q "window id" && break
    sleep 0.1
  done
  role_alive wm || die "openbox exited (Xvfb alive: $(role_alive xvfb && echo yes || echo no))"
  srun xprop -root _NET_SUPPORTING_WM_CHECK | grep -q "window id" || die "no window manager on the session display"
  START_OK=1
  echo "session $NAME ready (display :$(<"$S/display"))"
}

stop_session() {
  local grc=0
  stop_gui || grc=$?
  if [ "$grc" -eq 1 ]; then echo "gui-session: session left up until the app is closed" >&2; return 1; fi
  local role pa p st
  for role in wm dbus xvfb; do
    pa=$(recorded "$role")
    if [ -n "$pa" ]; then read -r p st <<<"$pa"; terminate_recorded "$p" "$st" 5; fi
  done
  if [ -f "$S/.gui-testing-session" ] && [[ $S == "$ROOT"/det-gui-session-* ]]; then rm -rf -- "$S"; fi
  return "$grc"
}

cmd_stop() {
  parse "$@"; load
  local rc=0; stop_session || rc=$?
  case $rc in
    0) echo "session $NAME stopped" ;;
    2) echo "session $NAME stopped, but the app exited with a non-zero status" >&2 ;;
  esac
  return "$rc"
}

# ---- app lifecycle --------------------------------------------------------
find_window() { # pid [seconds]
  { timeout "${2:-5}" env -i "${SESSION_ENV[@]}" xdotool search --onlyvisible --pid "$1" 2>/dev/null || true; } | head -1
}

cmd_a11y() {
  parse "$@"; load; enable_a11y
}
enable_a11y() {
  local addr set_flag
  require_live
  addr=$(srun gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
    --method org.a11y.Bus.GetAddress) || die "no accessibility bus (install at-spi2-core)"
  [[ $addr == *unix* ]] || die "unexpected accessibility bus address"
  for set_flag in ScreenReaderEnabled IsEnabled; do
    srun gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
      --method org.freedesktop.DBus.Properties.Set org.a11y.Status "$set_flag" '<true>' >/dev/null \
      || die "could not set $set_flag"
  done
  : >"$S/a11y"
}

cmd_prepare_profile() {
  parse "$@"; load
  if [ -e "$S/datadir" ]; then die "session $NAME already has a profile; use a new session for a fresh one"; fi
  local d; d=$(mktemp -d "${TMPDIR:-/tmp}/det-gui-data.XXXXXX") || die "data directory setup failed"
  cp "$REPO_ROOT/.env.example" "$d/.env" || { rmdir -- "$d" 2>/dev/null || true; die "data directory setup failed"; }
  echo "$d" >"$S/datadir"
  echo "$d"
}

datadir() { [ -s "$S/datadir" ] || die "no prepared data directory (run prepare-profile)"; cat "$S/datadir"; }
cmd_datadir() { parse "$@"; load; datadir; }

cmd_launch() {
  parse "$@"; load
  local d w h wid pid st wrap info end rem
  require_live
  d=$(datadir)
  [ -f "$d/.env" ] || die "prepared data directory has no .env"
  [[ $BIN == /* && -x $BIN ]] || die "--bin must be an absolute executable path"
  [[ $DET_CLI == /* && -x $DET_CLI ]] || die "--det-cli must be an absolute executable path (the network is checked before every launch)"
  if role_alive wrap || role_alive app; then die "an app is already running in this session (or its launch is incomplete): run stop-gui first"; fi
  # A recorded app that exited keeps its status until stop-gui collects it; retire only launches that never recorded an app.
  if [ -n "$(recorded app)" ]; then die "the previous app's exit was not collected: run stop-gui first"; fi
  retire_launch

  info=$(env -i PATH="$PATH" HOME="$S/home" DASH_EVO_DATA_DIR="$d" RUST_LOG=off "$DET_CLI" --standalone network-info) \
    || die "det-cli network-info failed"
  printf '%s' "$info" | python3 -I -c 'import json, sys; sys.exit(json.load(sys.stdin)["active"] != sys.argv[1])' "$EXPECT_NET" \
    || die "active network is not $EXPECT_NET"
  echo "other dash-evo-tool processes on this host (left alone): $(pgrep -c -x dash-evo-tool || true)" >&2
  if [ -n "$A11Y" ] || [ -f "$S/a11y" ]; then A11Y=1; enable_a11y; fi

  local log; log=$(mktemp "$d/gui-test-launch-XXXXXX.log")
  echo "$log" >"$S/applog"
  # The wrapper keeps the app's exit status; the app itself is never killed.
  # shellcheck disable=SC2016  # expanded by the inner bash on purpose
  setsid bash -c 'pf=$1; ef=$2; shift 2; "$@" & echo $! >"$pf"; wait $!; echo $? >"$ef"' _ \
    "$S/app.pid" "$S/app.exit" env -i "${SESSION_ENV[@]}" "${EXTRA_ENV[@]}" ${A11Y:+DASH_EVO_TOOL_ACCESSIBILITY=1} \
    DASH_EVO_DATA_DIR="$d" RUST_LOG=info,wgpu_hal=warn "$BIN" </dev/null >"$log" 2>&1 &
  wrap=$!
  record wrap "$wrap"
  end=$((SECONDS + WIN_TIMEOUT))
  for _ in $(seq 50); do [ -s "$S/app.pid" ] && break; sleep 0.1; done
  [ -s "$S/app.pid" ] || { stop_gui || true; die "app did not start; see $log"; }
  pid=$(<"$S/app.pid")
  if ! st=$(proc_start "$pid"); then
    for _ in $(seq 50); do role_alive wrap || break; sleep 0.1; done
    stop_gui || true; die "app exited right after start; see $log"
  fi
  echo "app $pid $st" >>"$S/pids"

  wid=
  while [ "$SECONDS" -lt "$end" ]; do
    if ! role_alive app; then
      if [ -s "$S/app.exit" ]; then { stop_gui || true; die "app exited early; see $log"; }; fi
    fi
    rem=$((end - SECONDS))
    wid=$(find_window "$pid" "$((rem < 5 ? rem : 5))")
    [ -n "$wid" ] && break
    sleep 0.5
  done
  [ -n "$wid" ] || { stop_gui || true; die "no GUI window; read $log"; }
  w=$(<"$S/size"); h=${w#*x}; w=${w%x*}
  if ! budget "$end"; then stop_gui || true; die "timed out before the window could be placed; read $log"; fi
  timeout "$REM" env -i "${SESSION_ENV[@]}" xdotool windowsize "$wid" $((w - 20)) $((h - 20)) windowmove "$wid" 10 0 windowactivate --sync "$wid" \
    || { stop_gui || true; die "could not place the window"; }
  if ! budget "$end"; then stop_gui || true; die "timed out before the window could be placed; read $log"; fi
  timeout "$REM" env -i "${SESSION_ENV[@]}" xdotool getwindowgeometry "$wid" >&2 || { stop_gui || true; die "could not read the window geometry"; }
  echo "app pid $pid log $log" >&2
  echo "$wid" # stdout: the window id only
}

# Alt+F4 once the window exists, one deadline, never a kill. Returns 1 while the app still runs, 2 on a non-zero exit.
stop_gui() {
  local pa pid st end sent='' wid rc=0
  pa=$(recorded app)
  if [ -z "$pa" ]; then
    if role_alive wrap; then echo "gui-session: an app launch is incomplete (wrapper running, no app recorded); state kept" >&2; return 1; fi
    if [ -f "$S/pids" ]; then sed -i '/^wrap /d' "$S/pids"; fi
    return 0
  fi
  pid=${pa% *}; st=${pa#* }
  if alive_recorded "$pid" "$st" && ! session_live; then
    echo "gui-session: app $pid runs but the session display or bus is gone; close it by hand" >&2; return 1
  fi
  end=$((SECONDS + CLOSE_TIMEOUT))
  while alive_recorded "$pid" "$st" && [ "$SECONDS" -lt "$end" ]; do
    if [ -z "$sent" ] && budget "$end"; then # a late window is found here too
      wid=$(find_window "$pid" "$((REM < 5 ? REM : 5))")
      if [ -n "$wid" ] && budget "$end"; then
        timeout "$((REM < 10 ? REM : 10))" env -i "${SESSION_ENV[@]}" xdotool windowactivate --sync "$wid" sleep 0.5 key --clearmodifiers alt+F4 || true
        sent=1
      fi
    fi
    sleep 0.5
  done
  if alive_recorded "$pid" "$st"; then
    echo "gui-session: app $pid is still running: do not reuse $(cat "$S/datadir" 2>/dev/null); close it by hand" >&2
    return 1
  fi
  while [ ! -s "$S/app.exit" ] && [ "$SECONDS" -lt "$end" ]; do sleep 0.1; done
  if [ -s "$S/app.exit" ]; then rc=$(<"$S/app.exit"); else rc=unknown; fi
  sed -i '/^app /d;/^wrap /d' "$S/pids"; rm -f "$S/app.pid" "$S/app.exit"
  [ "$rc" = 0 ] || { echo "gui-session: app exited with status $rc; read $(cat "$S/applog" 2>/dev/null) and the data directory det.log" >&2; return 2; }
}

cmd_stop_gui() { parse "$@"; load; stop_gui; }

cmd_window() { # print the running app's window id
  parse "$@"; load; require_live
  local pa wid; pa=$(recorded app)
  if [ -z "$pa" ] || ! role_alive app; then die "no running app in session $NAME"; fi
  wid=$(find_window "${pa% *}")
  [ -n "$wid" ] || die "the app has no visible window"
  echo "$wid"
}

cmd_scan_logs() {
  parse "$@"; load
  local d hits grc=0 files
  d=$(datadir)
  if [ ! -d "$d" ] || [ ! -r "$d" ]; then die "data directory is missing or unreadable"; fi
  shopt -s nullglob
  files=("$d"/gui-test-launch-*.log "$d"/det*.log)
  shopt -u nullglob
  [ "${#files[@]}" -gt 0 ] || die "no log files in the data directory: nothing was scanned"
  hits=$(grep -lE 'panicked at|location=.*\.rs:[0-9]+|FATAL: SIG|Segmentation fault' "${files[@]}") || grc=$?
  [ "$grc" -le 1 ] || die "a log file could not be read"
  if [ -n "$hits" ]; then echo "gui-session: panic or crash markers in:" >&2; echo "$hits" >&2; return 1; fi
  echo "no panic markers in ${#files[@]} log file(s)"
}

cmd_run() {
  parse "$@"; load
  [ "${#REST[@]}" -gt 0 ] || die "run needs a command after --"
  if [[ ${REST[0]} == *=* || ${REST[0]} == -* ]]; then die "run: the command word may not contain '=' or start with '-' (use --env)"; fi
  require_live
  exec env -i "${SESSION_ENV[@]}" "${EXTRA_ENV[@]}" "${REST[@]}"
}

cmd_status() {
  parse "$@"; load
  local r pa p st
  for r in xvfb dbus wm wrap app; do
    pa=$(recorded "$r"); [ -n "$pa" ] || continue
    read -r p st <<<"$pa"
    if alive_recorded "$p" "$st"; then echo "$r $p running"; else echo "$r $p gone"; fi
  done
  [ -s "$S/display" ] && echo "display :$(<"$S/display")"
  [ -s "$S/datadir" ] && echo "datadir $(<"$S/datadir")"
  return 0
}

main() {
  [ $# -ge 1 ] || usage
  local c=$1; shift
  case $c in
    check) cmd_check ;;
    start) cmd_start "$@" ;;
    a11y) cmd_a11y "$@" ;;
    prepare-profile) cmd_prepare_profile "$@" ;;
    datadir) cmd_datadir "$@" ;;
    launch) cmd_launch "$@" ;;
    stop-gui) cmd_stop_gui "$@" ;;
    window) cmd_window "$@" ;;
    scan-logs) cmd_scan_logs "$@" ;;
    run) cmd_run "$@" ;;
    status) cmd_status "$@" ;;
    stop) cmd_stop "$@" ;;
    *) usage ;;
  esac
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then main "$@"; fi
