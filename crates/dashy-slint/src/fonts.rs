//! Terminal font choices. Cascadia Mono (SIL OFL, assets/OFL.txt) is embedded;
//! the others are read from the Windows font folder when present.

pub const EMBEDDED: &[u8] = include_bytes!("../assets/CascadiaMono-Regular.ttf");

/// (label, file in %WINDIR%\Fonts). `None` = the embedded font.
pub const PRESETS: &[(&str, Option<&str>)] = &[
    ("Cascadia Mono", None),
    ("Consolas", Some("consola.ttf")),
    ("Lucida Console", Some("lucon.ttf")),
    ("Courier New", Some("cour.ttf")),
];

fn fonts_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into())).join("Fonts")
}

/// Bytes for a preset name, an installed family (best effort by file name) or a .ttf path.
pub fn load(name: &str) -> Vec<u8> {
    if let Some(path) = std::env::var_os("DASHY_FONT") {
        if let Ok(b) = std::fs::read(path) {
            return b;
        }
    }
    let name = name.trim();
    if name.is_empty() {
        return EMBEDDED.to_vec();
    }
    if let Some((_, file)) = PRESETS.iter().find(|(l, _)| l.eq_ignore_ascii_case(name)) {
        return file.and_then(|f| std::fs::read(fonts_dir().join(f)).ok()).unwrap_or_else(|| EMBEDDED.to_vec());
    }
    if let Ok(b) = std::fs::read(name) {
        return b;
    }
    let squashed: String = name.chars().filter(|c| !c.is_whitespace()).collect();
    for cand in [format!("{squashed}.ttf"), format!("{}.ttf", squashed.to_lowercase()), format!("{squashed}-Regular.ttf")] {
        if let Ok(b) = std::fs::read(fonts_dir().join(cand)) {
            return b;
        }
    }
    EMBEDDED.to_vec()
}

#[cfg(test)]
mod tests {
    #[test]
    fn unknown_font_falls_back_to_embedded() {
        assert_eq!(super::load("No Such Font 123").len(), super::EMBEDDED.len());
        assert_eq!(super::load("").len(), super::EMBEDDED.len());
    }
}
