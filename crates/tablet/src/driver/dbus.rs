//! The system bus: openvpn3's session manager and systemd-resolved. zbus is
//! async; every function here drives its call to the end on the calling
//! thread (`zbus::block_on`) with a 5 second method timeout, so a service
//! that hangs holds up only the thread that asked it. Signal streams are
//! plain iterators ([`Signals`]) for the daemon's watcher threads.
//!
//! The bus is the system bus, or whatever `DBUS_SYSTEM_BUS_ADDRESS` names
//! (the end-to-end test runs a fake openvpn3 on a private bus).

use anyhow::{Result, anyhow};
use futures_core::Stream;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::time::Duration;
use tablet_core::checks::Dns;
use tablet_core::openvpn::{BUS, IFACE, MANAGER_PATH, Props, Scan, Session, Value};
use zbus::{Connection, DynamicType, MatchRule, Message, MessageStream, OwnedVariant, Variant};

const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
pub const RESOLVED: &str = "org.freedesktop.resolve1";
const RESOLVED_PATH: &str = "/org/freedesktop/resolve1";
const RESOLVED_MANAGER: &str = "org.freedesktop.resolve1.Manager";
const RESOLVED_LINK: &str = "org.freedesktop.resolve1.Link";

/// A system-bus connection whose method calls give up after 5 seconds.
pub fn connect() -> Result<Connection> {
    Ok(zbus::block_on(
        zbus::connection::Builder::system()
            .method_timeout(Duration::from_secs(5))
            .build(),
    )?)
}

fn call<B>(
    conn: &Connection,
    bus: &str,
    path: &str,
    iface: &str,
    method: &str,
    body: &B,
) -> zbus::Result<Message>
where
    B: serde::ser::Serialize + DynamicType,
{
    zbus::block_on(conn.call_method(Some(bus), path, Some(iface), method, body))
}

/// The signals a match rule selects, as a blocking iterator. Ends when the
/// connection does.
pub struct Signals(MessageStream);

impl Iterator for Signals {
    type Item = zbus::Result<Message>;

    fn next(&mut self) -> Option<Self::Item> {
        let stream = &mut self.0;
        zbus::block_on(std::future::poll_fn(|cx| {
            Pin::new(&mut *stream).poll_next(cx)
        }))
    }
}

pub fn signals(conn: &Connection, rule: MatchRule<'static>, queued: usize) -> Result<Signals> {
    Ok(Signals(zbus::block_on(MessageStream::for_match_rule(
        rule,
        conn,
        NonZeroUsize::new(queued),
    ))?))
}

/// A D-Bus value as the parsers' [`Value`].
pub fn value(v: &Variant) -> Value {
    match v {
        Variant::Bool(b) => Value::Bool(*b),
        Variant::U8(x) => Value::UInt(*x as u64),
        Variant::U16(x) => Value::UInt(*x as u64),
        Variant::U32(x) => Value::UInt(*x as u64),
        Variant::U64(x) => Value::UInt(*x),
        Variant::I16(x) => Value::Int(*x as i64),
        Variant::I32(x) => Value::Int(*x as i64),
        Variant::I64(x) => Value::Int(*x),
        Variant::Str(s) => Value::Str(s.to_string()),
        Variant::ObjectPath(p) => Value::Str(p.to_string()),
        Variant::Variant(inner) => value(inner),
        Variant::Array(a) => {
            let items = a.inner();
            if !items.is_empty() && items.iter().all(|x| matches!(x, Variant::U8(_))) {
                Value::Bytes(
                    items
                        .iter()
                        .filter_map(|x| match x {
                            Variant::U8(b) => Some(*b),
                            _ => None,
                        })
                        .collect(),
                )
            } else {
                Value::List(items.iter().map(value).collect())
            }
        }
        Variant::Structure(s) => Value::List(s.fields().iter().map(value).collect()),
        Variant::Dict(d) => Value::Dict(
            d.iter()
                .filter_map(|(k, v)| match k {
                    Variant::Str(k) => Some((k.to_string(), value(v))),
                    _ => None,
                })
                .collect(),
        ),
        _ => Value::Other,
    }
}

pub fn props(map: &HashMap<String, OwnedVariant>) -> Props {
    map.iter().map(|(k, v)| (k.clone(), value(v))).collect()
}

fn dbus_call<B>(conn: &Connection, method: &str, body: &B) -> Result<Message>
where
    B: serde::ser::Serialize + DynamicType,
{
    Ok(call(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        method,
        body,
    )?)
}

/// The bus still answers.
pub fn bus_alive(conn: &Connection) -> bool {
    dbus_call(conn, "GetId", &()).is_ok()
}

/// Someone owns the name.
pub fn has_owner(conn: &Connection, name: &str) -> bool {
    owner(conn, name).is_ok_and(|o| o.is_some())
}

/// The connection that owns a name, or `None` when nobody does. An error is
/// the bus not answering, which says nothing either way.
///
/// openvpn3 is always called through its owner's unique name: a call to the
/// well-known name of a service nobody runs makes the bus start it, and
/// Tablet only starts openvpn3 when you connect.
pub fn owner(conn: &Connection, name: &str) -> Result<Option<String>> {
    match dbus_call(conn, "GetNameOwner", &(name,)) {
        Ok(m) => Ok(Some(m.body().deserialize::<String>()?)),
        Err(e) if no_owner(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// zbus gives the bus's own errors as a type of its own or as a method error,
/// depending on the version; both spell the name.
fn no_owner(e: &anyhow::Error) -> bool {
    e.to_string()
        .contains("org.freedesktop.DBus.Error.NameHasNoOwner")
}

fn manager(conn: &Connection) -> Result<String> {
    owner(conn, BUS)?.ok_or_else(|| anyhow!("openvpn3's session manager is not running"))
}

fn get_session(conn: &Connection, manager: &str, path: &str) -> Result<Session> {
    let reply = call(conn, manager, path, PROPERTIES, "GetAll", &(IFACE,))?;
    let map: HashMap<String, OwnedVariant> = reply.body().deserialize()?;
    Ok(Session::from_props(path, &props(&map)))
}

/// One session, read whole.
pub fn session(conn: &Connection, path: &str) -> Result<Session> {
    get_session(conn, &manager(conn)?, path)
}

/// Every session the session manager lists for this user, read whole.
/// `None` when the session manager is not running. A session that is listed
/// but cannot be read is still listed: one slow backend is not a session
/// that ended.
pub fn sessions(conn: &Connection) -> Result<Option<Scan>> {
    let Some(manager) = owner(conn, BUS)? else {
        return Ok(None);
    };
    let reply = call(
        conn,
        &manager,
        MANAGER_PATH,
        IFACE,
        "FetchAvailableSessions",
        &(),
    )?;
    let paths: Vec<zbus::OwnedObjectPath> = reply.body().deserialize()?;
    let listed: Vec<String> = paths.into_iter().map(|p| p.to_string()).collect();
    // At once, so a hung backend costs one timeout and not one each.
    let sessions = std::thread::scope(|t| {
        let reads: Vec<_> = listed
            .iter()
            .map(|path| {
                let manager = &manager;
                (path, t.spawn(move || get_session(conn, manager, path)))
            })
            .collect();
        reads
            .into_iter()
            .filter_map(|(path, h)| match h.join() {
                Ok(Ok(s)) => Some(s),
                Ok(Err(e)) => {
                    log!("tablet: reading {path}: {e:#}");
                    None
                }
                Err(_) => None,
            })
            .collect()
    });
    Ok(Some(Scan { listed, sessions }))
}

/// Calls a session method with no arguments: `Disconnect`, `Restart`.
pub fn session_call(conn: &Connection, path: &str, method: &str) -> Result<()> {
    let manager = manager(conn)?;
    call(conn, &manager, path, IFACE, method, &())
        .map_err(|e| anyhow!("openvpn3 refused {method}: {}", short(&e)))?;
    Ok(())
}

fn short(e: &zbus::Error) -> String {
    match e {
        zbus::Error::MethodError(name, Some(msg), _) => format!("{msg} ({name})"),
        zbus::Error::MethodError(name, None, _) => name.to_string(),
        other => other.to_string(),
    }
}

/// The resolved link object for an interface index.
fn link_path(conn: &Connection, ifindex: i32) -> Result<String> {
    let reply = call(
        conn,
        RESOLVED,
        RESOLVED_PATH,
        RESOLVED_MANAGER,
        "GetLink",
        &(ifindex,),
    )?;
    let p: zbus::OwnedObjectPath = reply.body().deserialize()?;
    Ok(p.to_string())
}

/// The interface's index, from sysfs.
pub fn ifindex(device: &str) -> Option<i32> {
    if device.is_empty() || device.contains('/') {
        return None;
    }
    std::fs::read_to_string(format!("/sys/class/net/{device}/ifindex"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// What systemd-resolved has on a device's link, or why that cannot be told.
pub fn link_dns(conn: &Connection, device: &str) -> Result<Dns> {
    let idx = ifindex(device).ok_or_else(|| anyhow!("there is no interface {device}"))?;
    if owner(conn, RESOLVED)?.is_none() {
        return Err(anyhow!("systemd-resolved is not running"));
    }
    let path = link_path(conn, idx)?;
    let reply = call(
        conn,
        RESOLVED,
        &path,
        PROPERTIES,
        "GetAll",
        &(RESOLVED_LINK,),
    )?;
    let map: HashMap<String, OwnedVariant> = reply.body().deserialize()?;
    let mut dns = Dns::from_props(&props(&map));
    // Not worth losing the rest over.
    if let Ok(domains) = resolved_property(conn, "Domains") {
        let name = |index: i32| ifname(index).unwrap_or_else(|| format!("link {index}"));
        dns.others = Dns::other_domains(&domains, idx)
            .into_iter()
            .map(|(index, domain)| (name(index), domain))
            .collect();
    }
    Ok(dns)
}

/// A property of systemd-resolved's manager.
fn resolved_property(conn: &Connection, name: &str) -> Result<Value> {
    let reply = call(
        conn,
        RESOLVED,
        RESOLVED_PATH,
        PROPERTIES,
        "Get",
        &(RESOLVED_MANAGER, name),
    )?;
    Ok(value(&*reply.body().deserialize::<OwnedVariant>()?))
}

/// The interface with that index, from sysfs.
fn ifname(index: i32) -> Option<String> {
    std::fs::read_dir("/sys/class/net")
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| ifindex(n) == Some(index))
}

/// Why programs here do not ask systemd-resolved, when they do not.
pub fn resolver_unused(conn: &Connection) -> Option<String> {
    let mode = resolved_property(conn, "ResolvConfMode").ok()?;
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    tablet_core::checks::resolver_unused(
        mode.as_str()?,
        &read("/etc/resolv.conf"),
        &read("/etc/nsswitch.conf"),
    )
}

/// Sets resolvers and domains (with whether each is routing-only) on a
/// device's link, as `resolvectl dns` and `resolvectl domain` do. Both
/// replace what is there, so hand in all of it. systemd-resolved asks
/// polkit; the rule in `packaging/polkit` allows it.
pub fn set_link_dns(
    conn: &Connection,
    device: &str,
    servers: &[std::net::IpAddr],
    domains: &[(String, bool)],
) -> Result<()> {
    let idx = ifindex(device).ok_or_else(|| anyhow!("there is no interface {device}"))?;
    let addrs: Vec<(i32, Vec<u8>)> = servers
        .iter()
        .map(|ip| match ip {
            std::net::IpAddr::V4(v4) => (libc::AF_INET, v4.octets().to_vec()),
            std::net::IpAddr::V6(v6) => (libc::AF_INET6, v6.octets().to_vec()),
        })
        .collect();
    let denied = |e: zbus::Error| {
        let s = short(&e);
        if s.contains("AccessDenied")
            || s.contains("InteractiveAuthorizationRequired")
            || s.contains("NotAuthorized")
        {
            anyhow!(
                "systemd-resolved did not allow it; install packaging/polkit/50-tablet.rules ({s})"
            )
        } else {
            anyhow!("systemd-resolved refused: {s}")
        }
    };
    if !addrs.is_empty() {
        call(
            conn,
            RESOLVED,
            RESOLVED_PATH,
            RESOLVED_MANAGER,
            "SetLinkDNS",
            &(idx, addrs),
        )
        .map_err(denied)?;
    }
    if !domains.is_empty() {
        call(
            conn,
            RESOLVED,
            RESOLVED_PATH,
            RESOLVED_MANAGER,
            "SetLinkDomains",
            &(idx, domains),
        )
        .map_err(denied)?;
    }
    Ok(())
}
