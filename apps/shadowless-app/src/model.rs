use crate::Action;
use shadowless_client::{Capabilities, CaptureState, CoreEvent};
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
    pub replay_attachable: bool,
    pub recording: bool,
    pub paused: bool,
    pub last_event: Option<String>,
    pub error: String,
}

impl Dashboard {
    pub fn connected(&mut self, caps: Capabilities, capture: CaptureState) {
        self.connection = Connection::Connected;
        self.caps = Some(caps);
        self.replay = capture.replay_active;
        self.replay_attachable = capture.replay_active && capture.replay_attachable;
        self.recording = capture.recording_active;
        self.paused = capture.recording_active && capture.paused;
        self.last_event = None;
        self.error.clear();
    }

    pub fn recording_supported(&self) -> bool {
        self.caps.is_some_and(|caps| caps.recording)
    }

    pub fn can_start_combined(&self) -> bool {
        self.caps.is_some_and(|caps| caps.recording && caps.combined)
    }

    pub fn recording_action(&self) -> Option<Action> {
        match (self.replay, self.recording) {
            (false, true) => Some(Action::StopRecording),
            (false, false) if self.recording_supported() => Some(Action::StartRecording),
            (true, recording) if self.can_start_combined() && self.replay_attachable => {
                Some(if recording { Action::DetachRecording } else { Action::AttachRecording })
            }
            _ => None,
        }
    }

    pub fn pause_action(&self) -> Option<Action> {
        if self.recording && !self.replay && self.caps.is_some_and(|caps| caps.recording && caps.pause) {
            Some(if self.paused { Action::Resume } else { Action::Pause })
        } else {
            None
        }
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
            CoreEvent::Replay(on) => {
                self.replay = on;
                if !on {
                    self.replay_attachable = false;
                }
            }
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
            CoreEvent::Interactive(_) | CoreEvent::PortalSelect { .. }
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
            "Per-app audio · {}\nAudio tracks · {}\nGame capture · {}",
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

fn is_video_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["mp4", "mkv", "webm"]
                .iter()
                .any(|video| extension.eq_ignore_ascii_case(video))
        })
}

fn scan_dir_level(directory: &Path, game: &str, clips: &mut Vec<ClipFile>) -> io::Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if file_name.is_empty() || file_name.starts_with('.') {
            continue;
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if game.is_empty() {
                scan_dir_level(&path, &file_name, clips)?;
            }
            continue;
        }
        if !meta.is_file() || !is_video_file(&path) {
            continue;
        }
        #[cfg(windows)]
        if shadowless_core_proto::being_recorded(&path) {
            continue;
        }
        let name = if game.is_empty() {
            file_name.clone()
        } else {
            format!("{game}/{file_name}")
        };
        let mode = mode_of(&file_name);
        clips.push(ClipFile {
            path,
            name,
            game: game.to_owned(),
            mode,
            bytes: meta.len(),
            modified: meta.modified()?,
        });
    }
    Ok(())
}

pub fn scan_clips(directory: &Path) -> io::Result<Vec<ClipFile>> {
    let mut clips = Vec::new();
    scan_dir_level(directory, "", &mut clips)?;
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

    #[cfg(windows)]
    #[test]
    fn a_recording_is_listed_only_once_it_is_closed() {
        let dir = tempfile::tempdir().unwrap();
        let writing = File::create(dir.path().join("Shadowless_Rec_1.mp4")).unwrap();
        File::create(dir.path().join("Shadowless_1.mp4")).unwrap();
        let names = || scan_clips(dir.path()).unwrap().into_iter().map(|clip| clip.name).collect::<Vec<_>>();
        assert_eq!(names(), ["Shadowless_1.mp4"]);
        drop(writing);
        let _playing = File::open(dir.path().join("Shadowless_Rec_1.mp4")).unwrap();
        assert_eq!(names().len(), 2);
    }

    #[test]
    fn recording_actions_follow_backend_caps_and_running_outputs() {
        let mut dashboard = Dashboard::default();
        assert_eq!(dashboard.recording_action(), None);
        dashboard.connected(Capabilities::default(), CaptureState::default());
        assert_eq!(dashboard.recording_action(), None);
        assert_eq!(dashboard.pause_action(), None);
        assert!(!dashboard.can_start_combined());

        dashboard.caps.as_mut().unwrap().recording = true;
        assert_eq!(dashboard.recording_action(), Some(Action::StartRecording));
        assert_eq!(dashboard.pause_action(), None);
        dashboard.capture_event(CoreEvent::Recording(true));
        assert_eq!(dashboard.recording_action(), Some(Action::StopRecording));
        assert_eq!(dashboard.pause_action(), None);

        dashboard.caps.as_mut().unwrap().pause = true;
        assert_eq!(dashboard.pause_action(), Some(Action::Pause));
        dashboard.control_event(CoreEvent::Paused(true));
        assert_eq!(dashboard.pause_action(), Some(Action::Resume));
        dashboard.capture_event(CoreEvent::Recording(false));
        assert_eq!(dashboard.pause_action(), None);

        dashboard.caps.as_mut().unwrap().combined = true;
        assert!(dashboard.can_start_combined());
        dashboard.capture_event(CoreEvent::Replay(true));
        assert_eq!(dashboard.recording_action(), None);
        dashboard.connected(dashboard.caps.unwrap(), CaptureState {
            replay_active: true,
            replay_attachable: true,
            ..CaptureState::default()
        });
        assert_eq!(dashboard.recording_action(), Some(Action::AttachRecording));
        dashboard.capture_event(CoreEvent::Recording(true));
        assert_eq!(dashboard.recording_action(), Some(Action::DetachRecording));
        assert_eq!(dashboard.pause_action(), None);
        dashboard.capture_event(CoreEvent::Recording(false));
        dashboard.caps.as_mut().unwrap().combined = false;
        assert_eq!(dashboard.recording_action(), None);
        dashboard.caps.as_mut().unwrap().combined = true;
        dashboard.capture_event(CoreEvent::Replay(false));
        assert!(!dashboard.replay_attachable);
        assert_eq!(dashboard.recording_action(), Some(Action::StartRecording));
    }

    #[test]
    fn dashboard_applies_capture_flags_and_clip_events_across_connections() {
        let mut dashboard = Dashboard::default();
        assert_eq!(dashboard.connection, Connection::Offline);

        let caps = Capabilities {
            per_app_audio: true,
            dynamic_audio_tracks: Some(6),
            game_capture: false,
            ..Capabilities::default()
        };
        dashboard.connected(caps, CaptureState { replay_active: true, ..CaptureState::default() });
        assert_eq!(dashboard.connection, Connection::Connected);
        assert!(dashboard.replay);
        assert!(dashboard
            .caps_summary()
            .contains("Audio tracks · 6"));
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
        dashboard.connected(caps, CaptureState { recording_active: true, paused: true, ..CaptureState::default() });
        assert!(dashboard.error.is_empty());
        assert!(!dashboard.replay && dashboard.recording);
        assert!(dashboard.paused);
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
        fs::create_dir(dir.path().join("Elden Ring")).unwrap();
        let nested = File::create(dir.path().join("Elden Ring/Replay_boss.mp4")).unwrap();
        nested.set_len(99).unwrap();
        nested.set_times(FileTimes::new().set_modified(mtime(250))).unwrap();
        fs::create_dir(dir.path().join(".hidden")).unwrap();
        fs::write(dir.path().join(".hidden/skip.mp4"), []).unwrap();
        fs::create_dir(dir.path().join("Elden Ring/too-deep")).unwrap();
        fs::write(dir.path().join("Elden Ring/too-deep/skip.mp4"), []).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("old.mp4", dir.path().join("link.mkv")).unwrap();

        let clips = scan_clips(dir.path()).unwrap();
        let names: Vec<_> = clips.iter().map(|clip| clip.name.as_str()).collect();
        assert_eq!(names, ["Elden Ring/Replay_boss.mp4", "a.MKV", "b.webm", "old.mp4"]);
        assert_eq!(clips[0].game, "Elden Ring");
        assert_eq!(clips[0].mode, "Instant Replay");
        assert_eq!(clips[0].bytes, 99);
        assert_eq!(clips[1].game, "");
        assert_eq!(clips[1].bytes, 42);
        assert_eq!(clips[1].modified, mtime(200));
        assert!(scan_clips(&dir.path().join("missing")).unwrap().is_empty());
    }
}
