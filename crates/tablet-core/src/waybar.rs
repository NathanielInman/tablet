//! Reads waybar's own config for where the bar is (`config.jsonc`), so the
//! drawer opens next to it under a compositor that cannot say.
//!
//! A small, forgiving parser: what it cannot read is left out.

use std::path::PathBuf;

/// What the drawer borrows from the bar's config.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BarLayout {
    pub position: Option<String>,
    pub height: Option<u32>,
    pub layer: Option<String>,
    /// Where the module that runs `tablet bar` sits along the bar: 0 in
    /// `modules-left`, 0.5 in `modules-center`, 1 in `modules-right`.
    pub along: Option<f64>,
}

impl BarLayout {
    /// What `bar_anchor` needs to open the drawer from this bar under a
    /// compositor that cannot say where the cursor is (sway, niri).
    pub fn hint(&self) -> bar_anchor::BarHint {
        let edge = match self.position.as_deref() {
            Some("bottom") => bar_anchor::Edge::Bottom,
            Some("left") => bar_anchor::Edge::Left,
            Some("right") => bar_anchor::Edge::Right,
            // Waybar's default.
            _ => bar_anchor::Edge::Top,
        };
        bar_anchor::BarHint {
            edge: Some(edge),
            size: self.height.map(f64::from),
            along: self.along,
        }
    }
}

/// `config.jsonc`, then `config`, as waybar looks for them.
pub fn config_path() -> Option<PathBuf> {
    let dir = crate::paths::waybar_dir();
    ["config.jsonc", "config"]
        .iter()
        .map(|n| dir.join(n))
        .find(|p| p.exists())
}

/// The bar's config and the files it includes, without their comments.
pub fn config_text(path: &std::path::Path) -> String {
    let mut out = String::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut todo = vec![path.to_path_buf()];
    while let Some(p) = todo.pop() {
        if seen.len() > 32 || !seen.insert(p.clone()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        let text = strip_jsonc(&text);
        let dir = p.parent().unwrap_or(std::path::Path::new("/"));
        todo.extend(includes(&text).iter().map(|i| {
            let i = crate::paths::expand(i);
            if i.is_absolute() { i } else { dir.join(i) }
        }));
        out.push_str(&text);
        out.push('\n');
    }
    out
}

/// What a config's bars `include`: a file or a list of them.
fn includes(text: &str) -> Vec<String> {
    use serde_json::Value;
    let bars = match serde_json::from_str(text) {
        Ok(Value::Array(a)) => a,
        Ok(v) => vec![v],
        Err(_) => return vec![],
    };
    bars.iter()
        .filter_map(|b| b.get("include"))
        .flat_map(|i| match i {
            Value::Array(a) => a.clone(),
            one => vec![one.clone()],
        })
        .filter_map(|i| i.as_str().map(String::from))
        .collect()
}

pub fn load_layout() -> Option<BarLayout> {
    std::fs::read_to_string(config_path()?)
        .ok()
        .map(|t| parse_config(&t))
}

/// Removes `//` and `/* */` comments and trailing commas, leaving strings
/// alone, so serde_json can read waybar's JSONC.
pub fn strip_jsonc(s: &str) -> String {
    // Comments first: one may stand between a comma and what it trails.
    strip(&strip(s, true), false)
}

fn strip(s: &str, comments: bool) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let mut in_str = false;
    while i < c.len() {
        let ch = c[i];
        let next = c.get(i + 1).copied();
        if in_str {
            out.push(ch);
            if ch == '\\' {
                if let Some(n) = next {
                    out.push(n);
                    i += 1;
                }
            } else if ch == '"' {
                in_str = false;
            }
            i += 1;
        } else if ch == '"' {
            in_str = true;
            out.push(ch);
            i += 1;
        } else if comments && ch == '/' && next == Some('/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if comments && ch == '/' && next == Some('*') {
            i += 2;
            while i < c.len() && !(c[i] == '*' && c.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if !comments
            && ch == ','
            && c[i + 1..]
                .iter()
                .find(|x| !x.is_whitespace())
                .is_some_and(|x| *x == '}' || *x == ']')
        {
            i += 1;
        } else {
            out.push(ch);
            i += 1;
        }
    }
    out
}

pub fn parse_config(text: &str) -> BarLayout {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&strip_jsonc(text)) else {
        return BarLayout::default();
    };
    // A config may hold one bar or a list of bars: the one with our module
    // wins, else the first.
    let bars = match v {
        serde_json::Value::Array(a) => a,
        other => vec![other],
    };
    let found = bars
        .iter()
        .find_map(|b| module_along(b).map(|along| (b, along)));
    let (bar, along) = match found {
        Some((b, along)) => (b.clone(), Some(along)),
        None => (bars.first().cloned().unwrap_or_default(), None),
    };
    BarLayout {
        position: bar
            .get("position")
            .and_then(|p| p.as_str())
            .map(String::from),
        height: bar.get("height").and_then(|h| h.as_u64()).map(|h| h as u32),
        layer: bar.get("layer").and_then(|l| l.as_str()).map(String::from),
        along,
    }
}

/// Where in `bar` the module that runs `tablet bar` sits, by the list that
/// names it (directly or inside a `group/`).
fn module_along(bar: &serde_json::Value) -> Option<f64> {
    [
        ("modules-left", 0.0),
        ("modules-center", 0.5),
        ("modules-right", 1.0),
    ]
    .into_iter()
    .find(|(list, _)| names_our_module(bar, bar.get(*list), 0))
    .map(|(_, along)| along)
}

fn names_our_module(bar: &serde_json::Value, list: Option<&serde_json::Value>, depth: u8) -> bool {
    let names = list.and_then(|l| l.as_array()).into_iter().flatten();
    names.filter_map(|n| n.as_str()).any(|name| {
        let Some(module) = bar.get(name) else {
            return false;
        };
        runs_our_bar(module)
            || (depth < 4
                && name.starts_with("group/")
                && names_our_module(bar, module.get("modules"), depth + 1))
    })
}

/// The module's `exec` is `tablet bar`, by any path.
fn runs_our_bar(module: &serde_json::Value) -> bool {
    let exec = module
        .get("exec")
        .and_then(|e| e.as_str())
        .unwrap_or_default();
    let mut words = exec.split_whitespace();
    let program = words.next().unwrap_or_default();
    let program = program.rsplit('/').next().unwrap_or_default();
    program == "tablet" && words.next() == Some("bar")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonc_config() {
        let cfg = r#"{
  // the bar
  "layer": "top",
  "position": "bottom", /* where */
  "height": 24,
  "format": "{icon} // not a comment °C 󰓅",
  "modules-right": ["cpu", "memory", // and no more
  ],
}"#;
        let l = parse_config(cfg);
        assert_eq!(l.position.as_deref(), Some("bottom"));
        assert_eq!(l.height, Some(24));
        assert_eq!(l.layer.as_deref(), Some("top"));
        assert!(strip_jsonc(cfg).contains("// not a comment °C 󰓅"));
    }

    #[test]
    fn a_config_is_read_with_what_it_includes() {
        let dir = std::env::temp_dir().join(format!("tablet-waybar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let main = dir.join("config.jsonc");
        std::fs::write(
            &main,
            "{ // \"exec\": \"tablet bar --old\"\n\"include\": [\"mods.json\", \"nowhere.json\"],\n\"modules-right\": [\"custom/tablet\"] }",
        )
        .unwrap();
        // It includes the first one again.
        std::fs::write(
            dir.join("mods.json"),
            "{\"include\": \"config.jsonc\", \"custom/tablet\": {\"exec\": \"tablet bar\"}}",
        )
        .unwrap();
        let text = config_text(&main);
        assert!(text.contains("\"tablet bar\""), "{text}");
        assert!(!text.contains("--old"), "a comment runs nothing");
        assert_eq!(text.matches("\"custom/tablet\"").count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_of_bars() {
        let l = parse_config(r#"[{"position":"left"},{"position":"top"}]"#);
        assert_eq!(l.position.as_deref(), Some("left"));
        assert_eq!(l.along, None);
    }

    #[test]
    fn finds_our_module_and_its_bar() {
        let cfg = r#"[
  {"position": "left", "modules-left": ["clock"], "clock": {}},
  {
    "position": "bottom",
    "height": 26,
    "modules-left": ["custom/other"],
    "modules-right": ["cpu", "group/media"],
    "group/media": {"modules": ["image#art", "custom/ours"]},
    "custom/other": {"exec": "other bar"},
    "custom/ours": {"exec": "~/.local/bin/tablet bar", "return-type": "json"}
  }
]"#;
        let l = parse_config(cfg);
        assert_eq!(l.position.as_deref(), Some("bottom"));
        assert_eq!(l.along, Some(1.0));
        let h = l.hint();
        assert_eq!(h.edge, Some(bar_anchor::Edge::Bottom));
        assert_eq!(h.size, Some(26.0));
        assert_eq!(h.along, Some(1.0));
        let center = parse_config(
            r#"{"modules-center": ["custom/x"], "custom/x": {"exec": "tablet bar --verbose"}}"#,
        );
        assert_eq!(center.along, Some(0.5));
        assert_eq!(center.hint().edge, Some(bar_anchor::Edge::Top));
        let lookalike = parse_config(
            r#"{"modules-left": ["custom/x"], "custom/x": {"exec": "nottablet bar"}}"#,
        );
        assert_eq!(lookalike.along, None);
    }
}
