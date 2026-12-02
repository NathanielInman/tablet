//! Windows and macOS until a native driver lands: no sessions, nothing to
//! start, and a doctor that says why.

use super::{Driver, Sink};
use anyhow::{Result, anyhow};
use std::net::IpAddr;
use std::path::Path;
use tablet_core::checks::Dns;
use tablet_core::config::{Config, DoctorConfig};
use tablet_core::doctor::Doctor;
use tablet_core::openvpn::{Scan, Session};

pub struct Unsupported;

fn platform() -> &'static str {
    if cfg!(windows) {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "this platform"
    }
}

fn not_yet() -> anyhow::Error {
    anyhow!("Tablet has no VPN driver on {} yet", platform())
}

impl Driver for Unsupported {
    fn sessions(&self) -> Result<Option<Scan>> {
        Ok(None)
    }

    fn session(&self, path: &str) -> Result<Session> {
        Err(anyhow!("no session {path}"))
    }

    fn watch(&self, _sink: Sink) {}

    fn start_command(&self, _cfg: &Config, _ovpn: &Path) -> Result<std::process::Command> {
        Err(not_yet())
    }

    fn disconnect(&self, _path: &str) -> Result<()> {
        Err(not_yet())
    }

    fn link_dns(&self, _device: &str) -> Result<Dns> {
        Err(not_yet())
    }

    fn set_link_dns(
        &self,
        _device: &str,
        _servers: &[IpAddr],
        _domains: &[(String, bool)],
    ) -> Result<()> {
        Err(not_yet())
    }

    fn examine(&self, _cfg: &DoctorConfig, now: f64) -> Doctor {
        Doctor {
            at: now,
            unsupported: Some(format!("{}", not_yet())),
            ..Default::default()
        }
    }

    fn stamp(&self) -> Option<std::time::SystemTime> {
        None
    }
}
