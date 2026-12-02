//! Text for the bar, the drawer and the CLI.

/// Escapes text for Pango markup (waybar renders module text and tooltips
/// as markup).
pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Text from outside (a server, a program that asks, openvpn3's output) on
/// one line and with nothing a terminal would act on: control characters and
/// the marks that turn text around become spaces.
pub fn clean(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            c if c.is_control() => ' ',
            // Line and paragraph separators break a line as `\n` does.
            '\u{2028}' | '\u{2029}' => ' ',
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => ' ',
            c => c,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// What stands in for a URL wherever one might be read by someone else.
pub const HIDDEN: &str = "<sign-in page>";

/// Replaces every URL, whatever its scheme, with [`HIDDEN`]: sign-in pages
/// carry one-time tokens. Takes whole words, and words without a scheme that
/// are a host with a path, or have a query or a fragment, since those have
/// the token.
pub fn redact(s: &str) -> String {
    s.split(' ')
        .map(|w| {
            let after = |c: char| {
                w.split_once(c)
                    .is_some_and(|(before, q)| before.contains('.') && q.contains('='))
            };
            if w.contains("://") || after('?') || after('#') || host_with_path(w) {
                HIDDEN
            } else {
                w
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `login.example.com/auth/x` or `198.51.100.7/auth`, and not a path, a
/// version (`OpenSSL/3.0`) or a network (`10.8.0.0/24`).
fn host_with_path(w: &str) -> bool {
    let w = w.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
    let Some((host, path)) = w.split_once('/') else {
        return false;
    };
    let host = host.split(':').next().unwrap_or(host);
    let last = host.rsplit('.').next().unwrap_or_default();
    let named = host.contains('.')
        && !host.starts_with('.')
        && last.len() >= 2
        && last.chars().all(|c| c.is_ascii_alphabetic());
    let numbered =
        host.parse::<std::net::Ipv4Addr>().is_ok() && path.chars().any(|c| c.is_ascii_alphabetic());
    (named && !path.is_empty()) || numbered
}

/// What stands in for the server's name or address.
pub const SERVER: &str = "<server>";

/// Replaces every word that has one of `names` or an IP address in it with
/// [`SERVER`].
pub fn hide_servers(s: &str, names: &[&str]) -> String {
    let names: Vec<String> = names
        .iter()
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|n| !n.is_empty())
        .collect();
    s.split(' ')
        .map(|w| {
            let lower = w.to_ascii_lowercase();
            let bare = lower
                .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                .split(':')
                .next()
                .unwrap_or_default();
            // A server called `vpn` is no reason to hide `openvpn3`.
            let named = |n: &String| {
                if n.contains(['.', ':']) {
                    lower.contains(n.as_str())
                } else {
                    bare == n
                }
            };
            if names.iter().any(named) || has_address(w) {
                SERVER
            } else {
                w
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn has_address(w: &str) -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr};
    w.split(|c: char| !(c.is_ascii_hexdigit() || matches!(c, '.' | ':')))
        .map(|t| t.trim_matches(|c| matches!(c, '.' | ':')).to_string())
        .any(|t| {
            let host = t.split(':').next().unwrap_or(&t);
            host.parse::<Ipv4Addr>().is_ok() || (t.contains(':') && t.parse::<Ipv6Addr>().is_ok())
        })
        // `::1` loses its colons above.
        || w.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | '.'))
            .parse::<Ipv6Addr>()
            .is_ok()
}

/// At most `max` characters of `s`, with an ellipsis for the rest.
pub fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_string(),
        Some((at, _)) => format!("{}\u{2026}", s[..at].trim_end()),
    }
}

/// Redacts a program's output a line at a time, following a URL that a line
/// break split.
#[derive(Debug, Default)]
pub struct Redactor {
    /// The last line ended in a URL.
    open: bool,
}

impl Redactor {
    pub fn line(&mut self, line: &str) -> String {
        let line = clean(line);
        let out = redact(&line);
        let rest = self.open && !line.is_empty() && !line.contains(' ') && line.len() > 8;
        self.open = rest || out.ends_with(HIDDEN);
        if rest { HIDDEN.into() } else { out }
    }
}

/// A history entry's kind, as the drawer and the CLI say it.
pub fn happened(what: &str) -> &str {
    match what {
        "signin" => "sign in",
        w => w,
    }
}

/// A length of time, short: `41s`, `3m`, `2h 14m`, `3d 4h`.
pub fn span(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86_399 => {
            let m = (s % 3600) / 60;
            if m == 0 {
                format!("{}h", s / 3600)
            } else {
                format!("{}h {m}m", s / 3600)
            }
        }
        _ => {
            let h = (s % 86_400) / 3600;
            if h == 0 {
                format!("{}d", s / 86_400)
            } else {
                format!("{}d {h}h", s / 86_400)
            }
        }
    }
}

/// How long ago, for "checked 40s ago": `just now` under five seconds.
pub fn ago(secs: f64) -> String {
    if secs < 5.0 {
        "just now".into()
    } else {
        format!("{} ago", span(secs))
    }
}

/// Bytes, short: `812 B`, `14.2 kB`, `3.1 MB`, `1.2 GB` (powers of 1000).
pub fn bytes(n: f64) -> String {
    let n = n.max(0.0);
    if n < 1000.0 {
        return format!("{n:.0} B");
    }
    let units = ["kB", "MB", "GB", "TB"];
    let mut v = n / 1000.0;
    let mut i = 0;
    while v >= 1000.0 && i + 1 < units.len() {
        v /= 1000.0;
        i += 1;
    }
    if v < 10.0 {
        format!("{v:.1} {}", units[i])
    } else {
        format!("{v:.0} {}", units[i])
    }
}

/// A rate in bytes a second: `14.2 kB/s`.
pub fn rate(n: f64) -> String {
    format!("{}/s", bytes(n))
}

/// Local wall-clock `HH:MM` for Unix seconds, from the C library so the
/// user's zone and its DST rules apply.
pub fn hhmm(t: f64) -> String {
    let (h, m, _) = local(t);
    format!("{h:02}:{m:02}")
}

/// `HH:MM` today, `yesterday HH:MM`, or `Nov 10 HH:MM`.
pub fn when(t: f64, now: f64) -> String {
    let (_, _, day) = local(t);
    let (_, _, today) = local(now);
    if day == today {
        hhmm(t)
    } else if day + 1 == today {
        format!("yesterday {}", hhmm(t))
    } else {
        format!("{} {}", date(t), hhmm(t))
    }
}

/// Short, for a column: `14:32` today, `Thu 18:20` this week, `Nov 11`
/// before that.
pub fn short_when(t: f64, now: f64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let (_, _, day) = local(t);
    let (_, _, today) = local(now);
    if day == today {
        hhmm(t)
    } else if today - day < 7 && t <= now {
        format!("{} {}", DAYS[tm(t).tm_wday.clamp(0, 6) as usize], hhmm(t))
    } else {
        date(t)
    }
}

/// `Nov 10`.
pub fn date(t: f64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let tm = tm(t);
    format!(
        "{} {}",
        MONTHS[(tm.tm_mon.clamp(0, 11)) as usize],
        tm.tm_mday
    )
}

fn tm(t: f64) -> libc::tm {
    let secs = t as libc::time_t;
    let mut out: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to live locals.
    #[cfg(unix)]
    unsafe {
        libc::localtime_r(&secs, &mut out);
    }
    #[cfg(windows)]
    unsafe {
        libc::localtime_s(&mut out, &secs);
    }
    out
}

/// Hour, minute and a day number that grows by one each local day.
fn local(t: f64) -> (i32, i32, i64) {
    let tm = tm(t);
    let day = (tm.tm_year as i64) * 400 + tm.tm_yday as i64;
    (tm.tm_hour, tm.tm_min, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans() {
        assert_eq!(span(41.0), "41s");
        assert_eq!(span(180.0), "3m");
        assert_eq!(span(3600.0), "1h");
        assert_eq!(span(2.0 * 3600.0 + 14.0 * 60.0 + 9.0), "2h 14m");
        assert_eq!(span(26.0 * 3600.0), "1d 2h");
        assert_eq!(span(48.0 * 3600.0), "2d");
        assert_eq!(span(-3.0), "0s");
        assert_eq!(ago(2.0), "just now");
        assert_eq!(ago(40.0), "40s ago");
    }

    #[test]
    fn sizes() {
        assert_eq!(bytes(812.0), "812 B");
        assert_eq!(bytes(14_200.0), "14 kB");
        assert_eq!(bytes(4_200.0), "4.2 kB");
        assert_eq!(bytes(1_522_947.0), "1.5 MB");
        assert_eq!(bytes(312_000_000.0), "312 MB");
        assert_eq!(rate(84_000.0), "84 kB/s");
    }

    #[test]
    fn nothing_a_terminal_would_act_on() {
        assert_eq!(clean("a\x1b]0;PWNED\x07b"), "a ]0;PWNED b");
        assert_eq!(clean("held\nwork: held 3h"), "held work: held 3h");
        assert_eq!(clean("a\u{202e}b"), "a b");
        assert_eq!(clean("a\u{2028}lab: held 3h"), "a lab: held 3h");
        assert_eq!(clean("a\u{2029}b\u{061c}c"), "a b c");
        assert_eq!(clean("pr\u{e9}cis"), "pr\u{e9}cis");
    }

    #[test]
    fn urls_never_show() {
        for s in [
            "Open https://login.example.com/a?code=SECRET or HTTPS://login.example.com/b?code=SECRET",
            "'https://login.example.com/c?x=\"1\"&code=SECRET'",
            "openvpn://import/SECRET",
            "login.example.com/auth?state=SECRET",
            "go to (Http://login.example.com/SECRET)",
            "go to login.example.com/auth/SECRET",
            "login.example.com:8443/SECRET",
            "login.example.com/a#id_token=SECRET",
            "198.51.100.7/auth/SECRET",
        ] {
            let r = redact(s);
            assert!(!r.contains("SECRET"), "{r}");
            assert!(r.contains(HIDDEN), "{r}");
        }
        for plain in [
            "Session path: /net/openvpn/v3/sessions/abc (is it up?)",
            "OpenSSL/3.0 and 10.8.0.0/24 in ~/vpn/work.ovpn or ./work.ovpn",
        ] {
            assert_eq!(redact(plain), plain);
        }
        // Wrapped in the middle of the token.
        let mut r = Redactor::default();
        let all: String = [
            "Open https://login.example.com/auth?state=SEC",
            "RETSECRETSECRETSECRET",
            "MORESECRET12345",
            "Session started.",
        ]
        .iter()
        .map(|l| r.line(l) + "\n")
        .collect();
        assert!(
            !all.contains("SECRET") && all.contains("Session started."),
            "{all}"
        );
    }

    #[test]
    fn servers_never_show() {
        let s = hide_servers(
            "Cannot resolve VPN.example.com:1194 (198.51.100.7), [2001:db8::7]:1194 or addr=198.51.100.8:443 at 12:30",
            &["vpn.example.com", ""],
        );
        assert_eq!(
            s,
            "Cannot resolve <server> <server> <server> or <server> at 12:30"
        );
        assert_eq!(hide_servers("via ::1", &[]), "via <server>");
        assert_eq!(
            hide_servers("openvpn3 cannot reach vpn:1194", &["vpn"]),
            "openvpn3 cannot reach <server>"
        );
        assert_eq!(hide_servers("nothing here 1.2", &[]), "nothing here 1.2");
        assert_eq!(clip("h\u{e9}llo", 2), "h\u{e9}\u{2026}");
        assert_eq!(clip("abc", 3), "abc");
    }

    #[test]
    fn escapes_markup() {
        assert_eq!(escape("a & <b>"), "a &amp; &lt;b&gt;");
    }
}
