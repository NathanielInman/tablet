//! What the daemon knows, as the drawer receives it and `tablet status
//! --json` prints it.

use crate::checks::{Health, Report};
use crate::doctor::Doctor;
use crate::openvpn::Session;
use serde::{Deserialize, Serialize};

/// Where a profile's tunnel stands.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// No session, and none expected.
    #[default]
    Off,
    /// A session is on its way up.
    Starting,
    /// openvpn3 waits for a web sign-in, a password or a challenge.
    #[serde(rename = "signin")]
    SignIn,
    /// Connected, and not stale. [`Health`] says whether the checks pass.
    Held,
    /// Was connected; openvpn3 lost the server and is trying again, or the
    /// session is paused.
    Reconnecting,
    /// openvpn3 says connected, but nothing gets through: every probe failed
    /// twice in a row, or the server has gone silent.
    Stale,
    /// The session gave up (a refused sign-in, a failed connection, a bad
    /// config) or never got as far as connecting. It stays red until you act
    /// or it connects after all.
    Failed,
    /// A session that had been up went away without being asked to. It
    /// stays red until you act or it is back.
    Dropped,
}

impl Phase {
    /// As the JSON and the bar's classes spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Off => "off",
            Phase::Starting => "starting",
            Phase::SignIn => "signin",
            Phase::Held => "held",
            Phase::Reconnecting => "reconnecting",
            Phase::Stale => "stale",
            Phase::Failed => "failed",
            Phase::Dropped => "dropped",
        }
    }

    /// In words, for the drawer and the CLI.
    pub fn label(self) -> &'static str {
        match self {
            Phase::Off => "off",
            Phase::Starting => "connecting",
            Phase::SignIn => "sign in",
            Phase::Held => "held",
            Phase::Reconnecting => "reconnecting",
            Phase::Stale => "stale",
            Phase::Failed => "failed",
            Phase::Dropped => "dropped",
        }
    }

    /// Needs the person: red or amber, never calm.
    pub fn trouble(self) -> bool {
        matches!(self, Phase::Stale | Phase::Failed | Phase::Dropped)
    }

    /// A session exists and is (or was just) carrying traffic.
    pub fn up(self) -> bool {
        matches!(self, Phase::Held | Phase::Stale | Phase::Reconnecting)
    }
}

/// One profile as the drawer shows it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ProfileView {
    pub name: String,
    /// What a click on the lamp connects.
    pub default: bool,
    /// The `.ovpn` file, as `~/...`.
    pub ovpn: String,
    pub phase: Phase,
    /// Unix seconds when it entered this phase.
    pub since: f64,
    /// Unix seconds when the current session connected (the session's
    /// creation, for one that was connected before Tablet started).
    pub connected_at: Option<f64>,
    /// Why it is stale, failed or dropped, or what openvpn3 is doing.
    pub reason: Option<String>,
    pub session: Option<Session>,
    /// The last check since it connected.
    pub checks: Option<Report>,
    /// What that check says of it.
    pub health: Health,
    /// It works: held, and its checks (when it has any) do not say
    /// otherwise. What `tablet need` waits for.
    pub usable: bool,
    /// Seconds the server has been silent while bytes went out.
    pub silent_for: Option<f64>,
    /// openvpn3 is waiting on a web sign-in. The page's address carries a
    /// one-time token, so only the daemon has it.
    pub signin_page: bool,
    /// What Tablet is doing for it right now: `connecting`,
    /// `disconnecting`, `checking`.
    pub busy: Option<String>,
}

/// An agent's request for a profile (`tablet need`), waiting on you.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Ask {
    pub id: u64,
    pub profile: String,
    /// The agent's reason, unverified.
    pub reason: String,
    /// The command it wants to run.
    pub command: String,
    pub cwd: String,
    /// The program that asked (the parent of `tablet need`).
    pub requester: String,
    /// Unix seconds.
    pub at: f64,
    /// You said Connect; it waits for the tunnel now, not for you.
    pub accepted: bool,
    /// When, in Unix seconds.
    pub accepted_at: f64,
}

/// A profile that went red, remembered across a daemon's restart: red
/// stays until you act or the tunnel is back.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Red {
    pub profile: String,
    pub phase: Phase,
    /// Unix seconds.
    pub since: f64,
    pub reason: String,
}

/// One line of history.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Entry {
    /// Unix seconds.
    pub at: f64,
    /// The profile, or empty for openvpn3 itself.
    pub profile: String,
    /// `connected`, `reconnected`, `recovered`, `stale`, `reconnecting`,
    /// `failed`, `dropped`, `disconnected`, `signin`, `broken`, `repaired`.
    pub what: String,
    pub detail: String,
}

/// The history file's entries, oldest first. A line that cannot be read
/// costs that line only. Older versions wrote the server's name with a
/// connect; it is left out.
pub fn read_history(bytes: &[u8]) -> Vec<Entry> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|l| serde_json::from_str::<Entry>(l).ok())
        .map(|mut e| {
            if matches!(e.what.as_str(), "connected" | "reconnected") {
                e.detail.clear();
            }
            e.detail = crate::text::clean(&crate::text::redact(&e.detail));
            e
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Snapshot {
    pub version: String,
    /// Unix seconds when this was made.
    pub now: f64,
    /// The lamp's state: `off`, `held`, `unchecked`, `degraded`,
    /// `connecting`, `stale`, `signin`, `asking`, `failed`, `dropped` or
    /// `broken`.
    pub lamp: String,
    /// The word beside its glyph, or empty.
    pub word: String,
    pub profiles: Vec<ProfileView>,
    /// openvpn3 sessions no profile claims.
    pub others: Vec<Session>,
    pub asks: Vec<Ask>,
    pub doctor: Doctor,
    /// Newest first.
    pub history: Vec<Entry>,
    /// openvpn3's session manager is running (it starts on demand).
    pub openvpn3: bool,
    /// Nobody could read the sessions yet, so a profile without one may well
    /// have one.
    pub unknown: bool,
    pub config_error: Option<String>,
}

impl Snapshot {
    pub fn profile(&self, name: &str) -> Option<&ProfileView> {
        self.profiles.iter().find(|p| p.name == name)
    }

    pub fn default_profile(&self) -> Option<&ProfileView> {
        self.profiles
            .iter()
            .find(|p| p.default)
            .or_else(|| self.profiles.first())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_survives_a_bad_line() {
        let mut bytes = b"{\"at\":1,\"profile\":\"work\",\"what\":\"connected\",\"detail\":\"vpn.example.com\"}\n\xff\xfe\n{half\n".to_vec();
        bytes.extend(b"{\"at\":2,\"profile\":\"work\",\"what\":\"failed\",\"detail\":\"\\u001b[2Jno https://x.example.com/?a=1\"}\n");
        let h = read_history(&bytes);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].detail, "");
        assert_eq!(h[1].detail, "[2Jno <sign-in page>");
    }
}
