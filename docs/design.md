# Tablet design

Tablet is a VPN lamp for a Wayland bar, around openvpn3-linux. The bar shows
one lamp for every profile; clicking it opens a drawer with each
profile's state, its checks, openvpn3's health and what happened. This
document is the reference for how it works and why. The README is the tour;
this is the spec.

## Goals

1. **A lamp that tells the truth.** Frost only while a tunnel is connected
   and a probe has answered through it. Anything else says what it is.
2. **Catch the tunnel that looks fine.** openvpn3 can report connected for a
   session the server stopped answering. Probes and openvpn3's own counters
   catch it: that is **stale**.
3. **Catch openvpn3 itself breaking.** A library update can leave a
   source-built openvpn3 unable to start a tunnel. Tablet says so before the
   click that would fail.
4. **Agents ask, people decide.** An agent can find out whether a host needs
   the VPN and ask for it; only a person connects.
5. **Cheap.** Signals when openvpn3 sends them, one property read every few
   seconds while a session exists, nothing while none does.

## Non-goals

- **Not a VPN client.** Tablet never speaks the protocol. openvpn3 starts,
  authenticates and runs every tunnel; Tablet starts and ends sessions and
  reads them.
- **Not a privacy VPN switcher.** One lamp for the tunnels you need for work.
- **No credentials.** Web sign-in happens in the browser openvpn3 opens;
  Tablet only opens the same page again on request. A username and password,
  a one-time code or a smart card is openvpn3's to ask for, in a terminal:
  Tablet says so, copies `openvpn3 session-auth`, or runs it in
  `doctor.terminal`. `session-start` runs with its input closed, so a profile
  that must be given a password as it starts is started by hand.

## Architecture

```mermaid
flowchart LR
  O["openvpn3 session manager<br/>(system bus)"] -- "SessionManagerEvent, StatusChange,<br/>PropertiesChanged, GetAll every 5 s" --> D["tablet daemon"]
  R["systemd-resolved"] <-- "link DNS: read, and set with apply_dns" --> D
  D -- "session-start --config" --> C3["openvpn3 CLI"]
  D -- "probes: TCP connect" --> P["hosts through the tunnel"]
  D <-- "local socket, JSON lines" --> B["tablet-board (GTK4 layer-shell)"]
  D -- socket --> W["tablet bar<br/>waybar custom module"]
  D <-- socket --> C["tablet CLI, agents"]
  C -. "anchor from" .-> H["Hyprland, sway or niri IPC"]
```

| Crate | Role |
|---|---|
| [`bar-anchor`](https://github.com/NathanielInman/bar-anchor) | Anchoring and panel placement, shared by the waybar apps and pinned by tag in the root `Cargo.toml`. |
| `tablet-core` | The model, openvpn3's statuses and sessions (`openvpn.rs`), the checks (`checks.rs`), the doctor (`doctor.rs`), routing names to profiles (`route.rs`), the daemon's state (`state.rs`: events in, effects out), the bar line, config, the socket protocol and the waybar reader. No D-Bus, no UI. |
| `tablet` | The `tablet` binary: daemon, CLI and waybar module. Owns the threads and the sockets, runs the probes and the doctor, and carries out the model's effects. The VPN client sits behind a driver (`driver/`): openvpn3 over zbus on Linux, which also runs `session-start` and reads systemd-resolved; no driver yet on Windows and macOS. |
| `tablet-board` | The Linux drawer: GTK4 on `gtk4-layer-shell`, overlay layer, namespace `tablet`; takes the keyboard when it opens (`bar_anchor::outside`). |

## Paths

| What | Where | Override |
|---|---|---|
| Config | `~/.config/tablet/config.toml` | `TABLET_CONFIG_DIR` |
| User stylesheet | `~/.config/tablet/style.css` | `TABLET_CONFIG_DIR` |
| Every drawer's stylesheet | `~/.config/bar-anchor/style.css` | `XDG_CONFIG_HOME` |
| History | `$XDG_STATE_HOME/tablet/history.jsonl` (0600, trimmed to 500 lines at start) | `TABLET_STATE_DIR` |
| Red profiles | `$XDG_STATE_HOME/tablet/red.json` | `TABLET_STATE_DIR` |
| Logs | `$XDG_STATE_HOME/tablet/daemon.log`, `board.log` (over 1 MB, moved to `.1` when next opened) | `TABLET_STATE_DIR` |
| Socket | `$XDG_RUNTIME_DIR/tablet/tablet.sock` | `TABLET_RUNTIME_DIR` |
| Daemon lock | `$XDG_RUNTIME_DIR/tablet/daemon.lock` | `TABLET_RUNTIME_DIR` |

On Windows the config lives in `%APPDATA%\tablet`, state in
`%LOCALAPPDATA%\tablet\state`, and the runtime directory is
`%LOCALAPPDATA%\tablet\run`. macOS keeps the XDG layout above, with the
runtime directory under `$TMPDIR` when `XDG_RUNTIME_DIR` is unset.

The runtime directory is mode 0700 and the socket 0600, the state directory
0700 and its files 0600. Daemon and clients refuse a runtime directory that
is not this user's own (without `XDG_RUNTIME_DIR` it is in `/tmp`, where
somebody else may have made it). The lock file holds the daemon's process
id. A daemon whose socket was removed (a cleaned `/tmp`) notices within 5
seconds and gives way to one that can be reached; `restart --force` ends one
that cannot, after making sure the process in the lock file is a tablet.
Windows has no Unix
socket in std: the daemon listens on a random localhost TCP port and writes
`<port> <token>` to `tablet.port` in the runtime directory; a client's first
line is `AUTH <token>` within 5 seconds, and a connection without it is
closed. The file is removed when the daemon leaves, and a client believes it
only while a daemon holds the lock: the port may be somebody else's by then.
The daemon holds an exclusive lock (`flock` on Unix) on the lock file for its lifetime; a second `tablet daemon` exits
with status 75, which `packaging/systemd/tablet.service` treats as success
and does not restart.

## Drivers

The daemon talks to the VPN client through a driver: it lists and reads
sessions, signals when they change (sessions came or went, one changed, a
new status, the client's channel is gone), starts a profile's session with
a command whose output it scans, disconnects a session, reads and sets the
tunnel's DNS, and examines the client's health for the doctor. Linux has one
driver, openvpn3 (below). Windows and macOS have none yet: the daemon, bar
line, CLI, probes and history run, `alive` is false, there are no sessions,
connecting fails with "Tablet has no VPN driver on <platform> yet", and the
doctor reports the same. Which client each platform drives is an open
decision (OpenVPN Connect has no headless control; the community openvpn
2.x management interface, directly or under Tunnelblick, is the likely
choice).

The config watcher uses the system's file watcher on every platform
(inotify, FSEvents, ReadDirectoryChangesW). On Linux a write counts when
the writer closes the file; elsewhere on any modification. A resume from
suspend is noticed where a clock that runs during sleep pulls away from one
that does not: `CLOCK_BOOTTIME` and `CLOCK_MONOTONIC` on Linux,
`CLOCK_MONOTONIC` and `CLOCK_UPTIME_RAW` on macOS, `GetTickCount64` and
`QueryUnbiasedInterruptTime` on Windows.

## openvpn3

openvpn3-linux's session manager owns `net.openvpn.v3.sessions` on the
system bus (`DBUS_SYSTEM_BUS_ADDRESS` moves it, which the end-to-end test
uses). Every session is an object under `/net/openvpn/v3/sessions/`.

Read:

- `FetchAvailableSessions` on the manager lists the sessions this user may
  see; `GetAll` on each reads `config_name` (the `.ovpn` path given to
  `session-start --config`, or an imported config's name), `session_name`
  (the server), `device_name`, `session_created`, `status` (`(uus)`:
  major, minor, message), `connected_to`, `statistics` (`a{sx}`) and
  `backend_pid`.
- Signals: `SessionManagerEvent` (created, destroyed) on the manager,
  `StatusChange` and `AttentionRequired` on a session, `PropertiesChanged`,
  and `NameOwnerChanged` for the manager's name. Only signals sent by the
  connection that owns the manager's name count: the system bus lets any
  local user send any signal, to everyone or to one connection. Signals have
  a connection of their own, so a burst of them never holds up a call (who
  owns the name is asked on the other one). A signal
  about a session makes the daemon read that session whole on its reader
  thread, which turns a burst of signals into one read.
- openvpn3 does not promise to send every listener every status change, so
  while any session exists (or a start is running) the daemon reads every
  session every 5 seconds. With no session nothing is read, once a scan has
  said that there is none: one that failed, the first one included, is tried
  again. Each watcher asks for a scan as soon as it listens, for what changed
  before.
- The daemon never starts the manager to ask it something: it calls it by
  its owner's unique name, which the bus never activates. The manager
  starts with the first `session-start`.

Reads run on threads of their own and come back in any order, so each is
numbered when it begins. A session is gone only when a scan that began after
everything known of it no longer lists it; a read that began before that is
ignored when it comes back late, and an older scan never undoes a newer one.
A session that is listed but cannot be read (its backend hangs) keeps what
was last known of it, and a scan that fails altogether changes nothing but
the clocks, which go on.

Act:

- **Connect**: `<openvpn3.command> session-start --config <ovpn>`, stdin
  closed, its output read line by line into the daemon log until it exits
  (every word with a URL in it replaced by `<sign-in page>`, whatever the
  scheme), stopped after
  `openvpn3.start_timeout` seconds. openvpn3 opens the web sign-in page
  itself. The CLI exits once the session runs in the background; a
  non-zero exit with no session to show for it fails the profile with the
  CLI's last line ("New tunnel did not respond").
  One start per profile runs at a time, and each has a number: what a
  cancelled or replaced start still says is ignored.
- **Disconnect**: the session's `Disconnect` method. While a start runs it
  is stopped too (SIGINT, then SIGKILL after 1.5 seconds), and a session
  that still turns up within 3 seconds of the cancel is ended. A new start
  waits for that, and what turns up meanwhile is ended and never taken for
  the new one's. A disconnect openvpn3 refuses, or that has not happened
  after 15 seconds, is forgotten, so a later drop is still a drop.
- **Reconnect**: what could stop the new session (openvpn3 broken, the
  `.ovpn` missing) is looked at first, and nothing is ended when it would.
  Then `Disconnect` on every session the profile has, up to 3 seconds for
  them to go, and a new `session-start`. The sessions that existed when the
  connect began are remembered, and none of them can be taken for the new
  one. When openvpn3 will not end the old one, nothing is started beside it,
  and it counts again: it is up, whatever was tried. So does one that has
  not gone 15 seconds after a connect that failed.
- **Dismiss** (`ack`) is for `failed` and `dropped` only; it ends a dead
  session that lingers, and never one that is connected.

Status codes are openvpn3's `StatusMinor`:

| Minor | Kind |
|---|---|
| `CONN_CONNECTED` | connected |
| `SESS_AUTH_URL`, `SESS_AUTH_USERPASS`, `SESS_AUTH_CHALLENGE`, `CFG_REQUIRE_USER`, `PKCS11_*` | sign-in |
| `CONN_RECONNECTING`, `CONN_RESUMING` | reconnecting |
| `CONN_PAUSING`, `CONN_PAUSED` | paused |
| `CONN_FAILED`, `CONN_AUTH_FAILED`, `CFG_ERROR`, `CFG_INLINE_MISSING`, `PROC_KILLED`, any major `CFG_ERROR` | failed |
| `CONN_DISCONNECTING`, `CONN_DISCONNECTED`, `CONN_DONE`, `SESS_REMOVED`, `PROC_STOPPED` | ended |
| anything else (`UNSET`, `CONN_INIT`, `CONN_CONNECTING`, `SESS_NEW`, ...) | starting |

A session that is not connected and whose `AUTH_FAILED` counter is above
what it was when it last connected (zero, if never) is failed whatever its status says: a refused sign-in can leave a
session at `CONN_CONNECTING` indefinitely.

## Profiles and phases

A profile owns a session when the session's `config_name` is the profile's
`ovpn` (as written, with `~` expanded, or the same file through another
path) or the profile's name, and the session's owner is this user. That is
worked out where the session is read, never under the lock: it may ask a
file system that hangs. A connected owned session counts, else the
newest. Sessions no
profile owns are listed apart and light the lamp `unchecked` at most.

Each refresh derives every profile's **phase** from its session and the
daemon's memory, in this order:

| Phase | When |
|---|---|
| `off` | You disconnected or dismissed it and its session is ending or gone, or there never was one |
| `starting` | A connect is running with no session yet, or the session is starting |
| `signin` | The session waits on a web sign-in or other input |
| `held` | Connected, and not stale |
| `stale` | Connected, but no probe answered through the tunnel in the last two checks in a row, or the server has sent nothing for `checks.silence` seconds since `BYTES_OUT` first grew (either way only while this machine had a network) |
| `reconnecting` | Was connected and is reconnecting, or paused |
| `failed` | The session failed or ended before it ever connected, starting and reconnecting together took longer than `checks.grace`, or the connect failed before it had a session. Stays until you act or it connects |
| `dropped` | A session that had been up ended or vanished without being asked to. Stays until you act or it is up again |

**Silence** compares openvpn3's `BYTES_IN` and `BYTES_OUT` across reads of
the session that counts: it is the time since the first byte out that
nothing has come back since. An idle tunnel to a server without keepalives
is not dead, however long it has been idle. Counters that go backwards start
over.

**Health** says how a held tunnel is by its last check since it connected:
`unchecked` (none yet, or nothing to prove anything with: no probes, no
interface named, or a DNS nobody could look at and no answer by name),
`good`, `offline` (a probe failed while this machine had no default route
besides its tunnels'), `failing` (something that would have gone through the
tunnel failed, and nothing answered through it; once), `partial` (some
failed, some answered through it), `bypassed` (what answered did not come
through the tunnel's interface, or there is no such interface) or `dns` (the
link is missing something; also when that is why no probe's name could be
looked up). A probe that answers around the tunnel says nothing for it, and
one that fails around it nothing against it. A tunnel is **usable**, which
is what `need` waits for, when it is held and its check says it works: not
`failing` or `offline`, with an interface, with an answer when its DNS is
missing something, and checked at all when it has probes. Reconnecting and a
resume from suspend put a tunnel back to `unchecked`, and so does a change
of its probes.

**Red stays red** until you reconnect or dismiss it, or the tunnel is up
again by itself. A session that fails and is then removed keeps its first
reason. The red profiles are kept in `red.json`, so a restart or an upgrade
of the daemon does not forget them, and neither does a config without them (a
typo at start, a file that is away for a moment): they are red again when it
has them again. A session that was there when it went red is still the one it
is red about for the next daemon.

The model runs on a clock that stands still while the machine sleeps, so a
suspend in the middle of a reconnect is not hours of reconnecting. Times it
reports are Unix seconds. An `AUTH_FAILED` counter from before the session
last connected does not count.

What was found at start (a session already up when the daemon started)
goes in without a history entry; its connected time is the session's
`session_created`.

## Checks

A check of a profile that is held or stale, on a helper thread (one that is
not up is never checked: its names would be looked up, and its hosts called,
outside of it). One check of a profile runs at a time; whoever asks for
another meanwhile shares its answer, so one bad moment counts once.

1. When the session has a device: the link's `DNS`, `Domains` and
   `DefaultRoute` from systemd-resolved (`GetLink`, then `GetAll` on
   `org.freedesktop.resolve1.Link`), and the domains of the other links (the
   manager's `Domains`). Missing are the profile's `dns` servers that are not
   on the link, its `zones` that no routing or search domain there covers
   (the zone, a domain it is under, or `~.`; the zone `~.` takes `~.`), those
   another link has a longer domain for, and any resolver at all when there
   are zones and none. When the link cannot be looked at (no
   systemd-resolved, no such interface), or programs do not ask
   systemd-resolved (its `ResolvConfMode` is neither `stub` nor `static`,
   `/etc/resolv.conf` does not name its stub and `nsswitch.conf` has no
   `resolve`), the check says so.
2. With `apply_dns` and something missing: `SetLinkDNS` and `SetLinkDomains`
   on the resolve1 manager with what is there plus what is missing (zones
   routing-only), then read again. What openvpn3 set stays, and the default
   route is never touched: a link whose domains are all routing-only is not
   one anyway. systemd-resolved asks polkit;
   `packaging/polkit/50-tablet.rules` allows active local `wheel` users. A
   refused change is reported, and not tried again until the link, the
   profile or the daemon changes.
3. Then, with that DNS, every probe at once: the host is resolved through the system resolver
   on a thread abandoned after `checks.timeout` seconds, then a TCP connect
   to up to three of its addresses, sharing what is left. A connect or a
   refusal is ok (something answered); a timeout, an unreachable network or
   no address is a failure. The interface it goes out of is the one that has
   the source address the system picks for it; when that is not the
   tunnel's, the probe answers without proving anything.

Checks run 4 seconds after a profile becomes held (not after it recovers
from stale), every `checks.every` seconds while it is up, 15 seconds after
any check that says it does not work, 4 seconds after a resume from suspend
(the boot clock jumped further than the monotonic clock), when the config
changes, and on `check`. A check of a session that is gone by the time it
finishes, or of a connection before the one there is now, is thrown away.

## Doctor

`doctor::examine` lists the files in `doctor.binaries` (directories by
their regular files), reads each one's ELF dynamic section for `DT_NEEDED`
and `DT_RUNPATH`/`DT_RPATH` (`$ORIGIN` expanded) and looks for every needed
library in those paths, the directories in `/etc/ld.so.conf` and its
includes (a relative one is next to the file that has it), and the usual
defaults, and then for what those libraries need. Only a library for the same
machine counts. Any library found nowhere makes openvpn3 **broken**; one this
user may not read counts as there.

It also looks through `/proc` for `openvpn3-service-*` processes of a system
account whose binary (`argv[0]`) came to be where it is more than a second
after they started (the later of its modification and its change time,
against the start time from `/proc/<pid>/stat` and the boot time); those are
**outdated**. A process can call itself anything, so only names of letters,
digits and dashes are believed.
They do not break anything new, so they only show in the drawer and
`tablet doctor`.

The daemon runs the doctor at start, whenever `/etc/ld.so.cache` changes
(checked once a minute; package managers run `ldconfig` after installing
libraries), before a connect while openvpn3 is broken, after a repair and
on `doctor`. A connect while it is still broken fails at once with the
summary. `repair` runs `doctor.repair` with `sh -c`, or as the last
argument of `doctor.terminal`, then runs the doctor again when it exits.

## The bar

`tablet bar` subscribes to the daemon and prints a waybar JSON line
whenever it changes. If the daemon is not running it starts one (detached,
in its own session), at most every 10 seconds, and meanwhile prints the off
glyph with class `offline`. When nothing came for 15 seconds it asks the
daemon whether it is there (`ping`), and prints the same when there is no
answer in 5: a daemon that hangs knows nothing of the tunnel.

The lamp, most urgent first:

| Lamp | When | Text |
|---|---|---|
| `asking` | An agent's request waits | `icon_off asked` |
| `signin` | A profile waits on a sign-in | `icon_off sign in` |
| `failed` | A profile failed | `icon_off failed` |
| `dropped` | A profile dropped | `icon_off dropped` |
| `broken` | openvpn3 is broken and nothing is held | `icon_broken rebuild` |
| `stale` | A profile is stale | `icon_off stale` |
| `connecting` | A profile is starting or reconnecting | `icon_off …` |
| `degraded` | A held profile's checks find fault with it | `icon_on` and `probes`, `route`, `dns` or `offline` |
| `offline` | Nobody could read openvpn3's sessions yet (connecting is refused meanwhile) | `icon_off` |
| `degraded` | The config cannot be used | `config` |
| `held` | A held profile's health is good | `icon_on` |
| `unchecked` | A profile is held with nothing to prove it works (yet), or a session without a profile is connected | `icon_on` |
| `off` | Otherwise | `icon_off` |

With `bar.words = false` only the glyph shows. The class is the lamp, then
`pulse` for `asking`, `signin` and `connecting`; `alt` is the lamp. The
tooltip has a line per request and per profile (with its connected time,
device and checks, or its reason), the doctor's summary when openvpn3 is
broken, and the clicks. Text and tooltip are escaped for Pango markup.

## Clicks

A click opens the drawer (`toggle`) and does nothing else, as with every
other app in the bar: what a click should do about a VPN depends on its
state, and a lamp over several profiles can only guess which one is meant.
A right click opens it on Checks (`toggle --tab checks`) and a middle click
checks every connected profile (`check`). `tablet flip`, which acted on the
click until 0.1, opens the drawer too, so an old bar config is harmless.

The drawer has one primary action (`view::primary`): accept the first
waiting request, else what fits the profile the lamp is about
(`view::subject`: the one in the most trouble, a held one its checks find
fault with included, else a held one, else the default). That is Connect when `off`, Reconnect when `stale`, `failed` or
`dropped`, and Open sign-in while a page waits. It never ends a tunnel that
works or cancels what you started.

Nothing a press was not meant for happens. A key that is held down acts once.
A button, or what Enter does, counts only once it has been there for 0.4
seconds, so the second of two quick clicks does nothing to what the first one
brought. Held and stale have the same buttons in the same places, and
Reconnect on a held one takes a second press (within 4 seconds, and not the
second click of two), like `r`.

## Agents

`tablet why <target>` takes a host, `host:port`, an scp-style
`user@host:path` or a URL. `route::why`: the longest zone the host is under
names the profile, leaving out a profile whose `outside` entry (a host, or
`*.suffix`) covers it; of several with the same zone, one that is held. A
held one is checked on the spot. The verdict says the VPN is why when the
profile is not held or not usable or its DNS is missing something (exit 75),
this machine when it has no default route (75), and the service when the
tunnel works, or when the host's own probe is the one that failed (0). It
says so when there is no probe to confirm anything (0) and when no profile
claims the host (0). With a broken config it says nothing about the host
(1).

`tablet need [profile] [--reason r] [--timeout s] -- cmd...` execs the
command at once when the profile is usable. One that is connected and not
checked yet is waited for without asking. Otherwise it sends `ask` and
waits: the daemon adds the request (with the requester, the nearest
ancestor process that is not a shell, the command and its directory),
lights the lamp `asking` and replies when it settles: once the profile is
usable, or with an error when you say Not now, the connect you accepted fails,
goes stale, is cancelled or ends, or `timeout` seconds pass (300; at most
3600). A request whose agent hangs up is dropped within a second. Once you
said Connect the request is no longer waiting on you: the lamp and the
drawer's primary action go on to the connect (a sign-in page, say), and the
drawer says who is waiting for it. At most 16 requests wait at once, and an
answer to one that is not waiting is an error. On an error `need` prints why
and exits 75 without running the command. A request never connects
anything by itself.

## Upgrades

As in Tannoy: a process whose binary was replaced sees ` (deleted)` on
`/proc/self/exe`. The daemon checks before every refresh and retires, unless
a connect (and what it ends first) is under way (sends the drawer `quit`,
exits), `ping` replies `stale: true` so commands
replace it first, the bar re-executes itself, and the drawer exits on
`quit`. `tablet restart` does it by hand.

## Anchoring and the drawer

As in Tannoy: `tablet toggle` asks the compositor for the cursor, its
monitor and the bar's edge while the cursor is still on the icon, and the
drawer springs open from there (`bar_anchor::place`). The panel is
`drawer.width` logical pixels wide; long text wraps, scrolls or ellipsizes
and never widens it. A request's command and reason scroll when they are
long, and its requester is cut to 60 characters (the rest of it to 4000), so
its buttons are always in reach.

What it shows and offers is decided in `view.rs`, without any drawing: the
profile the lamp is about (under the name), the cards in order of trouble
(with several profiles the ones that are off are a line each), each card's
headline (what it is and for how long) and buttons, and what the keys do.
One button in the whole panel is the primary one, and it is what Enter does.
A button whose action is under way is off and says so. After a rebuild the
focus goes back to the same button, or nowhere; Enter then does nothing until
you move again.

When the daemon's stream ends, or no snapshot comes for 20 seconds, the chip
says `offline`, a notice says when this is from, the clocks stop and the
buttons are off until it is back. The drawer follows the daemon with
bar-anchor's `link`: it reconnects every 0.8 seconds, skips a line it cannot
read (a newer daemon's event) instead of dropping the stream, and tells a
daemon that came back that it is open (`board_visible`).

The drawer redraws its clocks (durations, "checked 40s ago") every second
while open and rebuilds a tab only when what it shows changed, so hover and
focus survive. While open it reads `/sys/class/net/<device>/statistics`
once a second for the traffic graph (the last 60 seconds, in filled and out
as a line). It opens on the tab it was asked for, else on Doctor when the lamp is
`broken`, else on Now.

A click anywhere outside the panel, on any monitor, closes the drawer and
still lands where it was aimed (`bar_anchor::outside`). The surface takes the
pointer on the panel only; while the drawer is open Hyprland binds the mouse
buttons to a non-consuming event, which reports presses elsewhere, and closing
gives up the keyboard and the pointer before the close animation. A press on
the bar icon closes the drawer, and the toggle the bar then sends for that
press is dropped, unless it names another tab. A toggle for the tab that is
open (or naming none) closes the drawer; one for another tab switches to it,
and so does `show --tab`. Without Hyprland's Lua config (0.55), or with a touch
screen, the surface takes the pointer everywhere: a click on its own monitor
closes it and is spent. Before it quits, the drawer takes its binds out of
Hyprland, on a `quit` from the daemon and on SIGTERM or SIGINT alike. Two drawers never run at once: one that finds another listening
(a daemon that crashed was started over before its drawer came back) exits.

## Look

The drawer looks like every other drawer of the suite: bar-anchor's `look`
gives the palette as `@ba_` color tokens and styles the panel, header, tabs,
notice, footer, buttons and scrollbars; the board's `style.css` adds only
Tablet's own widgets (cards, their headings and marks, the traffic graph) in
those tokens. It does not follow the bar's colors or font. States map by
meaning: a held tunnel is frost, as its lamp in the bar; on its way
(connecting, sign-in, an agent asking) is caution; stale, failed, dropped
and broken are stop; off is idle; a check that passed is go. Layers, lowest
first: the tokens and bar-anchor's base stylesheet, Tablet's `style.css`,
`theme.font`, `~/.config/bar-anchor/style.css` (every drawer), then
`~/.config/tablet/style.css`. Edits to either override file apply at once,
while the drawer runs (bar-anchor's `look` watches them).

## Protocol

Newline-delimited JSON on the socket, one request per line, one reply per
request. Shapes follow Roundhouse's, Switchyard's and Tannoy's.

```json
{"cmd":"ping"}
{"cmd":"snapshot"}
{"cmd":"subscribe","kind":"bar"}
{"cmd":"subscribe","kind":"board"}
{"cmd":"toggle","tab":"checks","anchor":{"monitor":"DP-2","edge":"bottom","x":2310,"y":1417,"width":2560,"height":1440,"reserved":[0,0,0,40],"center":false}}
{"cmd":"show","anchor":null}
{"cmd":"hide"}
{"cmd":"board_visible","visible":true}
{"cmd":"desktop","vars":{"WAYLAND_DISPLAY":"wayland-1"}}
{"cmd":"connect","profile":"work"}
{"cmd":"disconnect","profile":null}
{"cmd":"disconnect","session":"/net/openvpn/v3/sessions/abc"}
{"cmd":"reconnect","profile":null}
{"cmd":"check","profile":null}
{"cmd":"ack","profile":"work"}
{"cmd":"open_sign_in","profile":null}
{"cmd":"sign_in_by_hand"}
{"cmd":"ask","profile":"work","reason":"...","command":"./mvnw verify","cwd":"/home/me/x","requester":"claude","timeout":300}
{"cmd":"answer","id":3,"connect":true}
{"cmd":"doctor"}
{"cmd":"repair"}
{"cmd":"quit"}
```

`profile: null` means the default profile, except for `disconnect` (every
session, or the one `session` names by its path, when no profile claims it),
`check` (every connected profile), `ack` (every red one) and `open_sign_in`
(the first whose page waits). `desktop` says which desktop the sender is on
(`tablet bar`, a click and the commands send it), for what the daemon starts
there: the drawer, a browser, a terminal and `session-start`. It takes only
the variables that name a display, a compositor or the session bus. Replies are `{"ok":true}`
with optional `snapshot` (`check`, `doctor`, `snapshot`), `message` (what a
command did), `version` and `stale` (`ping`), or `{"ok":false,"error":..}`.
`ask` replies only when the request settles. A request line may be at most
256 KiB.

A `board` subscription receives `{"event":"snapshot","snapshot":{...}}` on
every change, plus `show`, `toggle`, `hide` and `quit` events. A `bar`
subscription receives waybar lines, already formatted, only when they
change. Each subscriber has its own writer thread and a queue of 64 lines;
one that falls behind or hangs up is dropped. History, `red.json` and the
log lines about them are written by a thread of their own, so the lock that
feeds the bar never waits for a disk or a full pipe. When a toggle arrives and no drawer is
subscribed, the daemon starts `tablet-board` (next to `tablet`, else on
`PATH`) and holds the show until it subscribes.

The snapshot (`tablet status --json`) is `version`, `now`, `lamp`, `word`,
`profiles` (each `name`, `default`, `ovpn`, `phase`, `since`,
`connected_at`, `reason`, `session`, `checks`, `health`, `usable`,
`silent_for`, `signin_page` and `busy`), `others` (sessions without a profile), `asks`, `doctor`,
`history` (newest first, at most 40), `openvpn3` (the session manager is
running), `unknown` (no scan has worked yet) and `config_error`. Times are Unix seconds.

A snapshot is for anyone who may read it: it never holds a sign-in page's
address (only the daemon has it, and opens it), and the server's name,
address and port only with `drawer.addresses`, in openvpn3's messages too.
History, reasons, `red.json` and the log never have them: a word with the
server's name (the session's, or a `remote` of the `.ovpn`) or an IP address
in it becomes `<server>`. Text from outside (a server's messages, a request's
reason and command) is made one line without control characters, line
separators or marks that turn text around where it comes in.

## Config keys

| Key | Default | Meaning |
|---|---|---|
| `profile[].name` | required | A short name without spaces |
| `profile[].ovpn` | required | The `.ovpn` file for `session-start --config`; one profile's only |
| `profile[].default` | `false` | The profile commands mean when none is named; else the first |
| `profile[].dns` | `[]` | Resolvers the tunnel's link should have (IP addresses) |
| `profile[].zones` | `[]` | Domains that resolve through the tunnel (`~.` for everything); also what `why` matches |
| `profile[].apply_dns` | `false` | Add `dns` and `zones` to the link when they are missing |
| `profile[].probes` | `[]` | `host:port` (443 when left out) that must answer through the tunnel |
| `profile[].outside[]` | `[]` | `{ host, note }`: names that never go through it (`*.suffix` allowed) |
| `bar.icon_on` | `"\U000F0318"` | Glyph while held |
| `bar.icon_off` | `"\U000F0319"` | Glyph otherwise |
| `bar.icon_broken` | `""` | Glyph while openvpn3 is broken |
| `bar.words` | `true` | A word beside the glyph for anything but on and off |
| `bar.namespace` | `"waybar"` | The bar's layer-shell namespace |
| `checks.every` | `120` | Seconds between checks while up; 0 checks only on connect, resume and request |
| `checks.timeout` | `4` | Seconds one probe may take |
| `checks.silence` | `90` | Seconds without a byte in, while bytes go out, before stale; 0 turns it off |
| `checks.grace` | `90` | Seconds starting or reconnecting before failed; 0 waits forever |
| `openvpn3.command` | `"openvpn3"` | The CLI that starts sessions |
| `openvpn3.start_timeout` | `300` | Seconds `session-start` may run |
| `openvpn3.opener` | `"xdg-open"` | Opens a sign-in page again |
| `doctor.binaries` | openvpn3's | Files or directories checked for missing libraries; empty turns the check off |
| `doctor.repair` | `""` | What Repair runs |
| `doctor.terminal` | `""` | Runs `repair` and a sign-in by hand visibly, the command as its last argument |
| `drawer.width` | `400` | Panel width in logical pixels |
| `drawer.max_height` | `0.85` | Largest height as a fraction of the monitor |
| `drawer.gap` | `8` | Gap between the bar and the panel |
| `drawer.addresses` | `false` | Show the server's name, address and port, in the drawer and the CLI |
| `theme.font` | none | The drawer's font family |

Unknown keys, duplicate or empty profile names, two profiles with one
`.ovpn`, more than one default, probes that are not `host:port`, zones that
are empty, `outside` hosts that are a URL or have a port, names that are not
ASCII (write the `xn--` form), resolvers that are not IP addresses, numbers
out of range, a file that is not UTF-8 and one that cannot be read
are errors: the last config that worked stays (the defaults, when the daemon
starts with a broken one), and the bar's tooltip, the drawer and `tablet
doctor` say what is wrong. The daemon rereads the config when it changes
(the file watcher on its directory, and on its target's when it is a link).
A file that disappears is given 0.4 seconds to come back, as an editor that
renames on save does.

## Keyboard

| Key | Action |
|---|---|
| <kbd>Enter</kbd> | The panel's primary action, when there is one |
| <kbd>n</kbd> | Not now, for the waiting request |
| <kbd>r</kbd> | Reconnect the profile the lamp is about; one that is up or on its way takes a second press |
| <kbd>k</kbd> | Check now |
| <kbd>Tab</kbd>, <kbd>Shift</kbd>+<kbd>Tab</kbd> | Next and previous tab |
| <kbd>1</kbd> to <kbd>4</kbd> | Now, Checks, Doctor, History |
| Arrows | Move among the buttons; Enter is then the focused one's, and nobody's once that is gone |
| <kbd>Esc</kbd> | Close |

These follow the keyboard every drawer of the suite shares (bar-anchor's
`keys`): Esc steps back, then closes; Tab and the digits switch tabs and
never move the focus; letters never act with Ctrl, Alt or Super held, and a
held letter acts once. Nothing is focused when the drawer opens. Every
button can be clicked, and reached with the arrows. The footer lists the
keys that do something right now.
