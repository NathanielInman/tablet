//! openvpn3-linux on the system bus, and systemd-resolved for the tunnel's
//! DNS.
//!
//! Sessions are followed through openvpn3's signals (`SessionManagerEvent`,
//! `StatusChange`, `PropertiesChanged`) and the bus's `NameOwnerChanged`.
//! openvpn3 does not promise to send every status change to every listener,
//! so the daemon also reads sessions every few seconds while one exists.
//! openvpn3 is never started just to be asked.

use super::dbus;
use super::{Driver, Signal, Sink};
use anyhow::{Result, anyhow};
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tablet_core::checks::Dns;
use tablet_core::config::{Config, DoctorConfig};
use tablet_core::doctor::{self, Doctor};
use tablet_core::openvpn::{BUS, IFACE, MANAGER_PATH, Scan, Session, Status};
use zbus::message::Type as MsgType;
use zbus::{Connection, MatchRule};

pub struct Openvpn3 {
    /// For calls.
    conn: Connection,
    /// For signals. Not the same: anyone may fill a signal queue, and a full
    /// one holds up every reply behind it.
    signals: Connection,
}

/// Who may speak for openvpn3: the connection that owns its name. The
/// system bus lets any local user send any signal, to everyone or straight
/// to this connection, so a match rule alone proves nothing.
#[derive(Clone)]
struct Owner {
    known: Arc<Mutex<Option<String>>>,
    /// Where to ask the bus, which is never where the signals come in.
    calls: Connection,
}

impl Owner {
    /// The message came from openvpn3's session manager.
    fn sent(&self, msg: &zbus::Message) -> bool {
        let header = msg.header();
        let Some(sender) = header.sender().map(|s| s.as_str()) else {
            return false;
        };
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        if known.as_deref() != Some(sender) {
            // A new session manager, or somebody else.
            *known = dbus::owner(&self.calls, BUS).ok().flatten();
        }
        known.as_deref() == Some(sender)
    }
}

impl Openvpn3 {
    pub fn connect() -> Result<Openvpn3> {
        Ok(Openvpn3 {
            conn: dbus::connect()?,
            signals: dbus::connect()?,
        })
    }
}

fn rule(iface: &str, member: &str) -> zbus::match_rule::Builder<'static> {
    MatchRule::builder()
        .msg_type(MsgType::Signal)
        .interface(iface.to_string())
        .member(member.to_string())
}

/// Sessions created and destroyed.
fn watch_manager(conn: &Connection, owner: &Owner, sink: &Sink) -> Result<()> {
    let r = rule(IFACE, "SessionManagerEvent")
        .sender(BUS)
        .path(MANAGER_PATH.to_string())
        .build()?;
    let signals = dbus::signals(conn, r, 64)?;
    // What changed before this could hear of it.
    sink(Signal::Rescan);
    for msg in signals {
        if msg.is_ok_and(|m| owner.sent(&m)) {
            sink(Signal::Rescan);
        }
    }
    Err(anyhow!("the system bus closed"))
}

/// A session's status moved on.
fn watch_status(conn: &Connection, owner: &Owner, sink: &Sink) -> Result<()> {
    let r = rule(IFACE, "StatusChange")
        .sender(BUS)
        .path_namespace(MANAGER_PATH.to_string())
        .build()?;
    let signals = dbus::signals(conn, r, 256)?;
    sink(Signal::Rescan);
    for msg in signals {
        let Ok(msg) = msg else { continue };
        if !owner.sent(&msg) {
            continue;
        }
        let header = msg.header();
        let Some(path) = header.path().map(|p| p.to_string()) else {
            continue;
        };
        if path == MANAGER_PATH {
            continue;
        }
        let Ok((major, minor, message)) = msg.body().deserialize::<(u32, u32, String)>() else {
            continue;
        };
        sink(Signal::Status(
            path,
            Status {
                major,
                minor,
                message,
            },
        ));
    }
    Err(anyhow!("the system bus closed"))
}

/// Property changes and sign-in prompts on a session.
fn watch_props(conn: &Connection, owner: &Owner, sink: &Sink) -> Result<()> {
    let r = MatchRule::builder()
        .msg_type(MsgType::Signal)
        .sender(BUS)
        .path_namespace(MANAGER_PATH.to_string())
        .build()?;
    let signals = dbus::signals(conn, r, 256)?;
    sink(Signal::Rescan);
    for msg in signals {
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let member = header.member().map(|m| m.to_string()).unwrap_or_default();
        if !matches!(member.as_str(), "PropertiesChanged" | "AttentionRequired")
            || !owner.sent(&msg)
        {
            continue;
        }
        let Some(path) = header.path().map(|p| p.to_string()) else {
            continue;
        };
        if path == MANAGER_PATH {
            continue;
        }
        sink(Signal::Reread(path));
    }
    Err(anyhow!("the system bus closed"))
}

/// openvpn3's session manager starting or stopping.
fn watch_names(conn: &Connection, _: &Owner, sink: &Sink) -> Result<()> {
    let r = rule("org.freedesktop.DBus", "NameOwnerChanged")
        .sender("org.freedesktop.DBus")
        .path("/org/freedesktop/DBus")
        .build()?;
    let signals = dbus::signals(conn, r, 64)?;
    sink(Signal::Rescan);
    for msg in signals {
        let Ok(msg) = msg else { continue };
        // Only the bus itself can send as org.freedesktop.DBus.
        if msg.header().sender().map(|s| s.as_str()) != Some("org.freedesktop.DBus") {
            continue;
        }
        let Ok((name, _, _)) = msg.body().deserialize::<(String, String, String)>() else {
            continue;
        };
        if name == BUS {
            let sink = sink.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                sink(Signal::Rescan);
            });
        }
    }
    Err(anyhow!("the system bus closed"))
}

type Watcher = fn(&Connection, &Owner, &Sink) -> Result<()>;

/// Keeps a watcher alive; says [`Signal::Gone`] when the bus itself is.
fn keep(conn: &Connection, owner: &Owner, sink: &Sink, name: &'static str, f: Watcher) {
    let conn = conn.clone();
    let owner = owner.clone();
    let sink = sink.clone();
    std::thread::spawn(move || {
        loop {
            if let Err(e) = f(&conn, &owner, &sink) {
                log!("tablet: {name} watcher: {e:#}");
            }
            if !dbus::bus_alive(&conn) || !dbus::bus_alive(&owner.calls) {
                log!("tablet: the system bus is gone");
                sink(Signal::Gone);
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

impl Driver for Openvpn3 {
    fn sessions(&self) -> Result<Option<Scan>> {
        dbus::sessions(&self.conn)
    }

    fn session(&self, path: &str) -> Result<Session> {
        dbus::session(&self.conn, path)
    }

    fn watch(&self, sink: Sink) {
        let owner = Owner {
            known: Arc::default(),
            calls: self.conn.clone(),
        };
        let conn = &self.signals;
        keep(conn, &owner, &sink, "session manager", watch_manager);
        keep(conn, &owner, &sink, "status", watch_status);
        keep(conn, &owner, &sink, "properties", watch_props);
        keep(conn, &owner, &sink, "names", watch_names);
    }

    /// `openvpn3 session-start --config <ovpn>`; openvpn3 opens the web
    /// sign-in page itself.
    fn start_command(&self, cfg: &Config, ovpn: &Path) -> Result<std::process::Command> {
        let cmd = crate::daemon::words(&cfg.openvpn3.command);
        let Some((program, args)) = cmd.split_first() else {
            return Err(anyhow!("openvpn3.command is empty"));
        };
        let mut c = std::process::Command::new(program);
        c.args(args).arg("session-start").arg("--config").arg(ovpn);
        Ok(c)
    }

    fn disconnect(&self, path: &str) -> Result<()> {
        dbus::session_call(&self.conn, path, "Disconnect")
    }

    fn link_dns(&self, device: &str) -> Result<Dns> {
        dbus::link_dns(&self.conn, device)
    }

    fn set_link_dns(
        &self,
        device: &str,
        servers: &[IpAddr],
        domains: &[(String, bool)],
    ) -> Result<()> {
        dbus::set_link_dns(&self.conn, device, servers, domains)
    }

    fn resolver_unused(&self) -> Option<String> {
        dbus::resolver_unused(&self.conn)
    }

    fn examine(&self, cfg: &DoctorConfig, now: f64) -> Doctor {
        doctor::examine(cfg, now)
    }

    /// When `/etc/ld.so.cache` last changed: package managers run
    /// `ldconfig` after installing libraries.
    fn stamp(&self) -> Option<std::time::SystemTime> {
        doctor::ld_cache_stamp()
    }
}
