<p align="center">
  <img src="docs/assets/mark.svg" width="46" alt="">
</p>

<h1 align="center">Tablet</h1>

<p align="center">
  <img src="docs/assets/hero.svg" width="100%" alt="A floating waybar of frosted pills: workspaces, the window title, Tannoy&#x27;s song, then the lamps, where Tablet&#x27;s network lamp is dim. In a terminal an agent runs tablet need work for a Gradle build, and the lamp turns amber with the word asked. A click opens the Tablet drawer out of it: the agent&#x27;s request with its command, directory and unverified reason, and Connect work. A click on Connect turns the lamp into a pulsing ellipsis, then sign in while a browser finishes the web sign-in, then frost once both probes answered: the drawer holds work with its traffic graph, and the build runs in the terminal. The server goes quiet: the probes fail twice, the lamp says stale in orange and the drawer explains that openvpn3 says connected but nothing answers. A click on Reconnect brings it back. The Checks tab shows both probes, the resolvers and routing-only zones on tun0 and openvpn3&#x27;s counters; the History tab shows connected, stale, reconnected and an older dropped session. A click outside closes the drawer.">
</p>

<p align="center">
  <b>A VPN lamp in your bar that only says connected when the tunnel actually works.</b><br>
  openvpn3 sessions followed over D-Bus, probes that catch a tunnel gone stale,<br>
  a drawer that says why, and a way for your agents to ask for the VPN instead of guessing.
</p>

<p align="center">
  <a href="https://github.com/NathanielInman/tablet/actions/workflows/ci.yml"><img src="https://github.com/NathanielInman/tablet/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/status-early%20(0.3)-ebcb8b" alt="Early, version 0.3">
  <img src="https://img.shields.io/badge/Arch%20%2B%20Hyprland%20first-Linux%20%C2%B7%20Wayland-a3be8c" alt="Arch and Hyprland first; Linux with Wayland">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-b48ead" alt="MIT license"></a>
</p>

On a single-line railway a driver may only enter the section while carrying
the tablet, a metal token the signal box hands out one at a time, so two
trains never meet in the tunnel. [Switchyard](https://github.com/NathanielInman/switchyard)
dispatches your work, [Roundhouse](https://github.com/NathanielInman/roundhouse)
says whether the machine is fit to run it, [Signal Box](https://github.com/NathanielInman/credential-broker)
hands out secrets, and Tablet says whether you are holding the token for the
private line.

## Why

My bar had a `vpn.sh` that grepped `openvpn3 sessions-list` for `Path:` every
30 seconds. Any session object counted as connected, so a session whose
sign-in the server had refused sat there for more than a day with a frost
lamp while nothing internal resolved. When an update bumped protobuf, the
AUR build of openvpn3 could no longer load its backend and the button did
nothing at all. When the tunnel dropped mid-session, my agents spent their
time on an "expired" Grafana session before anyone looked at `tun0`.
That script is what Tablet replaces.

- **The lamp tells the truth.** The daemon follows every openvpn3 session
  on the system bus (its signals, plus a read of its status every few
  seconds while one exists, since openvpn3 does not promise to signal every
  change). Frost means connected and a probe answered through it. Plain
  means connected with nothing to prove it works: not checked yet, or no
  probes. Amber means it is connecting, waiting on a sign-in, an agent is
  asking, or the checks found something wrong (the word says what). Red means failed or dropped,
  and stays red (through restarts and upgrades too) until you act or the
  tunnel is back.
- **Stale is a state.** openvpn3 can report `CONN_CONNECTED` for a session
  the server stopped answering long ago. A profile names a few hosts that
  must answer through the tunnel (**probes**); when every probe fails twice
  in a row while this machine has a network, or the server sends nothing for
  90 seconds after something went out, the tunnel is **stale**: orange lamp,
  the reason in the drawer, Reconnect one button away. Checks run a few
  seconds after connecting, every two minutes, right after a resume from
  suspend, and whenever you press the middle button.
- **It knows openvpn3 is broken before you click.** Tablet reads the
  libraries every openvpn3 binary asks for by name (`DT_NEEDED`) and looks
  for them where the dynamic linker would. When a package update removes one,
  the lamp says `rebuild` and the drawer names the library, the binary and
  the fix; a tunnel that is up is left alone rather than ended for one that
  could not start. It also spots openvpn3 services still running a binary
  that was replaced.
- **DNS is checked, and set when you want.** The tunnel's link in
  systemd-resolved must have the profile's resolvers and routing-only zones.
  With `apply_dns` Tablet adds what is missing (through polkit) when
  openvpn3's netcfg did not, leaving what it did set alone, on whatever
  interface the session reports, so a switch to kernel DCO and a new
  interface name changes nothing.
- **Agents ask instead of guessing.** `tablet why <host>` says which profile
  a name needs and whether it is up. `tablet need work -- ./gradlew build`
  runs the command once `work` is connected, and while it is not, the lamp
  turns amber and the drawer shows the request with Connect and Not now.
  Nothing connects until you click.
- **It opens from the icon you clicked.** The drawer springs out of the bar
  on whichever monitor you clicked, with the same anchoring code as the other
  lamps, and looks and behaves like every other drawer of the suite (their
  shared look is bar-anchor's). Restyle every drawer at once in
  `~/.config/bar-anchor/style.css`, or Tablet's alone in
  `~/.config/tablet/style.css`; `theme.font` sets its font.

## What's in the drawer

**Now** has a card per profile, trouble first: how long it has been held (or
stale, or since when it is down, and why), the tunnel's interface, a graph of
the last minute of traffic, how many probes answered, and the buttons that
fit the state: Connect, Disconnect, Reconnect, Check now, Open sign-in,
Dismiss. An agent's request sits above the tabs with its command, directory
and its own (unverified) reason. **Checks** lists each probe with its time or its error,
the resolvers and domains on the tunnel's link, and openvpn3's counters
(bytes in and out, keepalive timeouts, reconnects, refused sign-ins).
**Doctor** is openvpn3's health and the setup. **History** is what happened,
newest first, kept in `~/.local/state/tablet/history.jsonl`.

<kbd>Enter</kbd> presses the panel's primary button when there is one (accept
a waiting request, connect, reconnect what is in trouble, open a sign-in
page) and never ends a tunnel that works, <kbd>r</kbd> reconnects (twice for
a tunnel that works), <kbd>k</kbd> checks now,
<kbd>Tab</kbd>, <kbd>Shift</kbd>+<kbd>Tab</kbd> and <kbd>1</kbd> to
<kbd>4</kbd> switch tabs, the arrows move among the buttons (then
<kbd>Enter</kbd> presses the focused one), and <kbd>Esc</kbd> or a click
outside closes it (on Hyprland 0.55 or newer with its Lua config, the click
still lands where you aimed it). A key that is held down counts once, and a
button that has only just appeared ignores the click that was already on its
way. Reconnecting a tunnel that works takes a second press on the button too.

## Install

Tablet is at 0.3. It runs on Linux with Wayland and drives
[openvpn3-linux](https://github.com/OpenVPN/openvpn3-linux) (the client for
OpenVPN's Access Server and CloudConnexa; on Arch it is the `openvpn3` AUR
package). Under Hyprland the drawer opens at the icon you clicked; under sway
and niri it opens on the monitor you clicked. The
[releases](https://github.com/NathanielInman/tablet/releases) have binaries
for x86_64 and aarch64 Linux, built on Ubuntu 24.04 (the drawer needs
gtk4-layer-shell). To build it from source, with Rust 1.92 or newer:

```sh
# Arch: a compiler and pkgconf (base-devel), git, Rust (or rustup) and the
# drawer's libraries
sudo pacman -S --needed base-devel git rust gtk4 gtk4-layer-shell

git clone https://github.com/NathanielInman/tablet
cd tablet
cargo build --release
install -Dm755 target/release/tablet target/release/tablet-board -t ~/.local/bin/
# The man page and your shell's completions (bash, zsh or fish).
install -Dm644 packaging/man/tablet.1 -t ~/.local/share/man/man1/
install -Dm644 packaging/completions/tablet.bash ~/.local/share/bash-completion/completions/tablet
install -Dm644 packaging/completions/_tablet -t ~/.local/share/zsh/site-functions/  # on your fpath
install -Dm644 packaging/completions/tablet.fish -t ~/.config/fish/completions/
```

Then, in this order:

1. Write `~/.config/tablet/config.toml` ([Config](#config)); a `name` and the
   path of your `.ovpn` file are enough to begin with.
2. Run `tablet doctor`, which says what is missing.
3. Add the module to waybar ([Waybar](#waybar)), and click it.

To upgrade, install the new binaries the same way. The running daemon,
drawer and bar module notice that their binary was replaced and switch to the
new one on the next event; `tablet restart` does it at once.

To let Tablet set a tunnel's DNS (`apply_dns`), install the polkit rule. It
lets members of `wheel` set the DNS servers and domains of a link (any link,
not only the tunnel's) through systemd-resolved without a password, the same
calls `resolvectl` makes:

```sh
sudo install -Dm644 packaging/polkit/50-tablet.rules /etc/polkit-1/rules.d/50-tablet.rules
```

The daemon starts the first time waybar runs `tablet bar`. To start it with
your session instead, copy
[`packaging/systemd/tablet.service`](packaging/systemd/tablet.service) to
`~/.config/systemd/user/`, point `ExecStart` at `%h/.local/bin/tablet`, and
`systemctl --user enable --now tablet.service`.

## Waybar

```jsonc
"custom/tablet": {
  "exec": "~/.local/bin/tablet bar",
  "return-type": "json",
  "on-click": "~/.local/bin/tablet toggle",
  "on-click-right": "~/.local/bin/tablet toggle --tab checks",
  "on-click-middle": "~/.local/bin/tablet check"
}
```

Put `"custom/tablet"` in one of your `modules-left`, `-center` or `-right`
lists and reload waybar (`pkill -SIGUSR2 waybar`). A click opens the drawer,
which has the buttons that fit the state; the click itself never connects or
disconnects anything. A right-click opens it on the Checks tab and a
middle-click checks now. The module's classes are the lamp's state: `off`,
`held` (a probe answered through it), `unchecked` (connected, with nothing to
prove it works), `degraded` (connected, but some probes fail, or answer
without going through the tunnel, or it has no interface, or the DNS is
missing something, or there is no network; or the config is broken),
`connecting`, `signin`, `asking`,
`stale`, `failed`, `dropped`, `broken` (openvpn3 cannot start) and `offline`
(no daemon), plus `pulse` while it waits on something:

```css
#custom-tablet.off, #custom-tablet.offline { color: #616e88; }
#custom-tablet.unchecked { color: #c5c8c6; }
#custom-tablet.held { color: #88c0d0; }
#custom-tablet.degraded, #custom-tablet.connecting,
#custom-tablet.signin, #custom-tablet.asking { color: #ebcb8b; }
#custom-tablet.stale { color: #d08770; }
#custom-tablet.failed, #custom-tablet.dropped, #custom-tablet.broken { color: #bf616a; }
#custom-tablet.pulse { animation: tablet-pulse 1.2s ease-in-out infinite alternate; }
@keyframes tablet-pulse { to { opacity: 0.45; } }
```

## Config

`~/.config/tablet/config.toml`. One `[[profile]]` per VPN; everything else
is optional ([`packaging/examples/config.toml`](packaging/examples/config.toml)
has every key with its default). Commands that name no profile mean the
default one: the one with `default = true`, else the first.

**Zones** are the domains whose names only the VPN's own resolvers know.
Connect once and `resolvectl status` lists them with the resolvers under the
tunnel's interface; a `~` in front marks a routing-only domain (looked up
there, never added to a short name), and is not needed here. A tunnel for
everything has the zone `~.`. `tablet why` goes by them too. **Probes** are what makes the lamp frost: without one,
connected is all that is known.

```toml
[[profile]]
name = "work"
ovpn = "~/work.ovpn"
# What the tunnel's DNS should have; checked while connected.
dns = ["10.8.0.2"]
zones = ["corp.example.com"]
# Add them when openvpn3 did not (needs the polkit rule).
apply_dns = false
# Hosts that must answer through the tunnel; port 443 when left out.
probes = ["git.corp.example.com:22", "wiki.corp.example.com"]

# Names that never go through this tunnel, and what to do instead.
[[profile.outside]]
host = "*.cloud.example.com"
note = "public endpoints; use the cloud gateway, not the VPN"

[checks]
every = 120   # seconds between checks while connected
silence = 90  # seconds of nothing from the server before it is stale
grace = 90    # seconds connecting or reconnecting before it has failed

[doctor]
# What `tablet doctor --repair` and the drawer's Repair button run.
repair = "paru -S --rebuild openvpn3"
terminal = "kitty --hold sh -c"
```

A session is matched to a profile by the file it was started from, so one
you start by hand with `openvpn3 session-start --config ~/work.ovpn` shows
up as `work` too. Sessions no profile claims are listed apart.

The config is reread within a moment of saving it. A mistake (an unknown
key, a probe that is not `host:port`, a resolver that is not an IP address,
two profiles with one `.ovpn`) changes nothing: the last config that worked stays in place, and the drawer
and `tablet doctor` say what is wrong.

## For agents

Commands with an exit status an agent can act on (75: the VPN, or this
machine's network, is the problem; 0: it is not; 1: something else, such as
a profile that does not exist; 2: a command line that makes no sense, so
nothing ran):

```sh
tablet why https://grafana.corp.example.com/d/abc
# grafana.corp.example.com needs work (zone corp.example.com). work is stale
# since 14:31: openvpn3 says connected, but all 2 probes failed twice in a
# row. This is the VPN, not the service.

tablet need work --reason "Nexus only answers on the VPN" -- ./mvnw verify
# Runs at once when work is held; otherwise asks on the bar and waits (5
# minutes by default, --timeout to change it).

tablet check   # every probe, the DNS and the counters, right now
tablet status --json
```

`tablet need` never connects on its own: the request waits for you to press
Connect in the drawer, which shows which program asked, the command, its
directory and the reason it gave. `tablet connect` is a command like any
other, so tell your agents to use `need` (and leave `connect` out of what
they may run): the web sign-in is still yours to finish.

A username and password, a one-time code or a smart card is openvpn3's to
ask for, in a terminal. The drawer says so, copies `openvpn3 session-auth`,
and runs it in `doctor.terminal` when that is set; a profile that must be
given a password as it starts is started by hand with `openvpn3
session-start`, and Tablet follows it from there.

## Commands

```
tablet connect [profile] [--wait] start a session (no profile: the default one)
tablet disconnect [profile|--all] end a profile's session, or every session
tablet reconnect [profile] [--wait]
tablet ack [profile]              dismiss a dropped or failed profile
tablet signin [profile]           open the waiting sign-in page again
tablet check [profile]            check now
tablet why <host|url>             which profile a host needs and whether it is up
tablet need [profile] [--reason <text>] [--timeout <secs>] -- <command>...
tablet status [--json]            every profile and session
tablet history [--count <n>]      what happened, newest first
tablet doctor [--repair]          check openvpn3, the config and the bar
tablet toggle | show | hide       the drawer (--tab checks opens it there)
tablet bar                        the waybar module
tablet daemon | restart [--force]
```

`man tablet` has the details; completions for bash, zsh and fish are in
`packaging/completions`.

## Platforms

Tablet is a Linux tool first: openvpn3-linux, systemd-resolved, waybar and
a layer-shell drawer are all Linux pieces. The `tablet` binary also builds
and runs on Windows and macOS, honestly short of a VPN:

| | Linux | Windows | macOS |
|---|---|---|---|
| Daemon and CLI | yes | yes (localhost port and token instead of a Unix socket) | yes |
| VPN driver | openvpn3 over D-Bus | not yet | not yet |
| Probes | yes | nothing to probe yet | nothing to probe yet |
| DNS check | systemd-resolved | not yet | not yet |
| Doctor | openvpn3's libraries and services | says there is no driver yet | says there is no driver yet |
| Waybar module, drawer | yes | no (Linux desktop pieces) | no (Linux desktop pieces) |

On Windows and macOS `tablet status`, `history` and `doctor` work, `why`
knows the zones and no tunnel, nothing is probed on its own, and `connect`
says there is no VPN driver on that platform yet. Which client Tablet drives
there (OpenVPN Connect, the community openvpn client or Tunnelblick) is still
being decided.

## How it works

Tablet does not speak the VPN protocol. It starts sessions with
`openvpn3 session-start --config <file>` (which also opens the web sign-in
page), ends them with the session's `Disconnect` method, and reads the rest
from openvpn3's session manager on the system bus. It never starts openvpn3
just to ask it something: with no session manager running there is nothing to
read. Probes are plain TCP connects through the system resolver; Tablet also
looks at which interface each one goes out of, since an answer that did not
come through the tunnel proves nothing about it. The tunnel's
DNS comes from systemd-resolved's D-Bus API. The doctor reads ELF headers
and `/proc`; it runs no programs.

`docs/design.md` is the full spec: the states and what moves a profile
between them, the protocol, every config key and why it works the way it
does.

Sign-in URLs carry one-time tokens, so the daemon keeps them to itself: they
are in no log, no history and no `tablet status --json`. The server's name
and address show nowhere unless `drawer.addresses` is on, and are in no log
and no history even then.

## License

MIT
