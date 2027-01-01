#[cfg(any(unix, windows))]
use std::time::Instant;

#[cfg(any(unix, windows))]
pub(super) const CLIP_SAVED: &str = r#"{"ev":"clip-saved","text":"Clip saved"}"#;
#[cfg(any(unix, windows))]
pub(super) const TOAST_OFF: &str = r#"{"ev":"toast-off"}"#;
const JSON_WHITESPACE: [char; 4] = [' ', '\t', '\r', '\n'];

#[cfg(any(unix, windows))]
#[derive(Default)]
pub(super) struct Overlay {
    pub(super) replay: bool,
    pub(super) recording: bool,
    pub(super) interactive: bool,
    pub(super) toast_until: Option<Instant>,
}

#[cfg(any(unix, windows))]
impl Overlay {
    pub(super) fn snapshot(&self) -> [String; 4] {
        [
            flag("replay", self.replay),
            flag("recording", self.recording),
            flag("interactive", self.interactive),
            if self.toast_until.is_some() {
                CLIP_SAVED
            } else {
                TOAST_OFF
            }
            .into(),
        ]
    }
}

#[cfg(any(unix, windows))]
pub(super) fn flag(event: &str, on: bool) -> String {
    format!(r#"{{"ev":"{event}","on":{on}}}"#)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Input {
    Save,
    OpenEditor,
    Closed,
    /// The overlay (re)connected and wants the current appearance settings.
    Hello,
    /// The overlay opened its gallery view and wants the newest clips.
    GalleryRequest,
    /// Fixed vocabulary only: `replay-toggle`, `record-toggle`, `pause-toggle`, `open-<view>`.
    Action(&'static str),
    /// A choice in the tray icon the overlay shows while the UI is closed.
    Tray(&'static str),
    /// Replay length chosen in the overlay (seconds, from a fixed list).
    Buffer(u32),
}

const ACTIONS: [&str; 10] = [
    "replay-toggle", "record-toggle", "pause-toggle", "sound-toggle", "indicator-toggle", "open-gallery", "open-audio", "open-mic", "open-folder", "open-settings",
];
const TRAY: [&str; 4] = ["open", "folder", "settings", "quit"];
const BUFFERS: [u32; 7] = [15, 30, 60, 120, 300, 600, 900];

impl Input {
    pub(super) fn parse(line: &str) -> Option<Self> {
        let line = line
            .trim_matches(JSON_WHITESPACE)
            .strip_prefix('{')?
            .strip_suffix('}')?;
        let (key, value, rest) = field(line)?;
        let rest = rest.trim_start_matches(JSON_WHITESPACE);
        if rest.is_empty() {
            if key != "ev" {
                return None;
            }
            return match value.as_str() {
                "overlay-closed" => Some(Self::Closed),
                "hello" => Some(Self::Hello),
                "gallery-request" => Some(Self::GalleryRequest),
                _ => None,
            };
        }

        let (other_key, other_value, rest) = field(rest.strip_prefix(',')?)?;
        if !rest.trim_start_matches(JSON_WHITESPACE).is_empty() {
            return None;
        }
        match (
            key.as_str(),
            value.as_str(),
            other_key.as_str(),
            other_value.as_str(),
        ) {
            ("ev", "overlay-action", "action", "save-30")
            | ("action", "save-30", "ev", "overlay-action") => Some(Self::Save),
            ("ev", "overlay-action", "action", "open-editor")
            | ("action", "open-editor", "ev", "overlay-action") => Some(Self::OpenEditor),
            ("ev", "tray", "action", token) => TRAY.iter().find(|action| **action == token).map(|action| Self::Tray(action)),
            ("ev", "overlay-action", "action", token) | ("action", token, "ev", "overlay-action") => {
                if let Some(action) = ACTIONS.iter().find(|a| **a == token) {
                    Some(Self::Action(action))
                } else {
                    token
                        .strip_prefix("buffer-")
                        .and_then(|n| n.parse::<u32>().ok())
                        .filter(|n| BUFFERS.contains(n))
                        .map(Self::Buffer)
                }
            }
            _ => None,
        }
    }
}

fn field(input: &str) -> Option<(String, String, &str)> {
    let (key, rest) = string(input)?;
    let (value, rest) = string(rest.trim_start_matches(JSON_WHITESPACE).strip_prefix(':')?)?;
    Some((key, value, rest))
}

// Every field name and accepted value in overlay input is an ASCII token.
// Decode JSON Unicode escapes so equivalent encodings match the same token.
fn string(input: &str) -> Option<(String, &str)> {
    let mut rest = input
        .trim_start_matches(JSON_WHITESPACE)
        .strip_prefix('"')?;
    let mut value = String::new();
    loop {
        let (&byte, _) = rest.as_bytes().split_first()?;
        match byte {
            b'"' => return Some((value, &rest[1..])),
            b'\\' => {
                let escape = rest.strip_prefix("\\u")?.get(..4)?;
                if !escape.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return None;
                }
                value.push(char::from_u32(u32::from_str_radix(escape, 16).ok()?)?);
                rest = &rest[6..];
            }
            b'a'..=b'z' | b'0'..=b'9' | b'-' => {
                value.push(char::from(byte));
                rest = &rest[1..];
            }
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Input;

    #[test]
    fn overlay_input_rejects_malformed_or_unknown_actions() {
        for line in [
            r#"{"ev":"overlay-action","action":"quit"}"#,
            r#"{"ev":"overlay-action","action":"save-30"} broken"#,
            r#"{"ev":"overlay-action","action":"save-30","action":"open-editor"}"#,
            r#"{"ev":"overlay-action","action":true}"#,
            r#"{"ev":"overlay-closed",}"#,
            "\x0c{\"ev\":\"overlay-closed\"}",
            "quit",
            r#"{"ev":"tray","action":"save-30"}"#,
        ] {
            assert_eq!(Input::parse(line), None, "{line}");
        }
        assert_eq!(
            Input::parse(r#" { "action" : "save-\u0033\u0030", "ev" : "overlay-action" } "#),
            Some(Input::Save),
        );
        assert_eq!(Input::parse(r#"{"ev":"hello"}"#), Some(Input::Hello));
        assert_eq!(Input::parse(r#"{"ev":"gallery-request"}"#), Some(Input::GalleryRequest));
        assert_eq!(Input::parse(r#"{"ev":"overlay-action","action":"pause-toggle"}"#), Some(Input::Action("pause-toggle")));
        assert_eq!(Input::parse(r#"{"ev":"overlay-action","action":"buffer-900"}"#), Some(Input::Buffer(900)));
        for bad in ["buffer-901", "buffer-0", "open-shell", "replay-toggle-x", "buffer-"] {
            assert_eq!(Input::parse(&format!(r#"{{"ev":"overlay-action","action":"{bad}"}}"#)), None, "{bad}");
        }
    }
}
