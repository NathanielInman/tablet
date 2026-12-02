//! What the daemon knows and how it changes, without D-Bus, threads,
//! sockets or the clock. The daemon tells the [`Model`] what happened (a
//! session appeared, its status changed, a check finished, you clicked
//! Connect) and carries out the [`Effect`]s that [`Model::refresh`]
//! returns.

use crate::checks::{Health, Report, Silence};
use crate::config::{Config, Profile};
use crate::doctor::Doctor;
use crate::model::{Ask, Entry, Phase, ProfileView, Red, Snapshot};
use crate::openvpn::{Kind, Scan, Session, Status};
use std::collections::BTreeMap;

/// How many history entries the snapshot carries.
pub const HISTORY_SHOWN: usize = 40;

/// Something the daemon has to do after a refresh.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// A new line for the bar subscribers.
    Bar(String),
    /// Append to the history file.
    History(Entry),
    /// Check this profile soon: it just connected or came back.
    Check(String),
    /// An agent's request is settled: `Ok` once the profile is held,
    /// `Err(why)` when you declined or the connect failed.
    Resolve(u64, Result<(), String>),
    /// Which profiles are red now, to remember for the next daemon.
    Red(Vec<Red>),
    /// End this session: a start that was cancelled left it behind.
    End(String),
}

/// Requests that may wait at once.
const ASKS_MAX: usize = 16;

/// How long after a cancelled start its session may still turn up.
const STRAYS_FOR: f64 = 3.0;
/// How long a disconnect you asked for may take before the session counts
/// as staying.
const STOPPING_FOR: f64 = 15.0;
/// How long after `session-start` is done its session may take to show up.
const SHOWS_UP: f64 = 10.0;

/// How much of a request's requester, and of its reason, command and
/// directory, is kept.
const REQUESTER_MAX: usize = 60;
const REQUEST_MAX: usize = 4000;

/// A `session-start` with no session to show for it yet.
#[derive(Debug, Clone, PartialEq)]
struct Start {
    id: u64,
    at: f64,
    /// When the CLI exited.
    exited: Option<f64>,
}

/// The daemon's memory of one profile between refreshes.
#[derive(Debug, Clone, Default)]
struct Track {
    /// Not refreshed yet: what is found now was there before the daemon
    /// started, so it goes in without a history entry.
    seen: bool,
    phase: Phase,
    /// Unix seconds.
    since: f64,
    reason: Option<String>,
    /// The session it last had.
    path: Option<String>,
    /// Since when that session has been connecting or reconnecting (the two
    /// take turns, so together), for the grace period.
    trying_since: Option<f64>,
    /// Its `AUTH_FAILED` counter when it was last connected.
    accepted: i64,
    /// When that session was first seen connected, in Unix seconds.
    connected_at: Option<f64>,
    /// You (or an agent you answered) asked to connect; no session has
    /// shown up yet.
    start: Option<Start>,
    /// Why the last connect failed before it had a session.
    start_error: Option<String>,
    /// Sessions the profile had when the connect began, and what cancelled
    /// ones left behind: none of them is the new one, and all of them are
    /// being ended.
    before: Vec<String>,
    /// Since when some of those are still there with no connect under way.
    lingering: Option<f64>,
    /// One of them counts again: it would not go.
    back: bool,
    /// You asked to disconnect, at this time: an ending session is expected.
    stopping: Option<f64>,
    /// A cancelled start may still leave a session behind, until this time
    /// and besides these.
    strays: Option<(f64, Vec<String>)>,
    checks: Option<Report>,
    /// Checks in a row in which no probe answered through the tunnel.
    fails: u32,
    checking: bool,
    /// Goes up with every connection: what was checked of an earlier one
    /// proves nothing about this one.
    epoch: u64,
    silence: Silence,
}

/// What a check is of, for [`Model::checked`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Checking {
    path: Option<String>,
    epoch: u64,
}

#[derive(Debug, Default)]
pub struct Model {
    pub cfg: Config,
    pub cfg_error: Option<String>,
    /// Every openvpn3 session, by path.
    sessions: BTreeMap<String, Session>,
    /// The read that last told of each session, in the order reads began.
    read_at: BTreeMap<String, u64>,
    /// Sessions known to be gone, and the read that said so. A read that
    /// began before that one and comes back late is ignored.
    tombs: std::collections::VecDeque<(String, u64)>,
    /// The last read that began, and the newest whole scan taken in.
    reads: u64,
    starts: u64,
    scanned: u64,
    /// Sessions openvpn3 lists that nobody could read yet.
    unread: bool,
    /// The last scan did not work (or there was none yet): nobody knows
    /// which sessions there are.
    unscanned: bool,
    tracks: BTreeMap<String, Track>,
    asks: Vec<Ask>,
    next_ask: u64,
    doctor: Doctor,
    /// Newest last.
    history: Vec<Entry>,
    openvpn3: bool,
    /// What to add to the model's clock for Unix seconds. The model's clock
    /// stands still while the machine sleeps, so a night's suspend is not
    /// eight hours of reconnecting.
    offset: f64,
    red: Vec<Red>,
    /// The red profiles the config does not have (a typo in it, a file that
    /// is being replaced), for when it has them again.
    parked: BTreeMap<String, Red>,
    /// This machine has no way out, so silence is nobody's fault.
    offline: bool,
    bar_line: String,
    pub snap: Snapshot,
}

impl Model {
    pub fn new(
        cfg: Config,
        cfg_error: Option<String>,
        history: Vec<Entry>,
        red: Vec<Red>,
    ) -> Model {
        let mut m = Model {
            cfg,
            cfg_error,
            history,
            unscanned: true,
            ..Default::default()
        };
        m.parked = red
            .iter()
            .filter(|r| matches!(r.phase, Phase::Failed | Phase::Dropped))
            .map(|r| (r.profile.clone(), r.clone()))
            .collect();
        m.sync_tracks();
        m.red = red;
        m
    }

    /// This machine has (or lost) its way out.
    pub fn set_offline(&mut self, offline: bool) {
        self.offline = offline;
    }

    /// Unix seconds minus the clock the model is given.
    pub fn set_clock(&mut self, offset: f64) {
        self.offset = offset;
    }

    pub fn bar_line(&self) -> &str {
        &self.bar_line
    }

    fn sync_tracks(&mut self) {
        let names: Vec<String> = self.cfg.profiles.iter().map(|p| p.name.clone()).collect();
        for (name, t) in &self.tracks {
            if !names.contains(name) && matches!(t.phase, Phase::Failed | Phase::Dropped) {
                self.parked.insert(name.clone(), red_of(name, t));
            }
        }
        self.tracks.retain(|k, _| names.contains(k));
        for n in names {
            let parked = self.parked.remove(&n);
            self.tracks.entry(n).or_insert_with(|| {
                parked.map_or_else(Track::default, |r| Track {
                    phase: r.phase,
                    since: r.since,
                    reason: Some(r.reason).filter(|x| !x.is_empty()),
                    ..Default::default()
                })
            });
        }
    }

    /// A new config that can be used. `claims` says which profile each
    /// known session's config belongs to now. True when it changed.
    pub fn reload(&mut self, cfg: Config, claims: &BTreeMap<String, Option<String>>) -> bool {
        if self.cfg == cfg && self.cfg_error.is_none() {
            return false;
        }
        // Checks of other probes say nothing about the ones there are now.
        for p in &cfg.profiles {
            if let Some(t) = self.tracks.get_mut(&p.name)
                && self
                    .cfg
                    .profile(&p.name)
                    .is_some_and(|old| old.probes != p.probes)
            {
                t.fails = 0;
                t.checks = None;
                t.epoch += 1;
            }
        }
        self.cfg = cfg;
        self.cfg_error = None;
        for s in self.sessions.values_mut() {
            s.profile = claims.get(&s.config_name).cloned().flatten();
        }
        self.sync_tracks();
        true
    }

    /// The config on disk cannot be used: the last one that could stays.
    pub fn config_broken(&mut self, why: String) {
        self.cfg_error = Some(why);
    }

    /// The configs the known sessions were started from.
    pub fn config_names(&self) -> Vec<String> {
        self.sessions
            .values()
            .map(|s| s.config_name.clone())
            .collect()
    }

    /// Call it before reading anything from openvpn3, and hand the number
    /// in with what was read: reads run on threads of their own and come
    /// back in any order.
    pub fn begin_read(&mut self) -> u64 {
        self.reads += 1;
        self.reads
    }

    /// A whole scan, or `None` when the session manager is not running. A
    /// session that is listed but could not be read keeps what was last
    /// known of it; only one that is no longer listed is gone.
    pub fn scan(&mut self, read: u64, scan: Option<Scan>, now: f64) {
        if read <= self.scanned {
            return;
        }
        self.scanned = read;
        self.unscanned = false;
        self.openvpn3 = scan.is_some();
        let scan = scan.unwrap_or_default();
        let gone: Vec<String> = self
            .sessions
            .keys()
            // One that a newer read told of may have come after this scan.
            .filter(|p| !scan.listed.contains(p) && self.read_at.get(*p) < Some(&read))
            .cloned()
            .collect();
        for p in gone {
            self.bury(p, read);
        }
        for s in scan.sessions {
            self.session(read, s, now);
        }
        self.unread = scan.listed.iter().any(|p| !self.sessions.contains_key(p));
    }

    fn bury(&mut self, path: String, read: u64) {
        self.sessions.remove(&path);
        self.read_at.remove(&path);
        self.tombs.retain(|(p, _)| p != &path);
        self.tombs.push_back((path, read));
        if self.tombs.len() > 64 {
            self.tombs.pop_front();
        }
    }

    /// One session's properties, as of `read`.
    pub fn session(&mut self, read: u64, s: Session, now: f64) {
        if self
            .tombs
            .iter()
            .any(|(p, buried)| p == &s.path && read <= *buried)
            || self.read_at.get(&s.path) > Some(&read)
        {
            return;
        }
        self.tombs.retain(|(p, _)| p != &s.path);
        self.read_at.insert(s.path.clone(), read);
        // Only of the session that counts: another one's counters (a refused
        // one that lingers) would read as the server talking.
        if let Some(t) = s.profile.as_ref().and_then(|p| self.tracks.get_mut(p))
            && t.path.as_deref() == Some(&s.path)
        {
            t.silence
                .sample(now, s.stat("BYTES_IN"), s.stat("BYTES_OUT"));
        }
        self.sessions.insert(s.path.clone(), s);
    }

    /// A `StatusChange` signal. False for a session not seen yet (the
    /// daemon then reads it whole).
    pub fn status(&mut self, path: &str, status: Status) -> bool {
        let read = self.begin_read();
        match self.sessions.get_mut(path) {
            Some(s) => {
                s.status = Status {
                    message: crate::text::clean(&status.message),
                    ..status
                };
                self.read_at.insert(path.to_string(), read);
                true
            }
            None => false,
        }
    }

    /// A session that is there as far as anyone knows.
    pub fn known(&self, path: &str) -> bool {
        self.sessions.contains_key(path)
    }

    /// Some scan has worked: what is not known is not there.
    pub fn known_at_all(&self) -> bool {
        self.scanned > 0
    }

    /// A scan did not work. What is known stays, and it is worth another.
    pub fn scan_failed(&mut self) {
        self.unscanned = true;
    }

    /// openvpn3 has sessions, known or not, so it is worth reading.
    pub fn watching(&self) -> bool {
        self.unread || self.unscanned || !self.sessions.is_empty()
    }

    /// The session that counts: one that is connected, else the newest.
    /// `before` are sessions a new start is replacing.
    fn session_of(&self, p: &Profile, before: &[String]) -> Option<&Session> {
        self.sessions
            .values()
            .filter(|s| s.profile.as_ref() == Some(&p.name) && !before.contains(&s.path))
            .max_by(|a, b| {
                let up = |s: &Session| s.status.kind() == Kind::Connected;
                up(a).cmp(&up(b)).then(a.created.total_cmp(&b.created))
            })
    }

    /// Every session path a profile owns (a failed one may linger beside a
    /// new one).
    pub fn paths_of(&self, profile: &str) -> Vec<String> {
        self.sessions
            .values()
            .filter(|s| s.profile.as_deref() == Some(profile))
            .map(|s| s.path.clone())
            .collect()
    }

    /// Begins a connect and returns its number, unless one is under way
    /// already. With `only_if_off` a profile in any other phase is left
    /// alone. Deciding and beginning are one step, so two clicks at once
    /// never start two sessions.
    pub fn begin_start(
        &mut self,
        profile: &str,
        only_if_off: bool,
        now: f64,
    ) -> Result<u64, Phase> {
        let before = self.paths_of(profile);
        self.starts += 1;
        let id = self.starts;
        let t = self.tracks.entry(profile.to_string()).or_default();
        if t.start.is_some() || (only_if_off && t.phase != Phase::Off) {
            return Err(t.phase);
        }
        t.before = before;
        t.start = Some(Start {
            id,
            at: now,
            exited: None,
        });
        t.start_error = None;
        t.stopping = None;
        t.fails = 0;
        t.epoch += 1;
        t.silence.reset();
        Ok(id)
    }

    /// Some profile's connect is under way.
    pub fn any_start(&self) -> bool {
        self.tracks.values().any(|t| t.start.is_some())
    }

    /// This connect is the one under way and nobody cancelled it.
    pub fn starting(&self, profile: &str, id: u64) -> bool {
        self.tracks
            .get(profile)
            .and_then(|t| t.start.as_ref())
            .is_some_and(|s| s.id == id)
    }

    /// A connect failed before a session showed up. Ignored for one that
    /// was cancelled, or replaced by a newer one.
    pub fn start_failed(&mut self, profile: &str, id: u64, why: String) {
        if let Some(t) = self.tracks.get_mut(profile)
            && t.start.as_ref().is_some_and(|s| s.id == id)
        {
            t.start = None;
            t.start_error = Some(why);
        }
    }

    /// A connect that could not even begin: the profile says why.
    pub fn cannot_start(&mut self, profile: &str, why: String) {
        if let Some(t) = self.tracks.get_mut(profile)
            && matches!(t.phase, Phase::Off | Phase::Failed | Phase::Dropped)
            && t.start.is_none()
        {
            t.start_error = Some(why);
        }
    }

    /// `session-start` exited well; its session is the bus's business now.
    pub fn start_exited(&mut self, profile: &str, id: u64, now: f64) {
        if let Some(s) = self
            .tracks
            .get_mut(profile)
            .and_then(|t| t.start.as_mut())
            .filter(|s| s.id == id)
        {
            s.exited = Some(now);
        }
    }

    /// You asked to disconnect. True when that cancels a connect.
    pub fn stopping(&mut self, profile: &str, now: f64) -> bool {
        let known = self.paths_of(profile);
        let Some(t) = self.tracks.get_mut(profile) else {
            return false;
        };
        let cancelled = t.start.take().is_some();
        if cancelled {
            t.strays = Some((now + STRAYS_FOR, known.clone()));
        }
        t.start_error = None;
        if known.is_empty() {
            // Nothing to wait for: whatever was red is settled.
            t.phase = match t.phase {
                Phase::Failed | Phase::Dropped => Phase::Off,
                other => other,
            };
        }
        t.stopping = (cancelled || !known.is_empty()).then_some(now);
        cancelled
    }

    /// openvpn3 would not end a session you asked it to end.
    pub fn refused(&mut self, profile: &str) {
        if let Some(t) = self.tracks.get_mut(profile) {
            t.stopping = None;
            // It is still there, so it is what counts.
            t.back = !t.before.is_empty();
            t.before.clear();
        }
    }

    /// No session of a cancelled start can turn up any more.
    pub fn settled(&self, profile: &str, now: f64) -> bool {
        self.tracks
            .get(profile)
            .and_then(|t| t.strays.as_ref())
            .is_none_or(|(until, _)| now >= *until)
    }

    /// You dismissed a red profile: the dead sessions to end with it, or
    /// `None` when it is not red.
    pub fn ack(&mut self, profile: &str, now: f64) -> Option<Vec<String>> {
        if !matches!(self.phase(profile), Phase::Failed | Phase::Dropped) {
            return None;
        }
        // Never one that is up: dismissing ends nothing that works.
        let dead: Vec<String> = self
            .sessions
            .values()
            .filter(|s| s.profile.as_deref() == Some(profile))
            .filter(|s| s.status.kind() != Kind::Connected)
            .map(|s| s.path.clone())
            .collect();
        let t = self.tracks.get_mut(profile)?;
        t.start = None;
        t.start_error = None;
        t.back = !t.before.is_empty();
        t.before.retain(|b| dead.contains(b));
        t.stopping = (!dead.is_empty()).then_some(now);
        t.phase = Phase::Off;
        t.reason = None;
        Some(dead)
    }

    /// A check begins; returns what it is of.
    pub fn checking(&mut self, profile: &str) -> Checking {
        let Some(t) = self.tracks.get_mut(profile) else {
            return Checking::default();
        };
        t.checking = true;
        Checking {
            path: t.path.clone(),
            epoch: t.epoch,
        }
    }

    /// What a check that begins now would be of.
    pub fn check_of(&self, profile: &str) -> Checking {
        self.tracks
            .get(profile)
            .map(|t| Checking {
                path: t.path.clone(),
                epoch: t.epoch,
            })
            .unwrap_or_default()
    }

    /// A check finished. One of a session that is gone, or of a connection
    /// before this one, proves nothing.
    pub fn checked(&mut self, profile: &str, of: &Checking, r: Report) {
        let current = self.check_of(profile) == *of;
        let Some(t) = self.tracks.get_mut(profile) else {
            return;
        };
        t.checking = false;
        if !current || !matches!(t.phase, Phase::Held | Phase::Stale) {
            return;
        }
        match r.health() {
            Health::Failing => t.fails += 1,
            // Not the tunnel's fault, and no proof of it either.
            Health::Offline => {}
            Health::Dns if !r.probes.is_empty() && !r.answered() => {}
            Health::Unchecked if !r.probes.is_empty() && !r.answered() => {}
            _ => t.fails = 0,
        }
        t.checks = Some(r);
    }

    /// What the last check said may no longer hold (the machine slept).
    pub fn unchecked(&mut self, profile: &str) {
        if let Some(t) = self.tracks.get_mut(profile)
            && t.phase == Phase::Held
        {
            t.checks = None;
        }
    }

    /// Consecutive failed checks, so the daemon can check again sooner.
    pub fn fails(&self, profile: &str) -> u32 {
        self.tracks.get(profile).map(|t| t.fails).unwrap_or(0)
    }

    /// The doctor looked again; what happened with that, if anything.
    #[must_use]
    pub fn set_doctor(&mut self, d: Doctor) -> Option<Effect> {
        let was = self.doctor.broken();
        let mut effect = None;
        if d.broken() != was && (d.broken() || self.doctor.at > 0.0) {
            let e = Entry {
                at: d.at,
                profile: String::new(),
                what: if d.broken() { "broken" } else { "repaired" }.into(),
                detail: d.summary(),
            };
            self.history.push(e.clone());
            effect = Some(Effect::History(e));
        }
        self.doctor = d;
        effect
    }

    pub fn doctor(&self) -> &Doctor {
        &self.doctor
    }

    /// An agent's request; returns its id, or why it cannot wait.
    pub fn ask(&mut self, mut a: Ask) -> Result<u64, String> {
        if self.asks.len() >= ASKS_MAX {
            return Err(format!("{ASKS_MAX} requests are waiting already"));
        }
        self.next_ask += 1;
        a.id = self.next_ask;
        for (text, max) in [
            (&mut a.reason, REQUEST_MAX),
            (&mut a.command, REQUEST_MAX),
            (&mut a.cwd, REQUEST_MAX),
            (&mut a.requester, REQUESTER_MAX),
        ] {
            *text = crate::text::clip(&crate::text::clean(text), max);
        }
        // Connected, only not checked yet: there is nothing to say yes to.
        a.accepted = self.phase(&a.profile) == Phase::Held;
        a.accepted_at = a.at;
        let id = a.id;
        self.asks.push(a);
        Ok(id)
    }

    /// You said Connect to a request: the profile to connect. `None` when
    /// it is not waiting (any more).
    pub fn accept(&mut self, id: u64, now: f64) -> Option<String> {
        let a = self.asks.iter_mut().find(|a| a.id == id)?;
        a.accepted = true;
        a.accepted_at = now + self.offset;
        Some(a.profile.clone())
    }

    /// Takes a request off the list (declined, failed, or its agent stopped
    /// waiting). False when it was not on it.
    pub fn drop_ask(&mut self, id: u64) -> bool {
        let n = self.asks.len();
        self.asks.retain(|a| a.id != id);
        self.asks.len() < n
    }

    /// The sign-in page a profile waits on, and which profile that is: the
    /// one named, or the first there is.
    pub fn signin_url(&self, profile: Option<&str>) -> Option<(String, String)> {
        self.cfg
            .profiles
            .iter()
            .filter(|p| profile.is_none_or(|n| n == p.name))
            .find_map(|p| {
                let before = &self.tracks.get(&p.name)?.before;
                let url = self.session_of(p, before)?.status.url()?;
                Some((p.name.clone(), url))
            })
    }

    /// The profile's phase as of the last refresh.
    pub fn phase(&self, profile: &str) -> Phase {
        self.tracks
            .get(profile)
            .map(|t| t.phase)
            .unwrap_or_default()
    }

    /// Recomputes every profile's phase and the snapshot, and says what the
    /// daemon must do about it.
    pub fn refresh(&mut self, now: f64) -> Vec<Effect> {
        let mut effects = vec![];
        let profiles = self.cfg.profiles.clone();
        let mut views = vec![];
        let addresses = self.cfg.drawer.addresses;
        let default = self.cfg.default_profile().map(|p| p.name.clone());
        for p in &profiles {
            // Sessions from before the last connect (ending, or failed) are
            // not the one it started, for as long as they linger.
            let owned = self.paths_of(&p.name);
            let before = {
                let t = self.tracks.entry(p.name.clone()).or_default();
                // What a cancelled start left behind is ended, not shown: no
                // later start begins until none can turn up any more, so it
                // is never that one's.
                if let Some((until, known)) = &mut t.strays {
                    for path in owned.iter().filter(|o| !known.contains(o)) {
                        effects.push(Effect::End(path.clone()));
                        t.before.push(path.clone());
                    }
                    known.extend(t.before.iter().cloned());
                    if now >= *until {
                        t.strays = None;
                    }
                }
                if t.stopping.is_some_and(|at| now - at > STOPPING_FOR) {
                    t.stopping = None;
                }
                t.before.retain(|b| owned.contains(b));
                // One that will not go is there, whatever was asked of it.
                if t.before.is_empty() || t.start.is_some() || t.stopping.is_some() {
                    t.lingering = None;
                } else if now - *t.lingering.get_or_insert(now) > STOPPING_FOR {
                    t.before.clear();
                    t.lingering = None;
                    t.back = true;
                }
                t.before.clone()
            };
            let session = self.session_of(p, &before).cloned();
            // What is said about it, and kept, never has the server's name.
            let said = session.as_ref().map(Session::nameless);
            let silence_limit = self.cfg.checks.silence as f64;
            let grace = self.cfg.checks.grace as f64;
            let start_timeout = self.cfg.openvpn3.start_timeout as f64 + 10.0;
            let wall = now + self.offset;
            let t = self.tracks.entry(p.name.clone()).or_default();
            let back = t.back;
            // A different session than last time starts from scratch.
            let mut replaced = false;
            if let Some(s) = &session {
                if t.path.as_deref() != Some(&s.path) {
                    replaced = true;
                    t.epoch += 1;
                    t.path = Some(s.path.clone());
                    t.connected_at = None;
                    t.trying_since = None;
                    t.accepted = 0;
                    t.fails = 0;
                    t.checks = None;
                    t.silence.reset();
                    t.silence
                        .sample(now, s.stat("BYTES_IN"), s.stat("BYTES_OUT"));
                }
                match s.status.kind() {
                    Kind::Starting | Kind::Reconnecting => {
                        t.trying_since.get_or_insert(now);
                    }
                    _ => t.trying_since = None,
                }
                if s.status.kind() != Kind::Connected {
                    // What was checked before it went away proves nothing
                    // once it is back.
                    t.epoch += 1;
                    t.fails = 0;
                    t.checks = None;
                    t.silence.reset();
                }
            }
            let (phase, reason) = derive(
                t,
                said.as_ref(),
                replaced,
                now,
                &Limits {
                    grace,
                    silence: silence_limit,
                    start: start_timeout,
                    manager: self.openvpn3,
                    offline: self.offline,
                },
            );

            // Remember when the session connected.
            match &session {
                Some(s) => {
                    let kind = s.status.kind();
                    if kind == Kind::Connected {
                        t.accepted = s.stat("AUTH_FAILED");
                    }
                    if kind == Kind::Connected && t.connected_at.is_none() {
                        // Seen connected for the first time: if Tablet was
                        // just started, the session's age is the best guess.
                        let was_there = !t.seen || t.back || t.phase == Phase::Off;
                        t.connected_at = Some(if was_there && s.created > 0.0 {
                            s.created
                        } else {
                            wall
                        });
                    }
                    t.back = false;
                    // The session a start was for is here.
                    if t.start.take().is_some() || kind == Kind::Connected {
                        t.start_error = None;
                    }
                }
                None => {
                    if t.path.take().is_some() {
                        t.trying_since = None;
                        t.connected_at = None;
                        t.checks = None;
                        t.fails = 0;
                        t.silence.reset();
                    }
                }
            }
            // A disconnect you asked for is over once its session is gone.
            if owned.is_empty() && t.strays.is_none() {
                t.stopping = None;
            }

            if phase != t.phase {
                // One that would not go never went: no news.
                if t.seen
                    && !back
                    && let Some(e) = history_for(&p.name, t.phase, phase, reason.as_deref(), wall)
                {
                    effects.push(Effect::History(e.clone()));
                    self.history.push(e);
                }
                if phase == Phase::Held && t.phase != Phase::Stale {
                    effects.push(Effect::Check(p.name.clone()));
                }
                t.phase = phase;
                t.since = wall;
            }
            if phase == Phase::Failed && t.start.take().is_some() {
                t.start_error = reason.clone();
            }
            // Until something was read, there is nothing to have seen.
            t.seen |= self.scanned > 0;
            t.reason = reason.clone();

            let busy = if t.checking {
                Some("checking".to_string())
            } else if t.stopping.is_some() && session.is_some() {
                Some("disconnecting".to_string())
            } else if t.start.is_some() {
                Some("connecting".to_string())
            } else {
                None
            };
            let health = match (&t.checks, phase) {
                (Some(r), Phase::Held) => r.health(),
                _ => Health::Unchecked,
            };
            let usable = phase == Phase::Held
                && match (health, &t.checks) {
                    (Health::Unchecked, checks) => p.probes.is_empty() || checks.is_some(),
                    (Health::Failing | Health::Offline, _) => false,
                    (_, Some(r)) if r.no_device.is_some() => false,
                    (Health::Dns, Some(r)) => r.probes.is_empty() || r.answered(),
                    _ => true,
                };
            views.push(ProfileView {
                health,
                usable,
                name: p.name.clone(),
                default: default.as_deref() == Some(&p.name),
                ovpn: crate::paths::tilde(&p.ovpn_path()),
                phase,
                since: t.since,
                connected_at: if phase.up() { t.connected_at } else { None },
                reason,
                signin_page: session.as_ref().is_some_and(|s| s.status.url().is_some()),
                session: session.as_ref().map(|s| s.shown(addresses)),
                checks: t.checks.clone(),
                silent_for: t.silence.silent_for(now).filter(|s| *s >= 15.0),
                busy,
            });
        }

        // Requests settle once their profile is held, or fail with it.
        let mut settled = vec![];
        for a in &self.asks {
            let Some(v) = views.iter().find(|v| v.name == a.profile) else {
                settled.push((a.id, Err(format!("there is no profile `{}`", a.profile))));
                continue;
            };
            if v.usable {
                settled.push((a.id, Ok(())));
            } else if a.accepted && v.since >= a.accepted_at {
                // What you said yes to did not work out.
                let why = v.reason.clone().unwrap_or_default();
                match v.phase {
                    Phase::Failed | Phase::Dropped | Phase::Stale => settled.push((
                        a.id,
                        Err(format!("{} is {}: {why}", a.profile, v.phase.label())),
                    )),
                    Phase::Off => settled.push((a.id, Err("you cancelled it".into()))),
                    _ => {}
                }
            }
        }
        for (id, r) in settled {
            self.asks.retain(|a| a.id != id);
            effects.push(Effect::Resolve(id, r));
        }

        let others: Vec<Session> = self
            .sessions
            .values()
            .filter(|s| s.profile.is_none())
            .map(|s| s.shown(addresses))
            .collect();
        let keep = self.history.len().saturating_sub(HISTORY_SHOWN);
        let mut snap = Snapshot {
            version: env!("CARGO_PKG_VERSION").into(),
            now: now + self.offset,
            lamp: String::new(),
            word: String::new(),
            profiles: views,
            others,
            asks: self.asks.clone(),
            doctor: self.doctor.clone(),
            history: self.history[keep..].iter().rev().cloned().collect(),
            openvpn3: self.openvpn3,
            unknown: !self.known_at_all(),
            config_error: self.cfg_error.clone(),
        };
        if self.history.len() > HISTORY_SHOWN * 4 {
            self.history.drain(..self.history.len() - HISTORY_SHOWN);
        }
        let red: Vec<Red> = self
            .tracks
            .iter()
            .filter(|(_, t)| matches!(t.phase, Phase::Failed | Phase::Dropped))
            .map(|(name, t)| red_of(name, t))
            .chain(self.parked.values().cloned())
            .collect();
        if red != self.red {
            self.red = red.clone();
            effects.push(Effect::Red(red));
        }
        (snap.lamp, snap.word) = {
            let (lamp, word) = crate::bar::lamp(&snap);
            (lamp.to_string(), word.to_string())
        };
        let line = serde_json::to_string(&crate::bar::line(&snap, &self.cfg)).unwrap_or_default();
        if line != self.bar_line {
            self.bar_line = line.clone();
            effects.push(Effect::Bar(line));
        }
        self.snap = snap;
        effects
    }
}

fn red_of(name: &str, t: &Track) -> Red {
    Red {
        profile: name.to_string(),
        phase: t.phase,
        since: t.since,
        reason: t.reason.clone().unwrap_or_default(),
    }
}

struct Limits {
    grace: f64,
    silence: f64,
    start: f64,
    /// openvpn3's session manager is running.
    manager: bool,
    /// This machine has no way out.
    offline: bool,
}

/// A profile's phase and why, from its session and memory. `replaced`: the
/// session is not the one it had last time.
fn derive(
    t: &Track,
    s: Option<&Session>,
    replaced: bool,
    now: f64,
    limits: &Limits,
) -> (Phase, Option<String>) {
    let Some(s) = s else {
        if let Some(e) = &t.start_error {
            return (Phase::Failed, Some(e.clone()));
        }
        if let Some(start) = &t.start {
            if now - start.at > limits.start {
                return (
                    Phase::Failed,
                    Some("openvpn3 never started a session".into()),
                );
            }
            if start.exited.is_some_and(|at| now - at > SHOWS_UP) {
                return (
                    Phase::Failed,
                    Some("openvpn3 said it started a session, and there is none".into()),
                );
            }
            return (Phase::Starting, Some("starting openvpn3".into()));
        }
        if t.stopping.is_some() {
            return (Phase::Off, None);
        }
        let how = if limits.manager {
            "ended"
        } else {
            "went away with openvpn3's session manager"
        };
        return match t.phase {
            // A session that was up went away by itself.
            Phase::Held | Phase::Stale | Phase::Reconnecting if t.path.is_some() => (
                Phase::Dropped,
                Some(format!("the session {how} without being asked to")),
            ),
            // One that never got there did not drop; it failed.
            Phase::SignIn => (
                Phase::Failed,
                Some(format!("the session {how} before the sign-in was done")),
            ),
            Phase::Starting if t.path.is_some() => (
                Phase::Failed,
                Some(format!("the session {how} before it connected")),
            ),
            // Red stays red until you act.
            Phase::Dropped | Phase::Failed => (t.phase, t.reason.clone()),
            _ => (Phase::Off, None),
        };
    };
    let kind = s.status.kind();
    let failure = s.failure(t.accepted);
    // Dismissed or disconnected on purpose: what is left of it is going.
    if t.stopping.is_some() && (matches!(kind, Kind::Failed | Kind::Ended) || failure.is_some()) {
        return (Phase::Off, None);
    }
    let was_up = t.connected_at.is_some();
    // The session it is red about, so the reason it has is the one to keep.
    // One that was there before the daemon that remembers it as red is.
    let known = !replaced || (!t.seen && s.created > 0.0 && s.created <= t.since);
    let red = t.phase == Phase::Failed && known;
    match kind {
        Kind::Connected => {
            if t.fails >= 2 {
                let n = t.checks.as_ref().map(|c| c.probes.len()).unwrap_or(0);
                let what = if n == 1 {
                    "the probe".to_string()
                } else {
                    format!("all {n} probes")
                };
                return (
                    Phase::Stale,
                    Some(format!(
                        "openvpn3 says connected, but {what} failed twice in a row"
                    )),
                );
            }
            if let Some(quiet) = t.silence.silent_for(now)
                && limits.silence > 0.0
                && quiet >= limits.silence
                && !limits.offline
            {
                return (
                    Phase::Stale,
                    Some(format!(
                        "the server has sent nothing for {} while traffic kept going out",
                        crate::text::span(quiet)
                    )),
                );
            }
            (Phase::Held, None)
        }
        Kind::SignIn => (Phase::SignIn, Some(s.status.describe())),
        Kind::Failed => (Phase::Failed, failure),
        Kind::Ended if red => (Phase::Failed, t.reason.clone()),
        // Found ending: whatever it was, it is nobody's news.
        Kind::Ended if replaced => match t.phase {
            Phase::Failed | Phase::Dropped => (t.phase, t.reason.clone()),
            _ => (Phase::Off, None),
        },
        Kind::Ended if was_up => (
            Phase::Dropped,
            Some(format!("openvpn3: {}", s.status.describe())),
        ),
        Kind::Ended => (
            Phase::Failed,
            Some(format!(
                "the session ended before it connected ({})",
                s.status.describe()
            )),
        ),
        Kind::Paused => (Phase::Reconnecting, Some("paused".into())),
        Kind::Starting | Kind::Reconnecting => {
            if let Some(why) = failure {
                return (Phase::Failed, Some(why));
            }
            let waited = now - t.trying_since.unwrap_or(now);
            let reconnecting = was_up || kind == Kind::Reconnecting;
            let late = limits.grace > 0.0 && waited > limits.grace;
            // Dismissed: it is on its way out.
            if late && t.stopping.is_some() {
                return (Phase::Off, None);
            }
            if late || red {
                let doing = if reconnecting {
                    "reconnecting"
                } else {
                    "connecting"
                };
                return (
                    Phase::Failed,
                    Some(if late {
                        format!("still {doing} after {}", crate::text::span(waited))
                    } else {
                        // Red until it connects after all, or you act.
                        t.reason.clone().unwrap_or_default()
                    }),
                );
            }
            if reconnecting {
                (Phase::Reconnecting, Some(s.status.describe()))
            } else {
                (Phase::Starting, Some(s.status.describe()))
            }
        }
    }
}

fn history_for(
    profile: &str,
    from: Phase,
    to: Phase,
    reason: Option<&str>,
    now: f64,
) -> Option<Entry> {
    // Never the server: history is shown on screens it must not be on.
    let (what, detail) = match (from, to) {
        (Phase::Reconnecting, Phase::Held) => ("reconnected", String::new()),
        (Phase::Stale, Phase::Held) => ("recovered", "the tunnel answers again".to_string()),
        (_, Phase::Held) => ("connected", String::new()),
        (_, Phase::Stale) => ("stale", reason.unwrap_or_default().to_string()),
        (Phase::Held | Phase::Stale, Phase::Reconnecting) => {
            ("reconnecting", reason.unwrap_or_default().to_string())
        }
        (_, Phase::Failed) => ("failed", reason.unwrap_or_default().to_string()),
        (_, Phase::Dropped) => ("dropped", reason.unwrap_or_default().to_string()),
        (_, Phase::SignIn) => ("signin", reason.unwrap_or_default().to_string()),
        (
            Phase::Held | Phase::Stale | Phase::Reconnecting | Phase::SignIn | Phase::Starting,
            Phase::Off,
        ) => ("disconnected", String::new()),
        _ => return None,
    };
    Some(Entry {
        at: now,
        profile: profile.to_string(),
        what: what.into(),
        detail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openvpn::minor;

    fn cfg() -> Config {
        Config::parse(
            r#"
[checks]
grace = 60
silence = 90

[[profile]]
name = "work"
ovpn = "/home/user/work.ovpn"
probes = ["git.corp.example.com:22", "wiki.corp.example.com"]
"#,
        )
        .unwrap()
    }

    fn session(path: &str, minor: u32, created: f64) -> Session {
        Session {
            path: path.into(),
            config_name: "/home/user/work.ovpn".into(),
            server: "vpn.example.com".into(),
            device: "tun0".into(),
            profile: Some("work".into()),
            created,
            status: Status {
                major: 2,
                minor,
                message: String::new(),
            },
            ..Default::default()
        }
    }

    /// A whole scan that found these.
    fn sessions(m: &mut Model, list: Vec<Session>, now: f64) {
        let r = m.begin_read();
        m.scan(r, Some(Scan::of(list)), now);
    }

    fn begin(m: &mut Model, now: f64) -> u64 {
        m.begin_start("work", false, now).unwrap()
    }

    fn connected(m: &mut Model, path: &str) {
        sessions(m, vec![session(path, minor::CONN_CONNECTED, 0.0)], 0.0);
        m.refresh(0.0);
        assert_eq!(phase(m), Phase::Held);
    }

    /// One session read on its own.
    fn read(m: &mut Model, s: Session, now: f64) {
        let r = m.begin_read();
        m.session(r, s, now);
    }

    fn phase(m: &Model) -> Phase {
        m.snap.profile("work").unwrap().phase
    }

    fn whats(e: &[Effect]) -> Vec<String> {
        e.iter()
            .filter_map(|e| match e {
                Effect::History(h) => Some(h.what.clone()),
                _ => None,
            })
            .collect()
    }

    fn report(ok: bool) -> Report {
        let p = |t: &str| crate::checks::Probe {
            target: t.into(),
            ok,
            ms: 30,
            error: (!ok).then(|| "timed out".into()),
            ..Default::default()
        };
        Report {
            at: 0.0,
            device: "tun0".into(),
            probes: vec![p("git.corp.example.com:22"), p("wiki.corp.example.com")],
            ..Default::default()
        }
    }

    /// A check of the session at `path` that began just now finished.
    fn checked(m: &mut Model, path: &str, r: Report) {
        let of = Checking {
            path: Some(path.into()),
            ..m.check_of("work")
        };
        m.checked("work", &of, r);
    }

    #[test]
    fn what_was_there_at_start_is_not_news() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 10.0)],
            50.0,
        );
        let e = m.refresh(50.0);
        assert_eq!(phase(&m), Phase::Held);
        assert!(whats(&e).is_empty());
        assert!(e.contains(&Effect::Check("work".into())));
    }

    #[test]
    fn a_click_connects_through_sign_in() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        assert_eq!(phase(&m), Phase::Off);
        begin(&mut m, 1.0);
        m.refresh(1.0);
        assert_eq!(phase(&m), Phase::Starting);
        assert_eq!(m.snap.lamp, "connecting");
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTING, 2.0)],
            2.0,
        );
        m.refresh(2.0);
        assert_eq!(phase(&m), Phase::Starting);
        let mut s = session("/s/1", minor::SESS_AUTH_URL, 2.0);
        s.status.message = "https://login.example.com/x".into();
        read(&mut m, s, 3.0);
        let e = m.refresh(3.0);
        assert_eq!(phase(&m), Phase::SignIn);
        assert_eq!(whats(&e), vec!["signin"]);
        assert_eq!(m.snap.lamp, "signin");
        assert!(m.snap.profile("work").unwrap().signin_page);
        assert_eq!(
            m.signin_url(None),
            Some(("work".into(), "https://login.example.com/x".into()))
        );
        assert_eq!(m.signin_url(Some("lab")), None);
        let json = serde_json::to_string(&m.snap).unwrap();
        assert!(!json.contains("login.example.com"), "{json}");
        assert!(m.status(
            "/s/1",
            Status {
                major: 2,
                minor: minor::CONN_CONNECTED,
                message: String::new()
            }
        ));
        let e = m.refresh(20.0);
        assert_eq!(phase(&m), Phase::Held);
        assert_eq!(whats(&e), vec!["connected"]);
        assert!(e.contains(&Effect::Check("work".into())));
        assert_eq!(m.snap.profile("work").unwrap().connected_at, Some(20.0));
        assert_eq!(m.snap.lamp, "unchecked");
        checked(&mut m, "/s/1", report(true));
        m.refresh(24.0);
        assert_eq!(m.snap.lamp, "held");
    }

    #[test]
    fn a_session_found_at_start_counts_from_its_creation() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 1000.0)],
            5000.0,
        );
        m.refresh(5000.0);
        assert_eq!(phase(&m), Phase::Held);
        assert_eq!(m.snap.profile("work").unwrap().connected_at, Some(1000.0));
    }

    #[test]
    fn a_session_that_vanishes_is_dropped_until_acknowledged() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 0.0)],
            0.0,
        );
        m.refresh(0.0);
        sessions(&mut m, vec![], 0.0);
        let e = m.refresh(10.0);
        assert_eq!(phase(&m), Phase::Dropped);
        assert_eq!(whats(&e), vec!["dropped"]);
        assert_eq!(m.snap.lamp, "dropped");
        // Still red later.
        m.refresh(500.0);
        assert_eq!(phase(&m), Phase::Dropped);
        m.ack("work", 1.0).unwrap();
        m.refresh(501.0);
        assert_eq!(phase(&m), Phase::Off);
        assert_eq!(m.snap.lamp, "off");
    }

    #[test]
    fn a_session_that_cannot_be_read_is_not_gone() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        let one = session("/s/1", minor::CONN_CONNECTED, 0.0);
        sessions(&mut m, vec![one.clone()], 0.0);
        m.refresh(0.0);
        // Listed, but its backend did not answer.
        let r = m.begin_read();
        m.scan(
            r,
            Some(Scan {
                listed: vec!["/s/1".into()],
                sessions: vec![],
            }),
            5.0,
        );
        m.refresh(5.0);
        assert_eq!(phase(&m), Phase::Held);
        // One nobody has read yet is worth another look.
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        let r = m.begin_read();
        m.scan(
            r,
            Some(Scan {
                listed: vec!["/s/1".into()],
                sessions: vec![],
            }),
            5.0,
        );
        assert!(m.watching());
        sessions(&mut m, vec![one], 6.0);
        m.refresh(6.0);
        assert_eq!(phase(&m), Phase::Held);
    }

    #[test]
    fn reads_apply_in_the_order_they_began() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        // A slow scan that began before the session existed.
        let slow = m.begin_read();
        read(&mut m, session("/s/1", minor::CONN_CONNECTED, 1.0), 1.0);
        m.scan(slow, Some(Scan::default()), 2.0);
        m.refresh(2.0);
        assert_eq!(phase(&m), Phase::Held, "the slow scan predates it");
        // An older scan that still lists it, after a newer one that does not.
        let old = m.begin_read();
        sessions(&mut m, vec![], 3.0);
        m.scan(
            old,
            Some(Scan::of(vec![session("/s/1", minor::CONN_CONNECTED, 1.0)])),
            3.1,
        );
        m.refresh(3.1);
        assert_eq!(phase(&m), Phase::Dropped);
        // Listed again by a newer scan: it is alive after all.
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 1.0)],
            4.0,
        );
        m.refresh(4.0);
        assert_eq!(phase(&m), Phase::Held);
        // A read from before a status change does not undo it.
        let old = m.begin_read();
        m.status(
            "/s/1",
            Status {
                major: 2,
                minor: minor::CONN_RECONNECTING,
                message: String::new(),
            },
        );
        m.session(old, session("/s/1", minor::CONN_CONNECTED, 1.0), 5.0);
        m.refresh(5.0);
        assert_eq!(phase(&m), Phase::Reconnecting);
    }

    #[test]
    fn a_session_manager_that_goes_away_takes_its_sessions() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 0.0)],
            0.0,
        );
        m.refresh(0.0);
        assert!(m.snap.openvpn3);
        let r = m.begin_read();
        m.scan(r, None, 1.0);
        m.refresh(1.0);
        assert_eq!(phase(&m), Phase::Dropped);
        assert!(!m.snap.openvpn3 && !m.watching());
    }

    #[test]
    fn a_disconnect_you_asked_for_is_not_a_drop() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 0.0)],
            0.0,
        );
        m.refresh(0.0);
        m.stopping("work", 0.5);
        m.status(
            "/s/1",
            Status {
                major: 2,
                minor: minor::CONN_DISCONNECTED,
                message: String::new(),
            },
        );
        m.refresh(1.0);
        assert_eq!(phase(&m), Phase::Off);
        // Still listed a moment later, still not a drop.
        m.refresh(1.5);
        assert_eq!(phase(&m), Phase::Off);
        // A read that started before it went comes back late: ignored.
        let early = m.begin_read();
        sessions(&mut m, vec![], 1.8);
        m.refresh(1.8);
        m.session(early, session("/s/1", minor::CONN_DISCONNECTED, 0.0), 1.9);
        let e = m.refresh(2.0);
        assert_eq!(phase(&m), Phase::Off);
        assert!(whats(&e).is_empty());
    }

    #[test]
    fn a_refused_sign_in_that_lingers_is_failed() {
        // The session from Nov 11: CONN_CONNECTING with AUTH_FAILED = 1,
        // for a day, while the old lamp said connected.
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        let mut s = session("/s/1", minor::CONN_CONNECTING, 0.0);
        s.stats.insert("AUTH_FAILED".into(), 1);
        sessions(&mut m, vec![s], 0.0);
        let e = m.refresh(0.0);
        assert_eq!(phase(&m), Phase::Failed);
        assert_eq!(whats(&e), vec!["failed"]);
        assert!(
            m.snap
                .profile("work")
                .unwrap()
                .reason
                .as_deref()
                .unwrap()
                .contains("refused")
        );
        assert_eq!(m.snap.lamp, "failed");
        // Dismissed: the dead session is being disconnected, so it is off.
        m.ack("work", 1.0).unwrap();
        let e = m.refresh(1.0);
        assert_eq!(phase(&m), Phase::Off);
        m.status(
            "/s/1",
            Status {
                major: 2,
                minor: minor::CONN_DISCONNECTED,
                message: String::new(),
            },
        );
        let e2 = m.refresh(1.2);
        assert_eq!(phase(&m), Phase::Off);
        assert!(whats(&e).is_empty() && whats(&e2).is_empty());
    }

    #[test]
    fn connecting_too_long_fails() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTING, 0.0)],
            0.0,
        );
        m.refresh(0.0);
        assert_eq!(phase(&m), Phase::Starting);
        m.refresh(61.0);
        assert_eq!(phase(&m), Phase::Failed);
        assert!(
            m.snap
                .profile("work")
                .unwrap()
                .reason
                .as_deref()
                .unwrap()
                .starts_with("still connecting")
        );
    }

    #[test]
    fn a_quick_connect_after_a_disconnect_ignores_the_old_session() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 100.0)],
            100.0,
        );
        m.refresh(100.0);
        m.stopping("work", 100.2);
        m.status(
            "/s/1",
            Status {
                major: 2,
                minor: minor::CONN_DISCONNECTED,
                message: String::new(),
            },
        );
        m.refresh(100.5);
        assert_eq!(phase(&m), Phase::Off);
        // Connect again while the old one is still listed as ending.
        begin(&mut m, 100.8);
        let e = m.refresh(100.8);
        assert_eq!(phase(&m), Phase::Starting);
        assert!(whats(&e).is_empty());
        sessions(
            &mut m,
            vec![
                session("/s/1", minor::CONN_DISCONNECTED, 100.0),
                session("/s/2", minor::CONN_CONNECTING, 101.0),
            ],
            101.0,
        );
        m.refresh(101.0);
        assert_eq!(phase(&m), Phase::Starting);
        sessions(
            &mut m,
            vec![session("/s/2", minor::CONN_CONNECTED, 101.0)],
            102.0,
        );
        m.refresh(102.0);
        assert_eq!(phase(&m), Phase::Held);
    }

    #[test]
    fn a_new_session_that_fails_at_once_is_failed() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        begin(&mut m, 1.0);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_AUTH_FAILED, 1.5)],
            2.0,
        );
        m.refresh(2.0);
        assert_eq!(phase(&m), Phase::Failed);
    }

    #[test]
    fn one_start_at_a_time() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        let id = m.begin_start("work", true, 1.0).unwrap();
        assert!(m.begin_start("work", true, 1.0).is_err());
        assert!(m.begin_start("work", false, 1.0).is_err());
        assert!(m.starting("work", id));
        // A connect leaves a profile that is up alone.
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        assert_eq!(m.begin_start("work", true, 1.0), Err(Phase::Held));
    }

    #[test]
    fn a_cancelled_start_stays_cancelled() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        let id = begin(&mut m, 1.0);
        m.refresh(1.0);
        assert!(m.stopping("work", 1.5));
        m.refresh(1.5);
        assert_eq!(phase(&m), Phase::Off);
        assert!(!m.starting("work", id) && !m.settled("work", 2.0));
        // What it still left behind is ended, once.
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTING, 2.0)],
            2.0,
        );
        let e = m.refresh(2.0);
        assert!(e.contains(&Effect::End("/s/1".into())));
        assert!(!m.refresh(2.1).contains(&Effect::End("/s/1".into())));
        // Its late word changes nothing for a newer start.
        sessions(&mut m, vec![], 3.0);
        m.refresh(4.6);
        assert!(m.settled("work", 4.6));
        let newer = begin(&mut m, 5.0);
        m.start_failed("work", id, "killed".into());
        m.refresh(5.0);
        assert_eq!(phase(&m), Phase::Starting);
        assert!(m.starting("work", newer));
    }

    #[test]
    fn a_session_started_by_hand_long_after_a_cancel_is_kept() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        begin(&mut m, 1.0);
        m.stopping("work", 1.5);
        m.refresh(10.0);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 11.0)],
            11.0,
        );
        let e = m.refresh(11.0);
        assert!(!e.iter().any(|x| matches!(x, Effect::End(_))));
        assert_eq!(phase(&m), Phase::Held);
    }

    #[test]
    fn a_start_with_nothing_to_show_fails() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        let id = begin(&mut m, 1.0);
        m.start_exited("work", id, 3.0);
        m.refresh(4.0);
        assert_eq!(phase(&m), Phase::Starting);
        m.refresh(14.0);
        assert_eq!(phase(&m), Phase::Failed);
        // And does not stand in the way of the next one.
        assert!(m.begin_start("work", false, 15.0).is_ok());
        // Past the CLI's own time limit too.
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        begin(&mut m, 1.0);
        m.refresh(400.0);
        assert_eq!(phase(&m), Phase::Failed);
        assert!(m.begin_start("work", false, 401.0).is_ok());
    }

    #[test]
    fn a_connect_that_cannot_begin_says_why() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        m.cannot_start("work", "~/work.ovpn does not exist".into());
        m.refresh(1.0);
        assert_eq!(phase(&m), Phase::Failed);
        // Never over a tunnel that is there.
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        m.cannot_start("work", "openvpn3 is broken".into());
        m.refresh(1.0);
        assert_eq!(phase(&m), Phase::Held);
    }

    #[test]
    fn dismissing_is_only_for_red() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        assert_eq!(m.ack("work", 1.0), None);
        // So a real drop later is still red.
        sessions(&mut m, vec![], 2.0);
        m.refresh(2.0);
        assert_eq!(phase(&m), Phase::Dropped);
        assert_eq!(m.ack("work", 3.0), Some(vec![]));
        m.refresh(3.0);
        assert_eq!(phase(&m), Phase::Off);
    }

    #[test]
    fn a_disconnect_that_does_not_happen_is_forgotten() {
        for how in ["refused", "ignored"] {
            let mut m = Model::new(cfg(), None, vec![], vec![]);
            connected(&mut m, "/s/1");
            m.stopping("work", 1.0);
            m.refresh(1.0);
            assert_eq!(
                m.snap.profile("work").unwrap().busy.as_deref(),
                Some("disconnecting")
            );
            if how == "refused" {
                m.refused("work");
            }
            m.refresh(20.0);
            assert_eq!(m.snap.profile("work").unwrap().busy, None, "{how}");
            sessions(&mut m, vec![], 30.0);
            m.refresh(30.0);
            assert_eq!(phase(&m), Phase::Dropped, "{how}");
        }
    }

    #[test]
    fn a_failed_session_beside_a_working_one_does_not_hide_it() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(
            &mut m,
            vec![
                session("/s/1", minor::CONN_CONNECTED, 10.0),
                session("/s/2", minor::CONN_AUTH_FAILED, 20.0),
            ],
            30.0,
        );
        m.refresh(30.0);
        assert_eq!(phase(&m), Phase::Held);
        assert_eq!(m.paths_of("work").len(), 2, "both end with it");
    }

    #[test]
    fn reconnects_by_itself() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 0.0)],
            0.0,
        );
        m.refresh(0.0);
        m.status(
            "/s/1",
            Status {
                major: 2,
                minor: minor::CONN_RECONNECTING,
                message: String::new(),
            },
        );
        let e = m.refresh(100.0);
        assert_eq!(phase(&m), Phase::Reconnecting);
        assert_eq!(whats(&e), vec!["reconnecting"]);
        m.status(
            "/s/1",
            Status {
                major: 2,
                minor: minor::CONN_CONNECTED,
                message: String::new(),
            },
        );
        let e = m.refresh(109.0);
        assert_eq!(phase(&m), Phase::Held);
        assert_eq!(whats(&e), vec!["reconnected"]);
        // Stuck reconnecting past the grace period.
        m.status(
            "/s/1",
            Status {
                major: 2,
                minor: minor::CONN_RECONNECTING,
                message: String::new(),
            },
        );
        m.refresh(200.0);
        m.refresh(261.0);
        assert_eq!(phase(&m), Phase::Failed);
        // Trying once more is not getting there: still red, until it is.
        move_to(&mut m, minor::CONN_CONNECTING);
        m.refresh(262.0);
        assert_eq!(phase(&m), Phase::Failed);
        move_to(&mut m, minor::CONN_CONNECTED);
        let e = m.refresh(263.0);
        assert_eq!(phase(&m), Phase::Held);
        assert_eq!(whats(&e), vec!["connected"]);
    }

    fn move_to(m: &mut Model, minor: u32) {
        m.status(
            "/s/1",
            Status {
                major: 2,
                minor,
                message: String::new(),
            },
        );
    }

    #[test]
    fn taking_turns_connecting_and_reconnecting_still_runs_out() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        for i in 0..30 {
            let t = 10.0 + i as f64 * 3.0;
            move_to(
                &mut m,
                if i % 2 == 0 {
                    minor::CONN_RECONNECTING
                } else {
                    minor::CONN_CONNECTING
                },
            );
            m.refresh(t);
        }
        assert_eq!(phase(&m), Phase::Failed);
    }

    #[test]
    fn a_refusal_before_a_sign_in_that_worked_is_over() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        let mut s = session("/s/1", minor::CONN_CONNECTED, 0.0);
        s.stats.insert("AUTH_FAILED".into(), 1);
        sessions(&mut m, vec![s.clone()], 0.0);
        m.refresh(0.0);
        s.status.minor = minor::CONN_RECONNECTING;
        read(&mut m, s.clone(), 1.0);
        m.refresh(1.0);
        assert_eq!(phase(&m), Phase::Reconnecting);
        s.stats.insert("AUTH_FAILED".into(), 2);
        read(&mut m, s, 2.0);
        m.refresh(2.0);
        assert_eq!(phase(&m), Phase::Failed);
    }

    #[test]
    fn a_refused_sign_in_keeps_its_reason_to_the_end() {
        // What openvpn3 really does: refused, then the session is removed.
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        begin(&mut m, 1.0);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_AUTH_FAILED, 1.5)],
            2.0,
        );
        m.refresh(2.0);
        move_to(&mut m, minor::CONN_DISCONNECTED);
        m.refresh(2.2);
        sessions(&mut m, vec![], 3.0);
        let e = m.refresh(3.0);
        assert_eq!(phase(&m), Phase::Failed);
        assert!(whats(&e).is_empty());
        assert_eq!(
            m.snap.profile("work").unwrap().reason.as_deref(),
            Some("the server refused the sign-in")
        );
    }

    #[test]
    fn a_session_that_never_connected_did_not_drop() {
        for (minor, says) in [
            (minor::SESS_AUTH_URL, "sign-in"),
            (minor::CONN_CONNECTING, "before it connected"),
        ] {
            let mut m = Model::new(cfg(), None, vec![], vec![]);
            sessions(&mut m, vec![], 0.0);
            m.refresh(0.0);
            begin(&mut m, 1.0);
            sessions(&mut m, vec![session("/s/1", minor, 1.5)], 2.0);
            m.refresh(2.0);
            sessions(&mut m, vec![], 3.0);
            m.refresh(3.0);
            assert_eq!(phase(&m), Phase::Failed);
            let why = m.snap.profile("work").unwrap().reason.clone().unwrap();
            assert!(why.contains(says), "{why}");
        }
    }

    #[test]
    fn red_is_remembered_for_the_next_daemon() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        sessions(&mut m, vec![], 10.0);
        let red = m
            .refresh(10.0)
            .into_iter()
            .find_map(|e| match e {
                Effect::Red(r) => Some(r),
                _ => None,
            })
            .unwrap();
        assert_eq!(red.len(), 1);
        let mut m = Model::new(cfg(), None, vec![], red.clone());
        let e = m.refresh(20.0);
        assert_eq!(phase(&m), Phase::Dropped);
        assert!(whats(&e).is_empty(), "not news twice");
        assert_eq!(m.snap.profile("work").unwrap().since, 10.0);
        // Back by itself, or dismissed: forgotten.
        sessions(
            &mut m,
            vec![session("/s/2", minor::CONN_CONNECTED, 21.0)],
            21.0,
        );
        let e = m.refresh(21.0);
        assert_eq!(phase(&m), Phase::Held);
        assert!(e.contains(&Effect::Red(vec![])));
        let mut m = Model::new(cfg(), None, vec![], red);
        m.refresh(20.0);
        m.ack("work", 21.0);
        assert!(m.refresh(21.0).contains(&Effect::Red(vec![])));
    }

    #[test]
    fn a_broken_config_keeps_the_last_one_that_worked() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        sessions(&mut m, vec![], 10.0);
        m.refresh(10.0);
        m.config_broken("config.toml: unknown field `zone`".into());
        m.refresh(11.0);
        assert_eq!(phase(&m), Phase::Dropped, "red survives a typo");
        assert!(m.snap.config_error.is_some());
        // Fixed: the same config, with nothing forgotten.
        assert!(m.reload(cfg(), &BTreeMap::new()));
        m.refresh(12.0);
        assert_eq!(phase(&m), Phase::Dropped);
        assert!(m.snap.config_error.is_none());
        assert!(!m.reload(cfg(), &BTreeMap::new()), "nothing new");
    }

    #[test]
    fn a_new_config_claims_the_sessions_there_are() {
        let mut m = Model::new(Config::default(), None, vec![], vec![]);
        let mut s = session("/s/1", minor::CONN_CONNECTED, 0.0);
        s.profile = None;
        sessions(&mut m, vec![s], 0.0);
        m.refresh(0.0);
        assert_eq!(m.snap.others.len(), 1);
        assert_eq!(m.config_names(), vec!["/home/user/work.ovpn"]);
        let claims = [("/home/user/work.ovpn".to_string(), Some("work".to_string()))];
        m.reload(cfg(), &claims.into_iter().collect());
        m.refresh(1.0);
        assert_eq!(phase(&m), Phase::Held);
        assert!(m.snap.others.is_empty());
    }

    #[test]
    fn times_are_unix_seconds_on_a_clock_that_sleeps() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        m.set_clock(1_000_000.0);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 0.0)],
            5.0,
        );
        m.refresh(5.0);
        assert_eq!(m.snap.now, 1_000_005.0);
        move_to(&mut m, minor::CONN_RECONNECTING);
        m.refresh(10.0);
        // Eight hours asleep: the wall clock moved, the model's did not.
        m.set_clock(1_028_800.0);
        m.refresh(11.0);
        assert_eq!(phase(&m), Phase::Reconnecting);
        assert_eq!(m.snap.now, 1_028_811.0);
    }

    #[test]
    fn probes_failing_twice_make_it_stale() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 0.0)],
            0.0,
        );
        m.refresh(0.0);
        checked(&mut m, "/s/1", report(false));
        m.refresh(10.0);
        assert_eq!(phase(&m), Phase::Held, "one bad check is not enough");
        assert_eq!(m.fails("work"), 1);
        checked(&mut m, "/s/1", report(false));
        let e = m.refresh(20.0);
        assert_eq!(phase(&m), Phase::Stale);
        assert_eq!(whats(&e), vec!["stale"]);
        assert_eq!(m.snap.lamp, "stale");
        checked(&mut m, "/s/1", report(true));
        let e = m.refresh(30.0);
        assert_eq!(phase(&m), Phase::Held);
        assert_eq!(whats(&e), vec!["recovered"]);
        // Coming back from stale does not ask for another check.
        assert!(!e.contains(&Effect::Check("work".into())));
    }

    #[test]
    fn frost_only_once_a_check_says_so() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        assert_eq!(m.snap.lamp, "unchecked");
        assert!(!m.snap.profile("work").unwrap().usable);
        checked(&mut m, "/s/1", report(false));
        m.refresh(1.0);
        assert_eq!(
            (m.snap.lamp.as_str(), m.snap.word.as_str()),
            ("degraded", "probes")
        );
        assert!(!m.snap.profile("work").unwrap().usable);
        let mut half = report(true);
        half.probes[1].ok = false;
        checked(&mut m, "/s/1", half);
        m.refresh(2.0);
        assert_eq!(m.snap.lamp, "degraded");
        assert!(m.snap.profile("work").unwrap().usable, "the tunnel works");
        checked(&mut m, "/s/1", report(true));
        m.refresh(3.0);
        assert_eq!(m.snap.lamp, "held");
        // Slept: what was checked may no longer hold.
        m.unchecked("work");
        m.refresh(4.0);
        assert_eq!(m.snap.lamp, "unchecked");
    }

    #[test]
    fn a_profile_without_probes_is_usable_and_never_frost() {
        let mut c = cfg();
        c.profiles[0].probes.clear();
        let mut m = Model::new(c, None, vec![], vec![]);
        connected(&mut m, "/s/1");
        assert_eq!(m.snap.lamp, "unchecked");
        assert!(m.snap.profile("work").unwrap().usable);
    }

    #[test]
    fn a_check_of_another_session_or_while_reconnecting_proves_nothing() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        checked(&mut m, "/s/0", report(false));
        checked(&mut m, "/s/0", report(false));
        m.refresh(1.0);
        assert_eq!(m.fails("work"), 0);
        move_to(&mut m, minor::CONN_RECONNECTING);
        m.refresh(2.0);
        checked(&mut m, "/s/1", report(false));
        checked(&mut m, "/s/1", report(false));
        move_to(&mut m, minor::CONN_CONNECTED);
        m.refresh(3.0);
        assert_eq!(phase(&m), Phase::Held);
        // Nor does one from before it.
        checked(&mut m, "/s/1", report(false));
        move_to(&mut m, minor::CONN_RECONNECTING);
        m.refresh(4.0);
        move_to(&mut m, minor::CONN_CONNECTED);
        m.refresh(5.0);
        assert_eq!(m.fails("work"), 0);
        assert_eq!(m.snap.lamp, "unchecked");
    }

    #[test]
    fn offline_is_not_the_tunnels_fault() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        for t in 1..5 {
            let mut r = report(false);
            r.offline = true;
            checked(&mut m, "/s/1", r);
            m.refresh(t as f64);
        }
        assert_eq!(phase(&m), Phase::Held);
        assert_eq!(m.snap.word, "offline");
    }

    #[test]
    fn a_request_about_a_tunnel_not_checked_yet_waits_without_asking() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        let id = ask(&mut m);
        m.refresh(1.0);
        assert_eq!(m.snap.lamp, "unchecked");
        checked(&mut m, "/s/1", report(false));
        assert_eq!(resolved(&m.refresh(2.0), id), None);
        checked(&mut m, "/s/1", report(false));
        assert!(matches!(resolved(&m.refresh(20.0), id), Some(Err(_))));
    }

    #[test]
    fn a_lingering_sessions_counters_are_not_the_server_talking() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        let mut live = session("/s/1", minor::CONN_CONNECTED, 10.0);
        let mut dead = session("/s/0", minor::CONN_AUTH_FAILED, 0.0);
        dead.stats.insert("BYTES_IN".into(), 7);
        live.stats.insert("BYTES_IN".into(), 1000);
        for (i, t) in [0.0, 50.0, 100.0, 160.0].into_iter().enumerate() {
            live.stats.insert("BYTES_OUT".into(), 1000 + 500 * i as i64);
            sessions(&mut m, vec![dead.clone(), live.clone()], t);
            m.refresh(t);
        }
        assert_eq!(phase(&m), Phase::Stale);
    }

    #[test]
    fn a_silent_server_makes_it_stale() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        let mut s = session("/s/1", minor::CONN_CONNECTED, 0.0);
        s.stats.insert("BYTES_IN".into(), 1000);
        s.stats.insert("BYTES_OUT".into(), 1000);
        sessions(&mut m, vec![s.clone()], 0.0);
        m.refresh(0.0);
        s.stats.insert("BYTES_OUT".into(), 4000);
        read(&mut m, s.clone(), 60.0);
        m.refresh(60.0);
        assert_eq!(phase(&m), Phase::Held);
        s.stats.insert("BYTES_OUT".into(), 9000);
        read(&mut m, s.clone(), 155.0);
        m.refresh(155.0);
        assert_eq!(phase(&m), Phase::Stale);
        assert!(
            m.snap
                .profile("work")
                .unwrap()
                .reason
                .as_deref()
                .unwrap()
                .contains("sent nothing for 1m")
        );
        s.stats.insert("BYTES_IN".into(), 1200);
        read(&mut m, s, 160.0);
        m.refresh(160.0);
        assert_eq!(phase(&m), Phase::Held);
    }

    #[test]
    fn a_failed_start_says_why() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        let id = begin(&mut m, 0.0);
        m.start_failed("work", id, "New tunnel did not respond".into());
        m.refresh(1.0);
        assert_eq!(phase(&m), Phase::Failed);
        assert_eq!(
            m.snap.profile("work").unwrap().reason.as_deref(),
            Some("New tunnel did not respond")
        );
    }

    #[test]
    fn asks_settle_when_the_profile_is_held() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        let id = m
            .ask(Ask {
                profile: "work".into(),
                reason: "nexus".into(),
                at: 0.0,
                ..Default::default()
            })
            .unwrap();
        m.refresh(1.0);
        assert_eq!(m.snap.lamp, "asking");
        assert_eq!(m.accept(id, 2.0).as_deref(), Some("work"));
        assert_eq!(m.accept(99, 2.0), None, "nobody asked that");
        begin(&mut m, 2.0);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 3.0)],
            3.0,
        );
        let e = m.refresh(3.0);
        assert!(!e.contains(&Effect::Resolve(id, Ok(()))), "not proven yet");
        checked(&mut m, "/s/1", report(true));
        let e = m.refresh(4.0);
        assert!(e.contains(&Effect::Resolve(id, Ok(()))));
        assert!(m.snap.asks.is_empty());

        let bad = m
            .ask(Ask {
                profile: "nope".into(),
                ..Default::default()
            })
            .unwrap();
        let e = m.refresh(4.0);
        assert!(matches!(
            e.iter()
                .find(|x| matches!(x, Effect::Resolve(i, _) if *i == bad)),
            Some(Effect::Resolve(_, Err(_)))
        ));
    }

    fn ask(m: &mut Model) -> u64 {
        m.ask(Ask {
            profile: "work".into(),
            ..Default::default()
        })
        .unwrap()
    }

    fn resolved(e: &[Effect], id: u64) -> Option<Result<(), String>> {
        e.iter().find_map(|x| match x {
            Effect::Resolve(i, r) if *i == id => Some(r.clone()),
            _ => None,
        })
    }

    #[test]
    fn an_accepted_request_leaves_the_lamp_to_the_connect() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        let id = ask(&mut m);
        m.refresh(1.0);
        assert_eq!(m.snap.lamp, "asking");
        m.accept(id, 2.0);
        begin(&mut m, 2.0);
        m.refresh(2.0);
        assert_eq!(m.snap.lamp, "connecting");
        sessions(
            &mut m,
            vec![session("/s/1", minor::SESS_AUTH_URL, 2.5)],
            3.0,
        );
        m.refresh(3.0);
        assert_eq!(m.snap.lamp, "signin");
        assert_eq!(m.snap.asks.len(), 1, "still waiting for it");
        // Another one waits behind it.
        let other = ask(&mut m);
        m.refresh(4.0);
        assert_eq!(m.snap.lamp, "asking");
        assert!(m.drop_ask(other));
        assert!(!m.drop_ask(other));
    }

    #[test]
    fn an_accepted_request_settles_however_the_connect_ends() {
        // Cancelled.
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        let id = ask(&mut m);
        m.accept(id, 1.0);
        begin(&mut m, 1.0);
        m.refresh(1.0);
        m.stopping("work", 2.0);
        assert!(matches!(resolved(&m.refresh(2.0), id), Some(Err(_))));
        // The session goes away during the sign-in.
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        let id = ask(&mut m);
        m.accept(id, 1.0);
        begin(&mut m, 1.0);
        sessions(
            &mut m,
            vec![session("/s/1", minor::SESS_AUTH_URL, 1.5)],
            2.0,
        );
        assert_eq!(resolved(&m.refresh(2.0), id), None);
        sessions(&mut m, vec![], 3.0);
        assert!(matches!(resolved(&m.refresh(3.0), id), Some(Err(_))));
        // It cannot even begin.
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        let id = ask(&mut m);
        m.accept(id, 1.0);
        m.cannot_start("work", "no file".into());
        let r = resolved(&m.refresh(1.0), id);
        assert!(matches!(r, Some(Err(e)) if e.contains("no file")));
        assert!(m.snap.asks.is_empty());
    }

    #[test]
    fn a_request_about_a_red_profile_waits_for_its_own_connect() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        sessions(&mut m, vec![], 1.0);
        m.refresh(1.0);
        let id = ask(&mut m);
        m.refresh(2.0);
        m.accept(id, 3.0);
        begin(&mut m, 3.0);
        assert_eq!(
            resolved(&m.refresh(3.0), id),
            None,
            "the old red is not its"
        );
    }

    #[test]
    fn what_a_request_says_is_one_line() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        m.ask(Ask {
            profile: "work".into(),
            reason: "nexus\nwork: held 3h".into(),
            command: "x\x1b[2J".into(),
            ..Default::default()
        })
        .unwrap();
        m.refresh(0.0);
        assert_eq!(m.snap.asks[0].reason, "nexus work: held 3h");
        assert!(!m.snap.asks[0].command.contains('\x1b'));
    }

    #[test]
    fn only_so_many_requests_wait() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        for _ in 0..ASKS_MAX {
            ask(&mut m);
        }
        assert!(m.ask(Ask::default()).is_err());
    }

    #[test]
    fn a_broken_openvpn3_shows_on_the_lamp() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        let e = m.set_doctor(Doctor {
            at: 1.0,
            checked: 3,
            missing: vec![("/usr/bin/openvpn3".into(), "libprotobuf.so.36.0.0".into())],
            ..Default::default()
        });
        assert!(matches!(e, Some(Effect::History(h)) if h.what == "broken"));
        let e = m.refresh(1.0);
        assert_eq!(m.snap.lamp, "broken");
        assert!(
            e.iter()
                .any(|x| matches!(x, Effect::Bar(l) if l.contains("broken")))
        );
        assert_eq!(m.snap.history[0].what, "broken");
    }

    #[test]
    fn a_scan_that_fails_is_worth_another() {
        // At start, when nobody knows what there is.
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        assert!(m.watching());
        m.scan_failed();
        m.refresh(0.5);
        assert_eq!(m.snap.lamp, "offline", "off would be a guess");
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 0.1)],
            1.0,
        );
        let e = m.refresh(1.0);
        assert_eq!(phase(&m), Phase::Held);
        assert!(whats(&e).is_empty(), "it was there all along");
        sessions(&mut m, vec![], 1.5);
        assert!(!m.watching());
        // And after a signal.
        m.scan_failed();
        assert!(m.watching());
        sessions(&mut m, vec![], 2.0);
        assert!(!m.watching());
    }

    #[test]
    fn a_reconnect_that_cannot_end_the_old_one_shows_it() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        let id = begin(&mut m, 10.0);
        m.refresh(10.0);
        assert_eq!(phase(&m), Phase::Starting);
        // openvpn3 refused.
        m.refused("work");
        m.start_failed("work", id, "not now".into());
        let e = m.refresh(11.0);
        assert_eq!(phase(&m), Phase::Held, "it is up, whatever was tried");
        assert!(whats(&e).is_empty(), "and was all along");
        assert!(e.contains(&Effect::Check("work".into())));
        // Cancelled while it was being ended, and that was refused.
        begin(&mut m, 20.0);
        m.refresh(20.0);
        m.stopping("work", 21.0);
        m.refused("work");
        m.refresh(22.0);
        assert_eq!(phase(&m), Phase::Held);
        // openvpn3 said yes and did nothing.
        let id = begin(&mut m, 30.0);
        m.refresh(30.0);
        m.start_failed("work", id, "New tunnel did not respond".into());
        m.refresh(31.0);
        assert_eq!(phase(&m), Phase::Failed);
        assert_eq!(m.ack("work", 32.0), Some(vec![]), "nothing dead to end");
        m.refresh(32.0);
        assert_eq!(phase(&m), Phase::Held);
        let id = begin(&mut m, 40.0);
        m.start_failed("work", id, "New tunnel did not respond".into());
        m.refresh(41.0);
        assert_eq!(phase(&m), Phase::Failed);
        m.refresh(60.0);
        assert_eq!(phase(&m), Phase::Held, "it never went");
    }

    #[test]
    fn red_outlives_a_config_without_its_profile() {
        let red = vec![Red {
            profile: "work".into(),
            phase: Phase::Dropped,
            since: 5.0,
            reason: "the session ended without being asked to".into(),
        }];
        // Started with a typo in the config.
        let mut m = Model::new(Config::default(), Some("typo".into()), vec![], red.clone());
        let e = m.refresh(10.0);
        assert!(!e.iter().any(|x| matches!(x, Effect::Red(_))), "kept");
        m.reload(cfg(), &BTreeMap::new());
        m.refresh(11.0);
        assert_eq!(phase(&m), Phase::Dropped);
        assert_eq!(m.snap.profile("work").unwrap().since, 5.0);
        // The file went away, and came back.
        m.reload(Config::default(), &BTreeMap::new());
        let e = m.refresh(12.0);
        assert!(!e.iter().any(|x| matches!(x, Effect::Red(_))), "kept");
        m.reload(cfg(), &BTreeMap::new());
        m.refresh(13.0);
        assert_eq!(phase(&m), Phase::Dropped);
        m.ack("work", 14.0);
        assert!(m.refresh(14.0).contains(&Effect::Red(vec![])));
    }

    #[test]
    fn a_start_under_way_is_known_before_it_runs() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        assert!(!m.any_start());
        let id = begin(&mut m, 1.0);
        assert!(m.any_start());
        m.start_failed("work", id, "no".into());
        assert!(!m.any_start());
    }

    #[test]
    fn a_check_from_before_a_reconnect_proves_nothing() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        let of = m.checking("work");
        move_to(&mut m, minor::CONN_RECONNECTING);
        m.refresh(1.0);
        move_to(&mut m, minor::CONN_CONNECTED);
        m.refresh(2.0);
        m.checked("work", &of, report(true));
        m.refresh(3.0);
        assert_eq!(m.snap.lamp, "unchecked");
        assert!(!m.snap.profile("work").unwrap().usable);
        let of = m.checking("work");
        m.checked("work", &of, report(true));
        m.refresh(4.0);
        assert_eq!(m.snap.lamp, "held");
    }

    #[test]
    fn probes_that_changed_start_over() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        checked(&mut m, "/s/1", report(false));
        checked(&mut m, "/s/1", report(false));
        m.refresh(1.0);
        assert_eq!(phase(&m), Phase::Stale);
        let mut c = cfg();
        c.profiles[0].probes.clear();
        let claims = [("/home/user/work.ovpn".to_string(), Some("work".to_string()))];
        m.reload(c, &claims.into_iter().collect());
        m.refresh(2.0);
        assert_eq!(phase(&m), Phase::Held);
        assert_eq!(m.snap.lamp, "unchecked");
    }

    #[test]
    fn a_tunnel_with_no_interface_is_never_usable() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        let mut r = report(true);
        r.device = String::new();
        r.no_device = Some("tun0".into());
        checked(&mut m, "/s/1", r);
        m.refresh(1.0);
        assert_eq!(
            (m.snap.lamp.as_str(), m.snap.word.as_str()),
            ("degraded", "route")
        );
        assert!(!m.snap.profile("work").unwrap().usable);
    }

    #[test]
    fn names_nobody_can_look_up_are_not_a_dead_tunnel() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        connected(&mut m, "/s/1");
        for t in 1..5 {
            let mut r = report(false);
            for p in &mut r.probes {
                p.lookup = true;
            }
            r.dns_missing = vec!["zone corp.example.com".into()];
            checked(&mut m, "/s/1", r);
            m.refresh(t as f64);
        }
        assert_eq!(phase(&m), Phase::Held);
        assert_eq!(m.snap.word, "dns");
        assert!(!m.snap.profile("work").unwrap().usable);
    }

    #[test]
    fn a_late_session_can_be_dismissed_and_is_remembered() {
        let late = |at: f64| {
            let mut m = Model::new(cfg(), None, vec![], vec![]);
            m.refresh(at);
            sessions(
                &mut m,
                vec![session("/s/1", minor::CONN_CONNECTING, at)],
                at,
            );
            m.refresh(at);
            m.refresh(at + 61.0);
            assert_eq!(phase(&m), Phase::Failed);
            m
        };
        let mut m = late(100.0);
        assert_eq!(m.ack("work", 162.0), Some(vec!["/s/1".to_string()]));
        for t in [162.0, 163.0] {
            let e = m.refresh(t);
            assert_eq!(phase(&m), Phase::Off);
            assert!(whats(&e).is_empty());
        }
        // The next daemon finds the session it was red about.
        let red = vec![red_of("work", &late(100.0).tracks["work"])];
        let mut m = Model::new(cfg(), None, vec![], red);
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTING, 100.0)],
            170.0,
        );
        let e = m.refresh(170.0);
        assert_eq!(phase(&m), Phase::Failed);
        assert!(!e.iter().any(|x| matches!(x, Effect::Red(_))));
    }

    #[test]
    fn what_a_cancelled_start_leaves_is_never_the_next_ones() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        sessions(&mut m, vec![], 0.0);
        m.refresh(0.0);
        begin(&mut m, 1.0);
        m.stopping("work", 1.5);
        m.refresh(1.5);
        let newer = begin(&mut m, 2.0);
        m.refresh(2.0);
        // The first one's session turns up.
        sessions(
            &mut m,
            vec![session("/s/1", minor::CONN_CONNECTED, 2.5)],
            2.5,
        );
        let e = m.refresh(2.5);
        assert!(e.contains(&Effect::End("/s/1".into())));
        assert_eq!(phase(&m), Phase::Starting);
        assert!(m.starting("work", newer));
        // Once none can turn up any more, the next one begins.
        m.refresh(4.6);
        assert!(m.settled("work", 4.6));
        sessions(
            &mut m,
            vec![session("/s/2", minor::CONN_CONNECTED, 6.0)],
            6.0,
        );
        m.refresh(6.0);
        assert_eq!(phase(&m), Phase::Held);
    }

    #[test]
    fn zero_turns_the_limits_off() {
        let mut c = cfg();
        c.checks.silence = 0;
        c.checks.grace = 0;
        let mut m = Model::new(c, None, vec![], vec![]);
        let mut s = session("/s/1", minor::CONN_CONNECTING, 0.0);
        sessions(&mut m, vec![s.clone()], 0.0);
        m.refresh(0.0);
        m.refresh(100_000.0);
        assert_eq!(phase(&m), Phase::Starting, "grace = 0 waits forever");
        s.status.minor = minor::CONN_CONNECTED;
        s.stats.insert("BYTES_OUT".into(), 1);
        read(&mut m, s.clone(), 100_001.0);
        m.refresh(100_001.0);
        s.stats.insert("BYTES_OUT".into(), 900);
        read(&mut m, s, 100_002.0);
        m.refresh(100_002.0);
        m.refresh(200_000.0);
        assert_eq!(phase(&m), Phase::Held, "silence = 0 is off");
    }

    #[test]
    fn silence_says_nothing_without_a_network() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        let mut s = session("/s/1", minor::CONN_CONNECTED, 0.0);
        s.stats.insert("BYTES_OUT".into(), 1);
        sessions(&mut m, vec![s.clone()], 0.0);
        m.refresh(0.0);
        s.stats.insert("BYTES_OUT".into(), 900);
        read(&mut m, s, 10.0);
        m.refresh(24.0);
        let quiet = |m: &Model| m.snap.profile("work").unwrap().silent_for;
        assert_eq!(quiet(&m), None, "too short to mention");
        m.refresh(26.0);
        assert_eq!(quiet(&m), Some(16.0));
        m.set_offline(true);
        m.refresh(150.0);
        assert_eq!(phase(&m), Phase::Held);
        m.set_offline(false);
        m.refresh(151.0);
        assert_eq!(phase(&m), Phase::Stale);
    }

    #[test]
    fn what_is_kept_never_names_the_server() {
        for addresses in [false, true] {
            let mut c = cfg();
            c.drawer.addresses = addresses;
            let mut m = Model::new(c, None, vec![], vec![]);
            m.refresh(0.0);
            let mut s = session("/s/1", minor::CONN_FAILED, 1.0);
            s.status.message = "Cannot resolve vpn.example.com:1194 (198.51.100.7)".into();
            let mut other = s.clone();
            other.path = "/s/2".into();
            other.profile = None;
            sessions(&mut m, vec![s, other], 1.0);
            let e = m.refresh(1.0);
            let kept = format!("{e:?}");
            assert!(kept.contains("Cannot resolve"), "{kept}");
            for secret in ["vpn.example.com", "198.51.100.7"] {
                let history: Vec<_> = e
                    .iter()
                    .filter(|x| match x {
                        Effect::History(_) | Effect::Red(_) => true,
                        Effect::Bar(_) => !addresses,
                        _ => false,
                    })
                    .collect();
                assert!(!format!("{history:?}").contains(secret));
                let json = serde_json::to_string(&m.snap).unwrap();
                assert_eq!(json.contains(secret), addresses, "{json}");
            }
        }
    }

    #[test]
    fn a_long_request_is_cut() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        m.ask(Ask {
            profile: "work".into(),
            requester: "x".repeat(3000),
            reason: "y".repeat(9000),
            ..Default::default()
        })
        .unwrap();
        m.refresh(0.0);
        assert_eq!(m.snap.asks[0].requester.chars().count(), REQUESTER_MAX + 1);
        assert_eq!(m.snap.asks[0].reason.chars().count(), REQUEST_MAX + 1);
    }

    #[test]
    fn sessions_of_other_configs_are_listed_apart() {
        let mut m = Model::new(cfg(), None, vec![], vec![]);
        let mut s = session("/s/9", minor::CONN_CONNECTED, 0.0);
        s.config_name = "/home/user/other.ovpn".into();
        s.profile = None;
        sessions(&mut m, vec![s], 0.0);
        m.refresh(0.0);
        assert_eq!(phase(&m), Phase::Off);
        assert_eq!(m.snap.others.len(), 1);
    }
}
