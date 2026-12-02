//! The daemon's local socket. A Unix socket only the user can open on Linux
//! and macOS; on Windows a localhost TCP port guarded by a random token,
//! both written to a file in the user's own runtime directory.

use anyhow::{Context, Result, anyhow};
use std::io::BufReader;
#[cfg(windows)]
use std::io::Write;
use std::time::Duration;

#[cfg(unix)]
pub type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
pub type Stream = std::net::TcpStream;

/// Where clients find the daemon: the socket, or on Windows the file that
/// holds its port and token.
pub fn endpoint() -> std::path::PathBuf {
    if cfg!(windows) {
        crate::paths::runtime_dir().join("tablet.port")
    } else {
        crate::paths::socket_path()
    }
}

/// Connects to the daemon, giving up on reads and writes after `timeout`.
pub fn connect_with(timeout: Option<Duration>) -> Result<Stream> {
    let path = endpoint();
    let s = open(&path).with_context(|| format!("cannot reach {}", path.display()))?;
    s.set_read_timeout(timeout)?;
    s.set_write_timeout(timeout)?;
    Ok(s)
}

#[cfg(unix)]
fn open(path: &std::path::Path) -> Result<Stream> {
    // An impostor's socket would be believed about the VPN.
    if let Some(dir) = path.parent() {
        crate::paths::check_own(dir)?;
    }
    Ok(Stream::connect(path)?)
}

#[cfg(windows)]
fn open(path: &std::path::Path) -> Result<Stream> {
    // A port file nobody stands behind: any program may have taken the port
    // since, and would get the token.
    if !locked() {
        return Err(anyhow!("no daemon is running"));
    }
    let text = std::fs::read_to_string(path)?;
    let (port, token) = parse_port_file(&text).ok_or_else(|| anyhow!("bad port file"))?;
    let mut s = Stream::connect(("127.0.0.1", port))?;
    s.write_all(format!("AUTH {token}\n").as_bytes())?;
    Ok(s)
}

/// `<port> <token>` from the port file.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_port_file(text: &str) -> Option<(u16, String)> {
    let mut it = text.split_whitespace();
    let port = it.next()?.parse().ok()?;
    let token = it.next()?.to_string();
    Some((port, token))
}

/// Connects to the Tablet daemon.
pub fn connect() -> Result<Stream> {
    connect_with(None).map_err(|_| {
        anyhow!(
            "cannot reach the Tablet daemon at {} (start it with `tablet daemon`)",
            endpoint().display()
        )
    })
}

pub fn daemon_alive() -> bool {
    connect().is_ok()
}

/// Another daemon holds the lock. Not a failure: `tablet daemon` exits with
/// [`ALREADY_RUNNING`] so a systemd unit does not keep restarting it.
#[derive(Debug)]
pub struct AlreadyRunning(pub std::path::PathBuf);

impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a Tablet daemon is already running ({})",
            self.0.display()
        )
    }
}

impl std::error::Error for AlreadyRunning {}

/// The exit status of a daemon that found another one running (EX_TEMPFAIL);
/// `packaging/systemd/tablet.service` names it in `RestartPreventExitStatus`.
pub const ALREADY_RUNNING: i32 = 75;

/// What a new connection must show before the daemon reads its requests:
/// nothing on Unix (the socket's file mode already decided), the token on
/// Windows.
#[derive(Clone, Default)]
pub struct Guard {
    #[cfg(windows)]
    token: String,
}

impl Guard {
    /// Reads and checks a new connection's credentials.
    pub fn admits(&self, reader: &mut BufReader<Stream>) -> bool {
        #[cfg(unix)]
        {
            let _ = reader;
            true
        }
        #[cfg(windows)]
        {
            // Anyone may connect: no more than a line, and not for long.
            let stream = reader.get_ref();
            if stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .is_err()
            {
                return false;
            }
            let line = read_line(reader);
            let _ = reader.get_ref().set_read_timeout(None);
            matches!(line, Ok(Some(l)) if l.strip_prefix("AUTH ").is_some_and(|t| t == self.token))
        }
    }
}

/// A daemon holds the lock, whether or not anybody can reach it.
pub fn locked() -> bool {
    std::fs::File::open(crate::paths::lock_path())
        .is_ok_and(|f| matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock)))
}

/// Tells one socket from another at the same path. `None` when there is
/// none.
pub fn socket_id() -> Option<(u64, u64)> {
    let m = std::fs::symlink_metadata(endpoint()).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        Some((0, 0))
    }
}

/// The daemon is leaving: on Windows its port may be anybody's next.
pub fn leave() {
    if cfg!(windows) {
        let _ = std::fs::remove_file(endpoint());
    }
}

/// The process that says it holds the lock.
pub fn holder() -> Option<u32> {
    std::fs::read_to_string(crate::paths::lock_path())
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub struct Listener {
    #[cfg(unix)]
    inner: std::os::unix::net::UnixListener,
    #[cfg(windows)]
    inner: std::net::TcpListener,
    guard: Guard,
    /// Held for the daemon's lifetime; the system drops the lock if it dies.
    _lock: std::fs::File,
}

impl Listener {
    pub fn bind() -> Result<Listener> {
        crate::paths::own_runtime_dir()?;
        let path = endpoint();
        let mut lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(crate::paths::lock_path())?;
        // Two daemons started at once (the bar and the art module) must not
        // both bind: the second would unlink the first one's socket.
        if lock.try_lock().is_err() {
            return Err(AlreadyRunning(path).into());
        }
        // Who holds it, for `tablet restart --force`.
        {
            use std::io::Write;
            let _ = lock.set_len(0);
            let _ = write!(lock, "{}", std::process::id());
        }
        let _ = std::fs::remove_file(&path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let inner = std::os::unix::net::UnixListener::bind(&path)
                .with_context(|| format!("binding {}", path.display()))?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(Listener {
                inner,
                guard: Guard::default(),
                _lock: lock,
            })
        }
        #[cfg(windows)]
        {
            let inner = std::net::TcpListener::bind(("127.0.0.1", 0))?;
            let port = inner.local_addr()?.port();
            let token = random_token();
            std::fs::write(&path, format!("{port} {token}\n"))
                .with_context(|| format!("writing {}", path.display()))?;
            Ok(Listener {
                inner,
                guard: Guard { token },
                _lock: lock,
            })
        }
    }

    pub fn accept(&self) -> std::io::Result<Stream> {
        self.inner.accept().map(|(s, _)| s)
    }

    /// What each connection is checked against.
    pub fn guard(&self) -> Guard {
        self.guard.clone()
    }
}

/// 32 random bytes as hex, from the system's randomly keyed hasher.
#[cfg(windows)]
fn random_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..4u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i ^ std::process::id() as u64);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// The other end is gone. Never blocks, and leaves anything it sent to be
/// read.
pub fn hung_up(s: &Stream) -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut byte = 0u8;
        // SAFETY: one byte into a live local, without taking it.
        let n = unsafe {
            libc::recv(
                s.as_raw_fd(),
                (&raw mut byte).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        n == 0
            || (n < 0
                && !matches!(
                    std::io::Error::last_os_error().kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ))
    }
    #[cfg(windows)]
    {
        // A read timeout, not a non-blocking socket: a clone of it may be
        // writing, and shares that.
        let mut byte = [0u8];
        let before = s.read_timeout().unwrap_or_default();
        if s.set_read_timeout(Some(Duration::from_millis(1))).is_err() {
            return true;
        }
        let n = s.peek(&mut byte);
        let _ = s.set_read_timeout(before);
        match n {
            Ok(n) => n == 0,
            Err(e) => !matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
        }
    }
}

/// The most one line of a request may hold.
pub const LINE_MAX: u64 = 256 * 1024;

/// The next line a client sent, or `None` at its end. A line longer than
/// [`LINE_MAX`] is an error, so a client cannot make the daemon hold more.
pub fn read_line(r: &mut impl std::io::BufRead) -> std::io::Result<Option<String>> {
    use std::io::{BufRead, Read};
    let mut buf = vec![];
    let n = r.by_ref().take(LINE_MAX + 1).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if n as u64 > LINE_MAX {
        return Err(std::io::Error::other("line too long"));
    }
    Ok(Some(String::from_utf8_lossy(&buf).trim_end().to_string()))
}

/// A connected pair of streams, for tests.
pub fn pair() -> std::io::Result<(Stream, Stream)> {
    #[cfg(unix)]
    {
        Stream::pair()
    }
    #[cfg(windows)]
    {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let a = Stream::connect(l.local_addr()?)?;
        let (b, _) = l.accept()?;
        Ok((a, b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_that_hung_up_is_noticed() {
        use std::io::Write;
        let (a, mut b) = pair().unwrap();
        assert!(!hung_up(&a));
        b.write_all(b"unread").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!hung_up(&a));
        let (a, b) = pair().unwrap();
        drop(b);
        std::thread::sleep(Duration::from_millis(50));
        assert!(hung_up(&a));
    }

    #[test]
    fn lines_have_a_limit() {
        let mut r = BufReader::new(&b"{}\nnot utf-8 \xff\n\nlast"[..]);
        assert_eq!(read_line(&mut r).unwrap().as_deref(), Some("{}"));
        assert!(read_line(&mut r).unwrap().unwrap().starts_with("not utf-8"));
        assert_eq!(read_line(&mut r).unwrap().as_deref(), Some(""));
        assert_eq!(read_line(&mut r).unwrap().as_deref(), Some("last"));
        assert_eq!(read_line(&mut r).unwrap(), None);
        let long = vec![b'x'; LINE_MAX as usize + 2];
        assert!(read_line(&mut BufReader::new(&long[..])).is_err());
    }

    #[test]
    fn port_files() {
        assert_eq!(
            parse_port_file("51234 abc123\n"),
            Some((51234, "abc123".into()))
        );
        assert_eq!(parse_port_file("51234\n"), None);
        assert_eq!(parse_port_file("port token"), None);
    }

    #[test]
    fn a_guard_checks_the_first_line() {
        use std::io::Write;
        let (mut a, b) = pair().unwrap();
        let guard = Guard {
            #[cfg(windows)]
            token: "right".into(),
        };
        #[cfg(windows)]
        a.write_all(b"AUTH right\n").unwrap();
        a.write_all(b"{}\n").unwrap();
        let mut r = BufReader::new(b);
        assert!(guard.admits(&mut r));
        #[cfg(windows)]
        {
            let (mut a, b) = pair().unwrap();
            a.write_all(b"AUTH wrong\n").unwrap();
            assert!(!guard.admits(&mut BufReader::new(b)));
        }
    }
}
