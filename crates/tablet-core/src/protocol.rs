//! The daemon socket: newline-delimited JSON, one request per line. The
//! shapes follow Roundhouse's, Switchyard's and Tannoy's (`{"cmd":"toggle",
//! "anchor":{...}}`, `{"event":"show",...}`), so a sibling can talk to any
//! of them without a shared crate.

use crate::Anchor;
use crate::model::Snapshot;
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SubKind {
    /// Snapshots and show/hide events, for the drawer.
    Board,
    /// Waybar JSON lines, already formatted.
    Bar,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Snapshot,
    Subscribe {
        kind: SubKind,
    },
    Toggle {
        #[serde(default)]
        anchor: Option<Anchor>,
        /// The tab to open on (`now`, `checks`, `doctor`, `history`); left
        /// out, the one that fits the lamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab: Option<String>,
    },
    Show {
        #[serde(default)]
        anchor: Option<Anchor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab: Option<String>,
    },
    Hide,
    /// The drawer reports whether it is on screen.
    BoardVisible {
        visible: bool,
    },
    /// The desktop the sender is on, for what the daemon starts there (the
    /// drawer, a browser, a terminal): it may itself have been started
    /// without one.
    Desktop {
        vars: BTreeMap<String, String>,
    },
    /// Starts a profile's session (`null`: the default profile).
    Connect {
        #[serde(default)]
        profile: Option<String>,
    },
    /// Ends a profile's sessions, or one session that no profile claims,
    /// by its path. With neither, every session Tablet knows.
    Disconnect {
        #[serde(default)]
        profile: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
    },
    /// Ends the profile's session and starts a new one.
    Reconnect {
        #[serde(default)]
        profile: Option<String>,
    },
    /// Checks a profile now (`null`: every connected profile) and replies
    /// once the checks are done, with the snapshot.
    Check {
        #[serde(default)]
        profile: Option<String>,
    },
    /// Dismisses a dropped or failed profile; a dead session is
    /// disconnected.
    Ack {
        #[serde(default)]
        profile: Option<String>,
    },
    /// Opens the sign-in page openvpn3 is waiting on, again.
    OpenSignIn {
        #[serde(default)]
        profile: Option<String>,
    },
    /// Opens `doctor.terminal` on openvpn3's own questions, for a sign-in
    /// that has no web page.
    SignInByHand,
    /// An agent asks for a profile. The reply comes once the profile is
    /// held (`ok`), or with an `error` when you decline, the connect fails
    /// or `timeout` seconds pass.
    Ask {
        profile: String,
        #[serde(default)]
        reason: String,
        #[serde(default)]
        command: String,
        #[serde(default)]
        cwd: String,
        #[serde(default)]
        requester: String,
        #[serde(default = "default_ask_timeout")]
        timeout: u64,
    },
    /// Your answer to a request: Connect, or Not now.
    Answer {
        id: u64,
        connect: bool,
    },
    /// Runs the doctor now and replies with the snapshot.
    Doctor,
    /// Runs `doctor.repair`.
    Repair,
    /// Stops the daemon and the drawer, for `tablet restart` and for
    /// replacing a daemon whose binary was upgraded.
    Quit,
}

/// What tells a program which desktop it is on. Nothing else of a client's
/// environment is taken.
const DESKTOP: [&str; 9] = [
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "XAUTHORITY",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "DBUS_SESSION_BUS_ADDRESS",
    "HYPRLAND_INSTANCE_SIGNATURE",
    "SWAYSOCK",
    "NIRI_SOCKET",
];

/// The variables of those that say which desktop it is.
pub fn desktop_vars(vars: BTreeMap<String, String>) -> BTreeMap<String, String> {
    vars.into_iter()
        .filter(|(k, v)| DESKTOP.contains(&k.as_str()) && !v.is_empty() && !v.contains('\0'))
        .collect()
}

/// This process's desktop, when it is on one.
pub fn desktop() -> Option<Request> {
    let vars = desktop_vars(
        DESKTOP
            .iter()
            .filter_map(|k| Some((k.to_string(), std::env::var(k).ok()?)))
            .collect(),
    );
    vars.contains_key("WAYLAND_DISPLAY")
        .then_some(Request::Desktop { vars })
}

fn default_ask_timeout() -> u64 {
    300
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Box<Snapshot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// What a command did, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// In a `ping` reply: the daemon's binary was replaced by an upgrade, so
    /// it is running old code and should be restarted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
}

impl Reply {
    pub fn ok() -> Reply {
        Reply {
            ok: true,
            ..Default::default()
        }
    }

    pub fn said(message: impl ToString) -> Reply {
        Reply {
            ok: true,
            message: Some(message.to_string()),
            ..Default::default()
        }
    }

    pub fn err(e: impl ToString) -> Reply {
        Reply {
            ok: false,
            error: Some(e.to_string()),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Snapshot {
        snapshot: Box<Snapshot>,
    },
    Show {
        #[serde(default)]
        anchor: Option<Anchor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab: Option<String>,
    },
    Toggle {
        #[serde(default)]
        anchor: Option<Anchor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab: Option<String>,
    },
    Hide,
    /// The daemon is going away for good (a restart or an upgrade): the
    /// drawer exits, and the daemon starts the new one when it is needed.
    Quit,
}

/// The line a waybar `custom` module with `"return-type": "json"` reads.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct BarLine {
    pub text: String,
    /// The lamp's state (`held`, `stale`, ...), then `pulse` while it waits
    /// on something.
    pub class: Vec<String>,
    pub alt: String,
    pub tooltip: String,
}

/// Sends one request and reads one reply, waiting at most `timeout`.
pub fn request_within(req: &Request, timeout: Duration) -> Result<Reply> {
    exchange(crate::transport::connect_with(Some(timeout))?, req)
}

/// Sends one request and reads one reply, with the friendly error when the
/// daemon is not running.
pub fn request(req: &Request) -> Result<Reply> {
    // These wait for openvpn3, probes or libraries; the rest is memory work.
    let patience = match req {
        Request::Check { .. }
        | Request::Connect { .. }
        | Request::Disconnect { .. }
        | Request::Reconnect { .. }
        | Request::Ack { .. }
        | Request::Answer { .. }
        | Request::Doctor => 90,
        _ => 5,
    };
    request_for(req, Duration::from_secs(patience))
}

/// Sends one request and waits up to `timeout` for its reply (an agent's
/// `ask`).
pub fn request_for(req: &Request, timeout: Duration) -> Result<Reply> {
    let s = crate::transport::connect()?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    exchange(s, req)
}

fn exchange(mut s: crate::transport::Stream, req: &Request) -> Result<Reply> {
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let mut reader = BufReader::new(s);
    let mut out = String::new();
    match reader.read_line(&mut out) {
        Ok(0) => return Err(anyhow!("the Tablet daemon went away")),
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            return Err(anyhow!(
                "the Tablet daemon does not answer (`tablet restart --force` ends it)"
            ));
        }
        Err(e) => return Err(e.into()),
    }
    serde_json::from_str(&out).map_err(|e| anyhow!("bad reply from daemon: {e}"))
}

/// A subscription's stream.
fn subscribed(kind: SubKind) -> Result<crate::transport::Stream> {
    let mut s = crate::transport::connect()?;
    let mut line = serde_json::to_string(&Request::Subscribe { kind })?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    Ok(s)
}

/// What a [`Lines`] has next.
#[derive(Debug, PartialEq)]
pub enum Next {
    Line(String),
    /// Nothing came for a while. A daemon with nothing to say is quiet, and
    /// so is one that hangs.
    Quiet,
    /// The daemon went away.
    End,
}

/// A subscription's lines, and the silences between them.
pub struct Lines {
    reader: BufReader<crate::transport::Stream>,
    /// What came of a line so far.
    part: Vec<u8>,
}

impl Lines {
    fn new(s: crate::transport::Stream, quiet: Duration) -> std::io::Result<Lines> {
        s.set_read_timeout(Some(quiet))?;
        Ok(Lines {
            reader: BufReader::new(s),
            part: vec![],
        })
    }

    pub fn next_line(&mut self) -> Next {
        match self.reader.read_until(b'\n', &mut self.part) {
            Ok(_) if self.part.ends_with(b"\n") => {
                let line = std::mem::take(&mut self.part);
                Next::Line(String::from_utf8_lossy(&line).trim_end().to_string())
            }
            Ok(_) => Next::End,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Next::Quiet
            }
            Err(_) => Next::End,
        }
    }
}

/// Subscribes to the bar's lines, saying so when none came for `quiet`.
pub fn subscribe_bar(quiet: Duration) -> Result<Lines> {
    Ok(Lines::new(subscribed(SubKind::Bar)?, quiet)?)
}

/// Subscribes and yields parsed events.
pub fn subscribe(kind: SubKind) -> Result<impl Iterator<Item = Result<Event>>> {
    Ok(BufReader::new(subscribed(kind)?).lines().map(|l| {
        let l = l?;
        serde_json::from_str::<Event>(&l).map_err(|e| anyhow!("bad event: {e}"))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_shapes() {
        let r: Request = serde_json::from_str(r#"{"cmd":"toggle"}"#).unwrap();
        assert_eq!(
            r,
            Request::Toggle {
                anchor: None,
                tab: None
            }
        );
        let s = serde_json::to_string(&Request::Subscribe { kind: SubKind::Bar }).unwrap();
        assert_eq!(s, r#"{"cmd":"subscribe","kind":"bar"}"#);
        let r: Request = serde_json::from_str(r#"{"cmd":"connect"}"#).unwrap();
        assert_eq!(r, Request::Connect { profile: None });
        // The lamp's click only opens the drawer; nothing acts by guessing.
        assert!(serde_json::from_str::<Request>(r#"{"cmd":"flip"}"#).is_err());
        let r: Request = serde_json::from_str(r#"{"cmd":"ask","profile":"work"}"#).unwrap();
        assert!(matches!(r, Request::Ask { timeout: 300, .. }));
        let r: Request = serde_json::from_str(
            r#"{"cmd":"show","anchor":{"monitor":"DP-2","edge":"bottom","x":2310,"y":1428,"width":2560,"height":1440,"reserved":[0,0,0,24],"center":false}}"#,
        )
        .unwrap();
        assert!(matches!(
            r,
            Request::Show {
                anchor: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn silence_is_told_from_the_end() {
        let (a, mut b) = crate::transport::pair().unwrap();
        let mut lines = Lines::new(a, Duration::from_millis(60)).unwrap();
        assert_eq!(lines.next_line(), Next::Quiet);
        b.write_all(b"half a ").unwrap();
        assert_eq!(lines.next_line(), Next::Quiet);
        b.write_all(b"line\nnext\n").unwrap();
        assert_eq!(lines.next_line(), Next::Line("half a line".into()));
        assert_eq!(lines.next_line(), Next::Line("next".into()));
        drop(b);
        assert_eq!(lines.next_line(), Next::End);
    }

    #[test]
    fn only_the_desktop_is_taken_from_a_client() {
        let vars = [
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("DISPLAY", ""),
            ("LD_PRELOAD", "/tmp/x.so"),
            ("PATH", "/tmp"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        let kept = desktop_vars(vars.into_iter().collect());
        assert_eq!(
            kept.into_iter().collect::<Vec<_>>(),
            vec![("WAYLAND_DISPLAY".to_string(), "wayland-1".to_string())]
        );
    }

    #[test]
    fn event_shapes() {
        let e = serde_json::to_string(&Event::Hide).unwrap();
        assert_eq!(e, r#"{"event":"hide"}"#);
        let e = serde_json::to_string(&Event::Quit).unwrap();
        assert_eq!(e, r#"{"event":"quit"}"#);
        let r = serde_json::to_string(&Reply::ok()).unwrap();
        assert_eq!(r, r#"{"ok":true}"#);
    }
}
