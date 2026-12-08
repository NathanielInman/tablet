# Tablet

`docs/design.md` is the spec; the README is the tour. Read the spec section
for whatever you change.

## Crates

- `bar-anchor` is no longer in this repo: it's the shared
  [bar-anchor](https://github.com/NathanielInman/bar-anchor) crate, pinned by tag in the root `Cargo.toml`.
  Change it there and move the tag; its `Anchor` JSON must stay
  identical across the apps.
- `tablet-core`: openvpn3's statuses and sessions (`openvpn.rs`), the checks
  (`checks.rs`), the doctor (`doctor.rs`), names to profiles (`route.rs`),
  the daemon's state and its transitions (`state.rs`: what happened in,
  effects out), what the drawer shows and offers (`view.rs`), the bar line
  (`bar.rs`), config, the socket protocol and the
  waybar reader. No D-Bus, no UI. A new rule about a profile's phase belongs
  in `state.rs` with a test, and one about a button, a key or a headline in
  `view.rs` with a test; `drawer.rs` only draws them.
- `tablet`: the daemon (`daemon.rs`: threads, sockets, `session-start`
  and probes around `state::Model`), the VPN client behind the `Driver`
  trait (`driver/`: openvpn3 and the zbus glue in `driver/dbus.rs` on Linux,
  `driver/unsupported.rs` elsewhere), the CLI and the waybar module (one
  binary, `tablet`).
- `tablet-board`: the Linux GTK4 layer-shell drawer. How it opens and
  where it sits (the spring and the stage) are bar-anchor's, as in every
  drawer of the suite; nothing in it is drawn scaled.

## Build and test

`cargo build --workspace --locked`, `cargo test --workspace --locked`,
`cargo clippy --workspace --all-targets -- -D warnings` and `tools/e2e.sh`
(the real daemon, bar and CLI against `tools/fake-openvpn3.py` on a private
bus; CI runs it too). CI also runs `cargo deny check`. The drawer needs
gtk4-layer-shell; CI builds it with bar-anchor's `gtk4-layer-shell` action,
and a `v*` tag is released by bar-anchor's shared release workflow after
this repo's own checks (`.github/workflows/release.yml`). A release's notes
are `docs/releases/<version>.md`, in plain words for whoever installs it;
the release fails without them.

Parsers are pure functions over plain data and are tested against recorded
samples in `crates/tablet-core/fixtures/` (busctl `GetAll` dumps of
openvpn3 sessions and a resolved link). Add a recorded sample
when you touch a parser, and replace every address, host, path and id
first.

To look at the drawer without a desktop: `tools/shot.sh out.png
snapshot.json [now|checks|doctor|history]`, with a snapshot from `tablet
status --json`. It renders under GTK's broadway backend, off the desktop's
bus and runtime directory.

## Never touch a real VPN

The machine you work on may hold a real tunnel someone is using. Tests and
experiments never connect, disconnect or reconnect a real session.

- Use `tools/e2e.sh`, or run a dev daemon against the fake: start
  `dbus-run-session`, export `DBUS_SYSTEM_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS`,
  run `tools/fake-openvpn3.py serve`, and set `openvpn3.command` to
  `python3 tools/fake-openvpn3.py`.
- A dev daemon pointed at the real system bus may read (`status`,
  `check`, `why`, `doctor`) but never send `connect`, `disconnect`,
  `reconnect`, `flip`, `ack` or `answer`.
- The daemon runs `session-start` with its own environment, not the
  command's that asked; the fake reads its mode from
  `FAKE_OPENVPN3_MODE_FILE` for that reason.

## Isolation

Point a dev build away from an installed Tablet with `TABLET_RUNTIME_DIR`
(keep it short: socket paths have a length limit; the drawer takes
`BAR_ANCHOR_RUNTIME_DIR` from it when that is unset), `TABLET_STATE_DIR` and
`TABLET_CONFIG_DIR`.

Set `XDG_RUNTIME_DIR` on `dbus-run-session` itself, never inside it:

```sh
rt=$(mktemp -d /tmp/tb.XXXXXX)
env XDG_RUNTIME_DIR="$rt" dbus-run-session -- bash test.sh
```

The bus hands its own environment to the services it starts, and the drawer
makes it start xdg-document-portal. Exported inside the script, the variable
comes too late: that portal mounts over the desktop's `/run/user/<uid>/doc`
and `xdg-document-portal.service` fails. If that happens,
`systemctl --user start xdg-document-portal` brings it back. `tools/e2e.sh`
never runs the drawer, so it doesn't need this.

## Privacy

The repo is public; VPNs are not.

- Never commit a real server, host, zone, resolver, `.ovpn` path or company
  name. Use `vpn.example.com`, `corp.example.com`, `10.8.0.2` and
  `198.51.100.7` (the documentation range).
- Sign-in URLs carry one-time tokens: never log them. The daemon replaces
  any URL in `session-start`'s output with `<sign-in page>`.
- The drawer shows the server's address only with `drawer.addresses`.

## Rules

- Never start openvpn3 just to ask it something: no manager call while
  nobody owns `net.openvpn.v3.sessions`.
- The daemon and the drivers log with `log!`, never `eprintln!`: that panics
  when the log cannot be written, and takes its thread with it.
- Calls and signals are on separate D-Bus connections: anyone may fill a
  signal queue, and a full one holds up every reply behind it.
- Nothing may stall the bar stream. D-Bus calls have a 5 second timeout and
  run on helper or connection threads; probes and `session-start` run on
  their own threads; the lock that feeds the bar is held for memory work
  only.
- Nothing connects without a person: `ask` waits for Connect, and no timer
  reconnects by itself.
- Red stays red until someone acts (reconnect or dismiss).

## When behavior changes

Update in the same commit:

- `docs/design.md` for a new config key, protocol message, phase or rule.
- The README for anything a new user meets (CLI, keys, install, config).
- `packaging/man/tablet.1` and the three files in `packaging/completions`
  for a new command or flag (a test fails until each one mentions it).
- `docs/assets/hero.py` when the drawer or the bar module looks different,
  then run `python3 docs/assets/hero.py` to rewrite `hero.svg` (never edit
  the SVG by hand).

Commits are conventional, scoped by area: `anchor`, `core`, `openvpn`,
`checks`, `doctor`, `state`, `cli`, `daemon`, `board`, `docs`, `ci`.

## Platforms

The suite targets Linux, Windows and macOS. `platforms` in
`docs/assets/suite.toml` lists where this app builds today, and `planned`
what a port still owes; CI and the pre-push hook hold it to `platforms`.

- Install the hook once per clone, and again when it changes: `install -m755
  .githooks/pre-push "$(git rev-parse --git-common-dir)/hooks/pre-push"`. Never
  point `core.hooksPath` into the work tree: a branch checked out to be
  reviewed could then bring a hook of its own and run it (the hook's own
  comment suggests `core.hooksPath`; this repo does not). The hook is a
  verbatim copy of bar-anchor's `tools/pre-push`: change it there and copy
  it here. Before a push it checks the format, then runs clippy for every
  platform listed, the host natively and the others by target (needs
  `rustup target add x86_64-pc-windows-gnu aarch64-apple-darwin` and, for
  crates with C code, `mingw-w64-gcc`). A failure there is a broken build on
  that platform: fix it, don't push past it with `--no-verify`.
- Code for one platform goes behind `#[cfg(...)]`, helpers included: a
  function only Linux calls is dead code on Windows, and `-D warnings` fails
  the build there.
- A test that needs something one platform has (a Linux-only binary, Unix
  socket behavior, a POSIX shell, a path layout) is gated with `#[cfg(...)]`
  or skips elsewhere.
