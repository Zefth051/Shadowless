//! Headless capture supervisor and local IPC for UI and overlay clients.
#[cfg(unix)]
mod audio_devices;
#[cfg(target_os = "linux")]
mod audio_watch;
#[cfg(any(target_os = "linux", windows))]
mod autostart;
#[cfg(target_os = "linux")]
pub use autostart::reconcile_disabled as reconcile_autostart_disabled;
#[cfg(windows)]
mod native_win;
mod engine_log;
#[cfg(windows)]
pub mod file_manager;
pub mod game_detection;
pub mod game_folders;
pub mod paths;
#[cfg(any(unix, windows))]
pub mod launcher;
#[cfg(windows)]
mod launcher_windows;
#[cfg(windows)]
mod game_windows;
mod health;
mod ipc;
mod library;
#[cfg(windows)]
pub use library::being_recorded;
#[cfg(any(target_os = "linux", windows))]
mod legacy_migration;
#[cfg(any(target_os = "linux", windows))]
mod legacy_migration_windows;
#[cfg(unix)]
mod portal;
/// Records where the portal restore token lives (see `portal::picker_expected`).

/// JSON outcome of the automatic 0.3 migration of this run, served by `migration status`.
static MIGRATION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

#[cfg(any(unix, windows))]
mod presence;
mod private_fs;
mod settings;
mod spool;
/// Spool entry points for the Core binary (the session lifecycle itself stays in this crate).
#[cfg(unix)]
pub fn open_audio_spool(clips_root: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    spool::open_session(clips_root).map(|session| session.env_value().to_path_buf())
}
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
    CaptureCapabilities {
        recording: true,
        pause: true,
        combined: true,
        ..gsr_adapter::capture_capabilities(info.as_deref())
    }
}

#[cfg(unix)]
pub fn recorder_engine_info(binary: &std::path::Path) -> contracts::EngineInfo {
    gsr_adapter::parse_engine_info(audio_devices::probe(binary, "--info").as_deref())
}


pub use contracts::{
    AudioPlan, BackendError, Capabilities, CaptureBackend, Event, State,
};
#[cfg(windows)]
pub use game_windows::foreground_game;
#[cfg(windows)]
pub use ipc::serve_native;
#[cfg(windows)]
pub use native_win::WindowsNativeBackend;
pub use ipc::{overlay_socket_path, request, serve, serve_with_audio};
#[cfg(unix)]
pub use ipc::{serve_full, serve_with_library};
#[cfg(unix)]
pub use portal::PortalBackend;
#[cfg(windows)]
pub use presence::Catalog;
#[cfg(unix)]
pub use private_fs::{open_existing_private_directory, open_user_output_directory};
pub use settings::{Settings, SettingsProfile};
pub use shortcuts::{Trigger as ShortcutTrigger, DEFAULTS as SHORTCUT_DEFAULTS, IDS as SHORTCUT_IDS, KEYS as SHORTCUT_KEYS};
pub use token_store::RestoreTokenStore;

use contracts::{CaptureCapabilities, CaptureConfig, CaptureMode, EffectiveCapture, EventSink, Range};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

pub struct MockBackend {
    running: bool,
    mode: CaptureMode,
    events: Option<EventSink>,
    n: u32,
    dir: PathBuf,
    session_output: PathBuf,
    extension: String,
    recording: Option<MockRecording>,
    windows: Option<contracts::WindowsCaptureCapabilities>,
}

fn sample_windows_capabilities() -> contracts::WindowsCaptureCapabilities {
    let gpu = |tag: &str, name: &str, device: u32, kind: &str, owns: &[&str]| contracts::WindowsGpu {
        id: format!("pci:{tag}:{device:04x}:00000001:{}", "0".repeat(64)), name: name.into(), vendor_id: 0, device_id: device,
        subsystem_id: 1, luid: "0".into(), kind: kind.into(), owns_displays: owns.iter().map(|s| (*s).into()).collect(), selectable: true,
    };
    contracts::WindowsCaptureCapabilities {
        gpus: vec![gpu("8086", "Intel UHD Graphics", 0x9a49, "integrated", &["\\\\.\\DISPLAY1"]), gpu("10de", "NVIDIA GeForce GTX 1650", 0x1f82, "discrete", &[])],
        capture_methods: vec!["auto".into(), "dxgi".into(), "wgc".into()],
        restart_required: contracts::CaptureRestartRequired { gpu: true, capture_method: true },
        ..Default::default()
    }
}

struct MockRecording {
    path: PathBuf,
    elapsed: Duration,
    resumed: Option<Instant>,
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
            recording: None,
            // Development aid for UI checks on Linux: `SHADOWLESS_MOCK_WINDOWS=1` makes the mock advertise sample adapters.
            windows: std::env::var_os("SHADOWLESS_MOCK_WINDOWS").map(|_| sample_windows_capabilities()),
            dir,
        }
    }

    /// Advertise Windows capture capabilities (adapters, methods) like the Windows engine host does.
    pub fn with_windows_capabilities(mut self, windows: contracts::WindowsCaptureCapabilities) -> Self {
        self.windows = Some(windows);
        self
    }
    fn start_file(&mut self) -> Result<(), BackendError> {
        loop {
            self.n += 1;
            let path = self.session_output.join(format!("recording-{}.{}", self.n, self.extension));
            if shadowless_media::marker_sidecar_path(&path).exists() {
                continue;
            }
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => {
                    self.recording = Some(MockRecording {
                        path,
                        elapsed: Duration::ZERO,
                        resumed: Some(Instant::now()),
                    });
                    return Ok(());
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(BackendError::Transient(e.to_string())),
            }
        }
    }

    fn start_mode(&mut self, mode: CaptureMode) -> Result<(), BackendError> {
        self.mode = mode;
        self.recording = None;
        if mode == CaptureMode::Recording {
            self.start_file()?;
        }
        self.running = true;
        Ok(())
    }
}

impl CaptureBackend for MockBackend {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            per_app_audio: true,
            separate_mic: true,
            recording: true,
            pause: true,
            simultaneous_record_and_replay: true,
            dynamic_audio_tracks: Some(6),
            ..Capabilities::default()
        }
    }

    fn start(&mut self, mode: CaptureMode, _: &AudioPlan) -> Result<(), BackendError> {
        self.session_output.clone_from(&self.dir);
        self.extension = "mp4".into();
        self.start_mode(mode)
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
            recording: true,
            pause: true,
            combined: true,
            windows: self.windows.clone(),
            ..Default::default()
        }
    }

    fn start_configured(
        &mut self, mode: CaptureMode, _: &AudioPlan, config: &CaptureConfig,
    ) -> Result<Option<EffectiveCapture>, BackendError> {
        let caps = self.capture_capabilities();
        let mut actual = config.clone();
        if !config.source.as_deref().is_some_and(|source| caps.supports_source(source)) {
            actual.source = caps.default_source;
        }
        let fps = caps.fps.unwrap().clamp(config.fps.unwrap_or(30));
        actual.fps = Some(fps);
        self.session_output.clone_from(config.output_root.as_ref().unwrap_or(&self.dir));
        self.extension = config.container.as_deref().unwrap_or("mp4").into();
        actual.output_root = Some(self.session_output.clone());
        actual.container = Some(self.extension.clone());
        actual.codec.get_or_insert_with(|| "h264".into());
        actual.size_limit_mb = None;
        let mut adjusted = Vec::new();
        if config.source.is_some() && actual.source != config.source { adjusted.push("capture_source"); }
        if config.fps.is_some_and(|v| v != fps) { adjusted.push("fps"); }
        if config.size_limit_mb.is_some_and(|v| v > 0) { adjusted.push("size_limit_mb"); }
        self.start_mode(mode)?;
        Ok(Some(EffectiveCapture { config: actual, adjusted }))
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        if !self.running {
            return Err(BackendError::NotRunning);
        }
        self.n += 1;
        let path = self.session_output.join(format!("clip-{}.{}", self.n, self.extension));
        let _ = std::fs::write(&path, b"mock");
        if let Some(events) = &self.events {
            events(Event::ClipSaved {
                path,
                ts: SystemTime::now(),
            });
        }
        Ok(())
    }

    fn recording_position(&mut self) -> Result<Option<contracts::RecordingPosition>, BackendError> {
        Ok(self.recording.as_ref().map(|file| contracts::RecordingPosition {
            path: file.path.clone(),
            elapsed: file.elapsed + file.resumed.map_or(Duration::ZERO, |start| start.elapsed()),
        }))
    }

    fn set_recording(&mut self, on: bool) -> Result<(), BackendError> {
        if !self.running {
            return Err(BackendError::NotRunning);
        }
        if self.mode != CaptureMode::RecordingWithReplay {
            return Err(BackendError::Unsupported);
        }
        if on == self.recording.is_some() {
            return Ok(());
        }
        if on {
            self.start_file()?;
        } else {
            self.recording = None;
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
        let file = self.recording.as_mut().ok_or(BackendError::NotRunning)?;
        if paused {
            if let Some(start) = file.resumed.take() {
                file.elapsed += start.elapsed();
            }
        } else {
            file.resumed.get_or_insert_with(Instant::now);
        }
        if let Some(events) = &self.events {
            events(Event::PauseChanged(paused));
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.running = false;
        self.recording = None;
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

/// Tests that hold session locks (flock) or spawn processes serialise here: a forked child shares its parent's
/// lock descriptors until it execs, which would make a concurrent lock attempt report "active".
#[cfg(test)]
pub(crate) fn test_serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SERIAL.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod checkout_guard {
    /// A test binary reused from another worktree still carries that worktree's path (BUILD_INTEGRITY_040.md).
    #[test]
    fn test_binary_was_built_from_this_checkout() {
        let running = std::env::var("CARGO_MANIFEST_DIR").expect("run the tests through cargo");
        assert_eq!(env!("CARGO_MANIFEST_DIR"), running, "stale test binary built from another checkout");
    }
}
