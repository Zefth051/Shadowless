//! User-visible settings owned by Core. UI clients read and change them over IPC.
use contracts::{AudioPlan, AudioTrack, TrackRole};
use std::io;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Record the microphone on its own track (track 2) next to system audio (track 1).
    pub mic: bool,
    pub replay_secs: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self { mic: false, replay_secs: 30 }
    }
}

impl Settings {
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key {
            "mic" => self.mic = parse_flag(value)?,
            "replay_secs" => {
                self.replay_secs = value
                    .parse::<u32>()
                    .ok()
                    .filter(|v| (5..=600).contains(v))
                    .ok_or("replay_secs must be 5..=600")?;
            }
            _ => return Err(format!("unknown setting {key}")),
        }
        Ok(())
    }

    pub fn audio_plan(&self) -> AudioPlan {
        if !self.mic {
            return AudioPlan::Mixed;
        }
        let track = |n: u8, role| AudioTrack { number: n.try_into().unwrap(), role };
        AudioPlan::Tracks(vec![track(1, TrackRole::System), track(2, TrackRole::Microphone)])
    }

    /// Single line, whitespace-delimited `key=value` fields (also the on-disk format).
    pub fn line(&self) -> String {
        format!("mic={} replay_secs={}", if self.mic { "on" } else { "off" }, self.replay_secs)
    }

    fn parse(text: &str) -> Self {
        let mut settings = Self::default();
        for field in text.split_ascii_whitespace() {
            if let Some((k, v)) = field.split_once('=') {
                let _ = settings.set(k, v); // invalid or unknown stored values keep their defaults
            }
        }
        settings
    }

    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).map(|t| Self::parse(&t)).unwrap_or_default()
    }

    /// Atomic replace in the (private) directory that already holds Core's other state.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, format!("{}\n", self.line()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, path)
    }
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
        let dir = tempfile_dir();
        let file = dir.join("settings");
        s.save(&file).unwrap();
        assert_eq!(Settings::load(&file), s);
        assert!(matches!(s.audio_plan(), AudioPlan::Tracks(t) if t.len() == 2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("sl-settings-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}
