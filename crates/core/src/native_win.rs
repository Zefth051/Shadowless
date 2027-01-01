//! Native Windows `CaptureBackend` powered directly by `shadowless-engine-win`
//! (WGC / DXGI + D3D11 + Media Foundation + WASAPI). Zero `.NET`, zero `libobs`.

use contracts::{
    AudioCapabilities, AudioConfig, AudioPlan, BackendError, Capabilities, CaptureBackend,
    CaptureCapabilities, CaptureConfig, CaptureMode, EffectiveCapture, Event, EventSink, Monitor,
    Range, Resolution, WindowsCaptureCapabilities,
};
use shadowless_engine_win::session::{CaptureSession, SaveError, SessionConfig};
use shadowless_engine_win::{display, CaptureMethod, ReplayStorage, VideoCodec};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct WindowsNativeBackend {
    clips_dir: PathBuf,
    session_output: PathBuf,
    temp_root: PathBuf,
    session: Option<CaptureSession>,
    mode: CaptureMode,
    events: Option<EventSink>,
}

impl WindowsNativeBackend {
    pub fn new(clips_dir: PathBuf) -> Self {
        shadowless_engine_win::enable_per_monitor_dpi_awareness();
        let temp_root = std::env::temp_dir().join("shadowless-ring");
        Self {
            session_output: clips_dir.clone(),
            clips_dir,
            temp_root,
            session: None,
            mode: CaptureMode::Replay,
            events: None,
        }
    }

    fn next_clip_path(&self, prefix: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let candidate = self.session_output.join(format!("{prefix}_{secs}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
        let n = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        self.session_output.join(format!("{prefix}_{secs}_{n}.mp4"))
    }

    fn build_session_config(&self, mode: CaptureMode, config: Option<&CaptureConfig>) -> SessionConfig {
        let monitor_id = config
            .and_then(|c| c.source.as_deref())
            .and_then(|s| s.strip_prefix("monitor:"))
            .unwrap_or("")
            .to_owned();
        let method = match config.and_then(|c| c.capture_method.as_deref()) {
            Some("wgc") => CaptureMethod::Wgc,
            Some("dxgi") => CaptureMethod::Dxgi,
            _ => CaptureMethod::Auto,
        };
        let codec = match config.and_then(|c| c.codec.as_deref()) {
            // A recording is fragmented MP4, which Windows only writes with H.264. Reported as adjusted.
            Some("hevc") if mode == CaptureMode::Replay => VideoCodec::Hevc,
            _ => VideoCodec::H264,
        };
        let storage = match (mode, config.and_then(|c| c.replay_storage.as_deref())) {
            (CaptureMode::Replay, Some("ram")) => ReplayStorage::Ram,
            _ => ReplayStorage::Disk,
        };
        let replay_secs = match mode {
            CaptureMode::Recording => 0,
            _ => config.and_then(|c| c.replay_secs).unwrap_or(crate::settings::DEFAULT_REPLAY_SECS).clamp(5, 900),
        };
        let fps = config.and_then(|c| c.fps).unwrap_or(crate::settings::DEFAULT_FPS).clamp(30, 120);
        let bitrate_kbps = config
            .and_then(|c| c.video_bitrate_kbps)
            .filter(|&v| v > 0)
            .unwrap_or(20_000);
        let (system_audio, mic_audio) = config
            .and_then(|c| c.audio.as_ref())
            .map(resolve_audio_flags)
            .unwrap_or((true, true));
        let temp_dir = self.temp_root.join(format!("pid-{}", std::process::id()));
        SessionConfig {
            monitor_id,
            method,
            codec,
            fps,
            bitrate_kbps,
            replay_secs,
            storage,
            cursor: true,
            system_audio,
            mic_audio,
            temp_dir,
            record_to: (mode == CaptureMode::Recording).then(|| self.next_clip_path("Shadowless_Rec")),
        }
    }

    fn start_inner(
        &mut self,
        mode: CaptureMode,
        config: Option<&CaptureConfig>,
    ) -> Result<Option<EffectiveCapture>, BackendError> {
        self.stop();
        if mode == CaptureMode::RecordingWithReplay {
            return Err(BackendError::Unsupported);
        }
        self.session_output = config
            .and_then(|c| c.output_root.clone())
            .unwrap_or_else(|| self.clips_dir.clone());
        self.mode = mode;

        let sc = self.build_session_config(mode, config);
        let sink_warning = self.events.clone();
        let sink_saved = self.events.clone();
        let sink_diag = self.events.clone();
        let sink_err = self.events.clone();
        let session = CaptureSession::start(
            sc.clone(),
            move |msg| {
                if let Some(sink) = &sink_diag {
                    sink(Event::Diagnostic(msg));
                }
            },
            move |msg| {
                if let Some(sink) = &sink_warning {
                    sink(Event::Warning(msg));
                }
            },
            move |path| {
                if let Some(sink) = &sink_saved {
                    sink(Event::ClipSaved { path, ts: SystemTime::now() });
                }
            },
            move |msg| {
                if let Some(sink) = &sink_err {
                    sink(Event::Failed(BackendError::Transient(msg)));
                }
            },
        )
        .map_err(BackendError::Transient)?;

        let actual = CaptureConfig {
            source: Some(format!("monitor:{}", session.info.monitor.id)),
            codec: Some(session.info.codec_actual.clone()),
            container: Some("mp4".into()),
            fps: Some(sc.fps),
            video_bitrate_kbps: Some(sc.bitrate_kbps),
            resolution: Some(Resolution {
                width: session.info.width,
                height: session.info.height,
            }),
            native_resolution: true,
            replay_secs: (mode == CaptureMode::Replay).then_some(sc.replay_secs),
            replay_storage: Some(match sc.storage {
                ReplayStorage::Disk => "disk".into(),
                ReplayStorage::Ram => "ram".into(),
            }),
            output_root: Some(self.session_output.clone()),
            capture_method: Some(session.info.capture_backend.clone()),
            ..Default::default()
        };
        self.session = Some(session);
        Ok(Some(EffectiveCapture {
            config: actual,
            // HEVC in a recording, or a stored codec this engine does not have.
            adjusted: if config.and_then(|c| c.codec.as_deref()).is_some_and(|codec| codec != codec_id(sc.codec)) {
                vec!["codec"]
            } else {
                Vec::new()
            },
        }))
    }
}

fn codec_id(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::Hevc => "hevc",
        VideoCodec::H264 => "h264",
    }
}

/// `NotRunning` makes the supervisor leave the capturing state, so Core and the overlay follow.
fn save_error(error: SaveError) -> BackendError {
    match error {
        SaveError::NotRunning => BackendError::NotRunning,
        SaveError::Failed(reason) => BackendError::Transient(reason),
    }
}

fn resolve_audio_flags(audio: &AudioConfig) -> (bool, bool) {
    let mic = audio.mic_enabled.unwrap_or(true);
    (true, mic)
}

impl CaptureBackend for WindowsNativeBackend {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            per_app_audio: false,
            dynamic_audio_tracks: Some(2),
            engine_info: None,
            separate_mic: true,
            game_capture: false,
            replay_in_ram: true,
            recording: true,
            pause: false,
            simultaneous_record_and_replay: false,
            needs_permission: Vec::new(),
        }
    }

    fn capture_capabilities(&self) -> CaptureCapabilities {
        let monitors = display::list_monitors()
            .into_iter()
            .map(|m| Monitor {
                id: m.id,
                name: format!("{} ({}x{} {}Hz)", m.name, m.width, m.height, m.refresh_hz),
                resolution: Resolution {
                    width: m.width,
                    height: m.height,
                },
                primary: Some(m.primary),
                selectable: true,
            })
            .collect();
        let active = self.session.as_ref().map(|s| &s.info);
        CaptureCapabilities {
            default_source: Some("desktop".into()),
            monitor_capture_method: active.map(|i| i.capture_backend.clone()),
            sources: vec!["desktop".into(), "monitor".into()],
            monitors,
            codecs: vec!["h264".into(), "hevc".into()],
            containers: vec!["mp4".into()],
            fps: Some(Range { min: 30, max: 120 }),
            fps_values: vec![30, 60, 120],
            video_bitrate_kbps: Some(Range {
                min: 0,
                max: 100_000,
            }),
            video_bitrate_step: 1000,
            replay_secs: Some(Range { min: 5, max: 900 }),
            replay_secs_values: Vec::new(), // any length in the range: Settings has a custom duration field
            editable_output: true,
            private_output: false,
            recording: true,
            pause: false,
            combined: false,
            windows: Some(WindowsCaptureCapabilities {
                capture_methods: vec!["auto".into(), "wgc".into(), "dxgi".into()],
                capture_methods_verified: true,
                active_capture_method: active.map(|i| i.capture_backend.clone()),
                encoder_device: active.map(|i| i.adapter_name.clone()),
                active_encoder: active.map(|i| i.encoder_name.clone()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn audio_capabilities(&self) -> Result<AudioCapabilities, BackendError> {
        Ok(self.capabilities().into())
    }

    fn start(&mut self, mode: CaptureMode, _audio: &AudioPlan) -> Result<(), BackendError> {
        self.start_inner(mode, None).map(drop)
    }

    fn start_configured(
        &mut self,
        mode: CaptureMode,
        _audio: &AudioPlan,
        config: &CaptureConfig,
    ) -> Result<Option<EffectiveCapture>, BackendError> {
        self.start_inner(mode, Some(config))
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        let session = self.session.as_ref().ok_or(BackendError::NotRunning)?;
        let path = self.next_clip_path("Shadowless");
        let saved = session.save_clip(path).map_err(save_error)?;
        if let Some(sink) = &self.events {
            sink(Event::ClipSaved {
                path: saved,
                ts: SystemTime::now(),
            });
        }
        Ok(())
    }

    fn set_replay_secs(&mut self, secs: u32) -> Result<(), BackendError> {
        if let Some(session) = &self.session {
            session.set_replay_secs(secs.clamp(5, 900));
        }
        Ok(())
    }

    fn stop(&mut self) {
        let _ = self.stop_with_events();
    }

    fn stop_with_events(&mut self) -> Result<Vec<Event>, BackendError> {
        let Some(session) = self.session.take() else {
            return Ok(Vec::new());
        };
        let Some(recorded) = session.stop() else {
            return Ok(Vec::new());
        };
        if recorded.files.is_empty() {
            return Err(BackendError::Transient(
                recorded.error.unwrap_or_else(|| "no video was captured".into()),
            ));
        }
        let mut events: Vec<_> = recorded
            .files
            .into_iter()
            .map(|path| Event::ClipSaved { path, ts: SystemTime::now() })
            .collect();
        if let Some(error) = recorded.error {
            events.push(Event::Failed(BackendError::Transient(format!("the recording may be incomplete: {error}"))));
        }
        Ok(events)
    }

    fn events(&mut self, sink: EventSink) {
        self.events = Some(sink);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recording_goes_straight_to_an_h264_file_and_a_replay_does_not() {
        let backend = WindowsNativeBackend::new(PathBuf::from("clips"));
        let config = CaptureConfig { codec: Some("hevc".into()), ..Default::default() };
        let recording = backend.build_session_config(CaptureMode::Recording, Some(&config));
        assert_eq!(recording.codec, VideoCodec::H264);
        assert!(recording.record_to.unwrap().starts_with("clips"));
        let replay = backend.build_session_config(CaptureMode::Replay, Some(&config));
        assert_eq!((replay.codec, replay.record_to), (VideoCodec::Hevc, None));
    }

    #[test]
    fn the_settings_shown_while_nothing_is_stored_are_the_ones_captured() {
        let settings = crate::Settings::default();
        let used = WindowsNativeBackend::new(PathBuf::from("clips"))
            .build_session_config(CaptureMode::Replay, Some(&settings.requested_capture()));
        assert_eq!((used.replay_secs, used.fps), (120, 60));
        assert!(settings.line().contains(" replay_secs=120 codec=h264 fps=60 "), "{}", settings.line());
    }
}
