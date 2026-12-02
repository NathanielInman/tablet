//! Command-line entry points.

use anyhow::{Result, anyhow};
use std::io::Write;
use std::time::Duration;
use tablet_core::config::Config;
use tablet_core::model::{Phase, ProfileView, Snapshot};
use tablet_core::protocol::Request;
use tablet_core::route::{self, Route};
use tablet_core::text::{ago, bytes, span, when};
use tablet_core::{now, paths};

/// The exit status for "the VPN is the problem": a profile is down, stale
/// or declined (EX_TEMPFAIL, as `tablet daemon` uses for "already
/// running").
pub const VPN_DOWN: i32 = 75;

const HELP: &str = "\
tablet: the VPN lamp for waybar, around openvpn3

Usage:
  tablet connect [profile] [--wait]
                                    start a session (no profile: the default one;
                                    --wait: until it works, exit 75 if it fails)
  tablet disconnect [profile|--all]  end a profile's session, or every session
  tablet reconnect [profile] [--wait]
                                    end the session and start a new one
  tablet ack [profile]              dismiss a dropped or failed profile
  tablet signin [profile]           open the waiting sign-in page again
  tablet check [profile]            check now: probes, DNS and traffic (exit 75
                                    when a tunnel does not work)
  tablet why <host|url>             which profile a host needs and whether it
                                    is up (exit 75 when it is down)
  tablet need [profile] [--reason <text>] [--timeout <secs>] -- <command>...
                                    run a command once the profile is
                                    connected, asking you on the bar first
                                    (exit 75 when it is not)
  tablet status [--json]            every profile and session
  tablet history [--count <n>]      what happened, newest first
  tablet doctor [--repair]          check openvpn3, the config and the bar
  tablet toggle [--tab <name>] [--center]
                                    open or close the drawer from the clicked icon
                                    (a tab: now, checks, doctor or history)
  tablet show [--tab <name>] [--center]
                                    open the drawer
  tablet hide                       close the drawer
  tablet help [command]             this, or one command's part of it
  tablet bar                        the waybar module (prints JSON lines)
  tablet daemon                     run the daemon in the foreground
  tablet restart [--force]          restart the daemon and the drawer (with
                                    --force, one that does not answer)
  tablet --version

Config: ~/.config/tablet/config.toml
";

/// The exit status of a command line that makes no sense (nothing ran).
pub const USAGE: i32 = 2;

/// What a command takes.
struct Spec {
    /// The command and its other spellings.
    names: &'static [&'static str],
    /// How many arguments that are not flags it takes at most.
    takes: usize,
    /// Flags without a value.
    flags: &'static [&'static str],
    /// Flags with one.
    valued: &'static [&'static str],
}

const fn spec(names: &'static [&'static str], takes: usize) -> Spec {
    Spec {
        names,
        takes,
        flags: &[],
        valued: &[],
    }
}

const fn with_flags(mut s: Spec, flags: &'static [&'static str]) -> Spec {
    s.flags = flags;
    s
}

const fn with_valued(mut s: Spec, valued: &'static [&'static str]) -> Spec {
    s.valued = valued;
    s
}

/// Every command but `need`, whose arguments end at `--` ([`parse_need`]).
const SPECS: &[Spec] = &[
    spec(&["daemon"], 0),
    with_flags(spec(&["restart"], 0), &["--force"]),
    spec(&["bar"], 0),
    // `flip` was the lamp's click until it acted on its own; a bar that
    // still runs it opens the drawer.
    with_valued(
        with_flags(spec(&["toggle", "flip"], 0), &["--center"]),
        &["--tab"],
    ),
    with_valued(with_flags(spec(&["show"], 0), &["--center"]), &["--tab"]),
    spec(&["hide"], 0),
    with_flags(spec(&["connect", "up"], 1), &["--wait"]),
    with_flags(spec(&["disconnect", "down"], 1), &["--all"]),
    with_flags(spec(&["reconnect"], 1), &["--wait"]),
    spec(&["ack", "dismiss"], 1),
    spec(&["signin", "sign-in"], 1),
    spec(&["check"], 1),
    spec(&["why"], 1),
    with_flags(spec(&["status"], 0), &["--json"]),
    with_valued(spec(&["history"], 0), &["--count", "-n"]),
    with_flags(spec(&["doctor"], 0), &["--repair"]),
];

/// The drawer's tabs, for `--tab`.
const TABS: [&str; 4] = ["now", "checks", "doctor", "history"];

/// A command line, checked against its [`Spec`].
#[derive(Debug, Default, PartialEq)]
struct Args {
    positional: Option<String>,
    flags: Vec<String>,
    values: Vec<(String, String)>,
    /// `--help` somewhere: say what the command does instead of doing it.
    help: bool,
}

impl Args {
    fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Reads a command's arguments. Anything it does not know is an error, so a
/// typo never runs the command as if the rest had not been there.
fn parse(spec: &Spec, args: &[String]) -> Result<Args, String> {
    let mut out = Args::default();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        out.help = true;
        return Ok(out);
    }
    let mut positional = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (name, inline) = match a.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        if spec.flags.contains(&name) && inline.is_none() {
            out.flags.push(name.to_string());
        } else if spec.valued.contains(&name) {
            let v = inline
                .or_else(|| it.next().cloned())
                .ok_or_else(|| format!("{name} needs a value"))?;
            out.values.push((name.to_string(), v));
        } else if a.starts_with('-') {
            return Err(format!("unknown option `{a}`"));
        } else {
            positional.push(a.clone());
        }
    }
    if positional.len() > spec.takes {
        return Err(format!("unexpected argument `{}`", positional[spec.takes]));
    }
    out.positional = positional.into_iter().next();
    Ok(out)
}

/// The part of the usage about one command.
fn help_for(command: &str) -> String {
    let mut out = String::new();
    let mut on = false;
    for line in HELP.lines() {
        if let Some(rest) = line.strip_prefix("  tablet ") {
            on = rest
                .split("  ")
                .next()
                .unwrap_or_default()
                .split([' ', '|'])
                .any(|w| w == command);
        } else if !line.starts_with("   ") {
            on = false;
        }
        if on {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn misused(command: &str, why: &str) -> i32 {
    eprintln!("tablet {command}: {why}");
    eprint!("{}", help_for(command));
    USAGE
}

pub fn run(args: &[String]) -> Result<i32> {
    let rest = args.get(1..).unwrap_or(&[]);
    let Some(command) = args.first().map(String::as_str) else {
        print!("{HELP}");
        return Ok(0);
    };
    match command {
        "help" | "-h" | "--help" => {
            match rest.first() {
                Some(c) if !help_for(c).is_empty() => print!("{}", help_for(c)),
                _ => print!("{HELP}"),
            }
            return Ok(0);
        }
        "-V" | "--version" | "version" => {
            println!("tablet {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        "need" => return need(rest),
        _ => {}
    }
    let Some(spec) = SPECS.iter().find(|s| s.names.contains(&command)) else {
        eprintln!("tablet: unknown command `{command}` (try `tablet --help`)");
        return Ok(USAGE);
    };
    let name = spec.names[0];
    let a = match parse(spec, rest) {
        Ok(a) if a.help => {
            print!("{}", help_for(name));
            return Ok(0);
        }
        Ok(a) => a,
        Err(e) => return Ok(misused(name, &e)),
    };
    let profile = a.positional.clone();
    match name {
        "daemon" => crate::daemon::run(),
        "restart" => restart(a.flag("--force")),
        "bar" => bar(),
        "toggle" | "show" => match a.value("--tab") {
            Some(t) if !TABS.contains(&t) => Ok(misused(
                name,
                &format!("there is no tab `{t}`; there are {}", TABS.join(", ")),
            )),
            _ => open(name == "toggle", &a),
        },
        "hide" => {
            if tablet_core::transport::daemon_alive() {
                send(&Request::Hide)?;
            }
            Ok(0)
        }
        "connect" | "reconnect" => {
            let wait = profile.clone();
            let req = if name == "connect" {
                Request::Connect { profile }
            } else {
                Request::Reconnect { profile }
            };
            match self::command(req)? {
                0 if a.flag("--wait") => wait_for(wait),
                code => Ok(code),
            }
        }
        "disconnect" if a.flag("--all") && profile.is_some() => {
            Ok(misused(name, "name a profile or say --all, not both"))
        }
        "disconnect" => self::command(Request::Disconnect {
            session: None,
            profile: if a.flag("--all") {
                None
            } else {
                Some(profile.map_or_else(default_name, Ok)?)
            },
        }),
        "ack" => self::command(Request::Ack { profile }),
        "signin" => self::command(Request::OpenSignIn { profile }),
        "check" => check(profile),
        "why" => match profile {
            Some(target) => why(&target),
            None => Ok(misused(name, "which host?")),
        },
        "status" => status(a.flag("--json")),
        "history" => {
            let count = match a.value("--count").or_else(|| a.value("-n")) {
                None => 20,
                Some(n) => match n.parse() {
                    Ok(n) => n,
                    Err(_) => return Ok(misused(name, &format!("`{n}` is not a number"))),
                },
            };
            history(count)
        }
        "doctor" => doctor(a.flag("--repair")),
        other => Err(anyhow!("`{other}` is not wired up")),
    }
}

/// The default profile, as the daemon has it: a config that was broken since
/// leaves the last one that worked in place.
fn default_name() -> Result<String> {
    ensure_daemon()?;
    let s = snapshot().ok_or_else(|| anyhow!("the Tablet daemon did not answer"))?;
    default_of(&s)
}

fn default_of(s: &Snapshot) -> Result<String> {
    if let Some(p) = s.default_profile() {
        return Ok(p.name.clone());
    }
    Err(match &s.config_error {
        Some(e) => anyhow!("there are no profiles, and the config is broken: {e}"),
        None => anyhow!(
            "no profiles yet: add a [[profile]] to {}",
            paths::tilde(&paths::config_file())
        ),
    })
}

fn send(req: &Request) -> Result<Option<String>> {
    let r = tablet_core::protocol::request(req)?;
    match r.error {
        Some(e) => Err(anyhow!(e)),
        None => Ok(r.message),
    }
}

/// Bar clicks and commands: start the daemon if needed, then ask it.
fn command(req: Request) -> Result<i32> {
    ensure_daemon()?;
    tell_desktop();
    if let Some(m) = send(&req)? {
        println!("{m}");
    }
    Ok(0)
}

/// Tells the daemon which desktop this is, for what it starts there. An
/// older daemon does not know the request, and nothing depends on it.
fn tell_desktop() {
    if let Some(req) = tablet_core::protocol::desktop() {
        let _ = tablet_core::protocol::request_within(&req, Duration::from_secs(1));
    }
}

/// Waits until a profile that was just connected works, or does not.
fn wait_for(profile: Option<String>) -> Result<i32> {
    let name = profile.map_or_else(default_name, Ok)?;
    let mut said = None;
    loop {
        std::thread::sleep(Duration::from_millis(400));
        let Some(s) = snapshot() else {
            return Err(anyhow!("the daemon went away"));
        };
        let p = s
            .profile(&name)
            .ok_or_else(|| anyhow!(unknown_profile(&s, &name)))?;
        if let Some((text, code)) = outcome(p) {
            println!("{text}");
            return Ok(code);
        }
        match p.phase {
            Phase::SignIn if said != Some(Phase::SignIn) => {
                println!(
                    "{name} waits for you: {}",
                    p.reason.as_deref().unwrap_or("a sign-in")
                );
            }
            _ => {}
        }
        said = Some(p.phase);
    }
}

/// How a connect ended, once it has: what to say, and the exit status.
fn outcome(p: &ProfileView) -> Option<(String, i32)> {
    if p.usable {
        return Some((format!("{} is connected", p.name), 0));
    }
    matches!(
        p.phase,
        Phase::Failed | Phase::Dropped | Phase::Stale | Phase::Off
    )
    .then(|| {
        (
            format!(
                "{} is {}{}",
                p.name,
                p.phase.label(),
                p.reason
                    .as_deref()
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default()
            ),
            VPN_DOWN,
        )
    })
}

/// Asks the daemon to quit and waits until that daemon is gone.
fn stop_daemon() -> bool {
    use std::io::{BufRead, BufReader};
    let Ok(mut s) = tablet_core::transport::connect_with(Some(Duration::from_secs(2))) else {
        return true;
    };
    let line = serde_json::to_string(&Request::Quit).unwrap_or_default();
    if writeln!(s, "{line}").is_err() {
        return true;
    }
    let mut lines = BufReader::new(s).lines();
    let ok = match lines.next() {
        Some(Ok(reply)) => {
            serde_json::from_str::<tablet_core::protocol::Reply>(&reply).is_ok_and(|r| r.ok)
        }
        _ => true,
    };
    ok && lines.all(|l| l.is_ok())
}

/// Kills a daemon that does not answer: the process in its lock file, when
/// that is a tablet.
#[cfg(target_os = "linux")]
fn kill_daemon() -> Result<()> {
    let pid =
        tablet_core::transport::holder().ok_or_else(|| anyhow!("no daemon says it is running"))?;
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    if comm.trim() != "tablet" {
        return Err(anyhow!("process {pid} is not a tablet daemon"));
    }
    // SAFETY: a signal to a process that was just looked at.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    std::thread::sleep(Duration::from_millis(300));
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn kill_daemon() -> Result<()> {
    Err(anyhow!("end the tablet process yourself"))
}

fn restart(force: bool) -> Result<i32> {
    let alive = tablet_core::transport::daemon_alive();
    if alive && !stop_daemon() {
        if !force {
            return Err(anyhow!(
                "the running daemon does not answer; `tablet restart --force` ends it"
            ));
        }
        kill_daemon()?;
    } else if !alive && tablet_core::transport::locked() {
        // Its socket was removed: it runs, and nobody can reach it.
        if !force {
            return Err(anyhow!(
                "a daemon is running that nobody can reach (its socket is gone); `tablet restart --force` ends it"
            ));
        }
        kill_daemon()?;
    }
    start_daemon()?;
    println!("tablet: daemon restarted; the drawer starts on the next click");
    Ok(0)
}

/// Starts the daemon in the background when it is not running. A daemon
/// whose binary an upgrade replaced is swapped for the new one first.
fn ensure_daemon() -> Result<()> {
    if tablet_core::transport::daemon_alive() {
        let stale = tablet_core::protocol::request_within(&Request::Ping, Duration::from_secs(1))
            .is_ok_and(|r| r.stale);
        if !stale || !stop_daemon() {
            return Ok(());
        }
    }
    start_daemon()
}

fn daemon_answers() -> bool {
    tablet_core::protocol::request_within(&Request::Ping, Duration::from_millis(500)).is_ok()
}

/// Starts a daemon in the background and waits until one answers. A new
/// daemon gives up when another holds the lock; one that gave up while
/// nobody answers is started again (the old one was just leaving).
fn start_daemon() -> Result<()> {
    let exe = paths::exe().ok_or_else(|| anyhow!("cannot find the tablet binary"))?;
    let log = paths::daemon_log();
    let spawn = || -> Result<std::process::Child> {
        let out = paths::open_log(&log)?;
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("daemon")
            .stdin(std::process::Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out);
        detach(&mut cmd);
        Ok(cmd.spawn()?)
    };
    let mut child = spawn()?;
    let mut tries = 3;
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        if daemon_answers() {
            std::thread::spawn(move || child.wait());
            return Ok(());
        }
        if let Ok(Some(_)) = child.try_wait() {
            if tries == 0 {
                break;
            }
            tries -= 1;
            std::thread::sleep(Duration::from_millis(400));
            child = spawn()?;
        }
    }
    let said = std::fs::read(&log)
        .ok()
        .and_then(|b| {
            String::from_utf8_lossy(&b)
                .lines()
                .last()
                .map(|l| format!(": {}", l.trim_start_matches("tablet: ")))
        })
        .unwrap_or_default();
    if tablet_core::transport::locked() {
        return Err(anyhow!(
            "a daemon is running that nobody can reach; `tablet restart --force` ends it"
        ));
    }
    Err(anyhow!(
        "the daemon did not start{said} (see {})",
        paths::tilde(&log)
    ))
}

fn open(toggle: bool, args: &Args) -> Result<i32> {
    let (cfg, _) = Config::load();
    // Ask the compositor first: the cursor is still on the icon.
    let hint = tablet_core::waybar::load_layout()
        .unwrap_or_default()
        .hint();
    let anchor = bar_anchor::anchor(&cfg.bar.namespace, hint, args.flag("--center"));
    ensure_daemon()?;
    tell_desktop();
    let tab = args.value("--tab").map(String::from);
    send(&if toggle {
        Request::Toggle { anchor, tab }
    } else {
        Request::Show { anchor, tab }
    })?;
    Ok(0)
}

/// Its own session, so restarting the bar does not take the daemon with
/// it.
#[cfg(unix)]
fn detach(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

/// No console window, and out of the console's process group, so closing
/// the terminal that started it does not end the daemon.
#[cfg(windows)]
fn detach(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
    cmd.creation_flags(0x0000_0008 | 0x0000_0200 | 0x0800_0000);
}

/// Runs `cmd` in place of this process. Windows has no exec, so there it
/// runs the command, waits, and exits with its status. Returns only when
/// the command cannot be run.
fn exec(cmd: &mut std::process::Command) -> std::io::Error {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.exec()
    }
    #[cfg(windows)]
    {
        match cmd.status() {
            Ok(s) => std::process::exit(s.code().unwrap_or(1)),
            Err(e) => e,
        }
    }
}

/// Runs the new `tablet bar` in this process after an upgrade replaced the
/// binary.
fn reexec_bar() {
    if let Some(exe) = paths::exe() {
        let err = exec(std::process::Command::new(exe).arg("bar"));
        eprintln!("tablet: cannot restart the bar module: {err}");
    }
}

/// How long the bar takes a daemon that says nothing at its word before it
/// asks whether it is still there.
const BAR_QUIET: Duration = Duration::from_secs(15);

fn bar() -> Result<i32> {
    use tablet_core::protocol::Next;
    let (cfg, _) = Config::load();
    let offline = serde_json::to_string(&tablet_core::bar::offline(&cfg))?;
    let mut out = std::io::stdout().lock();
    let mut last = String::new();
    let mut started: Option<std::time::Instant> = None;
    let mut print = |line: &str, last: &mut String| -> std::io::Result<()> {
        if line != last {
            writeln!(out, "{line}")?;
            out.flush()?;
            *last = line.to_string();
        }
        Ok(())
    };
    loop {
        if paths::exe_replaced() {
            reexec_bar();
        }
        match tablet_core::protocol::subscribe_bar(BAR_QUIET) {
            Ok(mut lines) => {
                tell_desktop();
                // What the daemon said last, for when it answers again.
                let mut said: Option<String> = None;
                loop {
                    match lines.next_line() {
                        Next::Line(l) => {
                            print(&l, &mut last)?;
                            said = Some(l);
                        }
                        Next::Quiet => {
                            if paths::exe_replaced() {
                                break;
                            }
                            // One that hangs knows nothing of the tunnel.
                            let up = tablet_core::protocol::request_within(
                                &Request::Ping,
                                Duration::from_secs(5),
                            )
                            .is_ok();
                            match (&said, up) {
                                (Some(l), true) => print(l, &mut last)?,
                                (None, true) => {}
                                (_, false) => print(&offline, &mut last)?,
                            }
                        }
                        Next::End => break,
                    }
                }
                if paths::exe_replaced() {
                    continue;
                }
            }
            Err(_) if started.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) => {
                started = Some(std::time::Instant::now());
                let _ = ensure_daemon();
                continue;
            }
            Err(_) => {}
        }
        print(&offline, &mut last)?;
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn snapshot() -> Option<Snapshot> {
    tablet_core::protocol::request(&Request::Snapshot)
        .ok()?
        .snapshot
        .map(|s| *s)
}

/// One profile in a line: `work  held 2h 14m · tun0 · vpn.example.com`.
fn profile_line(p: &ProfileView, t: f64) -> String {
    let mut s = format!("{:<10}{}", p.name, p.phase.label());
    match p.phase {
        Phase::Held | Phase::Stale | Phase::Reconnecting => {
            if let Some(at) = p.connected_at {
                s.push_str(&format!(" {}", span(t - at)));
            }
        }
        Phase::Off => {}
        _ => s.push_str(&format!(" since {}", when(p.since, t))),
    }
    if let Some(sess) = &p.session {
        if !sess.device.is_empty() {
            s.push_str(&format!(" \u{b7} {}", sess.device));
        }
        if !sess.server.is_empty() {
            s.push_str(&format!(" \u{b7} {}", sess.server));
        }
    }
    if p.default {
        s.push_str(" (default)");
    }
    s
}

fn status(json: bool) -> Result<i32> {
    ensure_daemon()?;
    let Some(s) = snapshot() else {
        println!(
            "{}",
            if json {
                "null"
            } else {
                "The Tablet daemon did not answer."
            }
        );
        return Ok(1);
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&s)?);
        return Ok(0);
    }
    let t = now();
    if s.unknown {
        println!("openvpn3 has not answered yet: what is off may be up.");
    }
    if s.profiles.is_empty() {
        println!(
            "No profiles yet: add a [[profile]] to {}.",
            paths::tilde(&paths::config_file())
        );
    }
    for p in &s.profiles {
        println!("{}", profile_line(p, t));
        if let Some(r) = &p.reason
            && p.phase != Phase::Held
        {
            println!("          {r}");
        }
        if let Some(c) = &p.checks {
            println!(
                "          checked {}: {}/{} probes answered{}",
                ago(t - c.at),
                c.probes.len() - c.failed(),
                c.probes.len(),
                p.health
                    .describe(c)
                    .map(|d| format!("; {d}"))
                    .unwrap_or_default()
            );
        }
        if p.signin_page {
            println!(
                "          a sign-in page is waiting: `tablet signin {}`",
                p.name
            );
        }
    }
    for o in &s.others {
        println!(
            "{:<10}{} \u{b7} {} (no profile)",
            "-",
            o.status.describe(),
            o.config_name
        );
    }
    for a in &s.asks {
        println!(
            "asking    {} wants {}: {}",
            if a.requester.is_empty() {
                "an agent"
            } else {
                &a.requester
            },
            a.profile,
            a.reason
        );
    }
    let client = if s.doctor.unsupported.is_some() {
        "vpn"
    } else {
        "openvpn3"
    };
    println!("{:<10}{}", client, s.doctor.summary());
    if let Some(e) = &s.config_error {
        println!("\nconfig: {e}");
    }
    Ok(0)
}

/// Asks for a check and returns the snapshot after it.
fn checked(profile: Option<String>) -> Result<Snapshot> {
    let r = tablet_core::protocol::request(&Request::Check { profile })?;
    match (r.error, r.snapshot) {
        (Some(e), _) => Err(anyhow!(e)),
        (None, Some(s)) => Ok(*s),
        (None, None) => Err(anyhow!("the daemon sent no snapshot")),
    }
}

fn check(profile: Option<String>) -> Result<i32> {
    ensure_daemon()?;
    let s = checked(profile.clone())?;
    let t = now();
    let mut bad = false;
    let shown: Vec<&ProfileView> = s
        .profiles
        .iter()
        .filter(|p| match &profile {
            Some(n) => &p.name == n,
            None => p.phase != Phase::Off,
        })
        .collect();
    if shown.is_empty() {
        println!("Nothing is connected.");
        return Ok(VPN_DOWN);
    }
    for p in shown {
        println!("{}", profile_line(p, t));
        if p.phase != Phase::Held {
            bad = true;
            if let Some(r) = &p.reason {
                println!("  {:<6}{r}", "why");
            }
        }
        if let Some(c) = &p.checks {
            bad |= p.health.degraded();
            if c.offline {
                println!("  {:<6}this machine has no default route", "fail");
            }
            let width = c.probes.iter().map(|p| p.target.len()).max().unwrap_or(0) + 2;
            for pr in &c.probes {
                let around = pr.bypasses(&c.device);
                println!(
                    "  {:<6}{:<width$}{}",
                    match (pr.ok, around) {
                        (true, false) => "ok",
                        (true, true) => "warn",
                        (false, _) => "fail",
                    },
                    pr.target,
                    if around {
                        format!(
                            "{} ms, but through {} and not {}",
                            pr.ms,
                            pr.via.as_deref().unwrap_or_default(),
                            c.device
                        )
                    } else if pr.ok {
                        format!("{} ms", pr.ms)
                    } else {
                        pr.error.clone().unwrap_or_default()
                    }
                );
            }
            if c.probes.is_empty() {
                println!("  {:<6}no probes: nothing proves the tunnel works", "info");
            }
            match (&c.dns, c.dns_missing.is_empty()) {
                (Some(d), true) => println!(
                    "  {:<6}DNS: {} \u{b7} {}",
                    "ok",
                    if d.servers.is_empty() {
                        "no resolvers".into()
                    } else {
                        d.servers.join(", ")
                    },
                    if d.domains.is_empty() {
                        "no domains".into()
                    } else {
                        d.domains.join(" ")
                    }
                ),
                (Some(_), false) => {
                    println!("  {:<6}DNS is missing {}", "fail", c.dns_missing.join(", "));
                }
                (None, _) => {}
            }
            if let Some(why) = &c.dns_unknown {
                println!("  {:<6}DNS was not checked: {why}", "info");
            }
            if c.dns_applied {
                println!("  {:<6}Tablet set the DNS itself", "note");
            }
            if let Some(e) = &c.dns_error {
                println!("  {:<6}setting the DNS failed: {e}", "fail");
            }
        }
        if let Some(sess) = &p.session {
            let quiet = p
                .silent_for
                .map(|q| format!(", nothing from the server for {}", span(q)))
                .unwrap_or_default();
            println!(
                "  {:<6}traffic: {} in, {} out, {} keepalive timeouts, {} reconnects{quiet}",
                match (p.silent_for, p.phase) {
                    (Some(_), _) => "warn",
                    (None, Phase::Held) => "ok",
                    _ => "info",
                },
                bytes(sess.stat("BYTES_IN") as f64),
                bytes(sess.stat("BYTES_OUT") as f64),
                sess.stat("KEEPALIVE_TIMEOUT"),
                sess.stat("N_RECONNECT"),
            );
        }
    }
    Ok(if bad { VPN_DOWN } else { 0 })
}

fn why(target: &str) -> Result<i32> {
    let (cfg, broken) = Config::load();
    if let Some(e) = broken {
        return Err(anyhow!(
            "the config is broken, so there is no telling which profile that needs: {e}"
        ));
    }
    let host = route::host_of(target);
    match route::why(&cfg, target) {
        Route::Unknown => {
            println!(
                "{host} is not under any profile's zones, so Tablet has nothing to say about it."
            );
            Ok(0)
        }
        Route::Outside { profile, note } => {
            println!("{host} does not go through {profile}: {note}");
            Ok(0)
        }
        Route::Through { profiles, zone } => {
            let _ = ensure_daemon();
            let Some(s) = snapshot() else {
                println!(
                    "{host} needs {} (zone {zone}); the Tablet daemon did not answer.",
                    profiles.join(" or ")
                );
                return Ok(1);
            };
            let views: Vec<&ProfileView> = profiles.iter().filter_map(|n| s.profile(n)).collect();
            let Some(p) = views
                .iter()
                .find(|v| v.phase == Phase::Held)
                .or_else(|| views.iter().find(|v| v.default))
                .or_else(|| views.first())
            else {
                println!(
                    "{host} needs {} (zone {zone}); the daemon does not know it (yet).",
                    profiles.join(" or ")
                );
                return Ok(1);
            };
            // A verdict about a tunnel that is up comes from looking now.
            let p = if p.phase == Phase::Held {
                checked(Some(p.name.clone()))?
                    .profile(&p.name)
                    .cloned()
                    .unwrap_or_default()
            } else {
                (*p).clone()
            };
            let tunnels: Vec<&str> = s
                .profiles
                .iter()
                .filter_map(|p| p.session.as_ref().map(|x| x.device.as_str()))
                .collect();
            let offline = tablet_core::checks::offline(&tunnels);
            let (text, code) = verdict(&host, &p, offline, now());
            println!(
                "{host} needs {} (zone {zone}). {text}",
                profiles.join(" or ")
            );
            Ok(code)
        }
    }
}

/// What to say about a host that needs `p`, and the exit status: 75 when
/// the VPN (or this machine's network) is why it would fail.
fn verdict(host: &str, p: &ProfileView, offline: bool, t: f64) -> (String, i32) {
    use tablet_core::checks::Health;
    let name = &p.name;
    if offline && !p.usable {
        return (
            format!(
                "{name} is {}, and this machine has no network (no default route). Neither the VPN nor the service is to blame.",
                p.phase.label()
            ),
            VPN_DOWN,
        );
    }
    let count = p
        .checks
        .as_ref()
        .map(|c| {
            format!(
                "{}/{} probes answered {}",
                c.probes.len() - c.failed(),
                c.probes.len(),
                ago(t - c.at)
            )
        })
        .unwrap_or_default();
    let missing = || {
        p.checks
            .as_ref()
            .map(|c| c.dns_missing.join(", "))
            .unwrap_or_default()
    };
    let own = p.checks.as_ref().and_then(|c| {
        c.probes.iter().find(|pr| {
            tablet_core::checks::parse_target(&pr.target)
                .is_ok_and(|(h, _)| h.eq_ignore_ascii_case(host))
        })
    });
    match p.phase {
        Phase::Held if !p.usable => (
            match p.health {
                Health::Unchecked => format!("{name} is connected, but not checked yet."),
                Health::Dns => format!(
                    "{name} is connected, but its DNS is missing {}, and the names of its probes do not resolve. This is the VPN's DNS, not the service.",
                    missing()
                ),
                _ => format!(
                    "{name} says it is connected, but {count}. This is most likely the VPN, not the service."
                ),
            },
            VPN_DOWN,
        ),
        Phase::Held => {
            let text = match (own, p.health) {
                (Some(pr), Health::Partial) if !pr.ok => format!(
                    "{name} is connected and {count}, but {} did not answer ({}). The tunnel works: look at the service.",
                    pr.target,
                    pr.error.as_deref().unwrap_or("no answer")
                ),
                (_, Health::Unchecked) if count.is_empty() || count.starts_with("0/0") => format!(
                    "{name} is connected. It has no probes, so Tablet cannot confirm that it works."
                ),
                (_, Health::Unchecked) => format!(
                    "{name} is connected and {count}, but Tablet cannot tell that they went through it."
                ),
                (_, Health::Bypassed) => format!(
                    "{name} is connected, but its probes answer without going through it, so they do not confirm that it works."
                ),
                (_, Health::Dns) => format!(
                    "{name} is connected and {count}, but its DNS is missing {}. If {host} does not resolve, that is why.",
                    missing()
                ),
                _ => format!("{name} is connected, {count}. If {host} fails, look at the service."),
            };
            let code = if p.health == Health::Dns { VPN_DOWN } else { 0 };
            (text, code)
        }
        Phase::Off => (
            format!(
                "{name} is not connected. This is the VPN, not the service: `tablet need {name} -- <command>` asks for it."
            ),
            VPN_DOWN,
        ),
        ph => (
            format!(
                "{name} is {} since {}{}. This is the VPN, not the service.",
                ph.label(),
                when(p.since, t),
                p.reason
                    .as_deref()
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default()
            ),
            VPN_DOWN,
        ),
    }
}

/// The nearest ancestor that is not a shell or a wrapper: the agent or
/// program that ran `tablet need`. Read from `/proc`, so empty on other
/// platforms.
#[cfg(not(target_os = "linux"))]
fn requester() -> String {
    String::new()
}

/// The nearest ancestor that is not a shell or a wrapper: the agent or
/// program that ran `tablet need`.
#[cfg(target_os = "linux")]
fn requester() -> String {
    const SKIP: [&str; 10] = [
        "sh", "bash", "zsh", "fish", "dash", "nu", "env", "timeout", "sudo", "tablet",
    ];
    let mut pid = std::os::unix::process::parent_id();
    for _ in 0..6 {
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        let comm = comm.trim().to_string();
        if comm.is_empty() {
            break;
        }
        if !SKIP.contains(&comm.as_str()) {
            return comm;
        }
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let Some(ppid) = stat
            .rfind(')')
            .and_then(|i| stat[i + 1..].split_whitespace().nth(1))
            .and_then(|p| p.parse::<u32>().ok())
        else {
            break;
        };
        if ppid <= 1 {
            break;
        }
        pid = ppid;
    }
    String::new()
}

#[derive(Debug, PartialEq)]
struct NeedArgs {
    profile: Option<String>,
    reason: String,
    timeout: u64,
    command: Vec<String>,
}

fn parse_need(args: &[String]) -> Result<NeedArgs> {
    let usage = || anyhow!("what to run goes after `--`");
    let split = args.iter().position(|a| a == "--").ok_or_else(usage)?;
    let (opts, command) = (&args[..split], &args[split + 1..]);
    if command.is_empty() {
        return Err(usage());
    }
    let mut out = NeedArgs {
        profile: None,
        reason: String::new(),
        timeout: 300,
        command: command.to_vec(),
    };
    let mut it = opts.iter();
    while let Some(a) = it.next() {
        let (name, inline) = match a.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| it.next().cloned());
        match name {
            "--reason" => out.reason = value().ok_or_else(|| anyhow!("--reason needs a value"))?,
            "--timeout" => {
                out.timeout = value()
                    .and_then(|t| t.parse().ok())
                    .ok_or_else(|| anyhow!("--timeout takes a number of seconds"))?
            }
            s if s.starts_with('-') => return Err(anyhow!("unknown option `{s}`")),
            s if out.profile.is_none() => out.profile = Some(s.to_string()),
            _ => return Err(usage()),
        }
    }
    Ok(out)
}

fn need(args: &[String]) -> Result<i32> {
    // `--help` after `--` is the command's own.
    if args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--help" || a == "-h")
    {
        print!("{}", help_for("need"));
        return Ok(0);
    }
    let n = match parse_need(args) {
        Ok(n) => n,
        Err(e) => return Ok(misused("need", &format!("{e:#}"))),
    };
    let profile = match n.profile.clone() {
        Some(p) => p,
        None => default_name()?,
    };
    ensure_daemon()?;
    let Some(snap) = snapshot() else {
        eprintln!("tablet: the daemon did not answer, so the command did not run");
        return Ok(VPN_DOWN);
    };
    let Some(view) = snap.profile(&profile) else {
        return Err(anyhow!(unknown_profile(&snap, &profile)));
    };
    if !view.usable {
        eprintln!(
            "tablet: {profile} is {}; {}",
            view.phase.label(),
            if view.phase == Phase::Held {
                "waiting for its checks"
            } else {
                "asking on the bar (the lamp is amber)"
            }
        );
        let timeout = n.timeout.clamp(1, 3600);
        let asked = tablet_core::protocol::request_for(
            &Request::Ask {
                profile: profile.clone(),
                reason: n.reason.clone(),
                command: n.command.join(" "),
                cwd: std::env::current_dir()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default(),
                requester: requester(),
                timeout,
            },
            Duration::from_secs(timeout + 10),
        );
        let r = match asked {
            Ok(r) => r,
            Err(e) => {
                eprintln!(
                    "tablet: the daemon went away while asking ({e:#}), so the command did not run"
                );
                return Ok(VPN_DOWN);
            }
        };
        if let Some(e) = r.error {
            eprintln!(
                "tablet: {profile} is not connected ({e}). The command needs the VPN, so it did not run."
            );
            return Ok(VPN_DOWN);
        }
        eprintln!(
            "tablet: {profile} is connected; running {}",
            n.command.join(" ")
        );
    }
    let err = exec(std::process::Command::new(&n.command[0]).args(&n.command[1..]));
    Err(anyhow!("cannot run {}: {err}", n.command[0]))
}

/// Which profiles there are, for someone who named another.
fn unknown_profile(s: &Snapshot, name: &str) -> String {
    if let Some(e) = &s.config_error {
        return format!("there is no profile `{name}`, and the config is broken: {e}");
    }
    let names: Vec<&str> = s.profiles.iter().map(|p| p.name.as_str()).collect();
    if names.is_empty() {
        format!(
            "there is no profile `{name}`; {} has none",
            paths::tilde(&paths::config_file())
        )
    } else {
        format!(
            "there is no profile `{name}`; there is {}",
            names.join(", ")
        )
    }
}

fn history(count: usize) -> Result<i32> {
    let bytes = std::fs::read(paths::history_file()).unwrap_or_default();
    let entries = tablet_core::model::read_history(&bytes);
    if entries.is_empty() {
        println!("Nothing has happened yet.");
    }
    let t = now();
    for e in entries.iter().rev().take(count) {
        println!(
            "{:<18}{:<10}{:<14}{}",
            when(e.at, t),
            if e.profile.is_empty() {
                "openvpn3"
            } else {
                &e.profile
            },
            tablet_core::text::happened(&e.what),
            e.detail
        );
    }
    Ok(0)
}

fn report(ok: Option<bool>, what: &str, detail: &str) {
    let tag = match ok {
        Some(true) => "ok  ",
        Some(false) => "fail",
        None => "info",
    };
    if detail.is_empty() {
        println!("{tag} {what}");
    } else {
        println!("{tag} {what}: {detail}");
    }
}

#[cfg(target_os = "linux")]
fn on_path(program: &str) -> Option<std::path::PathBuf> {
    if program.contains('/') {
        let p = paths::expand(program);
        return p.exists().then_some(p);
    }
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| std::path::Path::new(d).join(program))
        .find(|p| p.is_file())
}

/// openvpn3, its libraries and services, the system bus and
/// systemd-resolved. Returns whether something failed.
#[cfg(target_os = "linux")]
fn doctor_client(cfg: &Config) -> bool {
    use crate::driver::dbus;
    let mut failed = false;
    let cmd = cfg
        .openvpn3
        .command
        .split_whitespace()
        .next()
        .unwrap_or("openvpn3")
        .to_string();
    match on_path(&cmd) {
        Some(p) => report(Some(true), "openvpn3", &p.display().to_string()),
        None => {
            failed = true;
            report(
                Some(false),
                "openvpn3",
                &format!("`{cmd}` is not installed or not on PATH"),
            );
        }
    }
    let found = tablet_core::doctor::examine(&cfg.doctor, now());
    if found.broken() {
        failed = true;
        report(Some(false), "libraries", &found.summary());
        if cfg.doctor.repair.trim().is_empty() {
            report(
                None,
                "repair",
                "rebuild or reinstall openvpn3 (an AUR build: `paru -S --rebuild openvpn3`), or set doctor.repair",
            );
        } else {
            report(
                None,
                "repair",
                &format!(
                    "`tablet doctor --repair` runs `{}`",
                    cfg.doctor.repair.trim()
                ),
            );
        }
    } else if found.checked == 0 && !found.not_installed {
        report(None, "libraries", &found.summary());
    } else if !found.not_installed {
        report(
            Some(true),
            "libraries",
            &format!(
                "all {} openvpn3 binaries find their libraries",
                found.checked
            ),
        );
    }
    if !found.outdated.is_empty() {
        report(
            None,
            "services",
            &format!(
                "{} run a replaced binary; they restart when idle, or with `sudo pkill -f openvpn3-service-`",
                found.outdated.join(", ")
            ),
        );
    }
    match dbus::connect() {
        Ok(conn) => {
            let mgr = dbus::has_owner(&conn, tablet_core::openvpn::BUS);
            report(
                None,
                "session manager",
                if mgr {
                    "running"
                } else {
                    "not running (openvpn3 starts it with the first session)"
                },
            );
            let resolved = dbus::has_owner(&conn, dbus::RESOLVED);
            report(
                resolved.then_some(true),
                "systemd-resolved",
                if resolved {
                    "running: the tunnel's DNS can be checked"
                } else {
                    "not running: DNS checks are skipped"
                },
            );
        }
        Err(e) => {
            failed = true;
            report(Some(false), "system bus", &format!("{e:#}"));
        }
    }
    if cfg.profiles.iter().any(|p| p.apply_dns) {
        let found = |dir: &str| {
            std::path::Path::new(dir)
                .join("50-tablet.rules")
                .try_exists()
        };
        let looked = [
            found("/etc/polkit-1/rules.d"),
            found("/usr/share/polkit-1/rules.d"),
        ];
        let (ok, text) = if looked.iter().any(|l| matches!(l, Ok(true))) {
            (Some(true), "installed: Tablet may set the tunnel's DNS")
        } else if looked.iter().any(|l| l.is_err()) {
            (
                None,
                "only root may look in /etc/polkit-1/rules.d; `sudo ls` there shows whether 50-tablet.rules is installed",
            )
        } else {
            (
                Some(false),
                "apply_dns is on but packaging/polkit/50-tablet.rules is not installed",
            )
        };
        failed |= ok == Some(false);
        report(ok, "polkit rule", text);
    }
    failed
}

#[cfg(not(target_os = "linux"))]
fn doctor_client(cfg: &Config) -> bool {
    let found = crate::driver::open()
        .map(|d| d.examine(&cfg.doctor, now()).summary())
        .unwrap_or_else(|e| format!("{e:#}"));
    report(Some(false), "VPN driver", &found);
    true
}

/// The Linux desktop pieces: the compositor, waybar and the drawer. Returns
/// whether something failed.
#[cfg(target_os = "linux")]
fn doctor_desktop() -> bool {
    let mut failed = false;
    match bar_anchor::compositor() {
        Some("Hyprland") => report(
            Some(true),
            "compositor",
            "Hyprland: the drawer opens from the clicked icon",
        ),
        Some(wm) => report(
            Some(true),
            "compositor",
            &format!("{wm}: the drawer opens on the clicked bar"),
        ),
        None => report(
            None,
            "compositor",
            "not Hyprland, sway or niri; the drawer opens centered",
        ),
    }
    match tablet_core::waybar::config_path() {
        Some(p) => {
            let text = tablet_core::waybar::config_text(&p);
            let runs = text.contains("tablet bar");
            failed |= !runs;
            // Defining the module is not showing it.
            let listed = text.matches("\"custom/tablet\"").count() > 1;
            report(
                match (runs, listed) {
                    (true, true) => Some(true),
                    (true, false) => None,
                    (false, _) => Some(false),
                },
                "waybar config",
                &format!(
                    "{}: {}",
                    paths::tilde(&p),
                    match (runs, listed) {
                        (true, true) => "runs `tablet bar` and lists \"custom/tablet\"",
                        (true, false) =>
                            "runs `tablet bar`, but \"custom/tablet\" is in no modules list",
                        (false, _) => "no module runs `tablet bar`",
                    }
                ),
            );
            if text.contains("tablet flip") {
                report(
                    None,
                    "waybar config",
                    "`tablet flip` is gone; a click runs `tablet toggle` (README, Waybar)",
                );
            }
        }
        None => report(None, "waybar config", "not found"),
    }
    let board = paths::exe()
        .and_then(|e| e.parent().map(|d| d.join("tablet-board")))
        .filter(|p| p.exists());
    match board {
        Some(p) => report(Some(true), "drawer", &p.display().to_string()),
        None => report(
            None,
            "drawer",
            "tablet-board not next to tablet; it must be on PATH",
        ),
    }
    failed
}

#[cfg(not(target_os = "linux"))]
fn doctor_desktop() -> bool {
    report(
        None,
        "drawer",
        "the waybar module and the drawer are Linux only; use the CLI here",
    );
    false
}

fn doctor(repair: bool) -> Result<i32> {
    if repair {
        return command(Request::Repair);
    }
    let mut failed = false;
    let (cfg, err) = Config::load();
    match err {
        Some(e) => {
            failed = true;
            report(Some(false), "config", &e);
        }
        None if paths::config_file().exists() => report(
            Some(true),
            "config",
            &format!(
                "{}, {} profile{}",
                paths::tilde(&paths::config_file()),
                cfg.profiles.len(),
                if cfg.profiles.len() == 1 { "" } else { "s" }
            ),
        ),
        None => report(
            None,
            "config",
            &format!(
                "no {} yet: write a [[profile]] with a name and an ovpn file there (packaging/examples/config.toml shows every key)",
                paths::tilde(&paths::config_file())
            ),
        ),
    }
    for p in &cfg.profiles {
        let path = p.ovpn_path();
        let ok = path.exists();
        failed |= !ok;
        report(
            Some(ok),
            &format!("profile {}", p.name),
            &if ok {
                paths::tilde(&path)
            } else {
                format!("{} does not exist", paths::tilde(&path))
            },
        );
    }
    failed |= doctor_client(&cfg);
    let alive = tablet_core::transport::daemon_alive();
    let answers = alive && daemon_answers();
    let lost = !alive && tablet_core::transport::locked();
    failed |= (alive && !answers) || lost;
    report(
        match (alive, answers) {
            (false, _) if lost => Some(false),
            (false, _) => None,
            (true, ok) => Some(ok),
        },
        "daemon",
        match (alive, answers) {
            (false, _) if lost => "running, but its socket is gone (`tablet restart --force`)",
            (false, _) => "not running (`tablet bar` or a command starts it)",
            (true, true) => "running",
            (true, false) => "running, but it does not answer (`tablet restart --force`)",
        },
    );
    failed |= doctor_desktop();
    Ok(if failed { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// Every command and flag in the usage, from its `  tablet ...` lines.
    fn usage_words() -> Vec<String> {
        let mut words = vec![];
        for line in HELP.lines() {
            let Some(rest) = line.strip_prefix("  tablet ") else {
                continue;
            };
            let mut synopsis = rest.split("  ").next().unwrap_or_default().to_string();
            while let (Some(a), Some(b)) = (synopsis.find('<'), synopsis.find('>')) {
                if b < a {
                    break;
                }
                synopsis.replace_range(a..=b, "");
            }
            // A bare word in brackets stands for a value (`[profile]`).
            let mut inside = false;
            let mut word = String::new();
            for c in synopsis.chars().chain([' ']) {
                if c.is_ascii_lowercase() || c == '-' {
                    word.push(c);
                    continue;
                }
                let w = std::mem::take(&mut word);
                if !w.is_empty() && w != "--" && (!inside || w.starts_with('-')) {
                    words.push(w);
                }
                inside = match c {
                    '[' => true,
                    ']' => false,
                    _ => inside,
                };
            }
        }
        words
    }

    #[test]
    fn completions_and_man_page_know_every_command() {
        let words = usage_words();
        assert!(words.iter().any(|w| w == "need"));
        assert!(words.iter().any(|w| w == "--reason"));
        for (file, text) in [
            (
                "tablet.bash",
                include_str!("../../../packaging/completions/tablet.bash"),
            ),
            (
                "_tablet",
                include_str!("../../../packaging/completions/_tablet"),
            ),
            (
                "tablet.fish",
                include_str!("../../../packaging/completions/tablet.fish"),
            ),
            ("tablet.1", include_str!("../../../packaging/man/tablet.1")),
        ] {
            let mut text = text.replace("\\-", "-");
            for font in ["\\fB", "\\fI", "\\fP", "\\fR"] {
                text = text.replace(font, " ");
            }
            // fish writes `-l all` for `--all`.
            let has = |w: &str| match w.strip_prefix("--") {
                Some(long) if file == "tablet.fish" => text.contains(&format!("-l {long} ")),
                Some(_) => text
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                    .any(|x| x == w),
                None => text
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                    .any(|x| x == w),
            };
            for w in &words {
                assert!(has(w), "{file} does not mention `{w}`");
            }
        }
    }

    fn parsed(command: &str, args: &[&str]) -> Result<Args, String> {
        parse(
            SPECS.iter().find(|x| x.names.contains(&command)).unwrap(),
            &s(args),
        )
    }

    #[test]
    fn help_and_mistakes_never_run_a_command() {
        for c in ["connect", "disconnect", "reconnect", "restart", "ack"] {
            assert!(parsed(c, &["--help"]).unwrap().help, "{c}");
            assert!(parsed(c, &["work", "-h"]).unwrap().help, "{c}");
            assert!(parsed(c, &["--version"]).is_err(), "{c}");
        }
        assert!(parsed("disconnect", &["--al"]).is_err());
        assert!(parsed("connect", &["work", "lab"]).is_err());
        assert!(parsed("status", &["--jsn"]).is_err());
        assert!(parsed("status", &["work"]).is_err());
        assert!(parsed("history", &["--count"]).is_err());
        assert!(run(&s(&["bogus"])).is_ok_and(|c| c == USAGE));
        assert!(run(&s(&["history", "--count", "abc"])).is_ok_and(|c| c == USAGE));
        assert!(run(&s(&["disconnect", "--all", "work"])).is_ok_and(|c| c == USAGE));
        assert!(run(&s(&["need", "work"])).is_ok_and(|c| c == USAGE));
    }

    #[test]
    fn command_arguments() {
        let a = parsed("disconnect", &["--all"]).unwrap();
        assert!(a.flag("--all") && a.positional.is_none());
        let a = parsed("connect", &["work"]).unwrap();
        assert_eq!(a.positional.as_deref(), Some("work"));
        let a = parsed("history", &["--count=5"]).unwrap();
        assert_eq!(a.value("--count"), Some("5"));
        let a = parsed("history", &["-n", "5"]).unwrap();
        assert_eq!(a.value("-n"), Some("5"));
    }

    #[test]
    fn every_command_has_help_and_a_spec() {
        for s in SPECS {
            assert!(
                help_for(s.names[0]).contains(s.names[0]),
                "{} is not in the usage",
                s.names[0]
            );
        }
        assert!(help_for("disconnect").contains("--all"));
        assert!(!help_for("connect").contains("--all"));
        assert!(help_for("need").contains("exit 75"));
        assert!(help_for("nothing").is_empty());
    }

    #[test]
    fn verdicts() {
        use tablet_core::checks::{Health, Probe, Report};
        let probe = |target: &str, ok: bool| Probe {
            target: target.into(),
            ok,
            ..Default::default()
        };
        let view = |r: Report| {
            let health = r.health();
            ProfileView {
                name: "work".into(),
                phase: Phase::Held,
                usable: match health {
                    Health::Failing => false,
                    Health::Dns => r.answered(),
                    _ => true,
                },
                health,
                checks: Some(r),
                ..Default::default()
            }
        };
        let held = |probes: Vec<Probe>| {
            view(Report {
                probes,
                device: "tun0".into(),
                ..Default::default()
            })
        };
        let say = |p: &ProfileView| verdict("wiki.corp.example.com", p, false, 0.0);
        let (text, code) = say(&held(vec![probe("wiki.corp.example.com", true)]));
        assert!(text.contains("look at the service") && code == 0, "{text}");
        // Its own probe failing is the service; all of them failing is not.
        let (text, code) = say(&held(vec![
            probe("git.corp.example.com:22", true),
            probe("wiki.corp.example.com", false),
        ]));
        assert!(text.contains("look at the service") && code == 0, "{text}");
        let (text, code) = say(&held(vec![probe("git.corp.example.com:22", false)]));
        assert!(text.contains("the VPN") && code == VPN_DOWN, "{text}");
        // What answers around the tunnel is no evidence for it.
        let mut around = probe("www.example.com", true);
        around.via = Some("wlan0".into());
        let (text, code) = say(&held(vec![around, probe("wiki.corp.example.com", false)]));
        assert!(text.contains("the VPN") && code == VPN_DOWN, "{text}");
        // DNS that is missing something is the VPN's, whether or not its
        // probes get by without it.
        for ok in [true, false] {
            let mut pr = probe("git.corp.example.com:22", ok);
            pr.lookup = !ok;
            let (text, code) = say(&view(Report {
                probes: vec![pr],
                device: "tun0".into(),
                dns_missing: vec!["zone corp.example.com".into()],
                ..Default::default()
            }));
            assert!(
                text.contains("zone corp.example.com") && code == VPN_DOWN,
                "{text}"
            );
        }
        // Nor is an answer nobody saw go through it.
        let mut blind = held(vec![probe("wiki.corp.example.com", true)]);
        blind.health = Health::Unchecked;
        let (text, code) = say(&blind);
        assert!(text.contains("cannot tell") && code == 0, "{text}");
        // No probes is no evidence.
        let (text, code) = say(&held(vec![]));
        assert!(text.contains("cannot confirm") && code == 0, "{text}");
        assert!(!text.contains("look at the service"));
        let off = ProfileView {
            name: "work".into(),
            ..Default::default()
        };
        assert_eq!(say(&off).1, VPN_DOWN);
        let (text, _) = verdict("wiki.corp.example.com", &off, true, 0.0);
        assert!(text.contains("no network"), "{text}");
    }

    #[test]
    fn how_a_connect_ends() {
        let p = |phase, usable| ProfileView {
            name: "work".into(),
            phase,
            usable,
            reason: Some("the server refused the sign-in".into()),
            ..Default::default()
        };
        assert_eq!(outcome(&p(Phase::Held, true)).unwrap().1, 0);
        for phase in [Phase::Failed, Phase::Dropped, Phase::Stale, Phase::Off] {
            let (text, code) = outcome(&p(phase, false)).unwrap();
            assert_eq!(code, VPN_DOWN);
            assert!(text.contains("refused the sign-in"), "{text}");
        }
        for phase in [Phase::Starting, Phase::SignIn, Phase::Held] {
            assert_eq!(outcome(&p(phase, false)), None, "{phase:?}");
        }
    }

    #[test]
    fn the_default_profile_is_the_daemons() {
        let mut s = Snapshot {
            config_error: Some("unknown field `zone`".into()),
            profiles: vec![ProfileView {
                name: "work".into(),
                default: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(default_of(&s).unwrap(), "work", "a typo changes nothing");
        s.profiles.clear();
        let e = default_of(&s).unwrap_err().to_string();
        assert!(e.contains("unknown field"), "{e}");
        s.config_error = None;
        assert!(
            default_of(&s)
                .unwrap_err()
                .to_string()
                .contains("no profiles yet")
        );
    }

    #[test]
    fn need_arguments() {
        assert_eq!(
            parse_need(&s(&["work", "--reason", "nexus", "--", "mvn", "verify"])).unwrap(),
            NeedArgs {
                profile: Some("work".into()),
                reason: "nexus".into(),
                timeout: 300,
                command: s(&["mvn", "verify"])
            }
        );
        assert_eq!(
            parse_need(&s(&["--timeout", "30", "--", "curl", "-s", "--", "x"])).unwrap(),
            NeedArgs {
                profile: None,
                reason: String::new(),
                timeout: 30,
                command: s(&["curl", "-s", "--", "x"])
            }
        );
        let n = parse_need(&s(&["--timeout=60", "--reason=a=b", "--", "x"])).unwrap();
        assert_eq!((n.timeout, n.reason.as_str()), (60, "a=b"));
        assert!(parse_need(&s(&["--timeout=soon", "--", "x"])).is_err());
        assert!(parse_need(&s(&["work"])).is_err());
        assert!(parse_need(&s(&["work", "--"])).is_err());
        assert!(parse_need(&s(&["--bogus", "--", "x"])).is_err());
        assert!(parse_need(&s(&["a", "b", "--", "x"])).is_err());
    }
}
