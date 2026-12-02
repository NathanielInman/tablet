//! Where Tablet keeps things. Every location can be moved with an
//! environment variable, which tests and development builds use to stay away
//! from an installed copy.

use std::path::PathBuf;

pub fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Expands a leading `~`.
pub fn expand(s: &str) -> PathBuf {
    let s = s.trim();
    if s == "~" {
        home()
    } else if let Some(rest) = s.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(s)
    }
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn xdg_config() -> PathBuf {
    env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config"))
}

pub fn config_dir() -> PathBuf {
    if let Some(d) = env_dir("TABLET_CONFIG_DIR") {
        return d;
    }
    if cfg!(windows) {
        return env_dir("APPDATA")
            .unwrap_or_else(|| home().join("AppData/Roaming"))
            .join("tablet");
    }
    // The XDG layout on macOS too: it is where developers keep dot-files.
    xdg_config().join("tablet")
}

/// `%LOCALAPPDATA%`, where Windows keeps per-machine user data.
fn local_app_data() -> PathBuf {
    env_dir("LOCALAPPDATA").unwrap_or_else(|| home().join("AppData/Local"))
}

/// Logs and the history of sessions.
pub fn state_dir() -> PathBuf {
    if let Some(d) = env_dir("TABLET_STATE_DIR") {
        return d;
    }
    if cfg!(windows) {
        return local_app_data().join("tablet").join("state");
    }
    env_dir("XDG_STATE_HOME")
        .unwrap_or_else(|| home().join(".local/state"))
        .join("tablet")
}

/// Per-user directory for the socket, shared by the daemon, bar module and
/// drawer.
pub fn runtime_dir() -> PathBuf {
    if let Some(d) = env_dir("TABLET_RUNTIME_DIR") {
        return d;
    }
    #[cfg(unix)]
    {
        if let Some(d) = env_dir("XDG_RUNTIME_DIR") {
            return d.join("tablet");
        }
        let base = env_dir("TMPDIR").unwrap_or_else(|| PathBuf::from("/tmp"));
        base.join(format!("tablet-{}", unsafe { libc::getuid() }))
    }
    #[cfg(not(unix))]
    {
        local_app_data().join("tablet").join("run")
    }
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("tablet.sock")
}

/// Held (flock) by the running daemon, so two daemons started at once (two
/// bars, one per monitor, or a bar and a click) cannot both bind the socket.
pub fn lock_path() -> PathBuf {
    runtime_dir().join("daemon.lock")
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.toml")
}

/// The user's stylesheet for the drawer, loaded over the theme.
pub fn style_file() -> PathBuf {
    config_dir().join("style.css")
}

/// What happened to each profile (connected, dropped, failed), one JSON
/// object a line, kept to the last few hundred.
pub fn history_file() -> PathBuf {
    state_dir().join("history.jsonl")
}

/// The profiles that are red, for the next daemon.
pub fn red_file() -> PathBuf {
    state_dir().join("red.json")
}

pub fn board_log() -> PathBuf {
    state_dir().join("board.log")
}

pub fn daemon_log() -> PathBuf {
    state_dir().join("daemon.log")
}

/// A log past this size is rolled over to `<name>.1` when it is opened.
pub const LOG_MAX: u64 = 1024 * 1024;

/// Opens a log for appending, first moving it to `<name>.1` (replacing the
/// previous one) when it is over [`LOG_MAX`], so logs never grow without
/// bound. Logs are opened each time the daemon or the drawer starts.
pub fn open_log(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    if let Some(dir) = path.parent() {
        private_dir(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_MAX) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        std::fs::rename(path, old)?;
    }
    append(path)
}

/// Opens a file for appending that only the user may read.
pub fn append(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(0o600);
        let f = opts.open(path)?;
        // One an older version made for everyone.
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(f)
    }
    #[cfg(not(unix))]
    opts.open(path)
}

/// Makes a directory that only the user may enter.
pub fn private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

/// The directory for the socket, made if need be. An error when it is not
/// this user's own: without `XDG_RUNTIME_DIR` it is in a directory everyone
/// can write to, where somebody else may have made it first.
pub fn own_runtime_dir() -> std::io::Result<PathBuf> {
    let dir = runtime_dir();
    private_dir(&dir)?;
    check_own(&dir)?;
    Ok(dir)
}

/// Whether `dir` is a directory of this user's that nobody else may enter.
/// Takes the rights of others away when it is ours and they have some.
pub fn check_own(dir: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // Not following a link: its target may be anything.
        let m = std::fs::symlink_metadata(dir)?;
        // SAFETY: no arguments and no failure.
        if !m.is_dir() || m.uid() != unsafe { libc::getuid() } {
            return Err(std::io::Error::other(format!(
                "{} is not a directory of yours; set XDG_RUNTIME_DIR",
                dir.display()
            )));
        }
        if m.mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Waybar's config directory.
pub fn waybar_dir() -> PathBuf {
    xdg_config().join("waybar")
}

/// Shows a path under the home directory as `~/...`.
pub fn tilde(p: &std::path::Path) -> String {
    let home = home();
    match p.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

/// Linux names a running program's replaced binary `<path> (deleted)`.
const DELETED: &str = " (deleted)";

/// A program path as `/proc/self/exe` reports it, without the ` (deleted)`
/// Linux adds once the file was replaced, and whether it was.
pub fn split_deleted(p: &std::path::Path) -> (PathBuf, bool) {
    let s = p.to_string_lossy();
    match s.strip_suffix(DELETED) {
        Some(rest) => (PathBuf::from(rest), true),
        None => (p.to_path_buf(), false),
    }
}

/// This program's installed path, still right after an upgrade replaced
/// the file (`current_exe` then ends in ` (deleted)`).
pub fn exe() -> Option<PathBuf> {
    std::env::current_exe().ok().map(|p| split_deleted(&p).0)
}

/// The binary this process runs was replaced on disk: an upgrade installed
/// a new one, and this process is the old code.
pub fn exe_replaced() -> bool {
    std::fs::read_link("/proc/self/exe").is_ok_and(|p| split_deleted(&p).1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn replaced_binaries() {
        assert_eq!(
            split_deleted(Path::new("/home/n/.local/bin/tablet (deleted)")),
            (PathBuf::from("/home/n/.local/bin/tablet"), true)
        );
        assert_eq!(
            split_deleted(Path::new("/usr/bin/tablet")),
            (PathBuf::from("/usr/bin/tablet"), false)
        );
        assert!(!exe_replaced());
    }

    #[cfg(unix)]
    #[test]
    fn only_a_directory_of_ours_will_do() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let root = std::env::temp_dir().join(format!("tablet-own-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("run");
        private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        check_own(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700, "others are shut out");
        // A link to it, a file, nothing, and somebody else's.
        let link = root.join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(check_own(&link).is_err());
        assert!(check_own(&root.join("none")).is_err());
        let file = root.join("file");
        append(&file).unwrap();
        assert_eq!(mode(&file), 0o600);
        assert!(check_own(&file).is_err());
        // SAFETY: no arguments and no failure.
        if unsafe { libc::getuid() } != 0 {
            assert!(check_own(Path::new("/usr")).is_err());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn logs_roll_over_past_the_limit() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("tablet-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = dir.join("daemon.log");
        open_log(&log).unwrap().write_all(b"small\n").unwrap();
        open_log(&log).unwrap().write_all(b"kept\n").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "small\nkept\n");
        std::fs::write(&log, vec![b'x'; LOG_MAX as usize + 1]).unwrap();
        open_log(&log).unwrap().write_all(b"fresh\n").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "fresh\n");
        let rolled = dir.join("daemon.log.1");
        assert_eq!(std::fs::metadata(&rolled).unwrap().len(), LOG_MAX + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
