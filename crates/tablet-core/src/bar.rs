//! The waybar line: one lamp for every profile, the most urgent state
//! first.

use crate::checks::Health;
use crate::config::Config;
use crate::model::{Phase, Snapshot};
use crate::protocol::BarLine;
use crate::text::{escape, span};

/// The lamp's state and the word beside its glyph, most urgent first: a
/// request waiting on you, a sign-in, something red, openvpn3 broken, a
/// stale tunnel, one on its way up, a held one its checks find fault with, a
/// openvpn3 that has not answered yet, a config that cannot be used, a held one that works, one nothing proves,
/// nothing.
pub fn lamp(s: &Snapshot) -> (&'static str, &'static str) {
    let any = |ph: Phase| s.profiles.iter().any(|p| p.phase == ph);
    let held: Vec<Health> = s
        .profiles
        .iter()
        .filter(|p| p.phase == Phase::Held)
        .map(|p| p.health)
        .collect();
    if s.asks.iter().any(|a| !a.accepted) {
        ("asking", "asked")
    } else if any(Phase::SignIn) {
        ("signin", "sign in")
    } else if any(Phase::Failed) {
        ("failed", "failed")
    } else if any(Phase::Dropped) {
        ("dropped", "dropped")
    } else if s.doctor.broken() && held.is_empty() {
        ("broken", "rebuild")
    } else if any(Phase::Stale) {
        ("stale", "stale")
    } else if any(Phase::Starting) || any(Phase::Reconnecting) {
        ("connecting", "\u{2026}")
    } else if let Some(h) = held.iter().find(|h| h.degraded()) {
        ("degraded", h.word())
    } else if s.unknown {
        ("offline", "")
    } else if s.config_error.is_some() {
        ("degraded", "config")
    } else if held.contains(&Health::Good) {
        ("held", "")
    } else if !held.is_empty()
        || s.others
            .iter()
            .any(|o| o.status.kind() == crate::openvpn::Kind::Connected)
    {
        ("unchecked", "")
    } else {
        ("off", "")
    }
}

/// A tunnel is up, whatever else is to be said of it.
fn up(s: &Snapshot) -> bool {
    s.profiles.iter().any(|p| p.phase == Phase::Held)
        || s.others
            .iter()
            .any(|o| o.status.kind() == crate::openvpn::Kind::Connected)
}

/// The waybar line for a snapshot.
pub fn line(s: &Snapshot, cfg: &Config) -> BarLine {
    let lamp = s.lamp.as_str();
    let icon = match lamp {
        "held" | "unchecked" => &cfg.bar.icon_on,
        "degraded" if up(s) => &cfg.bar.icon_on,
        "broken" => &cfg.bar.icon_broken,
        _ => &cfg.bar.icon_off,
    };
    let w = s.word.as_str();
    let text = if cfg.bar.words && !w.is_empty() {
        if icon.is_empty() {
            w.to_string()
        } else {
            format!("{icon} {w}")
        }
    } else {
        icon.clone()
    };
    let mut class = vec![lamp.to_string()];
    if matches!(lamp, "asking" | "signin" | "connecting") {
        class.push("pulse".into());
    }
    BarLine {
        text: escape(&text),
        class,
        alt: lamp.to_string(),
        tooltip: escape(&tooltip(s)),
    }
}

/// What each profile is doing, one line each, then openvpn3's health and
/// the clicks.
pub fn tooltip(s: &Snapshot) -> String {
    let mut lines = vec![];
    for a in &s.asks {
        lines.push(format!(
            "{} {} {}: {}",
            if a.requester.is_empty() {
                "an agent"
            } else {
                &a.requester
            },
            if a.accepted {
                "is waiting for"
            } else {
                "wants"
            },
            a.profile,
            if a.reason.is_empty() {
                "no reason given"
            } else {
                &a.reason
            }
        ));
    }
    for p in &s.profiles {
        let mut l = format!("{}: {}", p.name, p.phase.label());
        match p.phase {
            Phase::Held => {
                if let Some(at) = p.connected_at {
                    l.push_str(&format!(" {}", span(s.now - at)));
                }
                if let Some(dev) = p
                    .session
                    .as_ref()
                    .map(|x| x.device.as_str())
                    .filter(|d| !d.is_empty())
                {
                    l.push_str(&format!(" \u{b7} {dev}"));
                }
                if let Some(c) = &p.checks {
                    if !c.probes.is_empty() {
                        l.push_str(&format!(
                            " \u{b7} {}/{} probes ok {}",
                            c.probes.len() - c.failed(),
                            c.probes.len(),
                            crate::text::ago(s.now - c.at)
                        ));
                    }
                    if let Some(d) = p.health.describe(c) {
                        l.push_str(&format!(" \u{b7} {d}"));
                    }
                }
                if p.health == Health::Unchecked {
                    l.push_str(if p.checks.is_some() {
                        " \u{b7} no probes to prove it works"
                    } else {
                        " \u{b7} not checked yet"
                    });
                }
            }
            Phase::Off => {}
            _ => {
                if let Some(r) = &p.reason {
                    l.push_str(&format!(": {r}"));
                }
            }
        }
        lines.push(l);
    }
    for o in &s.others {
        lines.push(format!(
            "{}: {} (no profile)",
            o.config_name.rsplit('/').next().unwrap_or(&o.config_name),
            o.status.describe()
        ));
    }
    if s.doctor.broken() || s.doctor.not_installed {
        lines.push(format!("{} (tablet doctor)", s.doctor.summary()));
    }
    if let Some(e) = &s.config_error {
        lines.push(format!("config: {e}"));
    }
    if s.profiles.is_empty() && s.others.is_empty() {
        lines.push("No profiles yet: add one to ~/.config/tablet/config.toml".into());
    }
    lines.push("Click opens the drawer, middle-click checks".into());
    lines.join("\n")
}

/// What the bar shows while the daemon cannot be reached.
pub fn offline(cfg: &Config) -> BarLine {
    BarLine {
        text: escape(&if cfg.bar.words {
            format!("{} offline", cfg.bar.icon_off).trim().to_string()
        } else {
            cfg.bar.icon_off.clone()
        }),
        class: vec!["offline".into()],
        alt: "offline".into(),
        tooltip: "The Tablet daemon is not running, so nothing here is known.\n`tablet doctor` says why; `tablet restart` starts it.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ProfileView;

    fn snap(phase: Phase) -> Snapshot {
        Snapshot {
            now: 100.0,
            profiles: vec![ProfileView {
                name: "work".into(),
                phase,
                connected_at: Some(0.0),
                reason: Some("the server refused the sign-in".into()),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn set_lamp(s: &mut Snapshot) {
        let (l, w) = lamp(s);
        s.lamp = l.into();
        s.word = w.into();
    }

    #[test]
    fn frost_is_for_a_tunnel_that_was_proven() {
        let mut s = snap(Phase::Held);
        assert_eq!(lamp(&s), ("unchecked", ""));
        s.profiles[0].health = Health::Good;
        assert_eq!(lamp(&s), ("held", ""));
        for (h, w) in [
            (Health::Dns, "dns"),
            (Health::Partial, "probes"),
            (Health::Failing, "probes"),
            (Health::Bypassed, "route"),
            (Health::Offline, "offline"),
        ] {
            s.profiles[0].health = h;
            assert_eq!(lamp(&s), ("degraded", w));
        }
        // A session nobody has a profile for proves nothing.
        let mut s = snap(Phase::Off);
        s.others.push(crate::openvpn::Session {
            status: crate::openvpn::Status {
                major: 2,
                minor: crate::openvpn::minor::CONN_CONNECTED,
                message: String::new(),
            },
            ..Default::default()
        });
        assert_eq!(lamp(&s), ("unchecked", ""));
    }

    #[test]
    fn a_broken_config_shows() {
        let mut s = snap(Phase::Off);
        s.config_error = Some("unknown field".into());
        set_lamp(&mut s);
        assert_eq!(s.lamp, "degraded");
        assert_eq!(line(&s, &Config::default()).text, "\u{f0319} config");
    }

    #[test]
    fn nothing_from_outside_is_markup() {
        let mut s = snap(Phase::Failed);
        s.profiles[0].reason = Some("<b>&".into());
        set_lamp(&mut s);
        let l = line(&s, &Config::default());
        assert!(l.tooltip.contains("&lt;b&gt;&amp;"), "{}", l.tooltip);
    }

    #[test]
    fn lines() {
        let cfg = Config::default();
        let mut s = snap(Phase::Held);
        s.profiles[0].health = Health::Good;
        set_lamp(&mut s);
        let l = line(&s, &cfg);
        assert_eq!(l.text, "\u{f0318}");
        assert_eq!(l.class, vec!["held"]);
        assert!(l.tooltip.starts_with("work: held 1m"));

        let mut s = snap(Phase::Failed);
        set_lamp(&mut s);
        let l = line(&s, &cfg);
        assert_eq!(l.text, "\u{f0319} failed");
        assert!(
            l.tooltip
                .contains("work: failed: the server refused the sign-in")
        );

        let mut s = snap(Phase::Starting);
        set_lamp(&mut s);
        assert_eq!(line(&s, &cfg).class, vec!["connecting", "pulse"]);

        let mut quiet = Config::default();
        quiet.bar.words = false;
        let mut s = snap(Phase::Stale);
        set_lamp(&mut s);
        assert_eq!(line(&s, &quiet).text, "\u{f0319}");
        assert_eq!(line(&s, &quiet).alt, "stale");
    }

    #[test]
    fn phases_spell_the_same_everywhere() {
        for ph in [
            Phase::Off,
            Phase::Starting,
            Phase::SignIn,
            Phase::Held,
            Phase::Reconnecting,
            Phase::Stale,
            Phase::Failed,
            Phase::Dropped,
        ] {
            assert_eq!(
                serde_json::to_string(&ph).unwrap(),
                format!("\"{}\"", ph.as_str())
            );
        }
    }

    #[test]
    fn urgency_order() {
        let mut s = snap(Phase::Held);
        s.profiles.push(ProfileView {
            name: "lab".into(),
            phase: Phase::Dropped,
            ..Default::default()
        });
        assert_eq!(lamp(&s).0, "dropped");
        s.asks.push(Default::default());
        assert_eq!(lamp(&s).0, "asking");
        let mut s = snap(Phase::Off);
        s.doctor.missing.push(("a".into(), "b".into()));
        assert_eq!(lamp(&s).0, "broken");
        // A held tunnel keeps working on the old binaries.
        let mut s = snap(Phase::Held);
        s.profiles[0].health = Health::Good;
        s.doctor.missing.push(("a".into(), "b".into()));
        assert_eq!(lamp(&s).0, "held");
        assert_eq!(lamp(&snap(Phase::Off)).0, "off");
    }
}
