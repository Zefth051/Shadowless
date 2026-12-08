//! Headless capture supervisor and local IPC for UI and overlay clients.
#[cfg(unix)]
mod audio_devices;
#[cfg(any(target_os = "linux", windows))]
mod autostart;
#[cfg(any(windows, test))]
mod engine_host;
pub mod game_folders;
#[cfg(windows)]
mod game_windows;
mod ipc;
mod library;
#[cfg(unix)]
mod portal;
#[cfg(any(unix, windows))]
mod presence;
mod private_fs;
mod settings;
mod shortcuts;
#[cfg(target_os = "linux")]
mod shortcuts_linux;
#[cfg(windows)]
mod shortcuts_windows;
mod token_store;
#[cfg(windows)]
mod win_security;

#[cfg(unix)]
pub use audio_devices::{available_ids as available_audio_ids, note_fallback as note_audio_fallback, set_recorder};
pub use contracts::{
    AudioPlan, BackendError, Capabilities, CaptureBackend, EngineHostState, Event, State,
};
#[cfg(windows)]
pub use engine_host::{EngineHostConfig, EngineHostSupervisor};
#[cfg(windows)]
pub use game_windows::foreground_game;
#[cfg(windows)]
pub use ipc::serve_with_engine_host;
pub use ipc::{overlay_socket_path, request, serve, serve_with_audio};
#[cfg(unix)]
pub use ipc::{serve_full, serve_with_library};
#[cfg(unix)]
pub use portal::PortalBackend;
#[cfg(windows)]
pub use presence::Catalog;
#[cfg(unix)]
pub use private_fs::open_existing_private_directory;
pub use settings::Settings;
pub use token_store::RestoreTokenStore;

use contracts::{CaptureMode, EventSink};
use std::path::PathBuf;
use std::time::SystemTime;

pub struct MockBackend {
    running: bool,
    mode: CaptureMode,
    events: Option<EventSink>,
    n: u32,
    dir: PathBuf,
}

impl MockBackend {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            running: false,
            mode: CaptureMode::Replay,
            events: None,
            n: 0,
            dir,
        }
    }
}

impl CaptureBackend for MockBackend {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            per_app_audio: true,
            separate_mic: true,
            simultaneous_record_and_replay: true,
            dynamic_audio_tracks: Some(6),
            ..Capabilities::default()
        }
    }

    fn start(&mut self, mode: CaptureMode, _: &AudioPlan) -> Result<(), BackendError> {
        self.mode = mode;
        self.running = true;
        Ok(())
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        if !self.running {
            return Err(BackendError::NotRunning);
        }
        self.n += 1;
        if let Some(events) = &self.events {
            events(Event::ClipSaved {
                path: self.dir.join(format!("clip-{}.mp4", self.n)),
                ts: SystemTime::now(),
            });
        }
        Ok(())
    }

    fn set_recording(&mut self, on: bool) -> Result<(), BackendError> {
        if !self.running {
            return Err(BackendError::NotRunning);
        }
        if self.mode != CaptureMode::RecordingWithReplay {
            return Err(BackendError::Unsupported);
        }
        if let Some(events) = &self.events {
            events(Event::RecordingChanged(on));
        }
        Ok(())
    }

    fn set_paused(&mut self, paused: bool) -> Result<(), BackendError> {
        if !self.running {
            return Err(BackendError::NotRunning);
        }
        if self.mode != CaptureMode::Recording {
            return Err(BackendError::Unsupported);
        }
        if let Some(events) = &self.events {
            events(Event::PauseChanged(paused));
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.running = false;
    }

    fn events(&mut self, sink: EventSink) {
        self.events = Some(sink);
    }
}

pub fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}
