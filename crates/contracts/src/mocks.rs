use crate::{
    AudioPlan, BackendError, Capabilities, CaptureBackend, CaptureMode, Event, EventSink,
    PermissionKind,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

type Notification = Option<(EventSink, Event)>;

fn emit(notification: Notification) {
    if let Some((sink, event)) = notification {
        sink(event);
    }
}

struct MockSession {
    output_dir: PathBuf,
    mode: Option<CaptureMode>,
    sink: Option<EventSink>,
    clip_count: u64,
}

impl MockSession {
    fn new(output_dir: PathBuf) -> Self {
        Self {
            output_dir,
            mode: None,
            sink: None,
            clip_count: 0,
        }
    }

    fn clip(&mut self) -> Result<Notification, BackendError> {
        if !matches!(
            self.mode,
            Some(CaptureMode::Replay | CaptureMode::RecordingWithReplay)
        ) {
            return Err(BackendError::NotRunning);
        }
        self.clip_count += 1;
        Ok(self.sink.clone().map(|sink| {
            let event = Event::ClipSaved {
                path: self
                    .output_dir
                    .join(format!("clip-{}.mp4", self.clip_count)),
                ts: SystemTime::now(),
            };
            (sink, event)
        }))
    }

    fn stop(&mut self) {
        self.mode = None;
        self.sink = None;
    }
}

/// Simulates fixed OBS track assignments and Windows process-loopback support.
pub struct ObsLike {
    os_build: u32,
    session: MockSession,
}

impl ObsLike {
    pub fn new(os_build: u32, output_dir: impl Into<PathBuf>) -> Self {
        Self {
            os_build,
            session: MockSession::new(output_dir.into()),
        }
    }
}

impl CaptureBackend for ObsLike {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            per_app_audio: self.os_build >= 20348,
            dynamic_audio_tracks: Some(6),
            separate_mic: true,
            game_capture: true,
            replay_in_ram: true,
            simultaneous_record_and_replay: true,
            needs_permission: Vec::new(),
        }
    }

    fn start(&mut self, mode: CaptureMode, audio: &AudioPlan) -> Result<(), BackendError> {
        audio
            .resolve(&self.capabilities())
            .map_err(|_| BackendError::Unsupported)?;
        self.session.mode = Some(mode);
        Ok(())
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        emit(self.session.clip()?);
        Ok(())
    }

    fn stop(&mut self) {
        self.session.stop();
    }

    fn events(&mut self, sink: EventSink) {
        self.session.sink = Some(sink);
    }
}

struct GsrSession {
    session: MockSession,
    kms_granted: bool,
    failing_starts: u32,
    crash_code: i32,
}

/// Controls the simulated KMS grant and injects engine exits from outside the supervisor.
#[derive(Clone)]
pub struct GsrControl(Arc<Mutex<GsrSession>>);

impl GsrControl {
    pub fn grant_kms(&self) {
        self.0.lock().unwrap().kms_granted = true;
    }

    /// Crashes a running engine. Returns whether there was an engine to crash.
    pub fn crash(&self, code: i32) -> bool {
        let sink = {
            let mut gsr = self.0.lock().unwrap();
            if gsr.session.mode.take().is_none() {
                return false;
            }
            gsr.session.sink.take()
        };
        if let Some(sink) = sink {
            sink(Event::Failed(BackendError::EngineCrashed { code }));
        }
        true
    }

    /// Makes the next `count` launches with a valid KMS grant crash during startup.
    pub fn crash_next_starts(&self, count: u32, code: i32) {
        let mut gsr = self.0.lock().unwrap();
        gsr.failing_starts = count;
        gsr.crash_code = code;
    }
}

/// Simulates GSR with dynamic app tracks and a KMS grant required before launch.
pub struct GsrLike {
    inner: Arc<Mutex<GsrSession>>,
}

impl GsrLike {
    pub fn new(output_dir: impl Into<PathBuf>) -> (Self, GsrControl) {
        let inner = Arc::new(Mutex::new(GsrSession {
            session: MockSession::new(output_dir.into()),
            kms_granted: false,
            failing_starts: 0,
            crash_code: 0,
        }));
        (
            Self {
                inner: Arc::clone(&inner),
            },
            GsrControl(inner),
        )
    }
}

impl CaptureBackend for GsrLike {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            per_app_audio: true,
            dynamic_audio_tracks: None,
            separate_mic: true,
            game_capture: false,
            replay_in_ram: true,
            simultaneous_record_and_replay: true,
            needs_permission: vec![PermissionKind::Kms],
        }
    }

    fn start(&mut self, mode: CaptureMode, audio: &AudioPlan) -> Result<(), BackendError> {
        audio
            .resolve(&self.capabilities())
            .map_err(|_| BackendError::Unsupported)?;
        let mut gsr = self.inner.lock().unwrap();
        if !gsr.kms_granted {
            return Err(BackendError::PermissionRequired(PermissionKind::Kms));
        }
        if gsr.failing_starts > 0 {
            gsr.failing_starts -= 1;
            return Err(BackendError::EngineCrashed {
                code: gsr.crash_code,
            });
        }
        gsr.session.mode = Some(mode);
        Ok(())
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        let notification = self.inner.lock().unwrap().session.clip()?;
        emit(notification);
        Ok(())
    }

    fn stop(&mut self) {
        self.inner.lock().unwrap().session.stop();
    }

    fn events(&mut self, sink: EventSink) {
        self.inner.lock().unwrap().session.sink = Some(sink);
    }
}
