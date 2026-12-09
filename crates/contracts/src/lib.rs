//! Headless capture contracts. The supervisor owns the engine and publishes events
//! independently of the lifetime of any UI subscriber.

mod audio;
mod capture;
mod groups;
mod mocks;
mod supervisor;

pub use audio::*;
pub use groups::wire as group_wire;
pub use groups::{Compiled, Group, GroupIssue, GroupSet, SourceId, MAX_APPS_PER_GROUP, MAX_GROUPS};
pub use capture::{resolve_value, CaptureCapabilities, CaptureConfig, CaptureRestartRequired, EffectiveCapture, EncoderDetails, Gpu, Monitor, Range, Resolution, WindowsCaptureCapabilities, WindowsGpu};
pub use mocks::{GsrControl, GsrLike, ObsLike};
pub use supervisor::{RecoveryPolicy, Supervisor};

use std::num::NonZeroU8;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub per_app_audio: bool,
    /// Maximum output track number, if advertised by the backend.
    pub dynamic_audio_tracks: Option<u8>,
    pub separate_mic: bool,
    pub game_capture: bool,
    pub replay_in_ram: bool,
    pub simultaneous_record_and_replay: bool,
    /// Permissions this backend can require, including grants already in effect.
    pub needs_permission: Vec<PermissionKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionKind {
    Kms,
    ScreenCastPortal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    Unsupported,
    NotRunning,
    NotRecording,
    RecordingPaused,
    PermissionRequired(PermissionKind),
    EngineCrashed {
        code: i32,
    },
    Transient(String),
    /// A mutation may have completed. Further mutations on this session are unsafe.
    UnknownResult {
        id: i64,
        reason: String,
    },
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("Command is unavailable in this capture mode"),
            Self::NotRunning => f.write_str("Recorder is no longer running"),
            Self::NotRecording => f.write_str("No recording is active"),
            Self::RecordingPaused => f.write_str("Recording paused"),
            Self::PermissionRequired(kind) => write!(f, "Recorder requires {kind:?} permission"),
            Self::EngineCrashed { code } => write!(f, "Recorder exited unexpectedly ({code})"),
            Self::Transient(message) => f.write_str(message),
            Self::UnknownResult { id, reason } => {
                write!(f, "Result of request {id} is unknown: {reason}")
            }
        }
    }
}

impl std::error::Error for BackendError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Stopped,
    Starting,
    Replaying,
    Recording,
    Failed,
    Recovering,
}

/// Connection lifecycle of a supervised engine host, independent of capture state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineHostState {
    Starting,
    Ready {
        pid: u32,
        engine: String,
    },
    /// Waiting to relaunch. The first restart is attempt 1.
    Restarting {
        attempt: u32,
        reason: String,
    },
    Failed {
        reason: String,
    },
}

impl State {
    fn is_capturing(self) -> bool {
        matches!(self, Self::Replaying | Self::Recording)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    Replay,
    Recording,
    RecordingWithReplay,
}

/// Effective outputs, independent of the requested launch mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureState {
    pub replay_active: bool,
    pub recording_active: bool,
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingPosition {
    pub path: PathBuf,
    pub elapsed: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    StateChanged(State),
    ClipSaved { path: PathBuf, ts: SystemTime },
    MarkerAdded { position: RecordingPosition, label: String, index: usize },
    AudioDegraded { reason: AudioDegradation },
    AudioEffective(Option<Box<EffectiveAudio>>),
    /// A backend supplies a new readback, while the supervisor retains session preferences.
    AudioPlanChanged { plan: AudioPlan, fallback: Option<String> },
    AudioCatalogChanged,
    AudioMeters(Vec<AudioMeter>),
    Failed(BackendError),
    RecordingChanged(bool),
    PauseChanged(bool),
    AuthenticationChanged(bool),
    FinalizationProgress,
    CaptureEffective(Option<Box<EffectiveCapture>>),
    Diagnostic(String),
}

/// Stable platform-specific identity, such as an executable path or PipeWire app ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppIdentity(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackRole {
    System,
    Microphone,
    Application(AppIdentity),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrack {
    /// One-based output track number. Multiple sources may share a track.
    pub number: NonZeroU8,
    pub role: TrackRole,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioPlan {
    Mixed,
    Tracks(Vec<AudioTrack>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioDegradation {
    PerAppUnavailable,
    SeparateMicUnavailable,
    TrackLimit { max: u8 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Degraded {
    pub to: AudioPlan,
    pub reason: AudioDegradation,
}

impl AudioPlan {
    /// Resolves the effective plan for this capture session, preserving the saved plan.
    pub fn resolve(&self, capabilities: &Capabilities) -> Result<Self, Degraded> {
        let Self::Tracks(tracks) = self else {
            return Ok(Self::Mixed);
        };
        for track in tracks {
            let reason = match track.role {
                TrackRole::Application(_) if !capabilities.per_app_audio => {
                    Some(AudioDegradation::PerAppUnavailable)
                }
                TrackRole::Microphone if !capabilities.separate_mic => {
                    Some(AudioDegradation::SeparateMicUnavailable)
                }
                _ => capabilities
                    .dynamic_audio_tracks
                    .filter(|&max| track.number.get() > max)
                    .map(|max| AudioDegradation::TrackLimit { max }),
            };
            if let Some(reason) = reason {
                return Err(Degraded {
                    to: Self::Mixed,
                    reason,
                });
            }
        }
        Ok(self.clone())
    }
}

pub type EventSink = Arc<dyn Fn(Event) + Send + Sync>;

/// Backend commands are serialized and must return within a backend-defined bound.
pub trait CaptureBackend: Send + 'static {
    fn capabilities(&self) -> Capabilities;
    fn capture_capabilities(&self) -> CaptureCapabilities {
        CaptureCapabilities::default()
    }
    fn audio_capabilities(&self) -> Result<AudioCapabilities, BackendError> {
        Ok(self.capabilities().into())
    }

    fn audio_catalog(&self) -> Result<Vec<AudioEntry>, BackendError> {
        Err(BackendError::Unsupported)
    }

    /// Prepare the launch controls without changing the user's preferences.
    fn resolve_audio(&self, requested: &AudioConfig, caps: &Capabilities) -> EffectiveAudio {
        requested.resolve(caps, &self.audio_capabilities().unwrap_or_default())
    }

    /// Apply all live controls in one operation. Rejections leave the previous
    /// controls in effect. An uncertain result must fence the session.
    fn update_audio(&mut self, _previous: &AudioConfig, _candidate: &AudioConfig) -> Result<(), BackendError> {
        Err(BackendError::Unsupported)
    }
    /// Start using the saved preferences and report what the backend accepted.
    fn start_configured(
        &mut self,
        mode: CaptureMode,
        audio: &AudioPlan,
        _config: &CaptureConfig,
    ) -> Result<Option<EffectiveCapture>, BackendError> {
        self.start(mode, audio)?;
        Ok(None)
    }
    /// Returns once capture is ready. Receives the resolved runtime audio plan.
    fn start(&mut self, mode: CaptureMode, audio: &AudioPlan) -> Result<(), BackendError>;
    /// Position on the active file's timeline. Paused time is excluded.
    fn recording_position(&mut self) -> Result<Option<RecordingPosition>, BackendError> {
        Err(BackendError::Unsupported)
    }
    /// Saves a replay clip. Report completion through `Event::ClipSaved`.
    fn save_clip(&mut self) -> Result<(), BackendError>;
    /// Start or stop the regular recording inside `CaptureMode::RecordingWithReplay`.
    /// The outcome is reported with `Event::RecordingChanged`.
    fn set_recording(&mut self, _on: bool) -> Result<(), BackendError> {
        Err(BackendError::Unsupported)
    }
    /// Pause or resume a `CaptureMode::Recording` session (`Event::PauseChanged`).
    fn set_paused(&mut self, _paused: bool) -> Result<(), BackendError> {
        Err(BackendError::Unsupported)
    }
    /// Releases any active or partially started session. Safe to call repeatedly.
    fn stop(&mut self);
    /// Installs the sink used by the next launch. Asynchronous producers retain that
    /// launch's sink. Report unexpected exits with `Event::Failed` and live mode
    /// changes with `StateChanged(Replaying)` or `StateChanged(Recording)`.
    fn events(&mut self, sink: EventSink);
}

impl<B: CaptureBackend + ?Sized> CaptureBackend for Box<B> {
    fn capabilities(&self) -> Capabilities {
        (**self).capabilities()
    }

    fn capture_capabilities(&self) -> CaptureCapabilities {
        (**self).capture_capabilities()
    }

    fn audio_capabilities(&self) -> Result<AudioCapabilities, BackendError> {
        (**self).audio_capabilities()
    }

    fn audio_catalog(&self) -> Result<Vec<AudioEntry>, BackendError> {
        (**self).audio_catalog()
    }

    fn resolve_audio(&self, requested: &AudioConfig, caps: &Capabilities) -> EffectiveAudio {
        (**self).resolve_audio(requested, caps)
    }

    fn update_audio(&mut self, previous: &AudioConfig, candidate: &AudioConfig) -> Result<(), BackendError> {
        (**self).update_audio(previous, candidate)
    }

    fn start_configured(
        &mut self,
        mode: CaptureMode,
        audio: &AudioPlan,
        config: &CaptureConfig,
    ) -> Result<Option<EffectiveCapture>, BackendError> {
        (**self).start_configured(mode, audio, config)
    }

    fn start(&mut self, mode: CaptureMode, audio: &AudioPlan) -> Result<(), BackendError> {
        (**self).start(mode, audio)
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        (**self).save_clip()
    }

    fn recording_position(&mut self) -> Result<Option<RecordingPosition>, BackendError> {
        (**self).recording_position()
    }

    fn set_recording(&mut self, on: bool) -> Result<(), BackendError> {
        (**self).set_recording(on)
    }

    fn set_paused(&mut self, paused: bool) -> Result<(), BackendError> {
        (**self).set_paused(paused)
    }

    fn stop(&mut self) {
        (**self).stop();
    }

    fn events(&mut self, sink: EventSink) {
        (**self).events(sink);
    }
}
