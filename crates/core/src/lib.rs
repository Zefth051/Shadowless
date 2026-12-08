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
pub use audio_devices::{
    available_ids as available_audio_ids, catalog as recorder_audio_catalog,
    note_fallback as note_audio_fallback, set_recorder, supports_app_audio as recorder_supports_app_audio,
};
#[cfg(unix)]
pub fn recorder_capture_capabilities(binary: &std::path::Path) -> contracts::CaptureCapabilities {
    let info = audio_devices::probe(binary, "--info");
    gsr_adapter::capture_capabilities(info.as_deref())
}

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

use contracts::{CaptureCapabilities, CaptureConfig, CaptureMode, EffectiveCapture, EventSink, Range};
use std::path::PathBuf;
use std::time::SystemTime;

pub struct MockBackend {
    running: bool,
    mode: CaptureMode,
    events: Option<EventSink>,
    n: u32,
    dir: PathBuf,
    session_output: PathBuf,
    extension: String,
}

impl MockBackend {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            running: false,
            mode: CaptureMode::Replay,
            events: None,
            n: 0,
            session_output: dir.clone(),
            extension: "mp4".into(),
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
        self.session_output.clone_from(&self.dir);
        self.extension = "mp4".into();
        self.running = true;
        Ok(())
    }

    fn capture_capabilities(&self) -> CaptureCapabilities {
        CaptureCapabilities {
            default_source: Some("portal".into()),
            sources: vec!["portal".into(), "focused".into(), "window".into()],
            codecs: ["h264", "hevc", "av1"].map(str::to_owned).into(),
            containers: ["mp4", "mkv"].map(str::to_owned).into(),
            fps: Some(Range { min: 24, max: 120 }),
            video_bitrate_kbps: Some(Range { min: 0, max: 100_000 }),
            video_bitrate_step: 1,
            dimensions: Some(Range { min: 2, max: 8192 }),
            replay_secs: Some(Range { min: 5, max: 900 }),
            editable_output: true,
            ..Default::default()
        }
    }

    fn start_configured(
        &mut self, mode: CaptureMode, audio: &AudioPlan, config: &CaptureConfig,
    ) -> Result<Option<EffectiveCapture>, BackendError> {
        self.start(mode, audio)?;
        let caps = self.capture_capabilities();
        let mut actual = config.clone();
        if !config.source.as_deref().is_some_and(|source| caps.supports_source(source)) {
            actual.source = caps.default_source;
        }
        let fps = caps.fps.unwrap().clamp(config.fps.unwrap_or(30));
        actual.fps = Some(fps);
        if let Some(root) = &config.output_root {
            self.session_output.clone_from(root);
        }
        self.extension = config.container.as_deref().unwrap_or("mp4").into();
        actual.output_root = Some(self.session_output.clone());
        actual.container = Some(self.extension.clone());
        actual.codec.get_or_insert_with(|| "h264".into());
        actual.size_limit_mb = None;
        let mut adjusted = Vec::new();
        if config.source.is_some() && actual.source != config.source { adjusted.push("capture_source"); }
        if config.fps.is_some_and(|v| v != fps) { adjusted.push("fps"); }
        if config.size_limit_mb.is_some_and(|v| v > 0) { adjusted.push("size_limit_mb"); }
        Ok(Some(EffectiveCapture { config: actual, adjusted }))
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        if !self.running {
            return Err(BackendError::NotRunning);
        }
        self.n += 1;
        if let Some(events) = &self.events {
            events(Event::ClipSaved {
                path: self.session_output.join(format!("clip-{}.{}", self.n, self.extension)),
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
