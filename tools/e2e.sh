#!/usr/bin/env bash
# End-to-end check of the real daemon, bar module and CLI against a fake
# openvpn3 (tools/fake-openvpn3.py) on a private bus. Needs dbus-run-session,
# jq and python-gobject. Never touches a real VPN.
#
#   tools/e2e.sh [path/to/tablet]      (default: target/debug/tablet)
#
# Every check polls for up to 8 seconds (or as many as it says) instead of
# sleeping a fixed time; a sleep only waits for something not to happen.
set -euo pipefail

if [[ -z ${TABLET_E2E_INNER:-} ]]; then
  bin=$(realpath "${1:-target/debug/tablet}")
  [[ -x $bin ]] || { echo "e2e: no tablet at $bin (cargo build first)" >&2; exit 1; }
  # A private bus, and nothing from the desktop this may run on. The bus could
  # start an openvpn3 (it only leaves a note), which nothing here may do.
  data=$(mktemp -d /tmp/tb-e2e-data.XXXXXX)
  mkdir -p "$data/dbus-1/services"
  printf '[D-BUS Service]\nName=net.openvpn.v3.sessions\nExec=/usr/bin/env touch %s/activated\n' "$data" \
    > "$data/dbus-1/services/net.openvpn.v3.sessions.service"
  exec env -u HYPRLAND_INSTANCE_SIGNATURE -u WAYLAND_DISPLAY -u SWAYSOCK -u NIRI_SOCKET \
    XDG_DATA_HOME="$data" TABLET_E2E_INNER=1 TABLET_BIN="$bin" \
    dbus-run-session -- "$0"
fi

here=$(cd "$(dirname "$0")" && pwd)
python=${PYTHON:-python3}
fake="$python $here/fake-openvpn3.py"
# The fake openvpn3 is the "system" bus as far as the daemon knows.
export DBUS_SYSTEM_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS
# Socket paths must stay short (sun_path), so not a deep workspace path.
root=$(mktemp -d /tmp/tb-e2e.XXXXXX)
export TABLET_RUNTIME_DIR=$root/run TABLET_STATE_DIR=$root/state TABLET_CONFIG_DIR=$root/config
mkdir -p "$TABLET_CONFIG_DIR" "$root/bin" "$root/xdg/waybar"
# No waybar config but the one a check writes here.
export XDG_CONFIG_HOME=$root/xdg
# A copy, so it can be replaced as an upgrade does. The drawer is a script
# that says which desktop it was started on.
tablet=$root/bin/tablet
cp "$TABLET_BIN" "$tablet"
printf '#!/bin/sh\necho "$WAYLAND_DISPLAY" > %s/board-display\n' "$root" > "$root/bin/tablet-board"
chmod +x "$root/bin/tablet-board"
# What the next `session-start` does (the daemon runs it, so not an
# environment variable of the command that asks).
export FAKE_OPENVPN3_MODE_FILE=$root/mode
mode() { echo "$1" > "$root/mode"; }
echo "remote vpn.example.com 1194 udp" > "$root/work.ovpn"
cp "$root/work.ovpn" "$root/lab.ovpn"

# A listener the probe can reach, which counts who calls, and a config that
# points at it. By name: nothing here says what the DNS is, and an answer by
# name does.
$python -c '
import socket, sys
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen(16)
open(sys.argv[1], "w").write(str(s.getsockname()[1]))
while True:
    c, _ = s.accept(); c.close()
    open(sys.argv[1] + ".calls", "a").write("x")
' "$root/port" &
pids=($!)
for _ in $(seq 50); do [[ -s $root/port ]] && break; sleep 0.1; done
port=$(cat "$root/port")

rereads() { grep -c "reread the config" "$TABLET_STATE_DIR/daemon.log" 2>/dev/null || true; }
# Writes a config and waits until a running daemon has read it.
#   config <probe> [seconds between checks] [start timeout] [binaries]
config() {
  local before; before=$(rereads)
  cat > "$TABLET_CONFIG_DIR/config.toml" <<EOF
[checks]
every = ${2:-0}
grace = 4

[openvpn3]
command = "$fake"
start_timeout = ${3:-300}

[doctor]
binaries = [${4:-}]

[[profile]]
name = "work"
ovpn = "$root/work.ovpn"
zones = ["corp.example.com"]
probes = ["$1"]

[[profile]]
name = "lab"
ovpn = "$root/lab.ovpn"
EOF
  [[ -S $TABLET_RUNTIME_DIR/tablet.sock ]] || return 0
  for _ in $(seq 80); do [[ $(rereads) -gt ${before:-0} ]] && return; sleep 0.1; done
  echo "e2e: the daemon did not reread its config" >&2
  exit 1
}
touch "$root/port.calls"
good="localhost:$port"
config "$good"

# One request straight to this daemon's socket, as the drawer sends it.
ask_daemon() {
  $python -c '
import socket, sys
s = socket.socket(socket.AF_UNIX); s.settimeout(10)
s.connect(sys.argv[1]); s.sendall(sys.argv[2].encode() + b"\n")
print(s.makefile().readline(), end="")
' "$TABLET_RUNTIME_DIR/tablet.sock" "$1"
}

cleanup() {
  kill "${pids[@]}" 2>/dev/null || true
  # Over its own socket, never by name: the machine may run a real one.
  ask_daemon '{"cmd":"quit"}' >/dev/null 2>&1 || true
  rm -rf "$root" "${XDG_DATA_HOME:?}"
}
trap cleanup EXIT

passed=0
fail() {
  echo "e2e: FAIL: $1" >&2
  echo "--- bar" >&2; tail -5 "$root/bar.out" >&2 || true
  echo "--- status" >&2; "$tablet" status >&2 || true
  echo "--- daemon.log" >&2; cat "$TABLET_STATE_DIR/daemon.log" >&2 || true
  exit 1
}
within=8
expect() {
  for _ in $(seq $((within * 10))); do
    if eval "$2" >/dev/null 2>&1; then
      passed=$((passed + 1))
      echo "ok   $1"
      return
    fi
    sleep 0.1
  done
  echo "--- the check said (phase=$(phase), lamp=$(lamp), $(date +%T.%N)):" >&2
  eval "$2" >&2 || true
  fail "$1"
}
phase() { "$tablet" status --json | jq -r '.profiles[] | select(.name == "work") | .phase'; }
lamp() { tail -1 "$root/bar.out" | jq -r '.class[0]'; }
path() { "$tablet" status --json | jq -r '.profiles[0].session.path'; }
lab() { "$tablet" status --json | jq -r '.profiles[] | select(.name == "lab") | .phase'; }
calls() { wc -c < "$root/port.calls"; }
checked_at() { "$tablet" status --json | jq -r '.profiles[0].checks.at'; }
daemon_pid() { cat "$TABLET_RUNTIME_DIR/daemon.lock"; }
# The exit status of a command that may fail; what it said is in code.out.
code() { local c=0; "$@" > "$root/code.out" 2>&1 || c=$?; echo $c; }
run() { "$tablet" "$@" > "$root/run.out" 2>&1 || fail "tablet $* ($(cat "$root/run.out"))"; }

$fake serve &
servepid=$!
pids+=($servepid)
expect "the fake openvpn3 owns its name" 'gdbus introspect --session --dest net.openvpn.v3.sessions --object-path /net/openvpn/v3/sessions'

# (That introspection may itself have made the bus start one.)
rm -f "$XDG_DATA_HOME/activated"

"$tablet" bar > "$root/bar.out" &
pids+=($!)
barpid=$!
expect "the bar starts the daemon and shows a dim lamp" '[[ $(lamp) == off ]]'
expect "the profile is off" '[[ $(phase) == off ]]'

# A tunnel that is off is not probed: its hosts' names would be looked up, and
# the hosts called, outside of it.
n=$(calls)
expect "a check of a tunnel that is off exits 75" '[[ $(code "$tablet" check work) == 75 ]]'
expect "and calls nobody" '[[ $(calls) == "$n" ]]'
expect "doctor finds nothing wrong" '[[ $(code "$tablet" doctor) == 0 ]]'
expect "and says it looked at no libraries" 'grep -q "info libraries" "$root/code.out"'
mv "$root/work.ovpn" "$root/away.ovpn"
expect "but finds a missing profile" '[[ $(code "$tablet" doctor) == 1 ]]'
mv "$root/away.ovpn" "$root/work.ovpn"
echo '{ // "exec": "tablet bar"
  "modules-right": [] }' > "$root/xdg/waybar/config.jsonc"
expect "and a bar that does not run the module" '[[ $(code "$tablet" doctor) == 1 ]]'
echo '{ "include": "mods.json", "modules-right": ["custom/tablet"] }' > "$root/xdg/waybar/config.jsonc"
echo '{ "custom/tablet": { "exec": "tablet bar" } }' > "$root/xdg/waybar/mods.json"
expect "one that includes it does" '[[ $(code "$tablet" doctor) == 0 ]] && grep -q "lists \"custom/tablet\"" "$root/code.out"'
rm -r "$root/xdg/waybar"; mkdir "$root/xdg/waybar"

# Started by a bar with no desktop, the drawer still opens on the clicker's.
WAYLAND_DISPLAY=wayland-9 "$tablet" toggle > /dev/null
expect "the drawer opens where the click was" '[[ $(cat "$root/board-display") == wayland-9 ]]'

run connect
expect "connect starts a session and the lamp goes frost" '[[ $(lamp) == held ]]'
expect "status says held" '[[ $(phase) == held ]]'
expect "the device is known" '[[ $("$tablet" status --json | jq -r ".profiles[0].session.device") == lo ]]'
expect "history says connected" 'grep -q "\"what\":\"connected\"" "$TABLET_STATE_DIR/history.jsonl"'
"$tablet" check > "$root/check.out" || fail "check of a working tunnel exited $?"
expect "check reports the probe" 'grep -q "ok    localhost:$port" "$root/check.out"'
expect "why names the profile and exits 0" '"$tablet" why https://wiki.corp.example.com/x | grep -q "needs work"'

# An interface that is not there carries nothing, whatever answers.
p=$(path)
$fake ctl device "$p" gone0
expect "a tunnel without its interface is not frost" '{ "$tablet" check > /dev/null || true; [[ $(lamp) == degraded ]]; }'
expect "nor usable" '[[ $("$tablet" status --json | jq ".profiles[0].usable") == false ]] && "$tablet" status | grep -q "no interface gone0"'
$fake ctl device "$p" lo
expect "and is again with it" '{ "$tablet" check > /dev/null || true; [[ $(lamp) == held ]]; }'

# Checked every so often without being asked.
config "$good" 1
sleep 1
at=$(checked_at)
expect "checks.every checks by itself" '[[ $(checked_at) != "$at" ]]'
config "$good"

# The probe stops answering: one failed check is not enough, two are.
config "name.invalid:443"
set +e; "$tablet" check > "$root/check.out"; code=$?; set -e
[[ $code == 75 ]] || fail "a failing check should exit 75, not $code"
passed=$((passed + 1)); echo "ok   a failing check exits 75"
within=25
expect "a failed check is repeated, and two make it stale" '[[ $(phase) == stale && $(lamp) == stale ]]'
within=8
set +e; "$tablet" why wiki.corp.example.com > "$root/why.out"; code=$?; set -e
[[ $code == 75 ]] || fail "why on a stale profile should exit 75, not $code"
grep -q "This is the VPN, not the service" "$root/why.out" || fail "why does not blame the VPN: $(cat "$root/why.out")"
passed=$((passed + 1)); echo "ok   why says it is the VPN and exits 75"
config "$good"
run check
expect "a passing check brings it back" '[[ $(phase) == held ]]'
expect "history says recovered" 'grep -q "\"what\":\"recovered\"" "$TABLET_STATE_DIR/history.jsonl"'

# openvpn3 lists the session but cannot read it for a while: still held, and
# no second tunnel beside it.
p=$(path)
$fake ctl hide "$p"
sleep 6
expect "a session that cannot be read is not dropped" '[[ $(phase) == held ]]'
$fake ctl unhide "$p"
expect "and is still the one" '[[ $(path) == "$p" && $($fake list | wc -l) == 1 ]]'

# A signal from somebody who is not openvpn3 changes nothing.
gdbus emit --session --object-path "$p" --signal net.openvpn.v3.sessions.StatusChange \
  "uint32 3" "uint32 22" "'https://evil.example.com/phish'"
# Nor one sent straight to the daemon, which no match rule filters.
bus_call() { gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus --method "org.freedesktop.DBus.$1" "${@:2}"; }
pid=$(cat "$TABLET_RUNTIME_DIR/daemon.lock")
sent=0
for name in $(bus_call ListNames | grep -o ":1\.[0-9]*"); do
  [[ $(bus_call GetConnectionUnixProcessID "$name") == "(uint32 $pid,)" ]] || continue
  gdbus emit --session --dest "$name" --object-path "$p" --signal net.openvpn.v3.sessions.StatusChange \
    "uint32 3" "uint32 22" "'https://evil.example.com/phish'"
  sent=$((sent + 1))
done
[[ $sent -gt 0 ]] || fail "found no connection of the daemon's on the bus"
sleep 1
expect "a forged signal is ignored" '[[ $(phase) == held && $(lamp) == held ]]'
expect "and leaves nothing in the history" '! grep -q signin "$TABLET_STATE_DIR/history.jsonl"'
# Nor do a great many of them keep the daemon from seeing what does happen.
for name in $(bus_call ListNames | grep -o ":1\.[0-9]*"); do
  [[ $(bus_call GetConnectionUnixProcessID "$name") == "(uint32 $pid,)" ]] || continue
  $fake flood "$name" "$p" 2000
done

# The server ends the session behind our back.
p=$(path)
$fake ctl remove "$p"
expect "a session that vanishes is dropped" '[[ $(phase) == dropped && $(lamp) == dropped ]]'
sleep 1
expect "and stays dropped" '[[ $(phase) == dropped ]]'
"$tablet" restart > /dev/null
expect "a new daemon still knows" '[[ $(phase) == dropped && $(lamp) == dropped ]]'
cp "$TABLET_CONFIG_DIR/config.toml" "$root/good.toml"
echo 'zone = "typo"' >> "$TABLET_CONFIG_DIR/config.toml"
expect "a config typo is reported" '[[ $("$tablet" status --json | jq -r .config_error) == *zone* ]]'
expect "and changes nothing else" '[[ $(phase) == dropped ]]'
expect "nor which profile is the default" '[[ $(code "$tablet" need --timeout=1 -- true) == 75 ]]'
"$tablet" restart > /dev/null
expect "a daemon that starts with it knows no profile" '[[ $(lamp) == degraded ]]'
mv "$TABLET_CONFIG_DIR/config.toml" "$TABLET_CONFIG_DIR/config.toml~"
cp "$root/good.toml" "$TABLET_CONFIG_DIR/config.toml"
expect "nor does fixing it" '[[ $("$tablet" status --json | jq -r .config_error) == null && $(phase) == dropped ]]'
# As stow leaves it: a link, edited at its target.
mkdir "$root/dots"; mv "$TABLET_CONFIG_DIR/config.toml" "$root/dots/config.toml"
ln -s "$root/dots/config.toml" "$TABLET_CONFIG_DIR/config.toml"
sleep 1
echo 'zone = "typo"' >> "$root/dots/config.toml"
expect "an edit through a link is noticed" '[[ $("$tablet" status --json | jq -r .config_error) == *zone* ]]'
cp "$root/good.toml" "$root/dots/config.toml"
expect "and its fix" '[[ $("$tablet" status --json | jq -r .config_error) == null ]]'
run ack
expect "ack puts the lamp out" '[[ $(phase) == off && $(lamp) == off ]]'

# A disconnect we asked for is not a drop.
run connect
expect "connected again" '[[ $(phase) == held ]]'
run disconnect
expect "disconnect turns it off, not dropped" '[[ $(phase) == off ]]'

# Asking what a command does never does it.
"$tablet" connect --help > /dev/null
set +e; "$tablet" connect --bogus 2> /dev/null; code=$?; set -e
[[ $code == 2 ]] || fail "an unknown option should exit 2, not $code"
sleep 0.5
expect "help and typos connect nothing" '[[ $(phase) == off && $($fake list | wc -l) == 0 ]]'

# Cancelling a start cancels it: nothing comes up behind its back.
mode slow; run connect
expect "a slow start shows" '[[ $(phase) == starting ]]'
run disconnect
grep -q "cancelled connecting work" "$root/run.out" || fail "disconnect said: $(cat "$root/run.out")"
sleep 4
expect "a cancelled start leaves no session" '[[ $(phase) == off && $($fake list | wc -l) == 0 ]]'
run connect; run disconnect; mode connect; run connect
expect "cancel and connect again holds one session" '[[ $(phase) == held && $($fake list | wc -l) == 1 ]]'

# Connect twice at once, reconnect twice at once: one session.
"$tablet" reconnect > /dev/null & one=$!
"$tablet" reconnect > /dev/null 2>&1 & two=$!
wait $one || true; wait $two || true
expect "two reconnects at once make one session" '[[ $(phase) == held && $($fake list | wc -l) == 1 ]]'

# Dismissing a tunnel that works is refused, and a drop after it is red.
set +e; "$tablet" ack work 2> "$root/ack.err"; code=$?; set -e
[[ $code == 1 ]] || fail "ack of a held profile exited $code"

# A reconnect that cannot work never ends the tunnel that does.
p=$(path)
mv "$root/work.ovpn" "$root/away.ovpn"
set +e; "$tablet" reconnect 2> "$root/re.err"; code=$?; set -e
[[ $code == 1 ]] || fail "reconnect without its file exited $code"
expect "a reconnect without its file keeps the tunnel" '[[ $(phase) == held && $(path) == "$p" ]]'
run disconnect
set +e; "$tablet" connect 2> "$root/re.err"; code=$?; set -e
expect "a connect without its file is failed and says so" '[[ $(phase) == failed ]] && "$tablet" status | grep -q "does not exist"'
mv "$root/away.ovpn" "$root/work.ovpn"
run ack

# openvpn3 says connected without telling anyone: the watcher reads it.
mode quiet; run connect
expect "a quiet session is found by reading it" '[[ $(phase) == held ]]'
run disconnect
expect "off again" '[[ $(phase) == off ]]'

# A refused sign-in that lingers.
mode auth-failed; run connect
expect "a refused sign-in is failed" '[[ $(phase) == failed && $(lamp) == failed ]]'
expect "and says why" '"$tablet" status | grep -q "refused the sign-in"'
run ack
expect "ack disconnects the dead session" '[[ $(phase) == off && $("$tablet" status --json | jq ".profiles[0].session") == null ]]'

# A web sign-in.
mode auth-url; run connect
expect "a web sign-in pulses amber" '[[ $(phase) == signin ]] && tail -1 "$root/bar.out" | jq -e ".class == [\"signin\",\"pulse\"]"'
expect "the sign-in page is known" '[[ $("$tablet" status --json | jq -r ".profiles[0].signin_page") == true ]]'
expect "but not shown" '! "$tablet" status --json | grep -q login.example.com'
echo "#!/bin/sh" > "$root/opener"; echo "echo \"\$@\" > $root/opened" >> "$root/opener"; chmod +x "$root/opener"
n=$(rereads)
sed -i "s|^command = .*|&\nopener = \"$root/opener\"|" "$TABLET_CONFIG_DIR/config.toml"
expect "the opener is taken in" '[[ $(rereads) -gt $n ]]'
run signin
expect "signin opens it" 'grep -q "^https://login.example.com/auth?state=x$" "$root/opened"'
expect "the log never has the sign-in URL" '! grep -q "login.example.com" "$TABLET_STATE_DIR/daemon.log"'
p=$(path)
$fake ctl status "$p" 2 7
expect "finishing the sign-in holds it" '[[ $(phase) == held ]]'
run disconnect

# Nothing a program prints gets a token into the log, or breaks the start.
mode noisy; run connect
expect "noisy output does not break a start" '[[ $(phase) == held ]]'
expect "and leaves no token anywhere" '! grep -rq SECRET "$TABLET_STATE_DIR" && ! "$tablet" status --json | grep -q SECRET'
run disconnect
expect "the server's name is nowhere to be seen" '! "$tablet" status --json | grep -q vpn.example.com && ! "$tablet" history | grep -q vpn.example.com'
mode userpass; run connect
expect "a password is a sign-in without a page" '[[ $(phase) == signin && $("$tablet" status --json | jq -r ".profiles[0].signin_page") == false ]]'
run disconnect
expect "only the user can read the state" '[[ $(stat -c %a "$TABLET_STATE_DIR" "$TABLET_STATE_DIR/daemon.log" "$TABLET_STATE_DIR/history.jsonl" "$TABLET_RUNTIME_DIR" "$TABLET_RUNTIME_DIR/tablet.sock" | xargs) == "700 600 600 700 600" ]]'

# openvpn3 cannot start: the failure says what openvpn3 said.
mode broken; run connect
expect "a start that fails is failed with openvpn3's words" '"$tablet" status | grep -q "New tunnel did not respond"'
run ack
mode connect

# Nor does what openvpn3 says of the server reach anything that is kept.
mode unresolved; run connect
expect "a server that does not resolve is said without its name" '"$tablet" status | grep -q "Cannot resolve <server> <server>"'
run ack
mode auth-url; run connect
expect "a sign-in waits" '[[ $(phase) == signin ]]'
$fake ctl status "$(path)" 2 10 "Cannot resolve vpn.example.com:1194 (198.51.100.7)"
expect "nor is it named when the session says so" '[[ $(phase) == failed ]] && "$tablet" status | grep -q "Cannot resolve <server> <server>"'
expect "and it is kept nowhere" '! grep -rqE "vpn.example.com|198.51.100.7" "$TABLET_STATE_DIR" && ! "$tablet" status --json | grep -qE "vpn.example.com|198.51.100.7" && ! grep -qE "vpn.example.com|198.51.100.7" "$root/bar.out"'
run ack
expect "dismissed" '[[ $(phase) == off ]]'
mode broken
expect "connect --wait exits 75 when it fails" '[[ $(code "$tablet" connect --wait) == 75 ]]'
run ack
mode connect

# A session-start that never ends is stopped.
config "$good" 0 10
mode hang; run connect
within=16
expect "a start that takes too long fails" '"$tablet" status | grep -q "did not finish in time"'
within=8
run ack; mode connect
config "$good"

# openvpn3 that could not start a tunnel is not asked to.
$python -c '
import sys
data = open("/bin/true", "rb").read()
assert b"libc.so.6" in data
open(sys.argv[1], "wb").write(data.replace(b"libc.so.6", b"libq.so.6"))
' "$root/broken-openvpn3"
config "$good" 0 300 "\"$root/broken-openvpn3\""
ask_daemon '{"cmd":"doctor"}' > /dev/null
expect "a library that is gone is found" '[[ $(code "$tablet" doctor) == 1 ]] && "$tablet" status | grep -q "openvpn3 cannot start: libq.so.6"'
expect "and a connect is refused" '[[ $(code "$tablet" connect) == 1 ]] && grep -q "libq.so.6" "$root/code.out" && [[ $($fake list | wc -l) == 0 ]]'
run ack
config "$good"
ask_daemon '{"cmd":"doctor"}' > /dev/null

# Two profiles: what is said about one is not done to the other.
run connect; run connect lab
expect "two profiles are held" '[[ $(phase) == held && $(lab) == held ]]'
run disconnect
expect "disconnect ends the default one" '[[ $(phase) == off ]]'
sleep 1
expect "and leaves the other" '[[ $(lab) == held && $($fake list | wc -l) == 1 ]]'
run connect
expect "both again" '[[ $(phase) == held ]]'
run disconnect --all
expect "--all ends every session" '[[ $(phase) == off && $(lab) == off && $($fake list | wc -l) == 0 ]]'

# Sessions that are nobody's here.
$fake session-start --config "$root/other.ovpn" > /dev/null
expect "a session no profile claims is listed apart" '[[ $("$tablet" status --json | jq ".others | length") == 1 ]]'
expect "without its server" '! "$tablet" status --json | grep -qE "vpn.example.com|198.51.100.7"'
$fake ctl remove "$($fake list)"
$fake session-start --config "$root/work.ovpn" > /dev/null
expect "one started by hand is the profile's" '[[ $(phase) == held ]]'
$fake ctl owner "$($fake list)" 4242
expect "but not another user's" '[[ $("$tablet" status --json | jq ".others | length") == 1 && $("$tablet" status --json | jq ".profiles[0].session") == null ]]'
$fake ctl remove "$($fake list)"
run ack
expect "nothing is left" '[[ $(phase) == off && $($fake list | wc -l) == 0 ]]'

# openvpn3 will not end a session: it goes on, and so does the lamp.
run connect
expect "connected once more" '[[ $(lamp) == held ]]'
p=$(path)
$fake ctl refuse "$p"
expect "a reconnect that is refused says so" '[[ $(code "$tablet" reconnect) == 1 ]] && grep -q "not now" "$root/code.out"'
expect "and the tunnel still shows" '[[ $(phase) == held && $(path) == "$p" ]]'
$fake ctl allow "$p"

# The session manager hangs while a daemon starts: it looks again.
kill -STOP $servepid
"$tablet" restart > /dev/null
expect "until it can, it does not say off" '[[ $(lamp) == offline ]]'
expect "and connects nothing" '[[ $(code "$tablet" connect) == 1 ]] && grep -q "no telling" "$root/code.out"'
sleep 6
kill -CONT $servepid
within=15
expect "a daemon that could not look at first looks again" '[[ $(phase) == held ]]'
within=8

# Its socket is removed: it notices, and the bar starts one that has one.
rm "$TABLET_RUNTIME_DIR/tablet.sock"
within=20
expect "a daemon nobody can reach gives way" '[[ -S $TABLET_RUNTIME_DIR/tablet.sock && $(phase) == held ]]'

# An upgrade replaces the binary: daemon and bar run the new one.
old=$(daemon_pid)
cp "$TABLET_BIN" "$root/bin/new"; mv "$root/bin/new" "$tablet"
expect "an upgrade replaces the daemon" '[[ $(daemon_pid) != "$old" && $(phase) == held ]]'
expect "and the bar" '[[ $(readlink /proc/$barpid/exe) == "$tablet" && $(lamp) == held ]]'
within=8
run disconnect
expect "and off" '[[ $(phase) == off ]]'

# A broken config says nothing about a host.
cp "$TABLET_CONFIG_DIR/config.toml" "$root/good.toml"
echo 'zone = "typo"' >> "$TABLET_CONFIG_DIR/config.toml"
expect "why says nothing with a broken config" '[[ $(code "$tablet" why wiki.corp.example.com) == 1 ]] && grep -q "config is broken" "$root/code.out"'
cp "$root/good.toml" "$TABLET_CONFIG_DIR/config.toml"
expect "fixed" '[[ $("$tablet" status --json | jq -r .config_error) == null ]]'

# An agent asks; nobody answers.
set +e; "$tablet" need work --reason "e2e" --timeout 1 -- true 2> "$root/need.err"; code=$?; set -e
[[ $code == 75 ]] || fail "an unanswered need should exit 75, not $code ($(cat "$root/need.err"))"
passed=$((passed + 1)); echo "ok   an unanswered need exits 75 without running the command"

# An agent asks and Connect in the drawer says yes.
"$tablet" need work --reason "e2e" --timeout 20 -- touch "$root/ran" 2> "$root/need.err" &
needpid=$!
expect "the request lights the lamp" '[[ $(lamp) == asking ]]'
expect "the request is in the snapshot" '[[ $("$tablet" status --json | jq -r ".asks[0].reason") == e2e ]]'
ask_daemon "{\"cmd\":\"answer\",\"id\":$("$tablet" status --json | jq ".asks[0].id"),\"connect\":true}" > /dev/null
wait $needpid || fail "need exited $? after the request was accepted ($(cat "$root/need.err"))"
expect "the command ran once the profile was held" '[[ -e $root/ran && $(phase) == held ]]'
expect "need with the profile held runs at once" '"$tablet" need work -- true'
run disconnect

# An agent that stops waiting takes its request with it.
"$tablet" need work --timeout 300 -- true 2> /dev/null &
needpid=$!
expect "a request waits" '[[ $(lamp) == asking ]]'
id=$("$tablet" status --json | jq ".asks[0].id")
kill -9 $needpid; wait $needpid 2> /dev/null || true
expect "and goes when its agent does" '[[ $(lamp) == off && $("$tablet" status --json | jq ".asks | length") == 0 ]]'
ask_daemon "{\"cmd\":\"answer\",\"id\":$id,\"connect\":true}" | grep -q "no longer waiting" || fail "an old request was answered"
ask_daemon "{\"cmd\":\"answer\",\"id\":$((id + 1)),\"connect\":false}" | grep -q "no longer waiting" || fail "a request was declined before it was made"
expect "answering it connects nothing" '[[ $(phase) == off ]]'

# Accepted, and the sign-in page waits: the lamp says so, and cancelling tells
# the agent.
mode auth-url
set +e; "$tablet" need work --timeout 30 -- touch "$root/ran2" 2> "$root/need.err" & needpid=$!; set -e
expect "a request waits again" '[[ $(lamp) == asking ]]'
ask_daemon "{\"cmd\":\"answer\",\"id\":$("$tablet" status --json | jq ".asks[0].id"),\"connect\":true}" > /dev/null
expect "an accepted request gives way to the sign-in" '[[ $(lamp) == signin ]]'
run disconnect
set +e; wait $needpid; code=$?; set -e
[[ $code == 75 && ! -e $root/ran2 ]] || fail "need after a cancel exited $code"
passed=$((passed + 1)); echo "ok   cancelling it tells the agent"
mode connect
set +e; "$tablet" need wrok -- true 2> "$root/need.err"; code=$?; set -e
[[ $code == 1 ]] && grep -q "there is work" "$root/need.err" || fail "need of a profile there is not exited $code: $(cat "$root/need.err")"
passed=$((passed + 1)); echo "ok   need of a profile that does not exist is not the VPN's fault"

# Every module state came with a tooltip.
expect "the bar line has a tooltip" 'tail -1 "$root/bar.out" | jq -e ".tooltip | length > 10"'

# The bar's own lock: a second daemon leaves the first one be.
set +e; timeout 10 "$tablet" daemon 2> /dev/null; code=$?; set -e
[[ $code == 75 ]] || fail "a second daemon exited $code"
passed=$((passed + 1)); echo "ok   a second daemon gives way"

# connect --wait says how it went.
run connect --wait
expect "connect --wait returns with a tunnel that works" 'grep -q "work is connected" "$root/run.out" && [[ $("$tablet" status --json | jq ".profiles[0].usable") == true ]]'

# openvpn3's session manager goes away: dropped, and nobody brings it back.
kill $servepid; wait $servepid 2> /dev/null || true
expect "a session manager that goes away is a drop" '[[ $(phase) == dropped ]]'
"$tablet" check > /dev/null || true
"$tablet" why wiki.corp.example.com > /dev/null || true
"$tablet" doctor > /dev/null || true
gdbus emit --session --object-path /net/openvpn/v3/sessions/fake1 --signal net.openvpn.v3.sessions.AttentionRequired \
  "uint32 1" "uint32 1" "''"
sleep 6
expect "nothing starts openvpn3 just to ask it" '[[ ! -e $XDG_DATA_HOME/activated ]]'

# A daemon that hangs is said to, soon, and can be ended.
kill -STOP "$(daemon_pid)"
within=30
expect "the bar does not repeat what a daemon that hangs said last" '[[ $(lamp) == offline ]]'
within=8
kill $barpid; wait $barpid 2> /dev/null || true
set +e; timeout 12 "$tablet" signin 2> "$root/hang.err"; code=$?; set -e
[[ $code == 1 ]] && grep -q "does not answer" "$root/hang.err" || fail "a hung daemon: exit $code, $(cat "$root/hang.err")"
"$tablet" restart --force > /dev/null
expect "restart --force ends a daemon that hangs" '[[ $(phase) == dropped ]]'

# But never a process that only holds the lock.
ask_daemon '{"cmd":"quit"}' > /dev/null
expect "the daemon is gone" 'flock -n "$TABLET_RUNTIME_DIR/daemon.lock" true'
rm -f "$TABLET_RUNTIME_DIR/tablet.sock"
( flock 9; printf %s "$BASHPID" > "$TABLET_RUNTIME_DIR/daemon.lock"; touch "$root/holds"; exec sleep 60 ) 9<> "$TABLET_RUNTIME_DIR/daemon.lock" &
holder=$!
pids+=($holder)
expect "something else holds the lock" '[[ -e $root/holds ]]'
expect "restart --force refuses to end it" '[[ $(code "$tablet" restart --force) == 1 ]] && grep -q "not a tablet daemon" "$root/code.out" && kill -0 $holder'
expect "and doctor says nobody can reach it" '[[ $(code "$tablet" doctor) == 1 ]] && grep -q "socket is gone" "$root/code.out"'

echo "e2e: $passed checks passed"
