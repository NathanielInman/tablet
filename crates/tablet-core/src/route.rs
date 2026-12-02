//! `tablet why <host>`: which profile a name depends on, so an agent whose
//! request just failed can tell a dropped tunnel from a broken service.

use crate::config::Config;

#[derive(Debug, Clone, PartialEq)]
pub enum Route {
    /// The name is under a zone of these profiles (one, unless several
    /// gateways serve the same zone).
    Through { profiles: Vec<String>, zone: String },
    /// The profile says this name never goes through it.
    Outside { profile: String, note: String },
    /// No profile claims it: not a VPN name, as far as Tablet knows.
    Unknown,
}

/// The host part of what an agent may paste: a URL, `host:port` or a bare
/// name.
pub fn host_of(s: &str) -> String {
    let s = s.trim();
    let s = s.split("://").nth(1).unwrap_or(s);
    let s = s.split(['/', '?', '#']).next().unwrap_or(s);
    let s = s.rsplit('@').next().unwrap_or(s);
    let s = if let Some(rest) = s.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        // `host:port`, or scp's `host:path`; a bare IPv6 address has more
        // than one colon and stays whole.
        match s.split_once(':') {
            Some((h, rest)) if !rest.contains(':') => h,
            _ => s,
        }
    };
    s.trim_end_matches('.').to_ascii_lowercase()
}

/// A zone as a bare domain: `~corp.example.com.` and `*.corp.example.com`
/// are `corp.example.com`.
pub fn bare(zone: &str) -> String {
    zone.trim()
        .trim_start_matches('~')
        .trim_start_matches("*.")
        .trim_matches('.')
        .to_ascii_lowercase()
}

/// `host` is `zone` or under it.
pub fn under(host: &str, zone: &str) -> bool {
    let zone = bare(zone);
    !zone.is_empty() && (host == zone || host.ends_with(&format!(".{zone}")))
}

fn matches_outside(host: &str, pattern: &str) -> bool {
    let p = pattern.trim().to_ascii_lowercase();
    match p.strip_prefix("*.") {
        Some(suffix) => host.ends_with(&format!(".{suffix}")),
        None => host == p.trim_end_matches('.'),
    }
}

/// Which profile `host` depends on: the one with the longest zone over it.
/// A profile's `outside` entry takes that profile out of it, not the others.
pub fn why(cfg: &Config, target: &str) -> Route {
    let host = host_of(target);
    let mut outside = None;
    let mut best: Vec<String> = vec![];
    let mut zone = String::new();
    for p in &cfg.profiles {
        if let Some(o) = p.outside.iter().find(|o| matches_outside(&host, &o.host)) {
            outside.get_or_insert(Route::Outside {
                profile: p.name.clone(),
                note: o.note.clone(),
            });
            continue;
        }
        let Some(z) = p
            .zones
            .iter()
            .filter(|z| under(&host, z))
            .map(|z| bare(z))
            .max_by_key(|z| z.len())
        else {
            continue;
        };
        if z.len() > zone.len() {
            zone = z;
            best = vec![p.name.clone()];
        } else if z == zone {
            best.push(p.name.clone());
        }
    }
    if !best.is_empty() {
        return Route::Through {
            profiles: best,
            zone,
        };
    }
    outside.unwrap_or(Route::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::parse(
            r#"
[[profile]]
name = "work"
ovpn = "~/work.ovpn"
zones = ["corp.example.com", "~example.io"]

[[profile.outside]]
host = "*.gke.example.io"
note = "control planes are public; use the gateway"

[[profile]]
name = "lab"
ovpn = "~/lab.ovpn"
zones = ["lab.corp.example.com"]
"#,
        )
        .unwrap()
    }

    #[test]
    fn hosts_from_what_agents_paste() {
        assert_eq!(
            host_of("https://Grafana.corp.example.com/api/health?x=1"),
            "grafana.corp.example.com"
        );
        assert_eq!(
            host_of("git@git.corp.example.com:group/repo.git"),
            "git.corp.example.com"
        );
        assert_eq!(
            host_of("ssh://git@git.corp.example.com:22/x"),
            "git.corp.example.com"
        );
        assert_eq!(host_of("nexus.example.io:8443"), "nexus.example.io");
        assert_eq!(host_of("[fd00::1]:22"), "fd00::1");
        assert_eq!(host_of("wiki.corp.example.com."), "wiki.corp.example.com");
    }

    #[test]
    fn routes() {
        let c = cfg();
        assert_eq!(
            why(&c, "https://grafana.corp.example.com/d/x"),
            Route::Through {
                profiles: vec!["work".into()],
                zone: "corp.example.com".into()
            }
        );
        assert_eq!(
            why(&c, "nexus.example.io"),
            Route::Through {
                profiles: vec!["work".into()],
                zone: "example.io".into()
            }
        );
        // The longer zone wins.
        assert_eq!(
            why(&c, "box.lab.corp.example.com"),
            Route::Through {
                profiles: vec!["lab".into()],
                zone: "lab.corp.example.com".into()
            }
        );
        assert!(matches!(
            why(&c, "abc.gke.example.io"),
            Route::Outside { .. }
        ));
        assert_eq!(why(&c, "github.com"), Route::Unknown);
        assert_eq!(why(&c, "notcorp.example.com"), Route::Unknown);
        assert!(!under("x.com", ""));
    }

    #[test]
    fn two_gateways_for_one_zone_and_one_profiles_outside() {
        let c = Config::parse(
            r#"
[[profile]]
name = "us"
ovpn = "~/us.ovpn"
zones = ["*.corp.example.com"]

[[profile.outside]]
host = "eu.corp.example.com"
note = "not from here"

[[profile]]
name = "eu"
ovpn = "~/eu.ovpn"
zones = ["corp.example.com"]
"#,
        )
        .unwrap();
        assert_eq!(
            why(&c, "wiki.corp.example.com"),
            Route::Through {
                profiles: vec!["us".into(), "eu".into()],
                zone: "corp.example.com".into()
            }
        );
        assert_eq!(
            why(&c, "eu.corp.example.com"),
            Route::Through {
                profiles: vec!["eu".into()],
                zone: "corp.example.com".into()
            }
        );
    }
}
