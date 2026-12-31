//! Global shortcut model shared by every platform: ids, defaults, trigger parsing and conflicts.
//! The platform workers (XDG GlobalShortcuts portal + Hyprland binds on Linux) live elsewhere.

/// Action ids, in settings order. They are also the portal shortcut ids.
pub const COUNT: usize = 6;
pub(crate) const MARKER_SLOT: usize = 4;
pub const IDS: [&str; COUNT] = ["toggle-overlay", "save-replay", "toggle-capture", "pause-recording", "marker", "toggle-mic"];
/// Settings keys matching `IDS`.
/// The fixed action id for diagnostics, or `<…>` for anything else (an id comes from outside Core).
pub fn action_name(id: &str) -> &'static str {
    ["save-replay", "marker", "toggle-capture", "pause-recording", "toggle-overlay", "toggle-mic"]
        .into_iter()
        .find(|name| *name == id)
        .unwrap_or("<…>")
}

pub const KEYS: [&str; COUNT] = ["shortcut_overlay", "shortcut_save", "shortcut_capture", "shortcut_pause", "shortcut_marker", "shortcut_mic"];
/// Defaults: overlay (Alt+X avoids NVIDIA App's Alt+Z), save, capture, pause, marker, mic mute.
pub const DEFAULTS: [&str; COUNT] = ["Alt+X", "Ctrl+Shift+F10", "Alt+F10", "Alt+F9", "Ctrl+Shift+F9", "Ctrl+Alt+M"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
    /// `A`..`Z`, `0`..`9`, `F1`..`F24`, `Space`, `Pause`, `Print`.
    pub key: String,
}

impl Trigger {
    /// Accepts `Ctrl+Shift+F10`, `alt+z`, `Super+Space` (any order, case-insensitive).
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut t = Trigger { ctrl: false, alt: false, shift: false, logo: false, key: String::new() };
        for part in text.split('+') {
            match part.trim().to_ascii_lowercase().as_str() {
                "ctrl" | "control" => t.ctrl = true,
                "alt" => t.alt = true,
                "shift" => t.shift = true,
                "super" | "meta" | "logo" | "win" => t.logo = true,
                key => {
                    if !t.key.is_empty() {
                        return Err("a shortcut has exactly one non-modifier key".into());
                    }
                    t.key = normalise_key(key).ok_or_else(|| format!("unsupported key {key:?}"))?;
                }
            }
        }
        if t.key.is_empty() {
            return Err("a shortcut needs a key".into());
        }
        // A bare letter, digit or punctuation key would swallow typing system-wide.
        if !(t.ctrl || t.alt || t.logo) && (t.key.chars().count() == 1 || t.key == "Space") {
            return Err("letters, digits and Space need Ctrl, Alt or Super".into());
        }
        Ok(t)
    }

    /// Stable text form; equal triggers always print equally (used for storage and conflicts).
    pub fn canonical(&self) -> String {
        let mut out = String::new();
        for (on, name) in [(self.ctrl, "Ctrl"), (self.alt, "Alt"), (self.shift, "Shift"), (self.logo, "Super")] {
            if on {
                out.push_str(name);
                out.push('+');
            }
        }
        out + &self.key
    }

    /// `preferred_trigger` of the XDG shortcuts spec (`CTRL+ALT+LOGO+f10`).
    pub fn portal(&self) -> String {
        let mut parts = Vec::new();
        for (on, name) in [(self.ctrl, "CTRL"), (self.alt, "ALT"), (self.shift, "SHIFT"), (self.logo, "LOGO")] {
            if on {
                parts.push(name.to_owned());
            }
        }
        parts.push(xkb_key_name(&self.key));
        parts.join("+")
    }

    /// Hyprland modifier mask (SHIFT 1, CTRL 4, ALT 8, SUPER 64) as `hyprctl -j binds` prints it.
    pub fn hypr_mask(&self) -> u32 {
        u32::from(self.shift) | u32::from(self.ctrl) << 2 | u32::from(self.alt) << 3 | u32::from(self.logo) << 6
    }

    /// Windows `RegisterHotKey` modifier flags (ALT 1, CONTROL 2, SHIFT 4, WIN 8).
    pub fn win_modifiers(&self) -> u32 {
        u32::from(self.alt) | u32::from(self.ctrl) << 1 | u32::from(self.shift) << 2 | u32::from(self.logo) << 3
    }

    /// Windows virtual-key code of the key (resolving non-US layout keys such as `Ñ` via active layout).
    pub fn win_vk(&self) -> u32 {
        let k = self.key.as_str();
        match k {
            "Space" => 0x20,
            "Pause" => 0x13,
            "Print" => 0x2C,
            _ if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => u32::from(k.as_bytes()[0]),
            _ if k.chars().count() == 1 => {
                let ch = k.chars().next().unwrap();
                win_vk_for_char(ch)
            }
            _ => 0x70 + k[1..].parse::<u32>().unwrap_or(1) - 1, // F1 = 0x70
        }
    }

    /// Flags and virtual key sent to RegisterHotKey. MOD_NOREPEAT is independent of keyboard modifiers.
    pub fn windows_registration(&self) -> (u32, u32) {
        (self.win_modifiers() | 0x4000, self.win_vk())
    }

    /// XKB key name used in the native Hyprland bind.
    pub fn hypr_key(&self) -> String {
        if self.key.len() == 1 && self.key.as_bytes()[0].is_ascii_alphanumeric() {
            self.key.clone()
        } else {
            xkb_key_name(&self.key)
        }
    }
}

fn xkb_key_name(key: &str) -> String {
    match key {
        "Space" => "space".into(),
        "Ñ" => "ntilde".into(),
        "Ç" => "ccedilla".into(),
        "Ü" => "udiaeresis".into(),
        "Ö" => "odiaeresis".into(),
        "Ä" => "adiaeresis".into(),
        "É" => "eacute".into(),
        "Á" => "aacute".into(),
        "Í" => "iacute".into(),
        "Ó" => "oacute".into(),
        "Ú" => "uacute".into(),
        ";" => "semicolon".into(),
        "'" => "apostrophe".into(),
        "," => "comma".into(),
        "." => "period".into(),
        "/" => "slash".into(),
        "[" => "bracketleft".into(),
        "]" => "bracketright".into(),
        "-" => "minus".into(),
        "=" => "equal".into(),
        "`" => "grave".into(),
        "\\" => "backslash".into(),
        _ if key.len() == 1 => key.to_ascii_lowercase(),
        _ => key.to_owned(),
    }
}

fn win_vk_for_char(ch: char) -> u32 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayout, VkKeyScanExW};
        let lower = ch.to_lowercase().next().unwrap_or(ch);
        let code = lower as u32;
        if code <= u16::MAX as u32 {
            let scanned = unsafe { VkKeyScanExW(code as u16, GetKeyboardLayout(0)) };
            if scanned != -1 {
                return (scanned & 0xFF) as u32;
            }
        }
    }
    match ch {
        'Ñ' => 0xC0, // VK_OEM_3 on Spanish layouts
        ';' => 0xBA,
        '=' => 0xBB,
        ',' => 0xBC,
        '-' => 0xBD,
        '.' => 0xBE,
        '/' => 0xBF,
        '`' => 0xC0,
        '[' => 0xDB,
        '\\' => 0xDC,
        ']' => 0xDD,
        '\'' => 0xDE,
        _ => 0,
    }
}

fn is_supported_oem_punct(c: char) -> bool {
    matches!(c, ';' | '\'' | ',' | '.' | '/' | '[' | ']' | '-' | '=' | '`' | '\\')
}

fn normalise_key(key: &str) -> Option<String> {
    let trimmed = key.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "space" => Some("Space".into()),
        "pause" => Some("Pause".into()),
        "print" => Some("Print".into()),
        "ntilde" => Some("Ñ".into()),
        "ccedilla" => Some("Ç".into()),
        _ if trimmed.chars().count() == 1 => {
            let c = trimmed.chars().next()?;
            if c.is_ascii_alphanumeric() {
                Some(c.to_ascii_uppercase().to_string())
            } else if c.is_alphabetic() {
                let upper: String = c.to_uppercase().collect();
                (upper.chars().count() == 1).then_some(upper)
            } else if is_supported_oem_punct(c) {
                Some(c.to_string())
            } else {
                None
            }
        }
        _ => {
            let lower = trimmed.to_ascii_lowercase();
            let n: u32 = lower.strip_prefix('f')?.parse().ok()?;
            (1..=24).contains(&n).then(|| format!("F{n}"))
        }
    }
}

/// Validates one setting value and returns its canonical form (`None` = default).
pub fn validate(value: &str) -> Result<Option<String>, String> {
    if value == "default" {
        return Ok(None);
    }
    Trigger::parse(value).map(|t| Some(t.canonical()))
}

/// Effective triggers, with an empty trigger for an unassigned marker default.
pub fn effective(stored: &[Option<String>; COUNT]) -> [String; COUNT] {
    let mut triggers = std::array::from_fn(|i| stored[i].clone().unwrap_or_else(|| DEFAULTS[i].to_owned()));
    if stored[MARKER_SLOT].is_none()
        && triggers[..MARKER_SLOT].iter().any(|trigger| trigger == DEFAULTS[MARKER_SLOT])
    {
        triggers[MARKER_SLOT].clear();
    }
    triggers
}

/// Index of an action already using `candidate`, ignoring slot `except`.
pub fn conflict(stored: &[Option<String>; COUNT], except: usize, candidate: &str) -> Option<usize> {
    effective(stored).iter().enumerate().position(|(i, trigger)| {
        let implicit_marker = i == MARKER_SLOT && stored[i].is_none();
        i != except && !implicit_marker && trigger == candidate
    })
}

/// Per-action outcome shown in Settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Slot {
    Pending,
    Active,
    /// Another application or compositor bind already owns the combination.
    Conflict,
    /// The desktop did not assign the key (the user may assign it in its own settings).
    Unassigned,
}

#[derive(Debug, Clone)]
pub struct Status {
    /// `portal`, `portal+hyprland` or `none` (with `note` explaining why).
    pub backend: &'static str,
    pub note: String,
    pub slots: [Slot; COUNT],
}

impl Status {
    pub fn new(backend: &'static str, note: &str, slot: Slot) -> Self {
        Self { backend, note: note.into(), slots: std::array::from_fn(|_| slot.clone()) }
    }

    /// One whitespace-free reply line: `shortcuts <backend> <id>=<trigger>,<state>... note=<escaped>`.
    pub fn line(&self, triggers: &[String; COUNT]) -> String {
        let mut out = format!("shortcuts {}", self.backend);
        for ((id, trigger), slot) in IDS.iter().zip(triggers).zip(&self.slots) {
            let state = match slot {
                Slot::Pending => "pending",
                Slot::Active => "active",
                Slot::Conflict => "conflict",
                Slot::Unassigned => "unassigned",
            };
            out.push_str(&format!(" {id}={},{state}", crate::settings::escape(trigger)));
        }
        out.push_str(&format!(" note={}", crate::settings::escape(&self.note)));
        out
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_normalises_and_rejects() {
        assert_eq!(Trigger::parse("shift+ctrl+f10").unwrap().canonical(), "Ctrl+Shift+F10");
        assert_eq!(Trigger::parse("Meta+space").unwrap().canonical(), "Super+Space");
        assert_eq!(Trigger::parse("Alt+z").unwrap().portal(), "ALT+z");
        assert_eq!(Trigger::parse("Ctrl+Shift+F10").unwrap().portal(), "CTRL+SHIFT+F10");
        assert!(Trigger::parse("Z").is_err(), "bare letters would break typing");
        assert!(Trigger::parse("F9").is_ok());
        assert!(Trigger::parse("Ctrl+").is_err() && Trigger::parse("Ctrl+A+B").is_err());
        assert!(Trigger::parse("Ctrl+F25").is_err() && Trigger::parse("Ctrl+Escape").is_err());
    }

    #[test]
    fn platform_codes() {
        let t = Trigger::parse("Ctrl+Shift+F10").unwrap();
        assert_eq!((t.hypr_mask(), t.win_modifiers(), t.win_vk()), (5, 6, 0x79));
        assert_eq!(Trigger::parse("Super+A").unwrap().hypr_mask(), 64);
        assert_eq!(Trigger::parse("Alt+Z").unwrap().win_vk(), u32::from(b'Z'));
    }

    #[test]
    fn marker_default_preserves_existing_shortcuts() {
        let triggers = effective(&Default::default());
        assert_eq!(triggers, ["Alt+X", "Ctrl+Shift+F10", "Alt+F10", "Alt+F9", "Ctrl+Shift+F9", "Ctrl+Alt+M"]);
        assert_eq!(IDS[4], "marker");
        assert_eq!(KEYS[4], "shortcut_marker");
        assert_eq!(IDS[5], "toggle-mic");
        assert_eq!(KEYS[5], "shortcut_mic");
        let mut stored = <[Option<String>; COUNT]>::default();
        stored[1] = Some("Ctrl+Shift+F9".into());
        assert_eq!(effective(&stored)[1], "Ctrl+Shift+F9");
        assert_eq!(effective(&stored)[4], "");
        assert_eq!(conflict(&stored, 4, "Ctrl+Shift+F9"), Some(1));
    }

    #[test]
    fn international_keys_like_alt_ntilde_parse_and_map_for_platforms() {
        let t = Trigger::parse("alt+ñ").unwrap();
        assert_eq!(t.canonical(), "Alt+Ñ");
        assert_eq!(t.portal(), "ALT+ntilde");
        assert_eq!(t.hypr_key(), "ntilde");
        assert!(t.win_vk() != 0);
        assert!(Trigger::parse("ñ").is_err(), "bare international letters must require a modifier");
    }

    #[test]
    fn detects_conflicts_between_actions() {
        let mut stored: [Option<String>; COUNT] = Default::default();
        assert_eq!(conflict(&stored, 1, "Alt+X"), Some(0), "default of the overlay");
        assert_eq!(conflict(&stored, 1, "Alt+Q"), None);
        stored[2] = Some("Alt+Q".into());
        assert_eq!(conflict(&stored, 1, "Alt+Q"), Some(2));
        assert_eq!(conflict(&stored, 2, "Alt+Q"), None, "an action never conflicts with itself");
    }
}
