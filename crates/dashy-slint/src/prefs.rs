//! UI preferences (sidebar, terminal font, group layouts), stored next to config.json.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Prefs {
    pub sidebar_collapsed: bool,
    pub sidebar_width: f32,
    pub term_font_px: f32,
    /// Preset label, installed family or .ttf path; empty = embedded Cascadia Mono.
    pub font: String,
    /// group id -> 0 grid, 1 columns, 2 rows
    pub group_layouts: HashMap<String, i32>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self { sidebar_collapsed: false, sidebar_width: 268.0, term_font_px: 15.0, font: String::new(), group_layouts: HashMap::new() }
    }
}

pub fn path_for(config: &Path) -> PathBuf {
    config.with_file_name("ui.json")
}

pub fn load(path: &Path) -> Prefs {
    let mut p: Prefs = std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    p.sidebar_width = p.sidebar_width.clamp(190.0, 480.0);
    p.term_font_px = p.term_font_px.clamp(9.0, 28.0);
    p
}

pub fn save(path: &Path, p: &Prefs) {
    if let Ok(s) = serde_json::to_string_pretty(p) {
        let _ = std::fs::write(path, s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_partial_file_gives_defaults() {
        let d = std::env::temp_dir().join("dashy-prefs-test.json");
        std::fs::write(&d, r#"{"sidebar_width": 9999}"#).unwrap();
        let p = load(&d);
        assert_eq!(p.sidebar_width, 480.0);
        assert!(!p.sidebar_collapsed);
        let _ = std::fs::remove_file(&d);
        assert_eq!(load(&d).sidebar_width, 268.0);
    }
}
