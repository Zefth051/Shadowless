//! UI language: the 11 original languages (WPF `Localization.SupportedLanguages`), chosen in the header popup,
//! persisted next to Core's settings in `$XDG_CONFIG_HOME/shadowless-dev/ui-language`: development builds never touch the
//! stable `Shadowless` directory (same rule as Core's `default_settings_path`).
use std::path::PathBuf;

/// `(code, display name, short code)`, same order as the original list.
pub const SUPPORTED: [(&str, &str, &str); 11] = [
    ("en", "English", "EN"), ("ru", "Русский", "RU"), ("uk", "Українська", "UK"), ("zh", "简体中文", "ZH"),
    ("es", "Español", "ES"), ("pt", "Português (Brasil)", "PT"), ("de", "Deutsch", "DE"), ("fr", "Français", "FR"),
    ("ja", "日本語", "JA"), ("ko", "한국어", "KO"), ("pl", "Polski", "PL"),
];

/// Dev channel directory; the stable channel will switch this when releases are cut from this app.
const CONFIG_DIR: &str = "shadowless-dev";

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join(CONFIG_DIR).join("ui-language"))
}

pub fn normalize(code: &str) -> &'static str {
    let code = code.split(['_', '-', '.', '@']).next().unwrap_or("").to_ascii_lowercase();
    SUPPORTED.iter().find(|(c, _, _)| *c == code).map_or("en", |(c, _, _)| *c)
}

/// `SHADOWLESS_LANG` (testing override), else the saved choice, else `LANG`, else English.
pub fn initial() -> &'static str {
    if let Ok(tag) = std::env::var("SHADOWLESS_LANG") {
        return normalize(&tag);
    }
    if let Some(saved) = path().and_then(|p| std::fs::read_to_string(p).ok()) {
        return normalize(saved.trim());
    }
    normalize(&std::env::var("LANG").unwrap_or_default())
}

/// Switches the running UI and remembers the choice.
pub fn apply(code: &str) -> &'static str {
    let code = normalize(code);
    if let Err(err) = slint::select_bundled_translation(code) {
        eprintln!("Shadowless: language {code} unavailable ({err:?}); using English");
    }
    if let Some(path) = path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, code);
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_locale_tags() {
        assert_eq!(normalize("es_ES.UTF-8"), "es");
        assert_eq!(normalize("pt-BR"), "pt");
        assert_eq!(normalize("xx"), "en");
        assert_eq!(normalize(""), "en");
    }
}
