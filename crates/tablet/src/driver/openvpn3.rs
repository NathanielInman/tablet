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
use std::path::Path;
use std::time::Duration;
use tablet_core::checks::Dns;
use tablet_core::config::{Config, DoctorConfig};
use tablet_core::doctor::{self, Doctor};
use tablet_core::openvpn::{BUS, IFACE, MANAGER_PATH, Session, Status};
use zbus::message::Type as MsgType;
use zbus::{Connection, MatchRule};

pub struct Openvpn3 {
    conn: Connection,
}

impl Openvpn3 {
    pub fn connect() -> Result<Openvpn3> {
        Ok(Openvpn3 {
            conn: dbus::connect()?,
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
fn watch_manager(conn: &Connection, sink: &Sink) -> Result<()> {
    let r = rule(IFACE, "SessionManagerEvent")
        .path(MANAGER_PATH.to_string())
        .build()?;
    for msg in dbus::signals(conn, r, 64)? {
        if msg.is_err() {
            continue;
        }
        sink(Signal::Rescan);
    }
    Err(anyhow!("the system bus closed"))
}

/// A session's status moved on.
fn watch_status(conn: &Connection, sink: &Sink) -> Result<()> {
    let r = rule(IFACE, "StatusChange")
        .path_namespace(MANAGER_PATH.to_string())
        .build()?;
    for msg in dbus::signals(conn, r, 256)? {
        let Ok(msg) = msg else { continue };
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
fn watch_props(conn: &Connection, sink: &Sink) -> Result<()> {
    let r = MatchRule::builder()
        .msg_type(MsgType::Signal)
        .path_namespace(MANAGER_PATH.to_string())
        .build()?;
    for msg in dbus::signals(conn, r, 256)? {
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let member = header.member().map(|m| m.to_string()).unwrap_or_default();
        if !matches!(member.as_str(), "PropertiesChanged" | "AttentionRequired") {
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
fn watch_names(conn: &Connection, sink: &Sink) -> Result<()> {
    let r = rule("org.freedesktop.DBus", "NameOwnerChanged")
        .path("/org/freedesktop/DBus")
        .build()?;
    for msg in dbus::signals(conn, r, 64)? {
        let Ok(msg) = msg else { continue };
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

type Watcher = fn(&Connection, &Sink) -> Result<()>;

/// Keeps a watcher alive; says [`Signal::Gone`] when the bus itself is.
fn keep(conn: &Connection, sink: &Sink, name: &'static str, f: Watcher) {
    let conn = conn.clone();
    let sink = sink.clone();
    std::thread::spawn(move || {
        loop {
            if let Err(e) = f(&conn, &sink) {
                eprintln!("tablet: {name} watcher: {e:#}");
            }
            if !dbus::bus_alive(&conn) {
                eprintln!("tablet: the system bus is gone");
                sink(Signal::Gone);
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

impl Driver for Openvpn3 {
    fn alive(&self) -> bool {
        dbus::has_owner(&self.conn, BUS)
    }

    fn sessions(&self) -> Result<Vec<Session>> {
        dbus::sessions(&self.conn)
    }

    fn session(&self, path: &str) -> Result<Session> {
        dbus::session(&self.conn, path)
    }

    fn watch(&self, sink: Sink) {
        keep(&self.conn, &sink, "session manager", watch_manager);
        keep(&self.conn, &sink, "status", watch_status);
        keep(&self.conn, &sink, "properties", watch_props);
        keep(&self.conn, &sink, "names", watch_names);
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

    fn link_dns(&self, device: &str) -> Option<Dns> {
        dbus::link_dns(&self.conn, device)
    }

    fn set_link_dns(&self, device: &str, servers: &[String], zones: &[String]) -> Result<()> {
        dbus::set_link_dns(&self.conn, device, servers, zones)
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
