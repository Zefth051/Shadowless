//! Headless capture contracts. The supervisor owns the engine and publishes events
//! independently of the lifetime of any UI subscriber.

mod audio;
mod audio_mode;
mod capture;
mod groups;
mod mocks;
mod overlays;
mod supervisor;

pub use audio::*;
pub use audio_mode::*;
pub use groups::wire as group_wire;
pub use groups::{Compiled, Group, GroupIssue, GroupSet, SourceId, MAX_APPS_PER_GROUP, MAX_GROUPS};
pub use capture::{resolve_value, CaptureCapabilities, CaptureConfig, CaptureRestartRequired, EffectiveCapture, EncoderDetails, Gpu, Monitor, Range, Resolution, WindowsCaptureCapabilities, WindowsGpu};
pub use mocks::{GsrControl, GsrLike, ObsLike};
pub use overlays::{OverlayLayer, OverlayScene, OVERLAY_FRAME_LIMIT};
pub use supervisor::{launch_audio_spool, probing_capture_launch, with_launch_audio_spool, AudioSpoolLaunch, CaptureLaunch, RecoveryPolicy, Supervisor};

/// Input Overlay is disabled for 0.4.0. Keep any saved input preferences for later builds.
pub const INPUT_OVERLAY: bool = false;

use std::num::NonZeroU8;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub per_app_audio: bool,
    /// The backend's legacy static track limit. GSR reports its dynamic cap in EngineInfo.
    pub dynamic_audio_tracks: Option<u8>,
    pub engine_info: Option<EngineInfo>,
    pub separate_mic: bool,
    pub game_capture: bool,
    pub replay_in_ram: bool,
    pub recording: bool,
    /// Standalone recording can pause and resume.
    pub pause: bool,
    pub simultaneous_record_and_replay: bool,
    /// Permissions this backend can require, including grants already in effect.
    pub needs_permission: Vec<PermissionKind>,
}

/// Recorder-reported Shadowless extensions. A successful stock probe has no contract version.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineInfo {
    pub probed: bool,
    pub contract_version: Option<u32>,
    pub recording_position: bool,
    pub dynamic_audio: bool,
    pub max_apps: Option<u8>,
    pub audio_manifest: bool,
    pub audio_overflow: bool,
    pub audio_spool_commit: bool,
    pub live_gain: bool,
    pub mic_hotplug: bool,
    /// `shadowless_audio_ready|1`: a dynamic session acknowledges startup (`shadowless-audio-ready`).
    pub audio_ready: bool,
    /// `shadowless_audio_terminal_inventory|1`: every recording and replay save ends with a terminal inventory.
    pub terminal_inventory: bool,
    /// `shadowless_audio_commit_cleanup|1`: the manifest carries a durable publication receipt and the engine
    /// retires `commit.json` itself.
    pub commit_cleanup: bool,
    pub capture_overlays: bool,
}

impl EngineInfo {
    pub fn dynamic_problem(&self) -> Option<&'static str> {
        match (self.probed, self.contract_version, self.dynamic_audio, self.max_apps) {
            (false, ..) => Some("EngineProbeUnavailable"),
            (_, None, ..) => Some("DynamicAudioContractMissing"),
            (_, Some(version), ..) if version != 1 => Some("DynamicAudioContractUnsupported"),
            (_, _, false, _) => Some("DynamicAudioUnavailable"),
            (_, _, true, None | Some(0)) => Some("DynamicAudioLimitUnavailable"),
            _ if !self.audio_manifest => Some("DynamicAudioManifestUnavailable"),
            _ if !self.audio_overflow => Some("DynamicAudioOverflowUnavailable"),
            _ if !self.audio_spool_commit => Some("DynamicAudioSpoolCommitUnavailable"),
            // Without a startup acknowledgement and a terminal inventory, Core can neither confirm a dynamic session
            // nor verify what a save contains, so such an engine is never admitted as dynamic-capable.
            _ if !self.audio_ready => Some("DynamicAudioReadyUnavailable"),
            _ if !self.terminal_inventory => Some("DynamicAudioInventoryUnavailable"),
            _ => None,
        }
    }

    pub fn supports_live_gain(&self) -> bool {
        self.probed && self.contract_version == Some(1) && self.live_gain
    }

    pub fn dynamic_tracks(&self) -> Option<u8> {
        self.dynamic_problem().is_none().then_some(self.max_apps).flatten()
    }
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
    /// The active replay session accepts recording attachment and detachment.
    pub replay_attachable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingPosition {
    pub path: PathBuf,
    pub elapsed: Duration,
}

#[derive(Debug, Clone, PartialEq)]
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
    /// Capture goes on, but the user should know.
    Warning(String),
    RecordingChanged(bool),
    PauseChanged(bool),
    AuthenticationChanged(bool),
    /// The retry backoff expired. The IPC owner must prepare the overlay before relaunching.
    DialogRecoveryReady(u64),
    FinalizationProgress,
    /// A successful recording IPC reply. Stream count is present only when
    /// the adapter also received a matching engine finalization report.
    AudioRecordingCommitted { spool: PathBuf, path: PathBuf, streams: Option<u32>, inventory: Option<Box<TerminalInventory>> },
    DynamicAudio(DynamicAudioEvent),
    CaptureEffective(Option<Box<EffectiveCapture>>),
    Diagnostic(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DynamicAudioEvent {
    SpoolOpened(PathBuf),
    App { name: String, game: bool },
    AppFailed { name: String, reason: String },
    Overflow { name: String },
    Finalized { path: PathBuf, streams: u32 },
    FinalizeFailed { path: PathBuf },
    Microphone { available: bool, source: String },
    Degraded { reason: &'static str },
    /// Positive startup acknowledgement of a dynamic session (engine contract `shadowless_audio_ready|1`).
    Ready { mode: ReadyMode, spool: PathBuf },
    /// Terminal result of a recording or replay save (engine contract `shadowless_audio_terminal_inventory|1`).
    Terminal(Box<TerminalInventory>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyMode {
    Replay,
    Both,
    Recording,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalKind {
    Recording,
    Replay,
}

/// Bounds of a parsed inventory; larger inventories are rejected, never truncated.
pub const TERMINAL_MAX_STEMS: usize = 66;
pub const TERMINAL_MAX_OMITTED: usize = 66;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalStem {
    /// Zero-based output stream index.
    pub index: u32,
    pub title: String,
    pub spool: Option<PathBuf>,
    pub packets: u64,
    pub duration_us: u64,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalInventory {
    pub kind: TerminalKind,
    pub path: Option<PathBuf>,
    /// Successful output streams including video; zero on failure.
    pub streams: u32,
    pub success: bool,
    pub reason: Option<String>,
    pub stems: Vec<TerminalStem>,
    pub omitted: Vec<(String, String)>,
    pub additional_omissions: u64,
}

impl TerminalInventory {
    /// Whether an omission entry is a non-fatal per-application route warning on a replay save.
    /// Synthetic router-wide entries (such as `"PipeWire route history"`) remain fatal.
    pub fn is_app_route_warning(title: &str, reason: &str) -> bool {
        reason == "route-unavailable" && title != "PipeWire route history"
    }

    /// Whether this inventory has any non-fatal per-application route warnings.
    pub fn has_route_warnings(&self) -> bool {
        self.omitted.iter().any(|(title, reason)| Self::is_app_route_warning(title, reason))
    }

    /// Whether this inventory positively confirms `path` with `streams` output streams: success, no fatal
    /// omission, every expected stem included with packets, unique indexes inside the stream count.
    /// For `TerminalKind::Replay`, per-application `route-unavailable` omissions are non-fatal warnings so
    /// one missing app route does not discard valid video and healthy audio tracks.
    pub fn confirms(&self, kind: TerminalKind, path: &std::path::Path, streams: u32) -> Result<(), &'static str> {
        if self.kind != kind || self.path.as_deref() != Some(path) {
            return Err("TerminalInventoryForAnotherOutput");
        }
        if !self.success || self.reason.is_some() {
            return Err("TerminalInventoryReportsFailure");
        }
        let has_fatal_omission = self.additional_omissions != 0
            || match kind {
                TerminalKind::Replay => self
                    .omitted
                    .iter()
                    .any(|(title, reason)| !Self::is_app_route_warning(title, reason)),
                TerminalKind::Recording => !self.omitted.is_empty(),
            };
        if has_fatal_omission {
            return Err("TerminalInventoryOmitsSources");
        }
        if self.streams != streams || self.streams == 0 || self.stems.len() >= self.streams as usize {
            return Err("TerminalInventoryStreamCountMismatch");
        }
        let mut seen = std::collections::BTreeSet::new();
        for stem in &self.stems {
            if stem.status != "included" || stem.packets == 0 || stem.index == 0 || stem.index >= streams || !seen.insert(stem.index) {
                return Err("TerminalInventoryStemInvalid");
            }
        }
        Ok(())
    }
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
    /// Update the scene on the capture owner without restarting the encoder.
    fn update_overlays(&mut self, _scene: &OverlayScene) -> Result<(), BackendError> {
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
    /// Updates the live replay buffer window in seconds (pruning immediately if active).
    fn set_replay_secs(&mut self, _secs: u32) -> Result<(), BackendError> {
        Ok(())
    }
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
    /// Like `stop`, but reports whether the session's output was finalized. A recorder that cannot confirm its file
    /// returns `Err`; callers (shutdown above all) must not treat that as a clean stop. The session is released either way.
    fn stop_finalized(&mut self) -> Result<(), BackendError> {
        self.stop();
        Ok(())
    }
    /// Terminal events produced while stopping. The caller can finish the committed output before shutdown.
    fn stop_with_events(&mut self) -> Result<Vec<Event>, BackendError> {
        self.stop_finalized().map(|()| Vec::new())
    }
    /// Installs the sink used by the next launch. Asynchronous producers retain that
    /// launch's sink. Report unexpected exits with `Event::Failed` and live mode
    /// changes with `StateChanged(Replaying)` or `StateChanged(Recording)`.
    fn events(&mut self, sink: EventSink);
}

impl<B: CaptureBackend + ?Sized> CaptureBackend for Box<B> {
    fn stop_with_events(&mut self) -> Result<Vec<Event>, BackendError> {
        (**self).stop_with_events()
    }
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

    fn update_overlays(&mut self, scene: &OverlayScene) -> Result<(), BackendError> {
        (**self).update_overlays(scene)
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

    fn set_replay_secs(&mut self, secs: u32) -> Result<(), BackendError> {
        (**self).set_replay_secs(secs)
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

    fn stop_finalized(&mut self) -> Result<(), BackendError> {
        (**self).stop_finalized()
    }

    fn events(&mut self, sink: EventSink) {
        (**self).events(sink);
    }
}
