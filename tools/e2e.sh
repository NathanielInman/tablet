#!/usr/bin/env bash
# End-to-end check of the real daemon, bar module and CLI against a fake
# openvpn3 (tools/fake-openvpn3.py) on a private bus. Needs dbus-run-session,
# jq and python-gobject. Never touches a real VPN.
#
#   tools/e2e.sh [path/to/tablet]      (default: target/debug/tablet)
#
# Every check polls for up to 8 seconds instead of sleeping a fixed time.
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
tablet=$TABLET_BIN
python=${PYTHON:-python3}
fake="$python $here/fake-openvpn3.py"
# The fake openvpn3 is the "system" bus as far as the daemon knows.
export DBUS_SYSTEM_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS
# Socket paths must stay short (sun_path), so not a deep workspace path.
root=$(mktemp -d /tmp/tb-e2e.XXXXXX)
export TABLET_RUNTIME_DIR=$root/run TABLET_STATE_DIR=$root/state TABLET_CONFIG_DIR=$root/config
mkdir -p "$TABLET_CONFIG_DIR"
# What the next `session-start` does (the daemon runs it, so not an
# environment variable of the command that asks).
export FAKE_OPENVPN3_MODE_FILE=$root/mode
mode() { echo "$1" > "$root/mode"; }
touch "$root/work.ovpn"

# A listener the probe can reach, and a config that points at it.
$python -c '
import socket, sys
s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen(16)
open(sys.argv[1], "w").write(str(s.getsockname()[1]))
while True:
    c, _ = s.accept(); c.close()
' "$root/port" &
pids=($!)
for _ in $(seq 50); do [[ -s $root/port ]] && break; sleep 0.1; done
port=$(cat "$root/port")

config() {
  cat > "$TABLET_CONFIG_DIR/config.toml" <<EOF
[checks]
every = 0
grace = 4

[openvpn3]
command = "$fake"

[doctor]
binaries = []

[[profile]]
name = "work"
ovpn = "$root/work.ovpn"
zones = ["corp.example.com"]
probes = ["$1"]
EOF
}
config "127.0.0.1:$port"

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
expect() {
  for _ in $(seq 80); do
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

run connect
expect "connect starts a session and the lamp goes frost" '[[ $(lamp) == held ]]'
expect "status says held" '[[ $(phase) == held ]]'
expect "the device is known" '[[ $("$tablet" status --json | jq -r ".profiles[0].session.device") == tun9 ]]'
expect "history says connected" 'grep -q "\"what\":\"connected\"" "$TABLET_STATE_DIR/history.jsonl"'
"$tablet" check > "$root/check.out" || fail "check of a working tunnel exited $?"
expect "check reports the probe" 'grep -q "ok    127.0.0.1:$port" "$root/check.out"'
expect "why names the profile and exits 0" '"$tablet" why https://wiki.corp.example.com/x | grep -q "needs work"'

# The probe stops answering: one failed check is not enough, two are.
config "name.invalid:443"
sleep 0.5
set +e; "$tablet" check > "$root/check.out"; code=$?; set -e
[[ $code == 75 ]] || fail "a failing check should exit 75, not $code"
passed=$((passed + 1)); echo "ok   a failing check exits 75"
"$tablet" check > /dev/null || true
expect "two failed checks make it stale" '[[ $(phase) == stale && $(lamp) == stale ]]'
set +e; "$tablet" why wiki.corp.example.com > "$root/why.out"; code=$?; set -e
[[ $code == 75 ]] || fail "why on a stale profile should exit 75, not $code"
grep -q "This is the VPN, not the service" "$root/why.out" || fail "why does not blame the VPN: $(cat "$root/why.out")"
passed=$((passed + 1)); echo "ok   why says it is the VPN and exits 75"
config "127.0.0.1:$port"
sleep 0.5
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
sed -i "s|^command = .*|&\nopener = \"$root/opener\"|" "$TABLET_CONFIG_DIR/config.toml"
sleep 1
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
kill -STOP "$(cat "$TABLET_RUNTIME_DIR/daemon.lock")"
kill $barpid; wait $barpid 2> /dev/null || true
set +e; timeout 12 "$tablet" signin 2> "$root/hang.err"; code=$?; set -e
[[ $code == 1 ]] && grep -q "does not answer" "$root/hang.err" || fail "a hung daemon: exit $code, $(cat "$root/hang.err")"
"$tablet" restart --force > /dev/null
expect "restart --force ends a daemon that hangs" '[[ $(phase) == dropped ]]'

echo "e2e: $passed checks passed"
