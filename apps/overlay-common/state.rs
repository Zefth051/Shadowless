//! Passive indicator and notification state for both overlay processes.
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// What the user hears, for when the notification cannot be seen: an exclusive fullscreen game covers every window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Sound {
    Saved,
    On,
    Off,
    Error,
}

impl Sound {
    fn of(toast: &str) -> Option<Self> {
        match toast {
            "saved" => Some(Self::Saved),
            "rec-on" | "replay-on" | "resume" => Some(Self::On),
            "rec-off" | "replay-off" | "pause" => Some(Self::Off),
            "error" | "device" => Some(Self::Error),
            _ => None,
        }
    }

    pub fn wav(self) -> &'static [u8] {
        static TONES: OnceLock<[Vec<u8>; 3]> = OnceLock::new();
        let [on, off, error] = TONES.get_or_init(|| [tones(&[660.0, 880.0]), tones(&[880.0, 660.0]), tones(&[330.0, 330.0])]);
        match self {
            Self::Saved => include_bytes!("../overlay-layer/ui/assets/ReplaySaved.wav"),
            Self::On => on,
            Self::Off => off,
            Self::Error => error,
        }
    }
}

/// A quiet WAV (16-bit mono) with one short, fading note after another.
fn tones(notes: &[f32]) -> Vec<u8> {
    const RATE: u32 = 44_100;
    const NOTE: u32 = RATE / 9;
    let data = notes.len() as u32 * NOTE * 2;
    let mut wav = Vec::with_capacity(44 + data as usize);
    wav.extend(b"RIFF");
    wav.extend((36 + data).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    for half in [1u16, 1] {
        wav.extend(half.to_le_bytes()); // PCM, mono
    }
    wav.extend(RATE.to_le_bytes());
    wav.extend((RATE * 2).to_le_bytes());
    for half in [2u16, 16] {
        wav.extend(half.to_le_bytes()); // bytes per sample, bits
    }
    wav.extend(b"data");
    wav.extend(data.to_le_bytes());
    for note in notes {
        for i in 0..NOTE {
            let at = i as f32 / NOTE as f32;
            // Fades in over 5 % of the note, so that it does not click, and out over the rest.
            let volume = 0.15 * (at / 0.05).min(1.0) * (1.0 - at).powi(2);
            let wave = (i as f32 / RATE as f32 * note * std::f32::consts::TAU).sin();
            wav.extend(((wave * volume * f32::from(i16::MAX)) as i16).to_le_bytes());
        }
    }
    wav
}

pub(crate) const INDICATOR_SIZE: u32 = 30;
pub(crate) const MARGIN: u32 = 12;
const FEEDBACK: Duration = Duration::from_millis(1600);
const MAX_TOASTS: usize = 4;
const TOAST_LEAVE: Duration = Duration::from_millis(220);

pub(crate) struct Config {
    pub indicator: bool,
    pub ipos: String,
    pub nstyle: String,
    pub nsize: String,
    pub npos: String,
    pub nms: u32,
    pub sound: bool,
    /// Keep the overlay out of screen captures. Windows only.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub hidden: bool,
    pub accent: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            indicator: true,
            ipos: "top-right".into(),
            nstyle: "tile".into(),
            nsize: "compact".into(),
            npos: "top-right".into(),
            nms: 3200,
            sound: true,
            hidden: false,
            accent: "violet".into(),
        }
    }
}

pub(crate) struct Toast {
    pub id: i32,
    key: String,
    pub kind: String,
    pub title: String,
    pub detail: String,
    born: Instant,
    life: Duration,
    pub out_since: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct State {
    pub cfg: Config,
    pub replay: bool,
    pub recording: bool,
    pub paused: bool,
    pub mic_muted: bool,
    feedback: Option<(Instant, &'static str)>,
    pub toasts: Vec<Toast>,
    next_id: i32,
}

/// Bottom and left anchors for a configured corner. Defaults to top-right.
pub(crate) fn corner_axes(name: &str) -> (bool, bool) {
    match name {
        "top-left" => (false, true),
        "bottom-left" => (true, true),
        "bottom-right" => (true, false),
        _ => (false, false),
    }
}

impl State {
    pub fn indicator_visible(&self) -> bool {
        self.cfg.indicator && (self.replay || self.recording || self.feedback.is_some())
    }

    pub fn indicator_feedback(&self) -> &'static str {
        self.feedback.map_or("", |(_, feedback)| feedback)
    }

    /// RGB of the user's configured accent palette (matches `apps/shadowless-app/ui/theme.slint`).
    pub fn accent_rgb(&self) -> (u8, u8, u8) {
        match self.cfg.accent.as_str() {
            "mint" => (0x63, 0xe0, 0xbd),
            "blue" => (0x64, 0xb5, 0xf6),
            "rose" => (0xff, 0x66, 0x66),
            "amber" => (0xf5, 0xb9, 0x4c),
            _ => (0xb6, 0x9a, 0xf7), // violet
        }
    }

    pub fn large_toasts(&self) -> bool {
        self.cfg.nsize == "large"
    }

    pub fn toast_size(&self) -> (u32, u32) {
        let (w, h) = if self.large_toasts() {
            (400, 88)
        } else {
            (320, 56)
        };
        (w + 20, MAX_TOASTS as u32 * (h + 10) + 10)
    }

    pub fn toast_margin(&self) -> u32 {
        if self.cfg.indicator && self.cfg.ipos == self.cfg.npos {
            MARGIN + INDICATOR_SIZE + 4
        } else {
            MARGIN
        }
    }

    #[cfg(test)]
    pub fn apply(&mut self, line: &str, now: Instant) -> Option<Sound> {
        self.apply_event(&jstr(line, "ev").unwrap_or_default(), line, now)
    }

    /// Apply a Core frame. Returns the sound the platform should play, if any.
    pub fn apply_event(&mut self, event: &str, line: &str, now: Instant) -> Option<Sound> {
        match event {
            "replay" => self.replay = jbool(line, "on").unwrap_or(false),
            "recording" => {
                self.recording = jbool(line, "on").unwrap_or(false);
                if !self.recording {
                    self.paused = false;
                }
            }
            "saving" => self.feedback = Some((now + FEEDBACK, "saving")),
            "marker-added" => self.feedback = Some((now + Duration::from_millis(900), "marker")),
            "clip-saved" => self.feedback = Some((now + FEEDBACK, "saved")),
            "config" => {
                let c = &mut self.cfg;
                c.indicator = jbool(line, "indicator").unwrap_or(c.indicator);
                if let Some(v) = jstr(line, "ipos") {
                    c.ipos = v;
                }
                if let Some(v) = jstr(line, "nstyle") {
                    c.nstyle = v;
                }
                if let Some(v) = jstr(line, "nsize") {
                    c.nsize = v;
                }
                if let Some(v) = jstr(line, "npos") {
                    c.npos = v;
                }
                if let Some(v) = jnum(line, "nms") {
                    c.nms = v.clamp(1000, 15000) as u32;
                }
                c.sound = jbool(line, "sound").unwrap_or(c.sound);
                c.hidden = jbool(line, "hidden").unwrap_or(c.hidden);
                if let Some(v) = jstr(line, "icon") {
                    c.accent = v;
                }
                self.paused = jbool(line, "paused").unwrap_or(self.paused);
                self.mic_muted = jbool(line, "mic_muted").unwrap_or(self.mic_muted);
            }
            "toast" => {
                let kind = jstr(line, "kind").unwrap_or_default();
                let sound = Sound::of(&kind).filter(|_| self.cfg.sound);
                if kind == "error" {
                    self.feedback = Some((now + FEEDBACK, "error"));
                }
                // A keyed toast (progress) updates its live card in place instead of stacking a new one.
                let key = jstr(line, "key").unwrap_or_default();
                if let Some(live) = self.toasts.iter_mut().find(|t| !key.is_empty() && t.key == key && t.out_since.is_none()) {
                    live.kind = kind;
                    live.title = jstr(line, "title").unwrap_or_default();
                    live.detail = jstr(line, "detail").unwrap_or_default();
                    live.born = now;
                    return sound;
                }
                self.next_id += 1;
                self.toasts.push(Toast {
                    key,
                    id: self.next_id,
                    kind,
                    title: jstr(line, "title").unwrap_or_default(),
                    detail: jstr(line, "detail").unwrap_or_default(),
                    born: now,
                    life: Duration::from_millis(self.cfg.nms as u64),
                    out_since: None,
                });
                while self.toasts.len() > MAX_TOASTS {
                    self.toasts.remove(0);
                }
                return sound;
            }
            _ => {}
        }
        None
    }

    /// Update time-based transitions and return the next deadline.
    pub fn tick(&mut self, now: Instant) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut note = |t: Instant| {
            next = Some(next.map_or(t, |n| n.min(t)));
        };
        if let Some((until, _)) = self.feedback {
            if now >= until {
                self.feedback = None;
            } else {
                note(until);
            }
        }
        for t in &mut self.toasts {
            if t.out_since.is_none() && now >= t.born + t.life {
                t.out_since = Some(now);
            }
        }
        self.toasts
            .retain(|t| t.out_since.map_or(true, |o| now < o + TOAST_LEAVE));
        for t in &self.toasts {
            note(t.out_since.map_or(t.born + t.life, |o| o + TOAST_LEAVE));
        }
        next
    }
}

// ---------------------------------------------------------------- tiny JSON field readers (the Core emits flat, simple objects)
pub(crate) fn jstr(line: &str, key: &str) -> Option<String> {
    let k = format!("\"{key}\":\"");
    let rest = &line[line.find(&k)? + k.len()..];
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => out.push(chars.next()?),
            c => out.push(c),
        }
    }
    None
}
pub(crate) fn jbool(line: &str, key: &str) -> Option<bool> {
    let k = format!("\"{key}\":");
    let rest = &line[line.find(&k)? + k.len()..];
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}
pub(crate) fn jnum(line: &str, key: &str) -> Option<i64> {
    let k = format!("\"{key}\":");
    let rest = line[line.find(&k)? + k.len()..].trim_start_matches('"');
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}
#[cfg(test)]
#[path = "tests.rs"]
mod tests;
