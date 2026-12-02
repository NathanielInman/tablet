//! Whether a connected tunnel actually works. openvpn3 can report
//! `CONN_CONNECTED` for a session the server stopped answering long ago, so
//! Tablet looks for itself:
//!
//! - **Probes**: a TCP connect to each host a profile names, and whether it
//!   went out of the tunnel's interface: one that is reached another way
//!   answers without proving anything.
//! - **DNS**: the tunnel's link in systemd-resolved has the resolvers and
//!   routing-only domains the profile expects.
//! - **Silence**: openvpn3's `BYTES_IN` stops growing while `BYTES_OUT`
//!   keeps growing. Servers send keepalives every few seconds, so a minute
//!   and a half of nothing back means the other end is gone.
//! - **Offline**: this machine has no default route at all, so nothing that
//!   fails is the tunnel's fault.

use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// `host:port` from a probe; port 443 when left out. IPv6 literals go in
/// brackets: `[fd00::1]:22`.
pub fn parse_target(s: &str) -> Result<(String, u16), String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty".into());
    }
    if s.contains("://") || s.contains('/') {
        return Err("a probe is host:port, not a URL or a path".into());
    }
    if s.contains(char::is_whitespace) {
        return Err("there is a space in it".into());
    }
    if !s.is_ascii() {
        return Err("write an international name in its xn-- form".into());
    }
    if let Some(rest) = s.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or("no closing ]")?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| format!("`{p}` is not a port"))?,
            None if after.is_empty() => 443,
            None => return Err("text after ]".into()),
        };
        // `fe80::1%eth0` names the interface too.
        let ip = host.split('%').next().unwrap_or(host);
        if ip.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(format!("`{host}` is not an IPv6 address"));
        }
        return Ok((host.to_string(), port));
    }
    match s.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => {
            let port: u16 = port
                .parse()
                .map_err(|_| format!("`{port}` is not a port"))?;
            if host.is_empty() {
                return Err("no host".into());
            }
            Ok((host.to_string(), port))
        }
        // A bare IPv6 address.
        Some(_) if s.parse::<std::net::Ipv6Addr>().is_ok() => Ok((s.to_string(), 443)),
        Some(_) => Err("more than one port".into()),
        None => Ok((s.to_string(), 443)),
    }
}

/// One probe's result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Probe {
    /// As the profile wrote it.
    pub target: String,
    pub ok: bool,
    /// Milliseconds to connect (or be refused).
    pub ms: u64,
    /// Why it failed: `no address`, `timed out`, `unreachable`, ...
    pub error: Option<String>,
    /// The interface it went out of, when that could be told.
    pub via: Option<String>,
    /// It failed at looking its name up, so nothing was sent to the host.
    pub lookup: bool,
}

impl Probe {
    /// It answered, but not through `device`.
    pub fn bypasses(&self, device: &str) -> bool {
        self.ok && self.around(device)
    }

    /// It would not have gone through `device`, whatever came of it.
    fn around(&self, device: &str) -> bool {
        !device.is_empty() && self.via.as_deref().is_some_and(|v| v != device)
    }

    /// Its host is a name, which something had to look up.
    fn by_name(&self) -> bool {
        parse_target(&self.target).is_ok_and(|(h, _)| h.parse::<IpAddr>().is_err())
    }
}

/// Connects to `target` within `timeout`. A refusal still proves the path
/// works (a host answered), so it counts as reachable.
pub fn probe(target: &str, timeout: Duration) -> Probe {
    let start = Instant::now();
    let mut out = Probe {
        target: target.to_string(),
        ..Default::default()
    };
    let (host, port) = match parse_target(target) {
        Ok(t) => t,
        Err(e) => {
            out.error = Some(e);
            return out;
        }
    };
    // Name lookup has no timeout of its own, so it runs on a thread that is
    // abandoned if it takes too long.
    let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => {
            let (tx, rx) = std::sync::mpsc::channel();
            let name = format!("{host}:{port}");
            std::thread::spawn(move || {
                let _ = tx.send(name.to_socket_addrs().map(|a| a.collect::<Vec<_>>()));
            });
            match rx.recv_timeout(timeout) {
                Ok(Ok(a)) if !a.is_empty() => a,
                Ok(_) => {
                    out.error = Some("no address (the name did not resolve)".into());
                    out.lookup = true;
                    out.ms = start.elapsed().as_millis() as u64;
                    return out;
                }
                Err(_) => {
                    out.error = Some("timed out looking up the name".into());
                    out.lookup = true;
                    out.ms = start.elapsed().as_millis() as u64;
                    return out;
                }
            }
        }
    };
    let mut last = None;
    let tried = addrs.len().min(3);
    for (i, a) in addrs.iter().take(3).enumerate() {
        // An address that never answers leaves time for the next one.
        let left = timeout.saturating_sub(start.elapsed()) / (tried - i) as u32;
        if left.is_zero() {
            break;
        }
        out.via = interface_to(a);
        match TcpStream::connect_timeout(a, left) {
            Ok(_) => {
                out.ok = true;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                out.ok = true;
                break;
            }
            Err(e) => last = Some(e),
        }
    }
    out.ms = start.elapsed().as_millis() as u64;
    if !out.ok {
        out.error = Some(match last {
            Some(e) if e.kind() == std::io::ErrorKind::TimedOut => "timed out".into(),
            Some(e) => short_io(&e),
            None => "timed out".into(),
        });
    }
    out
}

/// The system has an interface of that name with an address.
pub fn is_interface(name: &str) -> bool {
    !name.is_empty() && interfaces().iter().any(|(n, _)| n == name)
}

/// The interface the system would send to `addr` from, by the source
/// address it picks. Sends nothing.
fn interface_to(addr: &SocketAddr) -> Option<String> {
    let any: SocketAddr = if addr.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        ([0u16; 8], 0).into()
    };
    let s = std::net::UdpSocket::bind(any).ok()?;
    s.connect(addr).ok()?;
    let source = s.local_addr().ok()?.ip();
    interfaces()
        .into_iter()
        .find(|(_, ip)| *ip == source)
        .map(|(name, _)| name)
}

/// Every interface's addresses.
#[cfg(unix)]
fn interfaces() -> Vec<(String, IpAddr)> {
    let mut out = vec![];
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list`, which is walked while it is live and
    // freed once; each address is read as the family it says it is.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut at = list;
        while let Some(i) = at.as_ref() {
            if let Some(a) = i.ifa_addr.as_ref() {
                let ip = match a.sa_family as i32 {
                    libc::AF_INET => {
                        let a = std::ptr::read_unaligned(i.ifa_addr.cast::<libc::sockaddr_in>());
                        Some(IpAddr::from(a.sin_addr.s_addr.to_ne_bytes()))
                    }
                    libc::AF_INET6 => {
                        let a = std::ptr::read_unaligned(i.ifa_addr.cast::<libc::sockaddr_in6>());
                        Some(IpAddr::from(a.sin6_addr.s6_addr))
                    }
                    _ => None,
                };
                if let Some(ip) = ip {
                    let name = std::ffi::CStr::from_ptr(i.ifa_name);
                    out.push((name.to_string_lossy().into_owned(), ip));
                }
            }
            at = i.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    out
}

#[cfg(not(unix))]
fn interfaces() -> Vec<(String, IpAddr)> {
    vec![]
}

/// Whether this machine has no way out: no default route (or the halves of
/// one that a full tunnel sets) in the kernel's tables, leaving out those of
/// the `tunnels` themselves, which lead nowhere without one under them. Says
/// nothing on systems without `/proc`.
pub fn offline(tunnels: &[&str]) -> bool {
    let (Ok(v4), v6) = (
        std::fs::read_to_string("/proc/net/route"),
        std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default(),
    ) else {
        return false;
    };
    !has_default(&v4, &v6, tunnels)
}

/// A default route in `/proc/net/route` or `/proc/net/ipv6_route` that is
/// not one of the `tunnels`' own.
pub fn has_default(v4: &str, v6: &str, tunnels: &[&str]) -> bool {
    let four = v4.lines().skip(1).any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        // Destination 0.0.0.0 with mask 0.0.0.0, or 0.0.0.0/1.
        f.get(1) == Some(&"00000000")
            && matches!(f.get(7), Some(&"00000000") | Some(&"00000080"))
            && f.first().is_some_and(|i| !tunnels.contains(i))
    });
    // The loopback's own ::/0 is the kernel's "unreachable" entry.
    let six = v6.lines().any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f.first().is_some_and(|d| d.bytes().all(|b| b == b'0'))
            && f.get(1) == Some(&"00")
            && f.last().is_some_and(|i| *i != "lo" && !tunnels.contains(i))
    });
    four || six
}

fn short_io(e: &std::io::Error) -> String {
    let s = e.to_string();
    // "Network is unreachable (os error 101)" -> "network is unreachable".
    let s = s.split(" (os error").next().unwrap_or(&s);
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_lowercase().chain(c).collect(),
        None => s.to_string(),
    }
}

/// What to set on a link: resolvers, and domains with whether each is
/// routing-only.
pub type LinkDns = (Vec<IpAddr>, Vec<(String, bool)>);

/// What systemd-resolved has on the tunnel's link.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Dns {
    pub servers: Vec<String>,
    /// Domains, routing-only ones with a leading `~` as resolvectl prints
    /// them.
    pub domains: Vec<String>,
    pub default_route: Option<bool>,
    /// `(interface, domain)` of the domains other links have: a longer one
    /// there takes the names under it away from this link.
    pub others: Vec<(String, String)>,
}

impl Dns {
    /// From the link's `DNS` (`a(iay)`), `Domains` (`a(sb)`) and
    /// `DefaultRoute` properties.
    pub fn from_props(p: &crate::openvpn::Props) -> Dns {
        use crate::openvpn::Value;
        let servers = p
            .get("DNS")
            .map(Value::as_list)
            .unwrap_or_default()
            .iter()
            .filter_map(|e| {
                let l = e.as_list();
                match l.get(1) {
                    Some(Value::Bytes(b)) => ip_from_bytes(b).map(|ip| ip.to_string()),
                    _ => None,
                }
            })
            .collect();
        let domains = p
            .get("Domains")
            .map(Value::as_list)
            .unwrap_or_default()
            .iter()
            .filter_map(|e| {
                let l = e.as_list();
                let name = l.first()?.as_str()?;
                let routing = l.get(1).and_then(Value::as_bool).unwrap_or(false);
                Some(if routing {
                    format!("~{name}")
                } else {
                    name.to_string()
                })
            })
            .collect();
        Dns {
            servers,
            domains,
            default_route: p.get("DefaultRoute").and_then(Value::as_bool),
            others: vec![],
        }
    }

    /// The domains of links other than `ifindex`, from the resolve1 manager's
    /// `Domains` (`a(isb)`): `(ifindex, domain)`. Index 0 is the global ones.
    pub fn other_domains(domains: &crate::openvpn::Value, ifindex: i32) -> Vec<(i32, String)> {
        use crate::openvpn::Value;
        domains
            .as_list()
            .iter()
            .filter_map(|e| {
                let l = e.as_list();
                let at = l.first()?.as_i64()? as i32;
                let name = l.get(1).and_then(Value::as_str)?;
                (at != ifindex && at != 0).then(|| (at, name.to_string()))
            })
            .collect()
    }

    /// What is missing compared with what the profile expects; empty when
    /// it all matches. A zone may be set as a routing-only or a search
    /// domain; either routes its names to the link, and so does a domain it
    /// is under, or `~.` (everything).
    pub fn missing(&self, servers: &[String], zones: &[String]) -> Vec<String> {
        let mut out = vec![];
        for s in servers {
            let want: Option<IpAddr> = s.trim().parse().ok();
            if !self
                .servers
                .iter()
                .any(|have| have.parse::<IpAddr>().ok() == want)
            {
                out.push(format!("resolver {}", s.trim()));
            }
        }
        if servers.is_empty() && !zones.is_empty() && self.servers.is_empty() {
            out.push("any resolver".into());
        }
        for z in zones {
            let z = crate::route::bare(z);
            if z.is_empty() || self.covers(&z) {
                continue;
            }
            out.push(match self.taken(&z) {
                Some(link) if self.reach(&z).is_some() => format!("zone {z} ({link} has it)"),
                _ => format!("zone {z}"),
            });
        }
        out
    }

    /// Names under `zone` are looked up on this link.
    fn covers(&self, zone: &str) -> bool {
        self.reach(zone).is_some() && self.taken(zone).is_none()
    }

    /// How specific this link's best domain over `zone` is; systemd-resolved
    /// asks the link with the most labels in common.
    fn reach(&self, zone: &str) -> Option<usize> {
        self.domains
            .iter()
            .filter_map(|d| reach(zone, d, d.starts_with('~')))
            .max()
    }

    /// The other link that is asked about `zone` instead of this one.
    fn taken(&self, zone: &str) -> Option<&str> {
        let ours = self.reach(zone).unwrap_or(0);
        self.others
            .iter()
            .filter_map(|(link, d)| Some((link, reach(zone, d, true)?)))
            .max_by_key(|(_, n)| *n)
            .filter(|(_, n)| *n > ours)
            .map(|(link, _)| link.as_str())
    }

    /// What to set on the link for a profile: nothing unless it says
    /// `apply_dns` and something is missing.
    pub fn plan(&self, p: &crate::config::Profile) -> Option<LinkDns> {
        (p.apply_dns && !self.missing(&p.dns, &p.zones).is_empty())
            .then(|| self.with(&p.dns, &p.zones))
    }

    /// The link's DNS with what is missing added, as `(servers, domains)`,
    /// each domain with whether it is routing-only. What openvpn3 set stays:
    /// replacing it would take away names the profile does not list.
    pub fn with(&self, servers: &[String], zones: &[String]) -> LinkDns {
        let mut ips: Vec<IpAddr> = self.servers.iter().filter_map(|s| s.parse().ok()).collect();
        for ip in servers.iter().filter_map(|s| s.trim().parse().ok()) {
            if !ips.contains(&ip) {
                ips.push(ip);
            }
        }
        let mut domains: Vec<(String, bool)> = self
            .domains
            .iter()
            .map(|d| match d.strip_prefix('~') {
                Some(rest) => (rest.to_string(), true),
                None => (d.clone(), false),
            })
            .collect();
        for z in zones.iter().map(|z| crate::route::bare(z)) {
            if !z.is_empty() && !self.covers(&z) {
                // resolved spells the root domain `.`.
                let z = if z == crate::route::ROOT {
                    ".".into()
                } else {
                    z
                };
                domains.push((z, true));
            }
        }
        (ips, domains)
    }
}

/// How many labels `domain` has when names under `zone` are looked up where
/// it is set. The root domain covers everything, and only as a routing one.
fn reach(zone: &str, domain: &str, routing: bool) -> Option<usize> {
    let bare = domain.trim_start_matches('~').trim_matches('.');
    if bare.is_empty() {
        return routing.then_some(0);
    }
    crate::route::under(zone, bare).then(|| bare.split('.').count())
}

/// Why programs do not ask systemd-resolved, when they do not: by its
/// `ResolvConfMode`, `/etc/resolv.conf` and `/etc/nsswitch.conf`.
pub fn resolver_unused(mode: &str, resolv_conf: &str, nsswitch: &str) -> Option<String> {
    if matches!(mode, "stub" | "static") {
        return None;
    }
    let words = |line: &str| -> Vec<String> {
        line.split('#')
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .map(String::from)
            .collect()
    };
    let by_nss = nsswitch
        .lines()
        .map(words)
        .any(|w| w.first().is_some_and(|k| k == "hosts:") && w.iter().any(|s| s == "resolve"));
    let by_stub = resolv_conf.lines().map(words).any(|w| {
        w.first().is_some_and(|k| k == "nameserver")
            && w.get(1)
                .is_some_and(|a| a == "127.0.0.53" || a == "127.0.0.54")
    });
    (!by_nss && !by_stub)
        .then(|| "/etc/resolv.conf names other resolvers than systemd-resolved".into())
}

pub fn ip_from_bytes(b: &[u8]) -> Option<IpAddr> {
    match b.len() {
        4 => Some(IpAddr::from([b[0], b[1], b[2], b[3]])),
        16 => {
            let mut a = [0u8; 16];
            a.copy_from_slice(b);
            Some(IpAddr::from(a))
        }
        _ => None,
    }
}

/// One check of a profile's tunnel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Report {
    /// Unix seconds.
    pub at: f64,
    pub probes: Vec<Probe>,
    /// The link's DNS, when the tunnel has a device resolved knows.
    pub dns: Option<Dns>,
    /// What the link is missing from the profile's `dns` and `zones`.
    pub dns_missing: Vec<String>,
    /// Tablet set the DNS itself this time (`apply_dns`).
    pub dns_applied: bool,
    /// Why setting the DNS failed.
    pub dns_error: Option<String>,
    /// Why the DNS could not be looked at, when the profile expects some.
    pub dns_unknown: Option<String>,
    /// The tunnel's interface, when it exists here.
    pub device: String,
    /// The interface openvpn3 says the tunnel has, when there is no such
    /// interface here with an address: nothing can go through it.
    pub no_device: Option<String>,
    /// This machine had no default route.
    pub offline: bool,
}

/// How a held tunnel is, by its last check.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    /// Not checked yet, or there is no probe to prove anything with.
    #[default]
    Unchecked,
    /// A probe answered through the tunnel and nothing is amiss.
    Good,
    /// This machine has no network, so the probes say nothing.
    Offline,
    /// No probe answered through the tunnel, but not twice yet.
    Failing,
    /// Some probes failed.
    Partial,
    /// What answered was not reached through the tunnel.
    Bypassed,
    /// The link's DNS is missing something the profile expects.
    Dns,
}

impl Health {
    /// Held, and something is wrong with it.
    pub fn degraded(self) -> bool {
        !matches!(self, Health::Unchecked | Health::Good)
    }

    /// Beside the lamp's glyph.
    pub fn word(self) -> &'static str {
        match self {
            Health::Unchecked | Health::Good => "",
            Health::Offline => "offline",
            Health::Failing | Health::Partial => "probes",
            Health::Bypassed => "route",
            Health::Dns => "dns",
        }
    }

    /// In words, for the drawer, the tooltip and the CLI.
    pub fn describe(self, r: &Report) -> Option<String> {
        let list = |f: &dyn Fn(&Probe) -> bool| {
            let v: Vec<&str> = r
                .probes
                .iter()
                .filter(|p| f(p))
                .map(|p| p.target.as_str())
                .collect();
            v.join(", ")
        };
        match self {
            Health::Unchecked | Health::Good => None,
            Health::Offline => Some("this machine has no network (no default route)".into()),
            Health::Failing if r.failed() < r.probes.len() => Some(format!(
                "nothing answered through {}; checking again",
                r.device
            )),
            Health::Failing => Some("no probe answered; checking again".into()),
            Health::Partial => Some(format!("{} did not answer", list(&|p| !p.ok))),
            Health::Bypassed => Some(match &r.no_device {
                Some(d) => format!("there is no interface {d} for anything to go through"),
                None => format!(
                    "{} answered, but not through {}",
                    list(&|p| p.bypasses(&r.device)),
                    r.device
                ),
            }),
            Health::Dns => Some(format!("DNS is missing {}", r.dns_missing.join(", "))),
        }
    }
}

impl Report {
    pub fn health(&self) -> Health {
        if self.probes.iter().any(|p| !p.ok) && self.offline {
            Health::Offline
        } else if !self.dns_missing.is_empty() && self.all_failed() && self.only_lookups() {
            // The names cannot be looked up, so nothing was asked of the
            // tunnel.
            Health::Dns
        } else if self.all_failed() {
            Health::Failing
        } else if self.no_device.is_some() || (!self.probes.is_empty() && !self.answered()) {
            Health::Bypassed
        } else if self.failed() > 0 {
            Health::Partial
        } else if !self.dns_missing.is_empty() {
            Health::Dns
        } else if self.probes.is_empty() || self.device.is_empty() {
            // Nothing to prove it with, or no telling what went through it.
            Health::Unchecked
        } else if self.dns_unknown.is_some() && !self.probes.iter().any(Probe::by_name) {
            // Nobody knows where names are looked up, and nothing that
            // answered needed one.
            Health::Unchecked
        } else {
            Health::Good
        }
    }

    /// A probe answered, and not around the tunnel.
    pub fn answered(&self) -> bool {
        self.probes.iter().any(|p| p.ok && !p.around(&self.device))
    }

    /// Nothing answered through the tunnel, and something that would have
    /// gone through it failed.
    pub fn all_failed(&self) -> bool {
        !self.answered() && self.through().next().is_some()
    }

    /// The probes that failed and would have gone through the tunnel.
    fn through(&self) -> impl Iterator<Item = &Probe> {
        self.probes
            .iter()
            .filter(|p| !p.ok && !p.around(&self.device))
    }

    /// Every one of those failed at its name.
    fn only_lookups(&self) -> bool {
        self.through().all(|p| p.lookup)
    }

    pub fn failed(&self) -> usize {
        self.probes.iter().filter(|p| !p.ok).count()
    }
}

/// openvpn3's byte counters over time, to see a server go silent.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Silence {
    /// The last `(BYTES_IN, BYTES_OUT)`.
    last: Option<(i64, i64)>,
    /// When the first byte went out that nothing has come back since.
    unanswered: Option<f64>,
}

impl Silence {
    /// Records a reading. Counters that go backwards (a new session, a
    /// reconnect) start over.
    pub fn sample(&mut self, t: f64, bytes_in: i64, bytes_out: i64) {
        match self.last {
            Some((i, o)) if bytes_in == i && bytes_out >= o => {
                if bytes_out > o && self.unanswered.is_none() {
                    self.unanswered = Some(t);
                }
            }
            _ => self.unanswered = None,
        }
        self.last = Some((bytes_in, bytes_out));
    }

    /// Seconds the server has said nothing since something was sent, or
    /// `None` while it is talking. An idle tunnel to a server that sends no
    /// keepalives is not dead, however long it has been idle.
    pub fn silent_for(&self, now: f64) -> Option<f64> {
        self.unanswered.map(|t| now - t)
    }

    pub fn reset(&mut self) {
        *self = Silence::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        assert_eq!(
            parse_target("git.corp.example.com:22"),
            Ok(("git.corp.example.com".into(), 22))
        );
        assert_eq!(
            parse_target("wiki.corp.example.com"),
            Ok(("wiki.corp.example.com".into(), 443))
        );
        assert_eq!(parse_target("10.0.0.5:8080"), Ok(("10.0.0.5".into(), 8080)));
        assert_eq!(parse_target("[fd00::1]:22"), Ok(("fd00::1".into(), 22)));
        assert_eq!(parse_target("[fd00::1]"), Ok(("fd00::1".into(), 443)));
        assert_eq!(parse_target("fd00::1"), Ok(("fd00::1".into(), 443)));
        assert!(parse_target("host:http").is_err());
        let e = parse_target("https://wiki.corp.example.com/x").unwrap_err();
        assert!(e.contains("host:port"), "{e}");
        assert!(parse_target(":22").is_err());
        assert!(parse_target("").is_err());
        // Accepted, these could never answer.
        for bad in [
            "git.corp.example.com:22:33",
            "[]:22",
            "[nope]:22",
            "a b:22",
            "b\u{fc}cher.example:443",
        ] {
            assert!(parse_target(bad).is_err(), "{bad}");
        }
        assert!(parse_target("[fe80::1%eth0]:22").is_ok());
    }

    #[test]
    fn probes_a_local_listener_and_a_closed_port() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let p = probe(&format!("127.0.0.1:{port}"), Duration::from_secs(2));
        assert!(p.ok, "{p:?}");
        drop(l);
        // Refused: the host answered, so the path works. Windows retries a
        // refused connect for about two seconds before giving up.
        let p = probe(&format!("127.0.0.1:{port}"), Duration::from_secs(5));
        assert!(p.ok, "{p:?}");
        let p = probe("name.invalid:443", Duration::from_secs(3));
        assert!(!p.ok);
        assert!(p.error.is_some());
    }

    #[test]
    fn reads_a_recorded_link() {
        let v: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/resolved-link.json")).unwrap();
        let props = match crate::openvpn::from_busctl(
            &serde_json::json!({"type": v["type"], "data": v["data"][0]}),
        ) {
            crate::openvpn::Value::Dict(d) => d,
            _ => panic!(),
        };
        let d = Dns::from_props(&props);
        assert_eq!(d.servers, vec!["10.8.0.2", "10.8.0.3"]);
        assert_eq!(d.domains, vec!["~corp.example.com", "~corp.example.io"]);
        assert_eq!(d.default_route, Some(false));
        assert!(
            d.missing(&["10.8.0.2".into()], &["corp.example.com".into()])
                .is_empty()
        );
        assert_eq!(
            d.missing(
                &["10.8.0.9".into()],
                &["other.example.com".into(), "~corp.example.io".into()]
            ),
            vec!["resolver 10.8.0.9", "zone other.example.com"]
        );
        assert!(Dns::default().missing(&[], &[]).is_empty());
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn what_a_link_covers() {
        let dns = |domains: &[&str]| Dns {
            servers: strings(&["10.8.0.2"]),
            domains: strings(domains),
            ..Default::default()
        };
        let zone = strings(&["*.corp.example.com"]);
        assert!(dns(&["~."]).missing(&[], &zone).is_empty(), "full tunnel");
        assert!(dns(&["~example.com"]).missing(&[], &zone).is_empty());
        assert!(dns(&["corp.example.com"]).missing(&[], &zone).is_empty());
        assert_eq!(
            dns(&["~eng.corp.example.com"]).missing(&[], &zone),
            vec!["zone corp.example.com"]
        );
        // A zone with nobody to ask is not looked up at all.
        let mut none = dns(&["~corp.example.com"]);
        none.servers.clear();
        assert_eq!(none.missing(&[], &zone), vec!["any resolver"]);
        // Everything through the tunnel is a zone like any other.
        let all = strings(&["~."]);
        assert!(dns(&["~."]).missing(&[], &all).is_empty());
        assert_eq!(
            dns(&["~corp.example.com"]).missing(&[], &all),
            vec!["zone ~."]
        );
        assert_eq!(
            dns(&[]).with(&[], &all).1,
            vec![(".".to_string(), true)],
            "as resolved spells it"
        );
    }

    #[test]
    fn who_asks_systemd_resolved() {
        let other = "nameserver 198.51.100.7\n";
        let files = "hosts: files dns\n";
        assert_eq!(resolver_unused("stub", other, files), None);
        assert_eq!(
            resolver_unused("foreign", "nameserver 127.0.0.53 # by hand\n", files),
            None
        );
        assert_eq!(
            resolver_unused("uplink", other, "hosts: mymachines resolve files dns\n"),
            None
        );
        for mode in ["foreign", "uplink", "missing"] {
            assert!(resolver_unused(mode, other, files).is_some(), "{mode}");
            assert!(
                resolver_unused(mode, "# nameserver 127.0.0.53\n", "#hosts: resolve\n").is_some()
            );
        }
    }

    #[test]
    fn a_longer_domain_on_another_link_takes_the_names() {
        let mut d = Dns {
            servers: strings(&["10.8.0.2"]),
            domains: strings(&["~example.com"]),
            others: vec![("wlan0".into(), "corp.example.com".into())],
            ..Default::default()
        };
        let zone = strings(&["corp.example.com"]);
        assert_eq!(
            d.missing(&[], &zone),
            vec!["zone corp.example.com (wlan0 has it)"]
        );
        // As long as that one, both are asked.
        let (_, domains) = d.with(&[], &zone);
        assert!(domains.contains(&("corp.example.com".to_string(), true)));
        d.domains.push("~corp.example.com".into());
        assert!(d.missing(&[], &zone).is_empty());
        d.domains = strings(&["~example.com"]);
        d.others = vec![("wlan0".into(), ".".into())];
        assert!(d.missing(&[], &zone).is_empty());
        let isb = crate::openvpn::typed(
            "a(isb)",
            &serde_json::json!([
                [2, "lan.example.net", false],
                [5, "corp.example.com", true],
                [0, "global.example.org", false]
            ]),
        );
        assert_eq!(
            Dns::other_domains(&isb, 5),
            vec![(2, "lan.example.net".to_string())]
        );
    }

    #[test]
    fn only_apply_dns_changes_a_link() {
        let mut p = crate::config::Profile {
            zones: strings(&["corp.example.com"]),
            ..Default::default()
        };
        let have = Dns {
            servers: strings(&["10.8.0.2"]),
            ..Default::default()
        };
        assert!(!have.missing(&p.dns, &p.zones).is_empty());
        assert_eq!(have.plan(&p), None);
        p.apply_dns = true;
        let (_, domains) = have.plan(&p).unwrap();
        assert_eq!(domains, vec![("corp.example.com".to_string(), true)]);
        p.zones.clear();
        assert_eq!(have.plan(&p), None, "nothing missing");
    }

    #[test]
    fn missing_dns_is_added_to_what_is_there() {
        let have = Dns {
            servers: strings(&["10.8.0.2", "10.8.0.3"]),
            domains: strings(&["~example.com", "eng.example.net"]),
            default_route: Some(true),
            others: vec![],
        };
        let (servers, domains) = have.with(
            &strings(&["10.8.0.3", "10.8.0.9"]),
            &strings(&["corp.example.com", "lab.example.org"]),
        );
        let ips: Vec<String> = servers.iter().map(|s| s.to_string()).collect();
        assert_eq!(ips, vec!["10.8.0.2", "10.8.0.3", "10.8.0.9"]);
        assert_eq!(
            domains,
            vec![
                ("example.com".to_string(), true),
                ("eng.example.net".to_string(), false),
                ("lab.example.org".to_string(), true),
            ]
        );
    }

    #[test]
    fn silence() {
        let mut s = Silence::default();
        s.sample(0.0, 100, 100);
        assert_eq!(s.silent_for(10.0), None);
        // Bytes go out, nothing comes back.
        s.sample(30.0, 100, 160);
        s.sample(90.0, 100, 220);
        assert_eq!(s.silent_for(95.0), Some(65.0));
        // The server answers.
        s.sample(100.0, 140, 230);
        assert_eq!(s.silent_for(105.0), None);
        // An idle tunnel: nothing either way, then one packet out. The
        // clock starts with the packet, not with the idling.
        s.sample(400.0, 140, 230);
        assert_eq!(s.silent_for(500.0), None);
        s.sample(500.0, 140, 240);
        assert_eq!(s.silent_for(502.0), Some(2.0));
        // A reconnect resets the counters.
        s.sample(510.0, 10, 10);
        assert_eq!(s.silent_for(600.0), None);
    }

    fn probe_of(ok: bool, via: Option<&str>) -> Probe {
        Probe {
            target: "wiki.corp.example.com".into(),
            ok,
            via: via.map(String::from),
            ..Default::default()
        }
    }

    #[test]
    fn health() {
        let of = |probes: Vec<Probe>| Report {
            probes,
            device: "tun0".into(),
            ..Default::default()
        };
        assert_eq!(of(vec![]).health(), Health::Unchecked);
        let good = probe_of(true, Some("tun0"));
        assert_eq!(of(vec![good.clone()]).health(), Health::Good);
        // An interface nobody can name is not held against it.
        assert_eq!(of(vec![probe_of(true, None)]).health(), Health::Good);
        assert_eq!(
            of(vec![probe_of(false, Some("tun0"))]).health(),
            Health::Failing
        );
        assert_eq!(
            of(vec![good.clone(), probe_of(false, None)]).health(),
            Health::Partial
        );
        let around = probe_of(true, Some("wlan0"));
        let r = of(vec![around.clone()]);
        assert_eq!(r.health(), Health::Bypassed);
        assert!(
            r.health()
                .describe(&r)
                .unwrap()
                .contains("not through tun0")
        );
        assert_eq!(
            of(vec![around.clone(), good.clone()]).health(),
            Health::Good
        );
        // What answers around the tunnel says nothing for it.
        let r = of(vec![around.clone(), probe_of(false, Some("tun0"))]);
        assert_eq!(r.health(), Health::Failing);
        assert!(r.health().describe(&r).unwrap().contains("through tun0"));
        // Nor does what fails around it say anything against it.
        assert_eq!(
            of(vec![around.clone(), probe_of(false, Some("wlan0"))]).health(),
            Health::Bypassed
        );
        // An interface that is not there carries nothing.
        let mut r = of(vec![around]);
        r.device = String::new();
        r.no_device = Some("tun0".into());
        assert_eq!(r.health(), Health::Bypassed);
        assert!(
            r.health()
                .describe(&r)
                .unwrap()
                .contains("no interface tun0")
        );
        // And with no interface named, nobody can tell.
        let mut r = of(vec![good.clone()]);
        r.device = String::new();
        assert_eq!(r.health(), Health::Unchecked);
        // Names nobody can look up are the DNS's fault, when it is missing
        // something.
        let mut name = probe_of(false, None);
        name.lookup = true;
        let mut r = of(vec![name]);
        assert_eq!(r.health(), Health::Failing);
        r.dns_missing = vec!["zone corp.example.com".into()];
        assert_eq!(r.health(), Health::Dns);
        assert!(!r.answered());
        // DNS nobody could look at: an answer by name vouches for it, one
        // by address does not.
        let mut r = of(vec![good.clone()]);
        r.dns_unknown = Some("systemd-resolved is not running".into());
        assert_eq!(r.health(), Health::Good);
        r.probes[0].target = "10.8.0.5:443".into();
        assert_eq!(r.health(), Health::Unchecked);
        let mut r = of(vec![good]);
        r.dns_missing = vec!["zone corp.example.com".into()];
        assert_eq!(r.health(), Health::Dns);
        let mut r = of(vec![probe_of(false, None)]);
        r.offline = true;
        assert_eq!(r.health(), Health::Offline);
    }

    #[test]
    fn finds_the_way_out() {
        let head = "Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\n";
        let lan = "wlan0 0000A8C0 00000000 0001 0 0 600 00FFFFFF 0 0 0\n";
        let default = "wlan0 00000000 0101A8C0 0003 0 0 600 00000000 0 0 0\n";
        let half = "tun0 00000000 0100080A 0003 0 0 0 00000080 0 0 0\n";
        assert!(!has_default(&format!("{head}{lan}"), "", &[]));
        assert!(has_default(&format!("{head}{lan}{default}"), "", &[]));
        assert!(has_default(&format!("{head}{half}"), "", &[]));
        // The tunnel's own halves are no way out.
        assert!(!has_default(&format!("{head}{half}"), "", &["tun0"]));
        assert!(has_default(
            &format!("{head}{half}{default}"),
            "",
            &["tun0"]
        ));
        let zero = "00000000000000000000000000000000";
        let six = |dev: &str| format!("{zero} 00 {zero} 00 {zero} 00000400 1 0 00000003 {dev}\n");
        assert!(!has_default(head, &six("lo"), &[]));
        assert!(has_default(head, &six("wlan0"), &[]));
        assert!(!has_default(head, &six("tun0"), &["tun0"]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn loopback_goes_out_of_lo() {
        let a: SocketAddr = ([127, 0, 0, 1], 9).into();
        assert_eq!(interface_to(&a).as_deref(), Some("lo"));
    }
}
