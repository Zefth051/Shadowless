//! Turns a captured key press into the shortcut text Core validates (`Ctrl+Shift+F10`).
//! Modifier-only presses and unsupported keys yield `None` so the capture widget keeps waiting.

pub fn combo(text: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) -> Option<String> {
    let mut chars = text.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let key = match c as u32 {
        0x20 => "Space".to_owned(),
        // Slint private-use key codes: F1..F24 start at U+F704.
        n @ 0xF704..=0xF71B => format!("F{}", n - 0xF704 + 1),
        // Terminals/toolkits deliver Ctrl+A..Z as control characters.
        n @ 1..=26 if ctrl => ((b'A' + (n as u8 - 1)) as char).to_string(),
        _ if c.is_ascii_alphanumeric() => c.to_ascii_uppercase().to_string(),
        _ => return None,
    };
    let mut out = String::new();
    for (on, name) in [(ctrl, "Ctrl"), (alt, "Alt"), (shift, "Shift"), (meta, "Super")] {
        if on {
            out.push_str(name);
            out.push('+');
        }
    }
    out.push_str(&key);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::combo;

    #[test]
    fn builds_canonical_text() {
        assert_eq!(combo("\u{f70d}", true, false, true, false).as_deref(), Some("Ctrl+Shift+F10"));
        assert_eq!(combo("z", false, true, false, false).as_deref(), Some("Alt+Z"));
        assert_eq!(combo("Z", false, true, true, false).as_deref(), Some("Alt+Shift+Z"));
        assert_eq!(combo(" ", false, false, false, true).as_deref(), Some("Super+Space"));
        assert_eq!(combo("\u{1a}", true, false, false, false).as_deref(), Some("Ctrl+Z"));
    }

    #[test]
    fn ignores_modifier_only_and_unknown_keys() {
        assert_eq!(combo("\u{10}", false, false, false, false), None); // Shift press
        assert_eq!(combo("", true, false, false, false), None);
        assert_eq!(combo("é", true, false, false, false), None);
    }
}
