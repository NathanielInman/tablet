//! Turns the bar's stylesheet into the drawer's color tokens, so the drawer
//! looks like it grew out of the bar. Only tokens the bar actually defines
//! are overridden; the rest keep the built-in theme.

use tablet_core::config::Config;
use tablet_core::waybar::BarTheme;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rgba(pub f64, pub f64, pub f64, pub f64);

impl Rgba {
    pub fn css(self) -> String {
        format!(
            "rgba({}, {}, {}, {:.3})",
            (self.0 * 255.0).round() as u8,
            (self.1 * 255.0).round() as u8,
            (self.2 * 255.0).round() as u8,
            self.3
        )
    }

    pub fn mix(self, o: Rgba, t: f64) -> Rgba {
        Rgba(
            self.0 + (o.0 - self.0) * t,
            self.1 + (o.1 - self.1) * t,
            self.2 + (o.2 - self.2) * t,
            self.3 + (o.3 - self.3) * t,
        )
    }

    pub fn with_alpha(self, a: f64) -> Rgba {
        Rgba(self.0, self.1, self.2, a)
    }

    /// Relative luminance, as WCAG defines it.
    fn luminance(self) -> f64 {
        let f = |c: f64| {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * f(self.0) + 0.7152 * f(self.1) + 0.0722 * f(self.2)
    }

    /// How well two opaque colors tell apart, from 1 to 21.
    pub fn contrast(self, o: Rgba) -> f64 {
        let (a, b) = (self.luminance(), o.luminance());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// Whichever of black and white reads better on this.
    fn ink(self) -> Rgba {
        if self.contrast(INK) >= self.contrast(WHITE) {
            INK
        } else {
            WHITE
        }
    }

    /// This color, moved toward `fg`'s end of the scale (black or white)
    /// until it can be read on `bg`.
    fn readable(self, bg: Rgba, fg: Rgba) -> Rgba {
        let toward = if fg.luminance() < bg.luminance() {
            Rgba(0.0, 0.0, 0.0, 1.0)
        } else {
            WHITE
        };
        (0..=20)
            .map(|i| self.mix(toward, i as f64 / 20.0))
            .find(|c| c.contrast(bg) >= READS)
            .unwrap_or(toward)
    }
}

const WHITE: Rgba = Rgba(1.0, 1.0, 1.0, 1.0);
const INK: Rgba = Rgba(0.07, 0.08, 0.09, 1.0);
/// What text needs against what it is on: WCAG AA's 4.5, and a little for
/// the tint of a card.
const READS: f64 = 4.8;

/// Reads `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb(...)` and `rgba(...)`.
pub fn parse_color(s: &str) -> Option<Rgba> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix('#') {
        if !hex.is_ascii() {
            return None;
        }
        let h = |i: usize, n: usize| {
            u8::from_str_radix(&hex[i..i + n], 16)
                .ok()
                .map(|v| if n == 1 { v * 17 } else { v } as f64 / 255.0)
        };
        return match hex.len() {
            3 => Some(Rgba(h(0, 1)?, h(1, 1)?, h(2, 1)?, 1.0)),
            6 => Some(Rgba(h(0, 2)?, h(2, 2)?, h(4, 2)?, 1.0)),
            8 => Some(Rgba(h(0, 2)?, h(2, 2)?, h(4, 2)?, h(6, 2)?)),
            _ => None,
        };
    }
    let inner = s
        .strip_prefix("rgba(")
        .or_else(|| s.strip_prefix("rgb("))?
        .strip_suffix(')')?;
    let parts: Vec<f64> = inner
        .split(',')
        .filter_map(|p| p.trim().parse().ok())
        .collect();
    match parts.as_slice() {
        [r, g, b] => Some(Rgba(r / 255.0, g / 255.0, b / 255.0, 1.0)),
        [r, g, b, a] => Some(Rgba(r / 255.0, g / 255.0, b / 255.0, *a)),
        _ => None,
    }
}

fn opaque(c: &Option<String>) -> Option<Rgba> {
    // Only the hue counts: a floating bar is often transparent
    // (rgba(.., 0)), and mixing that alpha into the tiles would make the
    // drawer see-through.
    c.as_deref()
        .and_then(parse_color)
        .map(|c| c.with_alpha(1.0))
}

/// The panel and its text, taken from the bar as a pair that can be read: a
/// bar that is transparent, or colors its modules and not itself, names one
/// color that says nothing about the other.
fn ground(t: &BarTheme) -> Option<(Rgba, Rgba)> {
    match (opaque(&t.background), opaque(&t.foreground)) {
        (Some(bg), Some(fg)) if bg.contrast(fg) >= READS => Some((bg, fg)),
        (Some(bg), None) => Some((bg, bg.ink().mix(bg, 0.12))),
        // The text is meant for what is behind a see-through bar.
        (Some(_), Some(fg)) if fg.luminance() < 0.2 => Some((Rgba(0.955, 0.96, 0.97, 1.0), fg)),
        _ => None,
    }
}

/// The CSS that layers the bar's look over the built-in theme.
pub fn css(bar: Option<&BarTheme>, cfg: &Config) -> String {
    let mut out = String::new();
    let mut define = |token: &str, c: Rgba| {
        out.push_str(&format!("@define-color {token} {};\n", c.css()));
    };
    let mut font = cfg.theme.font.clone();
    let bar = bar.filter(|_| cfg.theme.from == "waybar");
    // What text sits on, for the colors below.
    let mut tile = Rgba(0.145, 0.153, 0.169, 1.0);
    let mut text = WHITE;
    let mut recolor = false;
    if let Some((bg, fg)) = bar.and_then(ground) {
        tile = bg.mix(fg, 0.05);
        text = fg;
        recolor = true;
        define("tb_panel", bg.with_alpha(0.97));
        define("tb_fg", fg);
        define("tb_dim", fg.mix(bg, 0.35).readable(tile, text));
        define("tb_tile", tile);
        define("tb_tile_border", bg.mix(fg, 0.12));
        define("tb_idle", bg.mix(fg, 0.4));
        let t = bar.expect("there is a bar");
        define(
            "tb_border",
            t.border
                .as_deref()
                .and_then(parse_color)
                .unwrap_or(bg.mix(fg, 0.25)),
        );
        define(
            "tb_tile_hover",
            opaque(&t.hover)
                .into_iter()
                .chain([bg.mix(fg, 0.12)])
                .find(|h| h.contrast(fg) >= READS)
                .unwrap_or(bg.mix(
                    if fg.luminance() < bg.luminance() {
                        WHITE
                    } else {
                        INK
                    },
                    0.12,
                )),
        );
    }
    // The accent and the state colors: the bar's when it names them, and
    // readable on these tiles either way.
    let named = |names: &[&str]| {
        names
            .iter()
            .find_map(|n| bar?.colors.get(*n).and_then(|c| parse_color(c)))
    };
    let accent = cfg
        .theme
        .accent
        .as_deref()
        .and_then(parse_color)
        .or_else(|| named(&["accent", "frost", "blue", "mauve", "peach"]));
    for (token, over, own) in [
        ("accent", accent, "#88c0d0"),
        ("ok", named(&["green"]), "#a3be8c"),
        ("warn", named(&["yellow"]), "#ebcb8b"),
        ("stale", named(&["orange"]), "#d08770"),
        ("bad", named(&["red"]), "#bf616a"),
    ] {
        if over.is_none() && !recolor {
            continue;
        }
        let Some(c) = over.or_else(|| parse_color(own)) else {
            continue;
        };
        let c = c.with_alpha(1.0).readable(tile, text);
        define(&format!("tb_{token}"), c);
        define(&format!("tb_on_{token}"), c.ink());
    }
    if font.is_none() {
        font = bar.and_then(|t| t.font.clone());
    }
    if let Some(f) = font {
        let f = f.replace(['"', '\\', '\n'], "");
        out.push_str(&format!(
            "window.tablet {{ font-family: \"{f}\", monospace; }}\n"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors() {
        assert_eq!(parse_color("#fff"), Some(Rgba(1.0, 1.0, 1.0, 1.0)));
        assert_eq!(
            parse_color("#282A2E").unwrap().css(),
            "rgba(40, 42, 46, 1.000)"
        );
        assert_eq!(parse_color("rgba(10, 20, 30, 0.5)").unwrap().3, 0.5);
        assert!(parse_color("teal").is_none());
        // Three bytes of hex that are not three characters of it.
        assert!(parse_color("#\u{e9}1").is_none());
        assert!(parse_color("#\u{e9}\u{e9}\u{e9}").is_none());
    }

    /// Every `@define-color` of a stylesheet.
    fn tokens(css: &str) -> std::collections::BTreeMap<String, Rgba> {
        css.lines()
            .filter_map(|l| {
                let (name, c) = l.strip_prefix("@define-color ")?.split_once(' ')?;
                Some((name.to_string(), parse_color(c.trim_end_matches(';'))?))
            })
            .collect()
    }

    fn over(top: Rgba, bottom: Rgba) -> Rgba {
        bottom.mix(top.with_alpha(bottom.3), top.3)
    }

    /// What can be read on the panel and its tiles, with `css` over the
    /// built-in theme.
    fn reads(css: &str) {
        let mut t = tokens(include_str!("style.css"));
        t.extend(tokens(css));
        let panel = t["tb_panel"].with_alpha(1.0);
        let tile = over(t["tb_tile"], panel);
        for on in [panel, tile] {
            for name in ["fg", "dim", "accent", "ok", "warn", "stale", "bad"] {
                let c = t[&format!("tb_{name}")].contrast(on);
                assert!(c >= 4.5, "tb_{name}: {c:.2}\n{css}");
            }
        }
        for name in ["accent", "ok", "warn", "stale", "bad"] {
            let c = t[&format!("tb_on_{name}")].contrast(t[&format!("tb_{name}")]);
            assert!(c >= 4.5, "tb_on_{name}: {c:.2}\n{css}");
        }
        // A red card is tinted.
        let red = over(t["tb_bad"].with_alpha(0.05), panel);
        assert!(t["tb_bad"].contrast(red) >= 4.5);
        assert!(t["tb_fg"].contrast(over(t["tb_tile_hover"], panel)) >= 4.5);
    }

    #[test]
    fn everything_can_be_read() {
        reads("");
        for bar in [
            // Nord, Latte, Mocha, black on white, monochrome.
            "window#waybar { background: #2e3440; color: #d8dee9; }",
            "@define-color blue #1e66f5;\n@define-color red #d20f39;\n@define-color yellow #df8e1d;\nwindow#waybar { background: #eff1f5; color: #4c4f69; }",
            "@define-color mauve #cba6f7;\nwindow#waybar { background: #1e1e2e; color: #cdd6f4; }",
            "window#waybar { background: #ffffff; color: #000000; }",
            "window#waybar { background: #000000; color: #ffffff; }",
            // Low contrast, half of a pair, and see-through ones.
            "window#waybar { background: #777777; color: #888888; }",
            "window#waybar { background: #f5f5f5; }",
            "window#waybar { background: #202020; }",
            "window#waybar { color: #2e3440; }",
            "window#waybar { background: rgba(0, 0, 0, 0); color: #2e3440; }",
            "window#waybar { background: rgba(0, 0, 0, 0); color: #eceff4; }",
            "window#waybar { background: #808080; color: #000000; }",
        ] {
            let t = tablet_core::waybar::parse_style(bar);
            reads(&css(Some(&t), &Config::default()));
        }
        let mut cfg = Config::default();
        cfg.theme.accent = Some("#202030".into());
        reads(&css(None, &cfg));
    }

    #[test]
    fn follows_the_bar() {
        let t = tablet_core::waybar::parse_style(
            "* { font-family: \"PragmataPro Liga\", monospace; }\nwindow#waybar { background: #282A2E; color: #C5C8C6; }",
        );
        let c = css(Some(&t), &Config::default());
        assert!(c.contains("@define-color tb_panel rgba(40, 42, 46, 0.970);"));
        assert!(c.contains("font-family: \"PragmataPro Liga\""));
        assert!(c.contains("window.tablet"));
        let mut cfg = Config::default();
        cfg.theme.from = "none".into();
        assert!(css(Some(&t), &cfg).is_empty());
    }

    #[test]
    fn platform_bar() {
        let t = tablet_core::waybar::parse_style(include_str!(
            "../../tablet-core/fixtures/waybar-platform.css"
        ));
        let c = css(Some(&t), &Config::default());
        assert!(c.contains("@define-color tb_panel rgba(40, 42, 46, 0.970);"));
        assert!(c.contains("@define-color tb_accent rgba(136, 192, 208, 1.000);"));
        assert!(c.contains("@define-color tb_warn rgba(235, 203, 139, 1.000);"));
    }

    #[test]
    fn transparent_bar_keeps_an_opaque_drawer() {
        let t = tablet_core::waybar::parse_style(
            "window#waybar { background: rgba(40, 42, 46, 0); color: #C5C8C6; }",
        );
        let c = css(Some(&t), &Config::default());
        assert!(c.contains("@define-color tb_panel rgba(40, 42, 46, 0.970);"));
        assert!(
            !c.contains(", 0.000)"),
            "no tile may inherit the bar's zero alpha: {c}"
        );
    }
}
