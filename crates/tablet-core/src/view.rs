//! What the drawer shows and offers, decided here without any drawing, so
//! the rules have tests: which profile the lamp is about and the one action
//! that fits it.

use crate::model::{Phase, ProfileView, Snapshot};
use crate::protocol::Request;

/// How badly a profile wants attention; the lamp shows the most urgent.
fn urgency(p: &ProfileView) -> u8 {
    match p.phase {
        Phase::SignIn => 5,
        Phase::Failed => 4,
        Phase::Dropped => 3,
        Phase::Stale => 2,
        Phase::Starting | Phase::Reconnecting => 1,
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
        Phase::SignIn if p.signin_url.is_some() => Some(Action {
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
        s.profiles[0].signin_url = Some("https://login.example.com".into());
        assert_eq!(primary(&s).unwrap().short, "open sign-in");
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
