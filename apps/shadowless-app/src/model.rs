use shadowless_client::{Capabilities, CoreEvent};
use std::cmp::Reverse;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum Connection {
    #[default]
    Offline,
    Reconnecting,
    Connected,
}

impl Connection {
    pub fn text(self) -> &'static str {
        match self {
            Self::Offline => "Offline",
            Self::Reconnecting => "Reconnecting",
            Self::Connected => "Connected",
        }
    }
}

#[derive(Clone, Default)]
pub struct Dashboard {
    pub connection: Connection,
    pub caps: Option<Capabilities>,
    pub replay: bool,
    pub recording: bool,
    pub paused: bool,
    pub last_event: Option<String>,
    pub error: String,
}

impl Dashboard {
    pub fn connected(&mut self, caps: Capabilities, replay: bool, recording: bool) {
        self.connection = Connection::Connected;
        self.caps = Some(caps);
        self.replay = replay;
        self.recording = recording;
        self.last_event = None;
        self.error.clear();
    }

    pub fn disconnected(&mut self, connection: Connection, error: String) {
        *self = Self {
            connection,
            error,
            ..Self::default()
        };
    }

    // The overlay feed supplies the initial flags and their subsequent changes.
    // Using one feed for the flags avoids ordering races between the two sockets.
    pub fn capture_event(&mut self, event: CoreEvent) -> bool {
        match event {
            CoreEvent::Replay(on) => self.replay = on,
            CoreEvent::Recording(on) => {
                self.recording = on;
                if !on {
                    self.paused = false;
                }
            }
            _ => return false,
        }
        true
    }

    pub fn control_event(&mut self, event: CoreEvent) -> Option<String> {
        let message = match event {
            CoreEvent::Replay(true) => "Replay started".into(),
            CoreEvent::Replay(false) => "Replay stopped".into(),
            CoreEvent::Recording(true) => "Recording started".into(),
            CoreEvent::Recording(false) => "Recording stopped".into(),
            CoreEvent::Paused(on) => {
                self.paused = on;
                if on { "Recording paused".into() } else { "Recording resumed".into() }
            }
            CoreEvent::ClipSaved { path, text } => {
                let name = path.as_deref().and_then(Path::file_name);
                let message = name.map_or_else(
                    || text.unwrap_or_else(|| "Clip saved".into()),
                    |name| format!("Clip saved · {}", name.to_string_lossy()),
                );
                self.last_event = Some(message.clone());
                return Some(message);
            }
            CoreEvent::MarkerAdded(marker) => format!("Marker added · {:.0} s", marker.t),
            CoreEvent::Error(error) => {
                self.error = format!("Core reported an error: {error}");
                self.error.clone()
            }
            CoreEvent::Other(line) => line,
            CoreEvent::Interactive(_)
            | CoreEvent::AudioCatalogChanged
            | CoreEvent::AudioSource { .. }
            | CoreEvent::ToastOff
            | CoreEvent::LibraryChanged
            | CoreEvent::TrimProgress(_)
            | CoreEvent::TrimDone(_)
            | CoreEvent::TrimFailed(_) => return None,
        };
        self.last_event = Some(message);
        None
    }

    pub fn caps_summary(&self) -> String {
        let Some(caps) = self.caps else {
            return "Core capabilities unavailable".into();
        };
        let available = |value| if value { "Available" } else { "Unavailable" };
        let tracks = caps
            .dynamic_audio_tracks
            .map_or_else(|| "Unavailable".into(), |count| count.to_string());
        format!(
            "Per-app audio · {}\nDynamic audio tracks · {}\nGame capture · {}",
            available(caps.per_app_audio),
            tracks,
            available(caps.game_capture),
        )
    }
}

#[derive(Debug)]
pub struct ClipFile {
    pub path: PathBuf,
    /// Name Core's media commands accept: the path relative to the clips root (`Game/clip.mp4` for game folders).
    pub name: String,
    /// Game folder, empty when unknown/flat.
    pub game: String,
    /// `Recording`, `Instant Replay` or `Clip`.
    pub mode: &'static str,
    pub bytes: u64,
    pub modified: SystemTime,
}

pub fn mode_of(file: &str) -> &'static str {
    let starts = |p: &str| file.get(..p.len()).is_some_and(|s| s.eq_ignore_ascii_case(p));
    if starts("Recording_") { "Recording" } else if starts("Replay_") { "Instant Replay" } else { "Clip" }
}

pub fn scan_clips(directory: &Path) -> io::Result<Vec<ClipFile>> {
    let mut clips = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let video = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                ["mp4", "mkv", "webm"]
                    .iter()
                    .any(|video| extension.eq_ignore_ascii_case(video))
            });
        if !video {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mode = mode_of(&name);
        clips.push(ClipFile {
            path,
            name,
            game: String::new(),
            mode,
            bytes: metadata.len(),
            modified: metadata.modified()?,
        });
    }
    clips.sort_unstable_by(|a, b| {
        (Reverse(a.modified), &a.path).cmp(&(Reverse(b.modified), &b.path))
    });
    Ok(clips)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, FileTimes};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn dashboard_applies_capture_flags_and_clip_events_across_connections() {
        let mut dashboard = Dashboard::default();
        assert_eq!(dashboard.connection, Connection::Offline);

        let caps = Capabilities {
            per_app_audio: true,
            dynamic_audio_tracks: Some(6),
            game_capture: false,
        };
        dashboard.connected(caps, true, false);
        assert_eq!(dashboard.connection, Connection::Connected);
        assert!(dashboard.replay);
        assert!(dashboard
            .caps_summary()
            .contains("Dynamic audio tracks · 6"));
        dashboard.capture_event(CoreEvent::Recording(true));
        dashboard.control_event(CoreEvent::Recording(true));
        assert!(dashboard.recording);
        assert_eq!(dashboard.last_event.as_deref(), Some("Recording started"));

        let toast = dashboard.control_event(CoreEvent::ClipSaved {
            path: Some("clips/first clip.mp4".into()),
            text: None,
        });
        assert_eq!(toast.as_deref(), Some("Clip saved · first clip.mp4"));
        assert_eq!(toast, dashboard.last_event);
        assert!(dashboard.replay);
        dashboard.capture_event(CoreEvent::Replay(false));
        dashboard.capture_event(CoreEvent::Recording(false));
        assert!(!dashboard.replay && !dashboard.recording);

        dashboard.disconnected(Connection::Reconnecting, "Connection lost".into());
        assert_eq!(dashboard.connection, Connection::Reconnecting);
        assert_eq!(dashboard.caps, None);
        assert_eq!(dashboard.error, "Connection lost");
        dashboard.connected(caps, false, true);
        assert!(dashboard.error.is_empty());
        assert!(!dashboard.replay && dashboard.recording);
    }

    #[test]
    fn scans_video_files_newest_first_with_metadata_and_a_stable_tie_break() {
        let dir = tempfile::tempdir().unwrap();
        let mtime = |seconds| UNIX_EPOCH + Duration::from_secs(seconds);
        for (name, modified) in [
            ("old.mp4", mtime(100)),
            ("b.webm", mtime(200)),
            ("a.MKV", mtime(200)),
            ("ignore.txt", mtime(300)),
        ] {
            let file = File::create(dir.path().join(name)).unwrap();
            file.set_len(42).unwrap();
            file.set_times(FileTimes::new().set_modified(modified))
                .unwrap();
        }
        fs::create_dir(dir.path().join("directory.mp4")).unwrap();
        fs::write(dir.path().join("directory.mp4/hidden.mp4"), []).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("old.mp4", dir.path().join("link.mkv")).unwrap();

        let clips = scan_clips(dir.path()).unwrap();
        let names: Vec<_> = clips
            .iter()
            .map(|clip| clip.path.file_name().unwrap())
            .collect();
        assert_eq!(names, ["a.MKV", "b.webm", "old.mp4"]);
        assert_eq!(clips[0].bytes, 42);
        assert_eq!(clips[0].modified, mtime(200));
        assert!(scan_clips(&dir.path().join("missing")).is_err());
    }
}
