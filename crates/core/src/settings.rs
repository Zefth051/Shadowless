//! User-visible settings owned by Core. UI clients read and change them over IPC.
use contracts::{AppIdentity, AudioPlan, AudioTrack, TrackRole};
use std::io;
use std::path::Path;

/// Only values the user (or a stored file) set explicitly are `Some`: an unset value never
/// overrides what Core was launched with.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Settings {
    /// Record the microphone on its own track (track 2) next to system audio (track 1).
    pub mic: Option<bool>,
    pub replay_secs: Option<u32>,
    /// Video codec: `h264`, `hevc` or `av1` (applies when the recorder is launched).
    pub codec: Option<String>,
    /// Frames per second, 24..=144.
    pub fps: Option<u32>,
    /// Start Core in the background at login (Linux XDG autostart entry).
    pub autostart: Option<bool>,
    /// Discord Rich Presence while a known game is focused (off by default in the dev build).
    pub presence: Option<bool>,
    /// Recorder id of the output (system audio) device; `None` = system default (applies at launch).
    pub output_device: Option<String>,
    /// Recorder id of the microphone device; `None` = system default (applies at launch).
    pub input_device: Option<String>,
    /// Applications that each get their own audio track (after system and microphone).
    pub apps: Vec<String>,
}

pub const DEFAULT_REPLAY_SECS: u32 = 30;

impl Settings {
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key {
            "mic" => self.mic = Some(parse_flag(value)?),
            "replay_secs" => {
                self.replay_secs = Some(
                    value
                        .parse::<u32>()
                        .ok()
                        .filter(|v| (5..=600).contains(v))
                        .ok_or("replay_secs must be 5..=600")?,
                );
            }
            "output_device" => self.output_device = device(value)?,
            "input_device" => self.input_device = device(value)?,
            "app_audio" => self.apps = apps(value)?,
            "presence" => self.presence = Some(parse_flag(value)?),
            "autostart" => self.autostart = Some(parse_flag(value)?),
            "codec" => {
                if !["h264", "hevc", "av1"].contains(&value) {
                    return Err("codec must be h264, hevc or av1".into());
                }
                self.codec = Some(value.into());
            }
            "fps" => {
                self.fps = Some(
                    value.parse::<u32>().ok().filter(|v| (24..=144).contains(v)).ok_or("fps must be 24..=144")?,
                );
            }
            _ => return Err(format!("unknown setting {key}")),
        }
        Ok(())
    }

    /// The plan the user asked for, or `None` when the microphone choice was never made.
    pub fn audio_plan(&self) -> Option<AudioPlan> {
        if self.mic.is_none() && self.apps.is_empty() {
            return None;
        }
        if self.mic != Some(true) && self.apps.is_empty() {
            return Some(AudioPlan::Mixed);
        }
        let track = |n: usize, role| AudioTrack { number: u8::try_from(n).unwrap().try_into().unwrap(), role };
        let mut tracks = vec![track(1, TrackRole::System)];
        if self.mic == Some(true) {
            tracks.push(track(2, TrackRole::Microphone));
        }
        for app in &self.apps {
            tracks.push(track(tracks.len() + 1, TrackRole::Application(AppIdentity(app.clone()))));
        }
        Some(AudioPlan::Tracks(tracks))
    }

    pub fn replay_secs_or_default(&self) -> u32 {
        self.replay_secs.unwrap_or(DEFAULT_REPLAY_SECS)
    }

    fn fields(&self) -> String {
        let mut out = Vec::new();
        if let Some(mic) = self.mic {
            out.push(format!("mic={}", if mic { "on" } else { "off" }));
        }
        if let Some(secs) = self.replay_secs {
            out.push(format!("replay_secs={secs}"));
        }
        if let Some(codec) = &self.codec {
            out.push(format!("codec={codec}"));
        }
        if let Some(fps) = self.fps {
            out.push(format!("fps={fps}"));
        }
        if let Some(d) = &self.output_device {
            out.push(format!("output_device={}", escape(d)));
        }
        if let Some(d) = &self.input_device {
            out.push(format!("input_device={}", escape(d)));
        }
        if !self.apps.is_empty() {
            out.push(format!("app_audio={}", self.apps.iter().map(|a| escape(a)).collect::<Vec<_>>().join(",")));
        }
        if let Some(p) = self.presence {
            out.push(format!("presence={}", if p { "on" } else { "off" }));
        }
        if let Some(a) = self.autostart {
            out.push(format!("autostart={}", if a { "on" } else { "off" }));
        }
        out.join(" ")
    }

    /// Effective values as one whitespace-delimited `key=value` line (IPC reply).
    pub fn line(&self) -> String {
        let mut line = format!(
            "mic={} replay_secs={} codec={} fps={} autostart={} presence={}",
            if self.mic.unwrap_or(false) { "on" } else { "off" },
            self.replay_secs_or_default(),
            self.codec.as_deref().unwrap_or("h264"),
            self.fps.unwrap_or(30),
            if self.autostart.unwrap_or(false) { "on" } else { "off" },
            if self.presence.unwrap_or(false) { "on" } else { "off" }
        );
        // Audio choices appear only when stored: absent means "system default" / "none".
        if let Some(d) = &self.output_device {
            line.push_str(&format!(" output_device={}", escape(d)));
        }
        if let Some(d) = &self.input_device {
            line.push_str(&format!(" input_device={}", escape(d)));
        }
        if !self.apps.is_empty() {
            line.push_str(&format!(" app_audio={}", self.apps.iter().map(|a| escape(a)).collect::<Vec<_>>().join(",")));
        }
        line
    }

    fn parse(text: &str) -> Self {
        let mut settings = Self::default();
        for field in text.split_ascii_whitespace() {
            if let Some((k, v)) = field.split_once('=') {
                let _ = settings.set(k, v); // invalid or unknown stored values are ignored
            }
        }
        settings
    }

    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).map(|t| Self::parse(&t)).unwrap_or_default()
    }

    /// Atomic replace through a uniquely named, exclusively created temporary file.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let tmp = path.with_extension(format!("tmp{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let result = options
            .open(&tmp)
            .and_then(|mut f| writeln!(f, "{}", self.fields()).and_then(|()| f.sync_all()))
            .and_then(|()| std::fs::rename(&tmp, path));
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

/// Settings travel as whitespace-delimited tokens: everything outside a safe set is `%XX`.
pub fn escape(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"._-:@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// An escaped device id; empty or `default` selects the system default.
fn device(value: &str) -> Result<Option<String>, String> {
    let id = crate::library::unescape(value).ok_or("bad device id")?;
    if id.is_empty() || id == "default" || id == "default_output" || id == "default_input" {
        return Ok(None);
    }
    if id.chars().any(|c| c.is_control() || c == '|') || id.len() > 256 {
        return Err("invalid device id".into());
    }
    Ok(Some(id))
}

/// Comma-separated escaped application names; `-` clears the list.
fn apps(value: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    if value == "-" {
        return Ok(out); // explicit clear (an empty value cannot travel through `set`)
    }
    for part in value.split(',').filter(|p| !p.is_empty()) {
        let name = crate::library::unescape(part).ok_or("bad application name")?;
        if name.is_empty() || name.chars().any(|c| c.is_control() || c == '|') || name.len() > 128 {
            return Err("invalid application name".into());
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    if out.len() > 4 {
        return Err("at most 4 applications".into());
    }
    Ok(out)
}

fn parse_flag(value: &str) -> Result<bool, String> {
    match value {
        "on" | "true" => Ok(true),
        "off" | "false" => Ok(false),
        _ => Err("expected on or off".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_round_trips() {
        let mut s = Settings::default();
        assert!(s.set("mic", "maybe").is_err());
        assert!(s.set("replay_secs", "4").is_err());
        assert!(s.set("nope", "1").is_err());
        s.set("mic", "on").unwrap();
        s.set("replay_secs", "90").unwrap();
        assert!(s.set("codec", "vp9").is_err() && s.set("fps", "500").is_err());
        s.set("codec", "hevc").unwrap();
        s.set("fps", "60").unwrap();
        let dir = tempfile_dir();
        let file = dir.join("settings");
        s.save(&file).unwrap();
        assert_eq!(Settings::load(&file), s);
        assert!(matches!(s.audio_plan(), Some(AudioPlan::Tracks(t)) if t.len() == 2));
        // A file that only sets the length never decides the audio plan.
        let mut only = Settings::default();
        only.set("replay_secs", "60").unwrap();
        only.save(&file).unwrap();
        assert_eq!(Settings::load(&file).audio_plan(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn devices_and_apps_validate_round_trip_and_build_tracks() {
        let mut s = Settings::default();
        s.set("output_device", "alsa_output.x%7Cy").unwrap_err();
        s.set("output_device", "sink.hdmi").unwrap();
        s.set("input_device", "default_input").unwrap();
        assert_eq!(s.input_device, None);
        s.set("app_audio", "Zen,My%20Game,Zen").unwrap();
        assert_eq!(s.apps, ["Zen", "My Game"]);
        assert!(s.set("app_audio", "a,b,c,d,e").is_err());
        let dir = tempfile_dir();
        let file = dir.join("settings2");
        s.save(&file).unwrap();
        assert_eq!(Settings::load(&file), s);
        // Applications alone decide the plan: system, then one track per app.
        let Some(AudioPlan::Tracks(t)) = s.audio_plan() else { panic!("tracks") };
        assert_eq!(t.len(), 3);
        assert_eq!(t[2].role, TrackRole::Application(AppIdentity("My Game".into())));
        s.set("app_audio", "").unwrap();
        assert_eq!(s.audio_plan(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("sl-settings-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}
