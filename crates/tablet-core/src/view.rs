//! What the drawer shows and offers, decided here without any drawing, so
//! the rules have tests: which profile the lamp is about and the one action
//! that fits it.

use crate::model::{Phase, ProfileView, Snapshot};
use crate::protocol::Request;
use crate::text::span;

/// How badly a profile wants attention; the lamp shows the most urgent.
fn urgency(p: &ProfileView) -> u8 {
    match p.phase {
        Phase::SignIn => 6,
        Phase::Failed => 5,
        Phase::Dropped => 4,
        Phase::Stale => 3,
        Phase::Starting | Phase::Reconnecting => 2,
        // The lamp is amber about it, so it is about this one.
        Phase::Held if p.health.degraded() => 1,
        Phase::Held | Phase::Off => 0,
    }
}

/// The profile the lamp is about: the one in the most trouble, else one
/// that is held, else the default one.
pub fn subject(s: &Snapshot) -> Option<&ProfileView> {
    let worst = s.profiles.iter().map(urgency).max().unwrap_or(0);
    if worst > 0 {
        return s.profiles.iter().find(|p| urgency(p) == worst);
    }
    s.profiles
        .iter()
        .find(|p| p.default && p.phase == Phase::Held)
        .or_else(|| s.profiles.iter().find(|p| p.phase == Phase::Held))
        .or_else(|| s.default_profile())
}

/// A button, and what Enter does when it is the panel's primary one.
#[derive(Debug, Clone, PartialEq)]
pub struct Action {
    /// As the button says it.
    pub label: String,
    /// In a word or two, for the footer.
    pub short: &'static str,
    pub request: Request,
}

/// What a button does.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Send(Request),
    /// Checks the profile and says so while it does.
    Check(String),
    /// Puts this on the clipboard.
    Copy(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Button {
    pub label: String,
    pub act: Act,
    /// The panel's primary action. At most one button has it.
    pub primary: bool,
    /// Off while what it would do is under way.
    pub enabled: bool,
    /// Takes a second press: it would end a tunnel that works.
    pub confirm: bool,
}

/// What finishes a sign-in that has no web page: a username and password, a
/// one-time code, a smart card. openvpn3 asks for those in a terminal.
pub const SIGN_IN_BY_HAND: &str = "openvpn3 session-auth";

/// A profile's buttons: its primary action first, what ends something last.
/// `terminal`: there is one to open for a sign-in by hand. A tunnel that is
/// up has the same buttons in the same places whether it is stale or not: it
/// may recover between two clicks.
pub fn buttons(p: &ProfileView, primary: Option<&Action>, terminal: bool) -> Vec<Button> {
    let profile = Some(p.name.clone());
    let busy = p.busy.as_deref();
    let ending = busy == Some("disconnecting");
    let mut out = vec![];
    let mut add = |label: &str, act: Act, enabled: bool| {
        let primary = matches!(
            (&act, primary),
            (Act::Send(r), Some(a)) if *r == a.request
        );
        out.push(Button {
            label: label.into(),
            act,
            primary,
            enabled,
            confirm: false,
        });
    };
    if let Some(a) = profile_action(p) {
        add(&a.label, Act::Send(a.request), !ending);
    }
    if p.phase == Phase::SignIn && !p.signin_page {
        if terminal {
            add(
                "Answer in a terminal",
                Act::Send(Request::SignInByHand),
                !ending,
            );
        }
        add("Copy command", Act::Copy(SIGN_IN_BY_HAND.into()), true);
    }
    if p.phase == Phase::Held {
        add(
            "Reconnect",
            Act::Send(Request::Reconnect {
                profile: profile.clone(),
            }),
            !ending,
        );
    }
    if matches!(p.phase, Phase::Held | Phase::Stale) {
        let checking = busy == Some("checking");
        add(
            if checking {
                "Checking\u{2026}"
            } else {
                "Check now"
            },
            Act::Check(p.name.clone()),
            !checking,
        );
    }
    let disconnect = Act::Send(Request::Disconnect {
        profile: profile.clone(),
        session: None,
    });
    match p.phase {
        Phase::Held | Phase::Stale => add(
            if ending {
                "Disconnecting\u{2026}"
            } else {
                "Disconnect"
            },
            disconnect,
            !ending,
        ),
        Phase::SignIn | Phase::Starting | Phase::Reconnecting => add(
            if ending {
                "Cancelling\u{2026}"
            } else {
                "Cancel"
            },
            disconnect,
            !ending,
        ),
        Phase::Failed | Phase::Dropped => {
            add("Dismiss", Act::Send(Request::Ack { profile }), true);
        }
        Phase::Off => {}
    }
    for b in &mut out {
        b.confirm = p.phase == Phase::Held && matches!(b.act, Act::Send(Request::Reconnect { .. }));
    }
    out
}

/// The big line of a profile's card: what it is, and for how long. Nothing
/// for one that is off.
pub fn headline(p: &ProfileView, now: f64) -> Option<String> {
    let for_ = |at: f64| span(now - at);
    Some(match p.phase {
        Phase::Off => return None,
        Phase::Held => format!("held {}", for_(p.connected_at.unwrap_or(p.since))),
        Phase::SignIn if p.signin_page => "sign in to go on".into(),
        Phase::SignIn => "openvpn3 is asking".into(),
        Phase::Failed | Phase::Dropped => {
            format!("{} {} ago", p.phase.label(), for_(p.since))
        }
        Phase::Starting | Phase::Reconnecting | Phase::Stale => {
            format!("{} {}", p.phase.label(), for_(p.since))
        }
    })
}

/// Profiles in the order the drawer shows them: trouble first, then what is
/// up, then the rest, each as the config has them.
pub fn ordered(s: &Snapshot) -> Vec<&ProfileView> {
    let mut v: Vec<&ProfileView> = s.profiles.iter().collect();
    v.sort_by_key(|p| std::cmp::Reverse((urgency(p), p.phase == Phase::Held)));
    v
}

/// Under the drawer's name: which profile the lamp is about.
pub fn subtitle(s: &Snapshot) -> String {
    match subject(s) {
        Some(p) if s.profiles.len() > 1 => {
            let up = s.profiles.iter().filter(|p| p.phase == Phase::Held).count();
            format!("{} \u{b7} {up} of {} held", p.name, s.profiles.len())
        }
        Some(p) => p.name.clone(),
        None if s.others.len() == 1 => "1 session without a profile".into(),
        None if !s.others.is_empty() => format!("{} sessions without a profile", s.others.len()),
        None => "no profiles yet".into(),
    }
}

/// The chip in the drawer's corner.
pub fn chip(s: &Snapshot) -> String {
    match s.lamp.as_str() {
        "connecting" => "connecting".into(),
        "broken" => "openvpn3 broken".into(),
        "degraded" => match s.word.as_str() {
            "dns" => "dns missing".into(),
            "probes" => "probes failing".into(),
            "route" => "not through it".into(),
            "config" => "config broken".into(),
            w => w.to_string(),
        },
        "unchecked" => "not proven".into(),
        "signin" => "sign in".into(),
        "asking" => "asked".into(),
        l => l.to_string(),
    }
}

/// What the keys do right now, as (key, what it does) for the footer.
pub fn hints(s: &Snapshot) -> Vec<(&'static str, &'static str)> {
    let mut keys = vec![];
    if let Some(a) = primary(s) {
        keys.push(("Enter", a.short));
    }
    if s.asks.iter().any(|a| !a.accepted) {
        keys.push(("n", "not now"));
    }
    let enter_does = primary(s).is_some_and(|a| a.short == "reconnect");
    if reconnect_key(s).is_some() && !enter_does {
        keys.push(("r", "reconnect"));
    }
    if s.profiles.iter().any(|p| p.phase.up()) {
        keys.push(("k", "check"));
    }
    keys.push(("1-4", "tabs"));
    keys.push(("Esc", "close"));
    keys
}

/// What `r` reconnects, and whether to ask first: it would end a tunnel
/// that works, or something on its way.
pub fn reconnect_key(s: &Snapshot) -> Option<(String, bool)> {
    let p = subject(s)?;
    match p.phase {
        Phase::Off => None,
        Phase::Stale | Phase::Failed | Phase::Dropped => Some((p.name.clone(), false)),
        Phase::Held | Phase::SignIn | Phase::Starting | Phase::Reconnecting => {
            Some((p.name.clone(), true))
        }
    }
}

/// The one thing to do about a profile, if there is one. Never something
/// that ends a tunnel that works or cancels what you started.
pub fn profile_action(p: &ProfileView) -> Option<Action> {
    let profile = Some(p.name.clone());
    match p.phase {
        Phase::Off => Some(Action {
            label: "Connect".into(),
            short: "connect",
            request: Request::Connect { profile },
        }),
        Phase::Stale | Phase::Failed | Phase::Dropped => Some(Action {
            label: "Reconnect".into(),
            short: "reconnect",
            request: Request::Reconnect { profile },
        }),
        Phase::SignIn if p.signin_page => Some(Action {
            label: "Open sign-in".into(),
            short: "open sign-in",
            request: Request::OpenSignIn { profile },
        }),
        Phase::SignIn | Phase::Held | Phase::Starting | Phase::Reconnecting => None,
    }
}

/// The panel's one primary action, which is what Enter does: accept a
/// waiting request, else what fits the profile the lamp is about.
pub fn primary(s: &Snapshot) -> Option<Action> {
    if let Some(a) = s.asks.iter().find(|a| !a.accepted) {
        return Some(Action {
            label: format!("Connect {}", a.profile),
            short: "accept",
            request: Request::Answer {
                id: a.id,
                connect: true,
            },
        });
    }
    profile_action(subject(s)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Ask;

    fn profile(name: &str, phase: Phase) -> ProfileView {
        ProfileView {
            name: name.into(),
            phase,
            ..Default::default()
        }
    }

    fn snap(profiles: Vec<ProfileView>) -> Snapshot {
        Snapshot {
            profiles,
            ..Default::default()
        }
    }

    #[test]
    fn the_action_is_about_the_profile_in_trouble() {
        let mut work = profile("work", Phase::Held);
        work.default = true;
        let s = snap(vec![work, profile("lab", Phase::Dropped)]);
        assert_eq!(subject(&s).unwrap().name, "lab");
        assert_eq!(
            primary(&s).unwrap().request,
            Request::Reconnect {
                profile: Some("lab".into())
            }
        );
    }

    #[test]
    fn no_action_ever_ends_a_tunnel_that_works() {
        for phase in [
            Phase::Held,
            Phase::Starting,
            Phase::Reconnecting,
            Phase::SignIn,
        ] {
            assert_eq!(profile_action(&profile("work", phase)), None, "{phase:?}");
        }
        for phase in [
            Phase::Off,
            Phase::Starting,
            Phase::SignIn,
            Phase::Held,
            Phase::Reconnecting,
            Phase::Stale,
            Phase::Failed,
            Phase::Dropped,
        ] {
            if let Some(a) = primary(&snap(vec![profile("work", phase)])) {
                assert!(!matches!(a.request, Request::Disconnect { .. }));
            }
        }
    }

    #[test]
    fn a_waiting_request_comes_first_and_an_accepted_one_does_not() {
        let mut s = snap(vec![profile("work", Phase::Off)]);
        s.asks.push(Ask {
            id: 3,
            profile: "work".into(),
            ..Default::default()
        });
        assert_eq!(
            primary(&s).unwrap().request,
            Request::Answer {
                id: 3,
                connect: true
            }
        );
        s.asks[0].accepted = true;
        s.profiles[0].phase = Phase::SignIn;
        s.profiles[0].signin_page = true;
        assert_eq!(primary(&s).unwrap().short, "open sign-in");
    }

    #[test]
    fn one_primary_button_in_the_whole_panel() {
        let mut s = snap(vec![
            profile("work", Phase::Off),
            profile("lab", Phase::Dropped),
            profile("eu", Phase::Off),
        ]);
        let count = |s: &Snapshot| {
            let a = primary(s);
            s.profiles
                .iter()
                .flat_map(|p| buttons(p, a.as_ref(), false))
                .filter(|b| b.primary)
                .count()
        };
        assert_eq!(count(&s), 1);
        // A waiting request has it instead.
        s.asks.push(Ask {
            id: 1,
            profile: "work".into(),
            ..Default::default()
        });
        assert_eq!(count(&s), 0);
    }

    #[test]
    fn what_ends_something_is_last_and_off_while_it_happens() {
        for phase in [
            Phase::Held,
            Phase::Stale,
            Phase::Starting,
            Phase::SignIn,
            Phase::Reconnecting,
        ] {
            let mut p = profile("work", phase);
            let ends = |p: &ProfileView| {
                let b = buttons(p, None, true);
                let last = b.last().unwrap().clone();
                assert!(matches!(last.act, Act::Send(Request::Disconnect { .. })));
                last.enabled
            };
            assert!(ends(&p));
            p.busy = Some("disconnecting".into());
            assert!(!ends(&p));
        }
    }

    #[test]
    fn a_tunnel_that_recovers_keeps_its_buttons_where_they_were() {
        let acts = |phase| -> Vec<(Act, bool)> {
            buttons(&profile("work", phase), None, true)
                .into_iter()
                .map(|b| (b.act, b.confirm))
                .collect()
        };
        let (held, stale) = (acts(Phase::Held), acts(Phase::Stale));
        let what = |v: &[(Act, bool)]| v.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
        assert_eq!(what(&held), what(&stale));
        // And ending one that works takes two presses.
        assert!(held[0].1, "{held:?}");
        assert!(!stale.iter().any(|x| x.1));
    }

    #[test]
    fn the_chip_and_the_subject_are_about_the_same_profile() {
        let mut work = profile("work", Phase::Held);
        work.default = true;
        work.health = crate::checks::Health::Good;
        let mut lab = profile("lab", Phase::Held);
        lab.health = crate::checks::Health::Failing;
        let mut s = snap(vec![profile("eu", Phase::Off), work, lab]);
        assert_eq!(crate::bar::lamp(&s), ("degraded", "probes"));
        assert_eq!(subject(&s).unwrap().name, "lab");
        // With nothing wrong, the default one of those that are held.
        s.profiles[2].health = crate::checks::Health::Good;
        s.profiles.swap(1, 2);
        assert_eq!(subject(&s).unwrap().name, "work");
        s.profiles[2].default = false;
        assert_eq!(subject(&s).unwrap().name, "lab", "else the first");
    }

    #[test]
    fn a_sign_in_without_a_page_says_how() {
        let p = profile("work", Phase::SignIn);
        let b = buttons(&p, None, false);
        assert!(b.iter().any(|b| b.act == Act::Copy(SIGN_IN_BY_HAND.into())));
        assert!(!b.iter().any(|b| b.act == Act::Send(Request::SignInByHand)));
        assert!(
            buttons(&p, None, true)
                .iter()
                .any(|b| b.act == Act::Send(Request::SignInByHand))
        );
    }

    #[test]
    fn headlines_say_what_and_for_how_long() {
        let mut p = profile("work", Phase::Stale);
        p.connected_at = Some(0.0);
        p.since = 7200.0;
        assert_eq!(headline(&p, 7380.0).as_deref(), Some("stale 3m"));
        p.phase = Phase::Held;
        assert_eq!(headline(&p, 7380.0).as_deref(), Some("held 2h 3m"));
        p.phase = Phase::Dropped;
        assert_eq!(headline(&p, 7380.0).as_deref(), Some("dropped 3m ago"));
        p.phase = Phase::Off;
        assert_eq!(headline(&p, 7380.0), None);
    }

    /// The footer's line, as bar-anchor's footer shows it.
    fn footer(s: &Snapshot) -> String {
        hints(s)
            .iter()
            .map(|(k, w)| format!("{k} {w}"))
            .collect::<Vec<_>>()
            .join(" \u{b7} ")
    }

    #[test]
    fn the_footer_says_what_the_keys_do_now() {
        let mut s = snap(vec![profile("work", Phase::Held)]);
        assert!(!footer(&s).contains("Enter"));
        assert!(footer(&s).contains("k check"));
        assert_eq!(reconnect_key(&s), Some(("work".into(), true)));
        s.profiles[0].phase = Phase::Failed;
        assert!(footer(&s).starts_with("Enter reconnect"));
        assert_eq!(reconnect_key(&s), Some(("work".into(), false)));
        s.asks.push(Ask::default());
        assert!(footer(&s).starts_with("Enter accept \u{b7} n not now"));
        s.profiles[0].phase = Phase::Off;
        assert_eq!(reconnect_key(&s), None);
    }

    #[test]
    fn trouble_comes_first() {
        let s = snap(vec![
            profile("a", Phase::Off),
            profile("b", Phase::Held),
            profile("c", Phase::Dropped),
            profile("d", Phase::Off),
        ]);
        let names: Vec<&str> = ordered(&s).iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["c", "b", "a", "d"]);
        assert_eq!(subtitle(&s), "c \u{b7} 1 of 4 held");
    }

    #[test]
    fn nothing_to_act_on() {
        assert_eq!(primary(&snap(vec![])), None);
        let mut lab = profile("lab", Phase::Off);
        lab.default = true;
        let s = snap(vec![profile("work", Phase::Off), lab]);
        assert_eq!(subject(&s).unwrap().name, "lab");
    }
}
