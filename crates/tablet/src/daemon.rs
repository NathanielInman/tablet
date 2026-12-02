//! The daemon: follows the VPN client's sessions through its driver
//! (openvpn3 on the system bus, on Linux), checks that a connected tunnel
//! actually works, keeps an eye on the client's own health, serves the
//! socket, feeds the bar module, and starts the drawer the first time it is
//! asked for.
//!
//! The driver signals sessions coming, going and changing. openvpn3 does
//! not promise to send every status change to every listener, so while a
//! session exists its properties are also read every few seconds (one D-Bus
//! call each); with no session nothing is read, and openvpn3 is never
//! started just to be asked. Every D-Bus call, probe and command runs on a
//! helper thread or a client's connection thread, never under the lock that
//! feeds the bar.

use crate::driver::{self, Driver, Signal};
use anyhow::{Result, anyhow};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tablet_core::checks::{self, Report};
use tablet_core::config::Config;
use tablet_core::model::{Ask, Entry, Phase, Red};
use tablet_core::protocol::{Event, Reply, Request, SubKind};
use tablet_core::state::{Checking, Effect, Model};
use tablet_core::transport::{Guard, Listener, Stream};
use tablet_core::{now, paths};

/// How often a session's properties are read while one exists.
const WATCH_EVERY: Duration = Duration::from_secs(5);
/// How long after connecting (or coming back) the first check waits, so
/// the tunnel's routes and DNS are in place.
const FIRST_CHECK: Duration = Duration::from_secs(4);
/// How soon a failed check is repeated before the tunnel counts as stale.
const RECHECK: Duration = Duration::from_secs(15);
/// How often `/etc/ld.so.cache` is looked at for a library update.
const DOCTOR_EVERY: Duration = Duration::from_secs(60);
/// History lines kept on disk.
const HISTORY_KEEP: usize = 500;

struct State {
    m: Model,
    boards: Vec<Sub>,
    bars: Vec<Sub>,
    /// A show the drawer has not received yet because it is still starting.
    pending: Option<Event>,
    board_started: Option<Instant>,
    /// When each profile is due a check.
    due: HashMap<String, Instant>,
    /// Settled agent requests, waiting for their connection to pick them up.
    resolved: HashMap<u64, Result<(), String>>,
    /// The DNS change that was refused for each profile, and why.
    refused_dns: HashMap<String, (String, String)>,
    /// Each profile's running `session-start`.
    children: HashMap<String, Running>,
    /// Each profile's running check, by its number, and what it is of.
    checking: HashMap<String, (u64, Checking)>,
    checks: u64,
    /// The desktop of whoever clicked last, for what is started on it: the
    /// daemon may have been started somewhere without one.
    desktop: BTreeMap<String, String>,
}

/// A `session-start` under way.
struct Running {
    id: u64,
    child: Arc<Mutex<std::process::Child>>,
}

/// Something for the disk, done by [`keeper`]: the state lock feeds the bar
/// and is never held for a write.
enum Keep {
    History(Entry),
    Red(Vec<Red>),
}

/// Writes what is to be kept, in order.
fn keeper(rx: std::sync::mpsc::Receiver<Keep>) {
    for k in rx {
        match k {
            Keep::History(e) => append_history(&e),
            Keep::Red(red) => keep_red(&red),
        }
    }
}

pub struct Daemon {
    keep: std::sync::mpsc::Sender<Keep>,
    state: Mutex<State>,
    cv: Condvar,
    driver: Box<dyn Driver>,
    dirty: Mutex<Dirty>,
    dirty_cv: Condvar,
    /// The socket this daemon listens on, to notice that it is gone.
    socket: Option<(u64, u64)>,
}

type Shared = Arc<Daemon>;

impl Daemon {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn send_line(s: &mut Stream, line: &str) -> bool {
    s.write_all(line.as_bytes())
        .and_then(|_| s.write_all(b"\n"))
        .and_then(|_| s.flush())
        .is_ok()
}

/// Lines a subscriber may fall behind by before it counts as stuck.
const SUB_QUEUE: usize = 64;

/// A bar or drawer subscription. Its own thread writes to the socket, so a
/// reader that stops reading never holds up the state lock.
struct Sub {
    tx: std::sync::mpsc::SyncSender<String>,
    writer: std::thread::JoinHandle<()>,
    /// The same connection, to notice that the reader is gone while there
    /// is nothing to write to it.
    peer: Option<Stream>,
}

impl Sub {
    fn new(mut s: Stream) -> Sub {
        let peer = s.try_clone().ok();
        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(SUB_QUEUE);
        let writer = std::thread::spawn(move || {
            for line in rx {
                if !send_line(&mut s, &line) {
                    break;
                }
            }
        });
        Sub { tx, writer, peer }
    }

    fn gone(&self) -> bool {
        self.peer
            .as_ref()
            .is_some_and(tablet_core::transport::hung_up)
    }

    fn send(&self, line: &str) -> bool {
        self.tx.try_send(line.to_string()).is_ok()
    }

    fn finish(self) {
        let Sub { tx, writer, .. } = self;
        drop(tx);
        let _ = writer.join();
    }
}

fn broadcast(subs: &mut Vec<Sub>, line: &str) -> usize {
    subs.retain(|s| s.send(line));
    subs.len()
}

fn event_line(e: &Event) -> String {
    serde_json::to_string(e).unwrap_or_default()
}

fn load_history() -> Vec<Entry> {
    let bytes = std::fs::read(paths::history_file()).unwrap_or_default();
    let mut v = tablet_core::model::read_history(&bytes);
    if v.len() > HISTORY_KEEP {
        v.drain(..v.len() - HISTORY_KEEP);
        // Rewrite the file shorter, once, at start.
        let body: String = v
            .iter()
            .filter_map(|e| serde_json::to_string(e).ok())
            .map(|l| l + "\n")
            .collect();
        let _ = std::fs::write(paths::history_file(), body);
    }
    v
}

fn append_history(e: &Entry) {
    let _ = paths::private_dir(&paths::state_dir());
    if let Ok(mut f) = paths::append(&paths::history_file())
        && let Ok(line) = serde_json::to_string(e)
    {
        let _ = writeln!(f, "{line}");
    }
    log!(
        "tablet: {}{}{}",
        if e.profile.is_empty() {
            String::new()
        } else {
            format!("{}: ", e.profile)
        },
        e.what,
        if e.detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", e.detail)
        }
    );
}

fn load_red() -> Vec<Red> {
    std::fs::read_to_string(paths::red_file())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn keep_red(red: &[Red]) {
    let tmp = paths::red_file().with_extension("tmp");
    let write = || -> std::io::Result<()> {
        paths::private_dir(&paths::state_dir())?;
        let _ = std::fs::remove_file(&tmp);
        paths::append(&tmp)?.write_all(serde_json::to_string(red)?.as_bytes())?;
        std::fs::rename(&tmp, paths::red_file())
    };
    if let Err(e) = write() {
        log!("tablet: remembering what is red: {e}");
    }
}

/// Tells the drawer to exit and exits: a restart, or an upgrade replaced
/// this binary. Bars see their stream end and start the new daemon.
fn retire(st: &mut State) -> ! {
    // A start with no session yet would come up behind the next daemon's
    // back. One that has a session goes on (its sign-in may be waiting).
    for (profile, r) in st.children.drain() {
        if st.m.starting(&profile, r.id) {
            let _ = lock(&r.child).kill();
        }
    }
    let quit = event_line(&Event::Quit);
    for b in std::mem::take(&mut st.boards) {
        b.send(&quit);
        b.finish();
    }
    tablet_core::transport::leave();
    log!("tablet: exiting");
    std::process::exit(0)
}

/// No connect is under way, so exiting leaves nothing half done.
fn idle(st: &State) -> bool {
    st.children.is_empty() && !st.m.any_start()
}

/// Recomputes the snapshot and pushes whatever changed.
fn refresh(d: &Shared, st: &mut State) {
    // An upgrade waits for a start under way, and for what it ends first.
    if idle(st) && paths::exe_replaced() {
        retire(st);
    }
    st.m.set_clock(now() - mono());
    let effects = st.m.refresh(mono());
    carry_out(d, st, effects);
    let ev = event_line(&Event::Snapshot {
        snapshot: Box::new(st.m.snap.clone()),
    });
    broadcast(&mut st.boards, &ev);
}

fn carry_out(d: &Shared, st: &mut State, effects: Vec<Effect>) {
    for e in effects {
        match e {
            Effect::Bar(line) => {
                broadcast(&mut st.bars, &line);
            }
            Effect::History(h) => {
                let _ = d.keep.send(Keep::History(h));
            }
            Effect::Red(red) => {
                let _ = d.keep.send(Keep::Red(red));
            }
            Effect::Check(p) => {
                st.due.insert(p, Instant::now() + FIRST_CHECK);
                d.cv.notify_all();
            }
            Effect::Resolve(id, r) => {
                st.resolved.insert(id, r);
                d.cv.notify_all();
            }
            Effect::End(path) => {
                let d = d.clone();
                std::thread::spawn(move || {
                    if let Err(e) = d.driver.disconnect(&path) {
                        log!("tablet: ending a cancelled session: {e:#}");
                    }
                    rescan(&d);
                });
            }
        }
    }
}

/// The session with the profile that claims it. Asks the file system, so
/// never under the lock.
fn claimed(d: &Shared, mut s: tablet_core::openvpn::Session) -> tablet_core::openvpn::Session {
    let cfg = d.lock().m.cfg.clone();
    s.profile = cfg
        .claim(&s.config_name)
        // Another user's session is not one of these, whatever it is called.
        .filter(|_| s.owner.is_none_or(|o| Some(o) == uid()));
    s
}

#[cfg(unix)]
fn uid() -> Option<u32> {
    // SAFETY: no arguments and no failure.
    Some(unsafe { libc::getuid() })
}

#[cfg(not(unix))]
fn uid() -> Option<u32> {
    None
}

/// Reads every session again. Never starts openvpn3: with nobody owning its
/// name there is nothing to read.
fn rescan(d: &Shared) {
    let read = d.lock().m.begin_read();
    match d.driver.sessions() {
        Ok(scan) => {
            let scan = scan.map(|mut x| {
                x.sessions = x.sessions.into_iter().map(|s| claimed(d, s)).collect();
                x
            });
            let mut st = d.lock();
            st.m.scan(read, scan, mono());
            refresh(d, &mut st);
        }
        // Says nothing about which sessions exist: keep what is known, and
        // the clocks going.
        Err(e) => {
            log!("tablet: reading openvpn3's sessions: {e:#}");
            let mut st = d.lock();
            st.m.scan_failed();
            refresh(d, &mut st);
        }
    }
}

/// Reads one session again (after a signal about it).
fn reread(d: &Shared, path: &str) {
    let read = d.lock().m.begin_read();
    match d.driver.session(path) {
        Ok(s) => {
            let s = claimed(d, s);
            let mut st = d.lock();
            st.m.session(read, s, mono());
            refresh(d, &mut st);
        }
        // Gone between the signal and the read, or slow to answer.
        Err(_) => rescan(d),
    }
}

/// What has to be read again, for [`reader`].
#[derive(Default)]
struct Dirty {
    all: bool,
    paths: std::collections::BTreeSet<String>,
}

impl Daemon {
    fn mark(&self, f: impl FnOnce(&mut Dirty)) {
        f(&mut self.dirty.lock().unwrap_or_else(|e| e.into_inner()));
        self.dirty_cv.notify_one();
    }
}

/// Reads what the signals said has changed. One thread, so a burst of
/// signals becomes a few reads instead of a thread each.
fn reader(d: Shared) {
    loop {
        let todo = {
            let mut dirty = d.dirty.lock().unwrap_or_else(|e| e.into_inner());
            while !dirty.all && dirty.paths.is_empty() {
                dirty = d.dirty_cv.wait(dirty).unwrap_or_else(|e| e.into_inner());
            }
            std::mem::take(&mut *dirty)
        };
        if todo.all {
            rescan(&d);
        } else {
            for p in &todo.paths {
                reread(&d, p);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// What the daemon does with each of the driver's signals. Reads run on
/// [`reader`], so a slow client never holds up the next signal.
fn on_signal(d: &Shared, sig: Signal) {
    match sig {
        Signal::Rescan => d.mark(|q| q.all = true),
        Signal::Reread(path) => d.mark(|q| {
            q.paths.insert(path);
        }),
        Signal::Status(path, status) => {
            let mut st = d.lock();
            if st.m.status(&path, status) {
                refresh(d, &mut st);
            }
            drop(st);
            // The counters and device may have changed too; read it whole.
            d.mark(|q| {
                q.paths.insert(path);
            });
        }
        Signal::Gone => retire(&mut d.lock()),
    }
}

/// Seconds of `clock`.
#[cfg(unix)]
fn clock_secs(clock: libc::clockid_t) -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: ts is a live local.
    unsafe {
        libc::clock_gettime(clock, &mut ts);
    }
    ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9
}

/// The model's clock: seconds that stand still while the machine sleeps.
fn mono() -> f64 {
    clocks().1
}

/// Two clocks in seconds: one that runs while the machine sleeps and one
/// that stops. They drift apart by however long it slept.
#[cfg(target_os = "linux")]
fn clocks() -> (f64, f64) {
    (
        clock_secs(libc::CLOCK_BOOTTIME),
        clock_secs(libc::CLOCK_MONOTONIC),
    )
}

#[cfg(target_os = "macos")]
fn clocks() -> (f64, f64) {
    (
        clock_secs(libc::CLOCK_MONOTONIC),
        clock_secs(libc::CLOCK_UPTIME_RAW),
    )
}

#[cfg(windows)]
fn clocks() -> (f64, f64) {
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    use windows_sys::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime;
    let mut unbiased = 0u64;
    // SAFETY: plain reads of the system's clocks into a live local.
    let ticks = unsafe {
        QueryUnbiasedInterruptTime(&mut unbiased);
        GetTickCount64()
    };
    (ticks as f64 / 1e3, unbiased as f64 / 1e7)
}

/// Reads sessions every few seconds while one exists (for the counters and
/// any status change openvpn3 did not signal), refreshes the timers
/// (grace periods), and notices a resume from suspend: the boot clock
/// jumps while the monotonic clock does not, and every tunnel is checked
/// a few seconds later.
fn watcher(d: Shared) {
    let mut last = clocks();
    loop {
        std::thread::sleep(WATCH_EVERY);
        {
            let mut st = d.lock();
            st.bars.retain(|s| !s.gone());
            st.boards.retain(|s| !s.gone());
        }
        let now_clocks = clocks();
        let slept = (now_clocks.0 - last.0) - (now_clocks.1 - last.1);
        last = now_clocks;
        if slept > 10.0 {
            log!("tablet: resumed after {:.0}s asleep; checking", slept);
            let mut st = d.lock();
            let up: Vec<String> =
                st.m.snap
                    .profiles
                    .iter()
                    .filter(|p| p.phase.up())
                    .map(|p| p.name.clone())
                    .collect();
            for p in up {
                // Until then nobody knows.
                st.m.unchecked(&p);
                st.due.insert(p, Instant::now() + FIRST_CHECK);
            }
            refresh(&d, &mut st);
            d.cv.notify_all();
        }
        if tablet_core::transport::socket_id() != d.socket {
            let mut st = d.lock();
            if idle(&st) {
                log!("tablet: the socket is gone; nobody can reach this daemon");
                retire(&mut st);
            }
        }
        // Looked up before the lock: it reads files.
        let offline = offline(&d);
        let busy = {
            let mut st = d.lock();
            st.m.set_offline(offline);
            st.m.watching()
                || st.m.snap.profiles.iter().any(|p| p.busy.is_some())
                || !st.children.is_empty()
        };
        if busy {
            rescan(&d);
        } else {
            let mut st = d.lock();
            refresh(&d, &mut st);
        }
    }
}

/// This machine has no way out besides its tunnels.
fn offline(d: &Shared) -> bool {
    let tunnels: Vec<String> = d
        .lock()
        .m
        .snap
        .profiles
        .iter()
        .filter_map(|p| p.session.as_ref().map(|s| s.device.clone()))
        .filter(|dev| !dev.is_empty())
        .collect();
    let tunnels: Vec<&str> = tunnels.iter().map(String::as_str).collect();
    checks::offline(&tunnels)
}

/// A profile's check under way. Over when it is dropped, however it ends.
struct Check<'a> {
    d: &'a Shared,
    profile: &'a str,
    id: u64,
}

impl Drop for Check<'_> {
    fn drop(&mut self) {
        let mut st = self.d.lock();
        if st
            .checking
            .get(self.profile)
            .is_some_and(|c| c.0 == self.id)
        {
            st.checking.remove(self.profile);
        }
        self.d.cv.notify_all();
    }
}

fn wait<'a>(d: &'a Shared, st: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
    d.cv.wait_timeout(st, Duration::from_secs(1))
        .map(|(g, _)| g)
        .unwrap_or_else(|e| e.into_inner().0)
}

/// Runs one profile's checks: its DNS, then its probes in parallel (their
/// names are looked up with that DNS). One runs at a time: whoever asks for
/// another meanwhile shares its answer, so one bad moment counts once. A
/// tunnel that is not up is not checked: its names would be looked up, and
/// its hosts called, outside of it. Call it on a helper thread.
fn run_checks(d: &Shared, profile: &str) {
    let (p, of, device, timeout, id) = {
        let mut st = d.lock();
        loop {
            if !matches!(st.m.phase(profile), Phase::Held | Phase::Stale) {
                return;
            }
            let Some((id, of)) = st.checking.get(profile).cloned() else {
                break;
            };
            let same = of == st.m.check_of(profile);
            while st.checking.get(profile).is_some_and(|c| c.0 == id) {
                st = wait(d, st);
            }
            if same {
                return;
            }
        }
        let Some(p) = st.m.cfg.profile(profile).cloned() else {
            return;
        };
        let device =
            st.m.snap
                .profile(profile)
                .and_then(|v| v.session.as_ref())
                .map(|s| s.device.clone())
                .unwrap_or_default();
        let timeout = Duration::from_secs(st.m.cfg.checks.timeout);
        let of = st.m.checking(profile);
        st.checks += 1;
        let id = st.checks;
        st.checking.insert(profile.to_string(), (id, of.clone()));
        refresh(d, &mut st);
        (p, of, device, timeout, id)
    };
    let _under_way = Check { d, profile, id };
    let mut r = Report::default();
    if checks::is_interface(&device) {
        r.device = device.clone();
    } else if !device.is_empty() {
        r.no_device = Some(device.clone());
    }
    if !device.is_empty() {
        check_dns(d, &p, &device, &mut r);
    }
    let handles: Vec<_> = p
        .probes
        .iter()
        .cloned()
        .map(|t| std::thread::spawn(move || checks::probe(&t, timeout)))
        .collect();
    r.probes = handles.into_iter().filter_map(|h| h.join().ok()).collect();
    r.at = now();
    r.offline = offline(d);
    let mut st = d.lock();
    st.m.checked(profile, &of, r);
    refresh(d, &mut st);
    check_again(d, &mut st, profile);
}

/// When a profile that was just checked is checked next: soon when that went
/// badly, else every `checks.every` seconds.
fn check_again(d: &Shared, st: &mut State, profile: &str) {
    if !st.m.phase(profile).up() {
        return;
    }
    let every = st.m.cfg.checks.every;
    let shaky = st.m.snap.profile(profile).is_some_and(|v| {
        v.phase == Phase::Stale
            || v.health == checks::Health::Failing
            || (v.phase == Phase::Held && !v.usable && v.checks.is_some())
    });
    let next = if shaky {
        RECHECK
    } else if every > 0 {
        Duration::from_secs(every)
    } else {
        return;
    };
    let at = Instant::now() + next;
    let due = st.due.entry(profile.to_string()).or_insert(at);
    *due = (*due).min(at);
    d.cv.notify_all();
}

/// The DNS half of a check.
fn check_dns(d: &Shared, p: &tablet_core::config::Profile, device: &str, r: &mut Report) {
    link_dns(d, p, device, r);
    if r.dns_unknown.is_none() && !(p.dns.is_empty() && p.zones.is_empty()) {
        // A perfect link nobody asks proves nothing.
        r.dns_unknown = d.driver.resolver_unused();
    }
}

fn link_dns(d: &Shared, p: &tablet_core::config::Profile, device: &str, r: &mut Report) {
    let dns = match d.driver.link_dns(device) {
        Ok(dns) => dns,
        Err(e) => {
            if !p.dns.is_empty() || !p.zones.is_empty() {
                r.dns_unknown = Some(format!("{e:#}"));
            }
            return;
        }
    };
    r.dns_missing = dns.missing(&p.dns, &p.zones);
    if let Some((servers, domains)) = dns.plan(p) {
        // What was refused once is refused again: not until the link, the
        // profile or the daemon changes.
        let attempt = format!("{device} {servers:?} {domains:?}");
        let refused = d.lock().refused_dns.get(&p.name).cloned();
        match refused.filter(|(a, _)| *a == attempt) {
            Some((_, why)) => r.dns_error = Some(why),
            None => match d.driver.set_link_dns(device, &servers, &domains) {
                Ok(()) => {
                    r.dns_applied = true;
                    if let Ok(after) = d.driver.link_dns(device) {
                        r.dns_missing = after.missing(&p.dns, &p.zones);
                        r.dns = Some(after);
                        return;
                    }
                }
                Err(e) => {
                    let why = format!("{e:#}");
                    d.lock()
                        .refused_dns
                        .insert(p.name.clone(), (attempt, why.clone()));
                    r.dns_error = Some(why);
                }
            },
        }
    }
    r.dns = Some(dns);
}

/// Runs checks when they are due: a few seconds after a tunnel comes up,
/// every `checks.every` seconds while it is up, and sooner after one fails.
fn checker(d: Shared) {
    loop {
        let todo: Vec<String> = {
            let mut st = d.lock();
            loop {
                let now_i = Instant::now();
                let due: Vec<String> = st
                    .due
                    .iter()
                    .filter(|(_, t)| **t <= now_i)
                    .map(|(p, _)| p.clone())
                    .collect();
                if !due.is_empty() {
                    for p in &due {
                        st.due.remove(p);
                    }
                    break due;
                }
                let wait = st
                    .due
                    .values()
                    .map(|t| t.saturating_duration_since(now_i))
                    .min()
                    .unwrap_or(Duration::from_secs(3600));
                st =
                    d.cv.wait_timeout(st, wait)
                        .map(|(g, _)| g)
                        .unwrap_or_else(|e| e.into_inner().0);
            }
        };
        for p in todo {
            run_checks(&d, &p);
        }
    }
}

/// Runs the doctor and records what it found.
fn examine(d: &Shared) {
    let cfg = d.lock().m.cfg.doctor.clone();
    let found = d.driver.examine(&cfg, now());
    let mut st = d.lock();
    let effect = st.m.set_doctor(found);
    carry_out(d, &mut st, effect.into_iter().collect());
    refresh(d, &mut st);
}

/// Runs the doctor at start and whenever the client may have been updated
/// (for openvpn3, the dynamic linker's cache changed).
fn doctor_watch(d: Shared) {
    let mut seen = None;
    loop {
        let stamp = d.driver.stamp();
        if seen.is_none() || stamp != seen.flatten() {
            seen = Some(stamp);
            examine(&d);
        }
        std::thread::sleep(DOCTOR_EVERY);
    }
}

/// Splits a configured command line into words (no shell).
pub(crate) fn words(cmd: &str) -> Vec<String> {
    tablet_core::config::expand_command(cmd)
        .split_whitespace()
        .map(String::from)
        .collect()
}

/// The command that starts a profile's session.
struct Launch {
    command: std::process::Command,
    ovpn: std::path::PathBuf,
    timeout: Duration,
}

/// Everything that can be known to stand in the way of a connect, before
/// anything is ended for it: openvpn3 is broken, or the profile's file is
/// missing.
fn preflight(d: &Shared, profile: &str) -> Result<Launch> {
    // A broken openvpn3 gets a fresh look first: it may have been rebuilt.
    if d.lock().m.doctor().broken() {
        examine(d);
        let st = d.lock();
        if st.m.doctor().broken() {
            return Err(anyhow!("{}; see `tablet doctor`", st.m.doctor().summary()));
        }
    }
    let cfg = d.lock().m.cfg.clone();
    let p = cfg
        .profile(profile)
        .ok_or_else(|| anyhow!("there is no profile `{profile}`"))?;
    let ovpn = p.ovpn_path();
    if !ovpn.exists() {
        return Err(anyhow!("{} does not exist", paths::tilde(&ovpn)));
    }
    Ok(Launch {
        command: d.driver.start_command(&cfg, &ovpn)?,
        ovpn,
        timeout: Duration::from_secs(cfg.openvpn3.start_timeout.max(10)),
    })
}

/// Stops a `session-start`: asked first, then killed.
fn stop_child(r: &Running) {
    #[cfg(unix)]
    {
        let mut c = lock(&r.child);
        if matches!(c.try_wait(), Ok(Some(_))) {
            return;
        }
        // SAFETY: a signal to a child that has not been waited for.
        unsafe {
            libc::kill(c.id() as libc::pid_t, libc::SIGINT);
        }
        drop(c);
        for _ in 0..15 {
            if matches!(lock(&r.child).try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let mut c = lock(&r.child);
    let _ = c.kill();
    let _ = c.wait();
}

/// Looks for what a cancelled start may still leave behind, until nothing
/// can turn up any more.
fn sweep(d: &Shared, profile: &str) {
    while !d.lock().m.settled(profile, mono()) {
        rescan(d);
        std::thread::sleep(Duration::from_millis(400));
    }
    rescan(d);
}

/// Ends what the profile has (for a reconnect) and starts a new session.
/// Nothing is ended before everything that could stop the new one has been
/// looked at, and only one start per profile runs at a time.
fn launch(d: &Shared, profile: &str, only_if_off: bool) -> Result<()> {
    let launch = match preflight(d, profile) {
        Ok(l) => l,
        Err(e) => {
            let mut st = d.lock();
            st.m.cannot_start(profile, format!("{e:#}"));
            refresh(d, &mut st);
            return Err(e);
        }
    };
    let (id, old, paths) = {
        let mut st = d.lock();
        if !st.m.known_at_all() {
            // It may be up: a second one beside it is the last thing to do.
            return Err(anyhow!(
                "openvpn3 has not answered yet, so there is no telling what is connected"
            ));
        }
        let paths = st.m.paths_of(profile);
        let id = match st.m.begin_start(profile, only_if_off, mono()) {
            Ok(id) => id,
            Err(Phase::Held) => return Err(anyhow!("{profile} is already connected")),
            Err(_) => return Err(anyhow!("{profile} is already connecting")),
        };
        let old = st.children.remove(profile);
        refresh(d, &mut st);
        (id, old, paths)
    };
    let failed = |e: String| {
        let mut st = d.lock();
        st.m.start_failed(profile, id, e.clone());
        refresh(d, &mut st);
        anyhow!(e)
    };
    if let Some(r) = old {
        stop_child(&r);
    }
    sweep(d, profile);
    for p in &paths {
        if let Err(e) = d.driver.disconnect(p) {
            rescan(d);
            let mut st = d.lock();
            if st.m.paths_of(profile).contains(p) {
                // It goes on, so it is what there is to show.
                st.m.refused(profile);
                drop(st);
                return Err(failed(format!("{e:#}")));
            }
        }
    }
    // Let the old tunnel go, so the new one gets its routes.
    for _ in 0..15 {
        if !d
            .lock()
            .m
            .paths_of(profile)
            .iter()
            .any(|p| paths.contains(p))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
        rescan(d);
    }
    if !d.lock().m.starting(profile, id) {
        return Err(anyhow!("connecting {profile} was cancelled"));
    }
    spawn_start(d, profile, id, launch).map_err(|e| failed(format!("{e:#}")))
}

/// Runs the driver's command for a profile (`openvpn3 session-start
/// --config <ovpn>`) on a helper thread. openvpn3 opens the web sign-in
/// page itself.
fn spawn_start(d: &Shared, profile: &str, id: u64, launch: Launch) -> Result<()> {
    let Launch {
        command: mut c,
        ovpn,
        timeout,
    } = launch;
    let program = c.get_program().to_string_lossy().into_owned();
    c.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // openvpn3 opens the browser for the sign-in.
    c.envs(d.lock().desktop.clone());
    let servers = Arc::new(remotes(&ovpn));
    let mut child = c
        .spawn()
        .map_err(|e| anyhow!("cannot run {program}: {e}"))?;
    let last = Arc::new(Mutex::new(String::new()));
    // What openvpn3 starts (the browser for the sign-in) keeps these pipes
    // open long after the CLI is done, and is none of the log's business.
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for out in [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let (last, done, servers) = (last.clone(), done.clone(), servers.clone());
        let name = profile.to_string();
        std::thread::spawn(move || follow(out, &name, &servers, &last, &done));
    }
    let child = Arc::new(Mutex::new(child));
    {
        let mut st = d.lock();
        st.children.insert(
            profile.to_string(),
            Running {
                id,
                child: child.clone(),
            },
        );
    }
    log!(
        "tablet: {profile}: {program} session-start --config {}",
        ovpn.display()
    );
    let d2 = d.clone();
    let profile = profile.to_string();
    std::thread::spawn(move || {
        let started = Instant::now();
        // Look for the new session soon; signals may be late.
        let d3 = d2.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            rescan(&d3);
        });
        let status = loop {
            let polled = lock(&child).try_wait();
            match polled {
                Ok(Some(s)) => break Some(s),
                Ok(None) if started.elapsed() > timeout => {
                    stop_child(&Running {
                        id,
                        child: child.clone(),
                    });
                    break None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(250)),
                Err(_) => break None,
            }
        };
        // Let the output threads finish their last line.
        std::thread::sleep(Duration::from_millis(100));
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let said = lock(&last).clone();
        rescan(&d2);
        let mut st = d2.lock();
        if st.children.get(&profile).is_some_and(|r| r.id == id) {
            st.children.remove(&profile);
        }
        // A session that exists (the sign-in still waiting, say) speaks for
        // itself; only a start with nothing to show for it fails here.
        match status {
            Some(s) if s.success() => st.m.start_exited(&profile, id, mono()),
            Some(s) => {
                let why = if said.is_empty() {
                    format!("openvpn3 session-start exited with {s}")
                } else {
                    said
                };
                st.m.start_failed(&profile, id, why);
            }
            None => st.m.start_failed(
                &profile,
                id,
                "openvpn3 session-start did not finish in time".into(),
            ),
        }
        refresh(&d2, &mut st);
    });
    Ok(())
}

/// The servers an `.ovpn` file names.
fn remotes(ovpn: &std::path::Path) -> Vec<String> {
    use std::io::Read;
    let mut text = vec![];
    if let Ok(f) = std::fs::File::open(ovpn) {
        let _ = f.take(1024 * 1024).read_to_end(&mut text);
    }
    tablet_core::openvpn::remotes(&String::from_utf8_lossy(&text))
}

/// Reads a `session-start`'s output to its end (a pipe nobody reads would
/// kill it), and until it exits keeps its last line and logs it, without the
/// `servers` it is about.
fn follow(
    out: Box<dyn std::io::Read + Send>,
    profile: &str,
    servers: &[String],
    last: &Mutex<String>,
    done: &std::sync::atomic::AtomicBool,
) {
    use std::io::Read;
    let mut redactor = tablet_core::text::Redactor::default();
    let names: Vec<&str> = servers.iter().map(String::as_str).collect();
    let mut r = BufReader::new(out);
    loop {
        let mut line = vec![];
        match r
            .by_ref()
            .take(tablet_core::transport::LINE_MAX)
            .read_until(b'\n', &mut line)
        {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if done.load(std::sync::atomic::Ordering::Relaxed) {
            continue;
        }
        // Sign-in pages carry one-time tokens: never log them.
        let shown = redactor.line(&String::from_utf8_lossy(&line));
        let shown = tablet_core::text::hide_servers(&shown, &names);
        log!("tablet: {profile}: openvpn3: {shown}");
        let t = shown
            .trim()
            .trim_start_matches("** ERROR **")
            .trim()
            .to_string();
        if !t.is_empty() {
            *lock(last) = t;
        }
    }
}

/// The profile a request names, or the default one.
fn pick(st: &State, profile: Option<String>) -> Result<String> {
    match profile {
        Some(p) if st.m.cfg.profile(&p).is_some() => Ok(p),
        Some(p) => Err(anyhow!(no_profile(&st.m.cfg, &p))),
        None => {
            st.m.cfg
                .default_profile()
                .map(|p| p.name.clone())
                .ok_or_else(|| {
                    anyhow!(
                        "no profiles yet: add a [[profile]] to {}",
                        paths::tilde(&paths::config_file())
                    )
                })
        }
    }
}

/// Says which profiles there are to someone who named another.
pub(crate) fn no_profile(cfg: &Config, name: &str) -> String {
    let names: Vec<&str> = cfg.profiles.iter().map(|p| p.name.as_str()).collect();
    if names.is_empty() {
        format!(
            "there is no profile `{name}`; {} has none",
            paths::tilde(&paths::config_file())
        )
    } else {
        format!(
            "there is no profile `{name}`; there {} {}",
            if names.len() == 1 { "is" } else { "are" },
            names.join(", ")
        )
    }
}

fn connect(d: &Shared, profile: Option<String>) -> Result<String> {
    let name = pick(&d.lock(), profile)?;
    let phase = d.lock().m.phase(&name);
    match phase {
        Phase::Held => return Ok(format!("{name} is already connected")),
        Phase::Starting | Phase::SignIn | Phase::Reconnecting => {
            return Ok(format!("{name} is already connecting"));
        }
        Phase::Stale | Phase::Failed | Phase::Dropped => return reconnect(d, Some(name)),
        Phase::Off => {}
    }
    launch(d, &name, true)?;
    Ok(format!("connecting {name}"))
}

/// What a disconnect ends.
enum Ending {
    Profile(String),
    /// One session, by path (one no profile claims).
    Session(String),
    Everything,
}

fn disconnect(d: &Shared, what: Ending) -> Result<String> {
    let mut children = vec![];
    let mut cancelled = vec![];
    let mut ended: Vec<String> = vec![];
    let mut by_profile: Vec<(String, Vec<String>)> = vec![];
    let mut asked: Option<String> = None;
    let mut others = vec![];
    {
        let mut st = d.lock();
        let names = match &what {
            Ending::Profile(p) => {
                let name = pick(&st, Some(p.clone()))?;
                asked = Some(name.clone());
                vec![name]
            }
            Ending::Everything => st.m.cfg.profiles.iter().map(|p| p.name.clone()).collect(),
            Ending::Session(path) => {
                let Some(o) = st.m.snap.others.iter().find(|o| &o.path == path) else {
                    return Err(anyhow!("that session is gone"));
                };
                others.push((o.path.clone(), short_config(&o.config_name)));
                vec![]
            }
        };
        if matches!(what, Ending::Everything) {
            others.extend(
                st.m.snap
                    .others
                    .iter()
                    .map(|o| (o.path.clone(), short_config(&o.config_name))),
            );
        }
        for n in names {
            let paths = st.m.paths_of(&n);
            let was_starting = st.m.stopping(&n, mono());
            children.extend(st.children.remove(&n));
            if was_starting {
                cancelled.push(n.clone());
            } else if !paths.is_empty() {
                ended.push(n.clone());
            }
            by_profile.push((n, paths));
        }
        refresh(d, &mut st);
    }
    for c in &children {
        stop_child(c);
    }
    let mut errors = vec![];
    for (name, paths) in &by_profile {
        for p in paths {
            if let Err(e) = d.driver.disconnect(p) {
                errors.push((Some(name.clone()), p.clone(), format!("{e:#}")));
            }
        }
    }
    for (path, label) in others {
        match d.driver.disconnect(&path) {
            Ok(()) => ended.push(label),
            Err(e) => errors.push((None, path, format!("{e:#}"))),
        }
    }
    rescan(d);
    // A session that went away by itself meanwhile is not a refusal.
    errors.retain(|(name, path, _)| {
        let mut st = d.lock();
        let there = st.m.known(path);
        if there && let Some(n) = name {
            st.m.refused(n);
            refresh(d, &mut st);
        }
        there
    });
    for n in cancelled.clone() {
        let d = d.clone();
        std::thread::spawn(move || sweep(&d, &n));
    }
    if !errors.is_empty() {
        let said: Vec<String> = errors.into_iter().map(|(_, _, e)| e).collect();
        return Err(anyhow!(said.join("; ")));
    }
    let mut said = vec![];
    if !cancelled.is_empty() {
        said.push(format!("cancelled connecting {}", cancelled.join(", ")));
    }
    if !ended.is_empty() {
        said.push(format!("disconnected {}", ended.join(", ")));
    }
    Ok(match (said.is_empty(), asked) {
        (false, _) => said.join("; "),
        (true, Some(n)) => format!("{n} had no session"),
        (true, None) => "nothing was connected".into(),
    })
}

/// A session's config by its last part: `other.ovpn`.
fn short_config(config: &str) -> String {
    config.rsplit('/').next().unwrap_or(config).to_string()
}

fn reconnect(d: &Shared, profile: Option<String>) -> Result<String> {
    let name = pick(&d.lock(), profile)?;
    launch(d, &name, false)?;
    Ok(format!("reconnecting {name}"))
}

fn ack(d: &Shared, profile: Option<String>) -> Result<String> {
    let named = profile.is_some();
    let names: Vec<String> = {
        let st = d.lock();
        match profile {
            Some(p) => vec![pick(&st, Some(p))?],
            None => {
                st.m.snap
                    .profiles
                    .iter()
                    .filter(|p| matches!(p.phase, Phase::Failed | Phase::Dropped))
                    .map(|p| p.name.clone())
                    .collect()
            }
        }
    };
    let mut done = vec![];
    for n in &names {
        let dead = {
            let mut st = d.lock();
            let Some(dead) = st.m.ack(n, mono()) else {
                if named {
                    return Err(anyhow!(
                        "{n} is {}; there is nothing to dismiss",
                        st.m.phase(n).label()
                    ));
                }
                continue;
            };
            refresh(d, &mut st);
            dead
        };
        done.push(n.clone());
        // A failed session that lingers is cleared away.
        for p in &dead {
            if let Err(e) = d.driver.disconnect(p) {
                log!("tablet: {n}: ending a dead session: {e:#}");
                d.lock().m.refused(n);
            }
        }
    }
    rescan(d);
    Ok(if done.is_empty() {
        "nothing to dismiss".into()
    } else {
        format!("dismissed {}", done.join(", "))
    })
}

/// Runs a command detached on the desktop, with its URL or command as the
/// last argument.
fn open_with(d: &Shared, opener: &str, arg: &str) -> Result<()> {
    let w = words(opener);
    let (program, args) = w.split_first().ok_or_else(|| anyhow!("no opener set"))?;
    let mut c = std::process::Command::new(program);
    c.args(args)
        .arg(arg)
        .envs(d.lock().desktop.clone())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = c
        .spawn()
        .map_err(|e| anyhow!("cannot run {program}: {e}"))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

fn open_signin(d: &Shared, profile: Option<String>) -> Result<String> {
    let (name, url, opener) = {
        let st = d.lock();
        let Some((name, url)) = st.m.signin_url(profile.as_deref()) else {
            return Err(anyhow!("no sign-in page is waiting"));
        };
        (name, url, st.m.cfg.openvpn3.opener.clone())
    };
    open_with(d, &opener, &url)?;
    Ok(format!("opened {name}'s sign-in page"))
}

fn answer(d: &Shared, id: u64, yes: bool) -> Result<String> {
    if yes {
        let Some(p) = d.lock().m.accept(id, mono()) else {
            return Err(anyhow!("that request is no longer waiting"));
        };
        let r = connect(d, Some(p));
        let mut st = d.lock();
        if let Err(e) = &r {
            settle(d, &mut st, id, Err(format!("{e:#}")));
        }
        refresh(d, &mut st);
        r
    } else {
        let mut st = d.lock();
        if !settle(d, &mut st, id, Err("you said Not now".into())) {
            return Err(anyhow!("that request is no longer waiting"));
        }
        refresh(d, &mut st);
        Ok("declined".into())
    }
}

/// Settles a request that waits. False when there is none.
fn settle(d: &Shared, st: &mut State, id: u64, r: Result<(), String>) -> bool {
    let waiting = st.m.drop_ask(id);
    if waiting {
        st.resolved.insert(id, r);
        d.cv.notify_all();
    }
    waiting
}

/// An agent's request: waits until it settles, times out, or the agent is
/// gone.
fn ask(d: &Shared, a: Ask, timeout: Duration, client: &Stream) -> Reply {
    let profile = a.profile.clone();
    let id = {
        let mut st = d.lock();
        if st.m.cfg.profile(&profile).is_none() {
            return Reply::err(no_profile(&st.m.cfg, &profile));
        }
        if st.m.snap.profile(&profile).is_some_and(|v| v.usable) {
            return Reply::said(format!("{profile} is connected"));
        }
        let id = match st.m.ask(a) {
            Ok(id) => id,
            Err(e) => return Reply::err(e),
        };
        refresh(d, &mut st);
        id
    };
    let deadline = Instant::now() + timeout;
    let mut st = d.lock();
    loop {
        if let Some(r) = st.resolved.remove(&id) {
            return match r {
                Ok(()) => Reply::said(format!("{profile} is connected")),
                Err(e) => Reply::err(e),
            };
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let gone = tablet_core::transport::hung_up(client);
        if left.is_zero() || gone {
            st.m.drop_ask(id);
            refresh(d, &mut st);
            return Reply::err(if gone {
                "the agent stopped waiting".into()
            } else {
                format!(
                    "nobody answered in {}",
                    tablet_core::text::span(timeout.as_secs_f64())
                )
            });
        }
        st =
            d.cv.wait_timeout(st, left.min(Duration::from_secs(1)))
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
    }
}

/// Opens the terminal on openvpn3's own questions: a username and password,
/// a one-time code or a smart card, which openvpn3 asks for and Tablet never
/// sees.
fn sign_in_by_hand(d: &Shared) -> Result<String> {
    let cfg = d.lock().m.cfg.clone();
    let openvpn3 = &cfg.openvpn3.command;
    if cfg.doctor.terminal.trim().is_empty() {
        return Err(anyhow!(
            "run `{openvpn3} session-auth` in a terminal (or set doctor.terminal)"
        ));
    }
    open_with(
        d,
        &cfg.doctor.terminal,
        &format!(
            "{openvpn3} session-auth && printf 'Auth request ID: ' && read -r id && {openvpn3} session-auth --auth-req \"$id\""
        ),
    )?;
    Ok("openvpn3 is asking in the terminal".into())
}

/// Runs `doctor.repair`, in `doctor.terminal` when one is set, then looks
/// again.
fn repair(d: &Shared) -> Result<String> {
    let cfg = d.lock().m.cfg.doctor.clone();
    let cmd = cfg.repair.trim().to_string();
    if cmd.is_empty() {
        return Err(anyhow!(
            "doctor.repair is not set; rebuild or reinstall openvpn3 by hand"
        ));
    }
    let mut c = if cfg.terminal.trim().is_empty() {
        let mut c = std::process::Command::new("sh");
        c.arg("-c").arg(&cmd);
        c
    } else {
        let w = words(&cfg.terminal);
        let (program, args) = w
            .split_first()
            .ok_or_else(|| anyhow!("doctor.terminal is empty"))?;
        let mut c = std::process::Command::new(program);
        c.args(args).arg(&cmd);
        c
    };
    c.stdin(std::process::Stdio::null())
        .envs(d.lock().desktop.clone());
    if let Ok(f) = paths::open_log(&paths::daemon_log())
        && let Ok(f2) = f.try_clone()
    {
        c.stdout(f).stderr(f2);
    }
    let mut child = c
        .spawn()
        .map_err(|e| anyhow!("cannot run the repair: {e}"))?;
    log!("tablet: repairing openvpn3: {cmd}");
    let d = d.clone();
    std::thread::spawn(move || {
        let s = child.wait();
        log!("tablet: repair finished: {s:?}");
        examine(&d);
    });
    Ok(format!("running {cmd}"))
}

/// Starts `tablet-board`, preferring the one installed next to `tablet`.
fn spawn_board(desktop: BTreeMap<String, String>) {
    let local = paths::exe()
        .as_ref()
        .and_then(|e| e.parent())
        .map(|dir| dir.join("tablet-board"))
        .filter(|p| p.exists());
    let bin = local
        .map(|p| p.into_os_string())
        .unwrap_or_else(|| "tablet-board".into());
    let mut cmd = std::process::Command::new(&bin);
    cmd.stdin(std::process::Stdio::null()).envs(desktop);
    if let Ok(f) = paths::open_log(&paths::board_log())
        && let Ok(f2) = f.try_clone()
    {
        cmd.stdout(f).stderr(f2);
    }
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => log!("tablet: cannot start {}: {e}", bin.to_string_lossy()),
    }
}

fn to_board(st: &mut State, ev: Event) {
    if broadcast(&mut st.boards, &event_line(&ev)) > 0 {
        return;
    }
    let show = match ev {
        Event::Toggle { anchor, tab } | Event::Show { anchor, tab } => Event::Show { anchor, tab },
        other => other,
    };
    if matches!(show, Event::Hide) {
        return;
    }
    st.pending = Some(show);
    if st
        .board_started
        .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
    {
        st.board_started = Some(Instant::now());
        let desktop = st.desktop.clone();
        std::thread::spawn(move || spawn_board(desktop));
    }
}

fn snapshot_reply(d: &Shared) -> Reply {
    Reply {
        snapshot: Some(Box::new(d.lock().m.snap.clone())),
        ..Reply::ok()
    }
}

fn result(r: Result<String>) -> Reply {
    match r {
        Ok(m) => Reply::said(m),
        Err(e) => Reply::err(format!("{e:#}")),
    }
}

fn handle(d: Shared, stream: Stream, guard: Guard) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut writer = stream;
    let mut reader = BufReader::new(read_half);
    if !guard.admits(&mut reader) {
        return;
    }
    while let Ok(Some(line)) = tablet_core::transport::read_line(&mut reader) {
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::err(format!("bad request: {e}")))
                        .unwrap_or_default(),
                );
                continue;
            }
        };
        let reply = match req {
            Request::Ping => Reply {
                version: Some(env!("CARGO_PKG_VERSION").into()),
                stale: paths::exe_replaced(),
                ..Reply::ok()
            },
            Request::Quit => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::ok()).unwrap_or_default(),
                );
                retire(&mut d.lock());
            }
            Request::Snapshot => snapshot_reply(&d),
            Request::Subscribe { kind } => {
                let _ = writer.set_write_timeout(Some(Duration::from_secs(2)));
                let mut st = d.lock();
                match kind {
                    SubKind::Board => {
                        let sub = Sub::new(writer);
                        let mut ok = sub.send(&event_line(&Event::Snapshot {
                            snapshot: Box::new(st.m.snap.clone()),
                        }));
                        if let Some(p) = st.pending.take() {
                            ok &= sub.send(&event_line(&p));
                        }
                        if ok {
                            st.boards.push(sub);
                        }
                    }
                    SubKind::Bar => {
                        let sub = Sub::new(writer);
                        let line = st.m.bar_line().to_string();
                        if line.is_empty() || sub.send(&line) {
                            st.bars.push(sub);
                        }
                    }
                }
                return;
            }
            Request::Toggle { anchor, tab } => {
                to_board(&mut d.lock(), Event::Toggle { anchor, tab });
                Reply::ok()
            }
            Request::Show { anchor, tab } => {
                to_board(&mut d.lock(), Event::Show { anchor, tab });
                Reply::ok()
            }
            Request::Hide => {
                let mut st = d.lock();
                st.pending = None;
                broadcast(&mut st.boards, &event_line(&Event::Hide));
                Reply::ok()
            }
            Request::BoardVisible { .. } => Reply::ok(),
            Request::Desktop { vars } => {
                d.lock().desktop = tablet_core::protocol::desktop_vars(vars);
                Reply::ok()
            }
            Request::Connect { profile } => result(connect(&d, profile)),
            Request::Disconnect { profile, session } => result(disconnect(
                &d,
                match (profile, session) {
                    (Some(p), _) => Ending::Profile(p),
                    (None, Some(path)) => Ending::Session(path),
                    (None, None) => Ending::Everything,
                },
            )),
            Request::Reconnect { profile } => result(reconnect(&d, profile)),
            Request::Ack { profile } => result(ack(&d, profile)),
            Request::OpenSignIn { profile } => result(open_signin(&d, profile)),
            Request::Check { profile } => {
                let known = match &profile {
                    Some(p) => pick(&d.lock(), Some(p.clone())).map(|_| ()),
                    None => Ok(()),
                };
                if let Err(e) = known {
                    let reply = serde_json::to_string(&result(Err(e))).unwrap_or_default();
                    if !send_line(&mut writer, &reply) {
                        return;
                    }
                    continue;
                }
                rescan(&d);
                let names: Vec<String> = {
                    let st = d.lock();
                    match &profile {
                        Some(p) => vec![p.clone()],
                        None => {
                            st.m.snap
                                .profiles
                                .iter()
                                .filter(|p| p.phase.up())
                                .map(|p| p.name.clone())
                                .collect()
                        }
                    }
                };
                let handles: Vec<_> = names
                    .into_iter()
                    .map(|n| {
                        let d = d.clone();
                        std::thread::spawn(move || run_checks(&d, &n))
                    })
                    .collect();
                for h in handles {
                    let _ = h.join();
                }
                snapshot_reply(&d)
            }
            Request::Ask {
                profile,
                reason,
                command,
                cwd,
                requester,
                timeout,
            } => ask(
                &d,
                Ask {
                    profile,
                    reason,
                    command,
                    cwd,
                    requester,
                    at: now(),
                    ..Default::default()
                },
                Duration::from_secs(timeout.clamp(1, 3600)),
                &writer,
            ),
            Request::Answer { id, connect } => result(answer(&d, id, connect)),
            Request::Doctor => {
                examine(&d);
                snapshot_reply(&d)
            }
            Request::SignInByHand => result(sign_in_by_hand(&d)),
            Request::Repair => result(repair(&d)),
        };
        if !send_line(
            &mut writer,
            &serde_json::to_string(&reply).unwrap_or_default(),
        ) {
            return;
        }
    }
}

/// Takes in a config that changed. One that cannot be used leaves the last
/// one that could in place.
fn reload_config(d: &Shared) {
    let mut read = Config::read();
    if matches!(read, Ok(None)) {
        // An editor that saves by moving the old file away puts the new one
        // there in a moment.
        std::thread::sleep(Duration::from_millis(400));
        read = Config::read();
    }
    let cfg = match read {
        Ok(c) => c.unwrap_or_default(),
        Err(e) => {
            log!("tablet: {e}");
            let mut st = d.lock();
            st.m.config_broken(e);
            refresh(d, &mut st);
            return;
        }
    };
    let names = d.lock().m.config_names();
    let claims = names
        .into_iter()
        .map(|n| {
            let claim = cfg.claim(&n);
            (n, claim)
        })
        .collect();
    let mut st = d.lock();
    if !st.m.reload(cfg, &claims) {
        return;
    }
    refresh(d, &mut st);
    log!("tablet: reread the config");
    // What is up is checked as the new config says.
    let up: Vec<String> =
        st.m.snap
            .profiles
            .iter()
            .filter(|p| p.phase.up())
            .map(|p| p.name.clone())
            .collect();
    for p in up {
        st.due.insert(p, Instant::now());
    }
    d.cv.notify_all();
    drop(st);
    d.mark(|q| q.all = true);
}

pub fn run() -> Result<i32> {
    let listener = match Listener::bind() {
        Ok(l) => l,
        Err(e) if e.is::<tablet_core::transport::AlreadyRunning>() => {
            log!("tablet: {e}");
            return Ok(tablet_core::transport::ALREADY_RUNNING);
        }
        Err(e) => return Err(e),
    };
    let driver = driver::open()?;
    let (cfg, cfg_error) = Config::load();
    if let Some(e) = &cfg_error {
        log!("tablet: {e}");
    }
    let (keep, kept) = std::sync::mpsc::channel();
    std::thread::spawn(move || keeper(kept));
    let d: Shared = Arc::new(Daemon {
        keep,
        state: Mutex::new(State {
            m: Model::new(cfg, cfg_error, load_history(), load_red()),
            boards: vec![],
            bars: vec![],
            pending: None,
            board_started: None,
            due: HashMap::new(),
            resolved: HashMap::new(),
            refused_dns: HashMap::new(),
            children: HashMap::new(),
            checking: HashMap::new(),
            checks: 0,
            desktop: BTreeMap::new(),
        }),
        cv: Condvar::new(),
        driver,
        dirty: Mutex::default(),
        dirty_cv: Condvar::new(),
        socket: tablet_core::transport::socket_id(),
    });
    // Watch first, then scan, so nothing that changes in between is lost.
    {
        let d2 = d.clone();
        d.driver.watch(Arc::new(move |sig| on_signal(&d2, sig)));
    }
    // An openvpn3 that hangs must not keep anybody waiting for the daemon.
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let d2 = d.clone();
        std::thread::spawn(move || {
            rescan(&d2);
            let _ = tx.send(());
        });
        if rx.recv_timeout(Duration::from_secs(1)).is_err() {
            refresh(&d, &mut d.lock());
        }
    }
    for (name, f) in [
        ("watcher", watcher as fn(Shared)),
        ("reader", reader),
        ("checker", checker),
        ("doctor", doctor_watch),
    ] {
        let d = d.clone();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || f(d))?;
    }
    {
        let d = d.clone();
        std::thread::spawn(move || {
            crate::watch::watch_file(&paths::config_file(), || reload_config(&d));
            log!("tablet: cannot watch the config; restart to pick up changes");
        });
    }
    log!(
        "tablet: listening on {}",
        tablet_core::transport::endpoint().display()
    );
    loop {
        match listener.accept() {
            Ok(stream) => {
                let d = d.clone();
                let guard = listener.guard();
                std::thread::spawn(move || handle(d, stream, guard));
            }
            Err(e) => {
                log!("tablet: accept failed: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (Stream, Stream) {
        let (a, b) = tablet_core::transport::pair().unwrap();
        a.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        (a, b)
    }

    #[test]
    fn subscribers_get_lines_in_order() {
        let (a, b) = pair();
        let mut subs = vec![Sub::new(a)];
        assert_eq!(broadcast(&mut subs, "one"), 1);
        assert_eq!(broadcast(&mut subs, "two"), 1);
        subs.pop().unwrap().finish();
        let lines: Vec<String> = BufReader::new(b).lines().map(|l| l.unwrap()).collect();
        assert_eq!(lines, vec!["one", "two"]);
    }

    #[test]
    fn a_stuck_subscriber_never_blocks_a_broadcast() {
        let (a, unread) = pair();
        let mut subs = vec![Sub::new(a)];
        let big = "x".repeat(64 * 1024);
        let start = Instant::now();
        for _ in 0..(SUB_QUEUE + 40) {
            broadcast(&mut subs, &big);
        }
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(subs.is_empty());
        drop(unread);
    }

    #[test]
    fn command_words() {
        assert_eq!(words("openvpn3"), vec!["openvpn3"]);
        assert_eq!(
            words(" kitty --hold sh -c "),
            vec!["kitty", "--hold", "sh", "-c"]
        );
        assert!(words("~/bin/x").first().unwrap().ends_with("/bin/x"));
    }
}
