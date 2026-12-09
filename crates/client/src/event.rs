use std::path::PathBuf;
use std::str::Chars;

/// Presence of a device in Core's audio catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSourceState {
    Missing,
    Present,
}

/// An update from Core's control or overlay feed.
#[derive(Debug, Clone, PartialEq)]
pub enum CoreEvent {
    Replay(bool),
    Recording(bool),
    /// A recording session was paused (`true`) or resumed.
    Paused(bool),
    MarkerAdded(crate::MarkerAdded),
    /// Control supplies the saved path, while overlay supplies the display text.
    ClipSaved {
        path: Option<PathBuf>,
        text: Option<String>,
    },
    /// Percentage of the active trim, in the range 0 to 100.
    TrimProgress(u8),
    /// File name of the published trim.
    TrimDone(String),
    /// Reason the active trim failed or was cancelled.
    TrimFailed(String),
    LibraryChanged,
    AudioCatalogChanged,
    /// A microphone appeared or disappeared from the device list.
    AudioSource { device: String, state: AudioSourceState },
    Interactive(bool),
    ToastOff,
    Error(String),
    /// An unrecognized or malformed line, with invalid UTF-8 replaced if present.
    Other(String),
}

impl CoreEvent {
    /// Whether this control frame invalidates a cached recovery list or usage count.
    pub fn is_recovery_changed(&self) -> bool {
        matches!(self, Self::Other(line) if line == "event recovery-changed")
    }
}

#[derive(Default)]
pub(crate) struct EventDecoder {
    replay: Option<bool>,
    recording: Option<bool>,
}

impl EventDecoder {
    pub(crate) fn emit<E>(
        &mut self,
        line: &str,
        mut send: impl FnMut(CoreEvent) -> Result<(), E>,
    ) -> Result<(), E> {
        use CoreEvent::*;

        let event = match line {
            "event library-changed" => LibraryChanged,
            "event audio-catalog-changed" => AudioCatalogChanged,
            "event interactive on" => Interactive(true),
            "event interactive off" => Interactive(false),
            "event state replaying" | "event state recording" | "event state stopped" => {
                let replay = line == "event state replaying";
                let recording = line == "event state recording";
                // Core sends both flags together as an exclusive capture state. An
                // explicit recording event can also update recording independently.
                let stopped = !replay && !recording;
                for (previous, on, event) in [
                    (&mut self.replay, replay, Replay(replay)),
                    (&mut self.recording, recording, Recording(recording)),
                ] {
                    let old = previous.replace(on);
                    if old != Some(on) && (on || stopped || old == Some(true)) {
                        send(event)?;
                    }
                }
                return Ok(());
            }
            "event recording true" | "event recording false" => {
                let on = line == "event recording true";
                self.recording = Some(on);
                Recording(on)
            }
            "event paused true" => Paused(true),
            "event paused false" => Paused(false),
            _ => {
                if let Some(path) = line
                    .strip_prefix("event clip ")
                    .filter(|path| !path.is_empty())
                {
                    ClipSaved {
                        path: Some(path.into()),
                        text: None,
                    }
                } else if let Some(error) = line
                    .strip_prefix("event failed ")
                    .or_else(|| line.strip_prefix("err "))
                {
                    Error(error.into())
                } else {
                    line.strip_prefix("event marker-added ")
                        .and_then(crate::MarkerAdded::decode)
                        .map(MarkerAdded)
                        .or_else(|| trim_event(line))
                        .or_else(|| audio_source_event(line))
                        .or_else(|| overlay_event(line))
                        .unwrap_or_else(|| Other(line.into()))
                }
            }
        };
        send(event)
    }
}

fn trim_event(line: &str) -> Option<CoreEvent> {
    use CoreEvent::*;
    let (event, value) = line.strip_prefix("event trim-")?.split_once(' ')?;
    if value.is_empty() {
        return None;
    }
    match event {
        "progress" => value
            .parse::<u8>()
            .ok()
            .filter(|&pct| pct <= 100)
            .map(TrimProgress),
        "done" => crate::unescape(value).map(TrimDone),
        "failed" => Some(TrimFailed(value.into())),
        _ => None,
    }
}

fn audio_source_event(line: &str) -> Option<CoreEvent> {
    let (device, state) = line.strip_prefix("event audio-source device=")?.split_once(" state=")?;
    if device.is_empty() || device.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    let state = match state {
        "missing" => AudioSourceState::Missing,
        "present" => AudioSourceState::Present,
        _ => return None,
    };
    Some(CoreEvent::AudioSource { device: crate::unescape(device)?, state })
}

const JSON_WHITESPACE: [char; 4] = [' ', '\t', '\r', '\n'];

enum Value {
    Text(String),
    Flag(bool),
}

// Parse only the flat shapes emitted by the overlay. Other JSON is passed through.
fn overlay_event(line: &str) -> Option<CoreEvent> {
    use CoreEvent::*;

    let line = line
        .trim_matches(JSON_WHITESPACE)
        .strip_prefix('{')?
        .strip_suffix('}')?;
    let (key, value, rest) = field(line)?;
    let rest = rest.trim_start_matches(JSON_WHITESPACE);
    if rest.is_empty() {
        return match (key.as_str(), value) {
            ("ev", Value::Text(event)) if event == "toast-off" => Some(ToastOff),
            _ => None,
        };
    }
    let (other_key, other_value, rest) = field(rest.strip_prefix(',')?)?;
    if !rest.trim_start_matches(JSON_WHITESPACE).is_empty() {
        return None;
    }
    let (event, key, value) = match (key.as_str(), value, other_key.as_str(), other_value) {
        ("ev", Value::Text(event), other_key, value) => (event, other_key, value),
        (key, value, "ev", Value::Text(event)) => (event, key, value),
        _ => return None,
    };
    match (event.as_str(), key, value) {
        ("replay", "on", Value::Flag(on)) => Some(Replay(on)),
        ("recording", "on", Value::Flag(on)) => Some(Recording(on)),
        ("interactive", "on", Value::Flag(on)) => Some(Interactive(on)),
        ("clip-saved", "text", Value::Text(text)) => Some(ClipSaved {
            path: None,
            text: Some(text),
        }),
        _ => None,
    }
}

fn field(input: &str) -> Option<(String, Value, &str)> {
    let (key, rest) = string(input.trim_start_matches(JSON_WHITESPACE))?;
    let value = rest
        .trim_start_matches(JSON_WHITESPACE)
        .strip_prefix(':')?
        .trim_start_matches(JSON_WHITESPACE);
    let (value, rest) = if let Some(rest) = value.strip_prefix("true") {
        (Value::Flag(true), rest)
    } else if let Some(rest) = value.strip_prefix("false") {
        (Value::Flag(false), rest)
    } else {
        let (text, rest) = string(value)?;
        (Value::Text(text), rest)
    };
    Some((key, value, rest))
}

fn string(input: &str) -> Option<(String, &str)> {
    let mut chars = input.strip_prefix('"')?.chars();
    let mut value = String::new();
    while let Some(ch) = chars.next() {
        value.push(match ch {
            '"' => return Some((value, chars.as_str())),
            '\\' => match chars.next()? {
                ch @ ('"' | '\\' | '/') => ch,
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'u' => {
                    let first = hex_quad(&mut chars)?;
                    if (0xd800..=0xdbff).contains(&first) {
                        chars = chars.as_str().strip_prefix("\\u")?.chars();
                        let second = hex_quad(&mut chars)?;
                        char::decode_utf16([first, second]).next()?.ok()?
                    } else {
                        char::from_u32(u32::from(first))?
                    }
                }
                _ => return None,
            },
            '\0'..='\u{1f}' => return None,
            _ => ch,
        });
    }
    None
}

fn hex_quad(chars: &mut Chars<'_>) -> Option<u16> {
    let mut value = 0;
    for _ in 0..4 {
        value = (value << 4) | chars.next()?.to_digit(16)? as u16;
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::{AudioSourceState, CoreEvent::*, EventDecoder};

    #[test]
    fn audio_hotplug_events_decode_catalog_and_device_presence() {
        let mut decoder = EventDecoder::default();
        let device = "USB Mic é%";
        for (line, expected) in [
            ("event audio-catalog-changed", AudioCatalogChanged),
            ("event audio-source device=USB%20Mic%20%C3%A9%25 state=missing",
                AudioSource { device: device.into(), state: AudioSourceState::Missing }),
            ("event audio-source device=USB%20Mic%20%C3%A9%25 state=present",
                AudioSource { device: device.into(), state: AudioSourceState::Present }),
        ] {
            decoder.emit(line, |event| {
                assert_eq!(event, expected);
                Ok::<_, ()>(())
            }).unwrap();
        }
    }

    #[test]
    fn malformed_audio_hotplug_events_remain_other() {
        let mut decoder = EventDecoder::default();
        for line in [
            "event audio-catalog-changed extra",
            "event audio-source device= state=missing",
            "event audio-source device=USB Mic state=present",
            "event audio-source device=%GG state=present",
            "event audio-source device=%FF state=present",
            "event audio-source device=mic",
            "event audio-source device=mic state=unknown",
            "event audio-source device=mic state=present extra",
        ] {
            decoder.emit(line, |event| {
                assert_eq!(event, Other(line.into()));
                Ok::<_, ()>(())
            }).unwrap();
        }
    }

    #[test]
    fn marker_events_decode_path_timestamp_label_and_index() {
        let mut decoder = EventDecoder::default();
        let mut events = Vec::new();
        for line in [
            r#"event marker-added {"path":"/recordings/a b.mkv","t":3.125,"label":"first\n🔥","index":4}"#,
            r#"event marker-added {"path":"/recordings/a b.mkv","t":-1,"label":"","index":5}"#,
        ] {
            decoder.emit(line, |event| { events.push(event); Ok::<_, ()>(()) }).unwrap();
        }
        assert_eq!(events[0], MarkerAdded(crate::MarkerAdded {
            path: "/recordings/a b.mkv".into(), t: 3.125, label: "first\n🔥".into(), index: 4,
        }));
        assert!(matches!(&events[1], Other(_)));
    }

    #[test]
    fn media_events_decode_progress_names_and_failures() {
        let mut decoder = EventDecoder::default();
        for (line, expected) in [
            ("event trim-progress 42", TrimProgress(42)),
            ("event trim-progress 100", TrimProgress(100)),
            (
                "event trim-done %C3%A9%20%25.mp4",
                TrimDone("é %.mp4".into()),
            ),
            (
                "event trim-failed Media operation cancelled",
                TrimFailed("Media operation cancelled".into()),
            ),
            ("event library-changed", LibraryChanged),
            (
                "event trim-progress 101",
                Other("event trim-progress 101".into()),
            ),
            (
                "event trim-done bad%GG.mp4",
                Other("event trim-done bad%GG.mp4".into()),
            ),
        ] {
            decoder
                .emit(line, |event| {
                    assert_eq!(event, expected);
                    Ok::<_, ()>(())
                })
                .unwrap();
        }
    }

    #[test]
    fn control_events_cover_both_flags_and_preserve_unknown_lines() {
        let mut decoder = EventDecoder::default();
        let mut events = Vec::new();
        for line in [
            "event state replaying",
            "event recording true",
            "event clip /mock/clip with spaces.mp4",
            "event state stopped",
            "event state recording",
            "event state stopped",
            "event failed NotRunning",
            "err Unavailable",
            "event finalization-progress",
        ] {
            decoder
                .emit(line, |event| Ok::<_, ()>(events.push(event)))
                .unwrap();
        }
        assert_eq!(
            events,
            [
                Replay(true),
                Recording(true),
                ClipSaved {
                    path: Some("/mock/clip with spaces.mp4".into()),
                    text: None
                },
                Replay(false),
                Recording(false),
                Recording(true),
                Recording(false),
                Error("NotRunning".into()),
                Error("Unavailable".into()),
                Other("event finalization-progress".into()),
            ]
        );
    }

    #[test]
    fn overlay_decodes_known_shapes_and_keeps_malformed_or_unknown_frames() {
        let mut decoder = EventDecoder::default();
        let malformed = r#"{"ev":"interactive","on":true,}"#;
        let bad_bool = r#"{"ev":"recording","on":"true"}"#;
        let bad_surrogate = r#"{"ev":"clip-saved","text":"\ud83d\u0041"}"#;
        let unknown = r#"{"ev":"future","data":{"key":123}}"#;
        let mut events = Vec::new();
        for line in [
            r#" { "on" : true, "ev": "replay" } "#,
            r#"{"ev":"recording","on":false}"#,
            r#"{"ev":"interactiv\u0065","on":false}"#,
            r#"{"ev":"clip-saved","text":"Clip saved \ud83d\udcbe"}"#,
            r#"{"ev":"toast-off"}"#,
            malformed,
            bad_bool,
            bad_surrogate,
            unknown,
        ] {
            decoder
                .emit(line, |event| Ok::<_, ()>(events.push(event)))
                .unwrap();
        }
        assert_eq!(
            events,
            [
                Replay(true),
                Recording(false),
                Interactive(false),
                ClipSaved {
                    path: None,
                    text: Some("Clip saved 💾".into())
                },
                ToastOff,
                Other(malformed.into()),
                Other(bad_bool.into()),
                Other(bad_surrogate.into()),
                Other(unknown.into()),
            ]
        );
    }
}
