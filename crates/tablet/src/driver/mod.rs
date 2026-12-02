//! What Tablet drives: the VPN client whose sessions it follows, starts and
//! ends, and the system resolver that holds the tunnel's DNS. The daemon
//! keeps the state and the checks; a driver only talks to the client.
//!
//! On Linux the driver is openvpn3-linux on the system bus, with
//! systemd-resolved for DNS. Windows and macOS have no driver yet: Tablet
//! builds and runs there, shows no sessions, and says so in `tablet doctor`.

use anyhow::Result;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use tablet_core::checks::Dns;
use tablet_core::config::{Config, DoctorConfig};
use tablet_core::doctor::Doctor;
use tablet_core::openvpn::{Scan, Session, Status};

#[cfg(target_os = "linux")]
pub mod dbus;
#[cfg(target_os = "linux")]
mod openvpn3;
#[cfg(not(target_os = "linux"))]
mod unsupported;

/// Something the client told the driver. Only the Linux driver sends any
/// so far.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum Signal {
    /// Sessions came or went: read them all again.
    Rescan,
    /// One session changed: read it again.
    Reread(String),
    /// A session's status moved on, as signalled. The daemon applies it at
    /// once, then reads the session whole.
    Status(String, Status),
    /// The client's control channel is gone for good: the daemon exits and
    /// the bar starts a new one.
    Gone,
}

/// Where a driver sends its [`Signal`]s, from threads of its own.
pub type Sink = Arc<dyn Fn(Signal) + Send + Sync>;

pub trait Driver: Send + Sync {
    /// Every session, read whole. `None` when the client's service is not
    /// running; a driver never starts the client just to answer. An error
    /// says nothing about which sessions exist.
    fn sessions(&self) -> Result<Option<Scan>>;
    /// One session, read whole.
    fn session(&self, path: &str) -> Result<Session>;
    /// Starts following the client on threads of its own. Call it before
    /// the first [`Driver::sessions`], so nothing that changes in between
    /// is lost.
    fn watch(&self, sink: Sink);
    /// The command that starts a session for the profile file `ovpn`. Its
    /// output is scanned for errors and the sign-in page.
    fn start_command(&self, cfg: &Config, ovpn: &Path) -> Result<std::process::Command>;
    /// Ends a session.
    fn disconnect(&self, path: &str) -> Result<()>;
    /// What the system resolver has on a tunnel interface, or why that
    /// cannot be told.
    fn link_dns(&self, device: &str) -> Result<Dns>;
    /// Sets a tunnel interface's resolvers and domains (with whether each is
    /// routing-only), replacing what is there.
    fn set_link_dns(
        &self,
        device: &str,
        servers: &[IpAddr],
        domains: &[(String, bool)],
    ) -> Result<()>;
    /// Why programs here do not ask the system resolver, when they do not:
    /// what it has on a link then says nothing about where names go.
    fn resolver_unused(&self) -> Option<String> {
        None
    }
    /// Whether the client itself is fit to run.
    fn examine(&self, cfg: &DoctorConfig, now: f64) -> Doctor;
    /// Changes when the client may have been updated, so the doctor looks
    /// again.
    fn stamp(&self) -> Option<std::time::SystemTime>;
}

/// The driver for this platform.
pub fn open() -> Result<Box<dyn Driver>> {
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(openvpn3::Openvpn3::connect()?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(Box::new(unsupported::Unsupported))
    }
}
