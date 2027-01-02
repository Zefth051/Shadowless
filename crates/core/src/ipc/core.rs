use super::overlay::{self, Input, Overlay, CLIP_SAVED, TOAST_OFF};
#[cfg(target_os = "linux")]
use crate::audio_watch::{AudioWatch, CatalogDiff, Sample};
use crate::rss_kb;
use crate::settings::{ClipWhileRecording, Settings};
#[cfg(target_os = "linux")]
use crate::shortcuts_linux::Shortcuts;
#[cfg(windows)]
use crate::shortcuts_windows::Shortcuts;
use contracts::{
    AudioDegradation, AudioPlan, CaptureBackend, CaptureMode, EffectiveAudio, Event, GroupSet, RecoveryPolicy, State,
    Supervisor, TrackRole,
};
use shadowless_media::{AudioLayout, LayoutGroup, LayoutStream};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const LINE_LIMIT: usize = 4096;
const TOAST_DURATION: Duration = Duration::from_millis(2500);
/// Replay on launch starts on the launcher's `launch-ready` (sent after its readiness probe was answered), or after
/// this long when no launcher started Core.
const LAUNCH_REPLAY_FALLBACK: Duration = Duration::from_secs(10);
/// After `launch-ready`, how long the launch replay waits for the dashboard's subscription at most.
const LAUNCH_REPLAY_ARMED_FALLBACK: Duration = Duration::from_secs(30);
const OUTPUT_QUEUE: usize = 32;
const INBOX_QUEUE: usize = 64;

#[path = "audio.rs"]
mod audio;

#[path = "audio_layout.rs"]
mod audio_layout;

#[path = "capture.rs"]
mod capture;

#[cfg(target_os = "linux")]
#[path = "input.rs"]
mod input;

#[path = "dialog.rs"]
mod dialog;

#[path = "markers.rs"]
mod markers;

#[cfg(any(target_os = "linux", windows))]
#[path = "update.rs"]
mod update;

#[path = "media.rs"]
mod media;

#[path = "recovery.rs"]
mod recovery;

pub(super) fn request_io(mut stream: impl Read + Write, line: &str) -> io::Result<String> {
    writeln!(stream, "{line}")?;
    let mut reply = String::new();
    if BufReader::new(stream).read_line(&mut reply)? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Core closed the connection",
        ));
    }
    Ok(reply.trim().into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Feed {
    Control,
    Overlay,
}

pub(super) struct Client {
    feed: Feed,
    dialog_listener: bool,
    /// The overlay process (it says hello); the UI listens to the overlay feed too but cannot keep a tray icon for itself.
    shows_tray: bool,
    subscribed: bool,
    capture_subscribed: bool,
    audio_subscribed: bool,
    /// Nonzero only while this connection owns an active shortcut capture.
    shortcut_capture: u64,
    audio_catalog: Option<Vec<contracts::AudioEntry>>,
    output: SyncSender<String>,
    pending_lines: VecDeque<DeferredCommand>,
    /// Disconnects when this client's writer thread has finished (every queued frame written or abandoned).
    written: Receiver<()>,
}

enum DeferredCommand {
    Line(String),
    CancelAcknowledged,
}

type ClientId = u64;

pub(super) enum Message {
    Connected(ClientId, Client),
    Disconnected(ClientId),
    Line(ClientId, String),
    Backend(Event),
    #[cfg(target_os = "linux")]
    AudioCatalog(Sample),
    TrimProgress(u8),
    ChapterFailed(String),
    AudioLayoutUnavailable { path: std::path::PathBuf, reason: String },
    ClipFinalized { path: std::path::PathBuf, publish: bool, groups_fallback: bool },
    /// Linux Groups: combining a long capture's audio tracks before it is published.
    FinalizeProgress { path: std::path::PathBuf, percent: u8 },
    MediaFinished {
        kind: media::Kind,
        result: Result<String, String>,
        recovery_changed: bool,
        library_changed: bool,
    },
    ListenerFailed(io::Error),
    /// A global shortcut fired (action id).
    Shortcut(String),
    /// A peripheral input edge (allowlisted id only) for the live overlay.
    #[cfg(target_os = "linux")]
    InputEdge { generation: u64, id: String, down: bool },
    /// The polkit-gated input access setup finished.
    #[cfg(target_os = "linux")]
    InputAccessDone { outcome: shadowless_input::AccessOutcome, removing: bool },
}

/// Keys whose values name a device, an application or a window: a diagnostics report keeps only their count/shape.
/// How long a shutdown waits for replay saves the backend already accepted.
const SAVE_DRAIN: Duration = Duration::from_secs(10);

pub(super) type Inbox = SyncSender<Message>;

pub(super) fn attach_io<W: Write + Send + 'static>(
    reader: impl Read + Send + 'static,
    mut writer: W,
    feed: Feed,
    inbox: Inbox,
    shutdown: impl FnOnce(W) + Send + 'static,
) -> io::Result<[thread::JoinHandle<()>; 2]> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let (output, frames) = mpsc::sync_channel::<String>(OUTPUT_QUEUE);
    let (writing, written) = mpsc::channel::<()>();
    let writer = thread::Builder::new().spawn(move || {
        let _writing = writing;
        for mut frame in frames {
            frame.push('\n');
            if writer.write_all(frame.as_bytes()).is_err() {
                break;
            }
        }
        shutdown(writer);
    })?;
    let reader = thread::Builder::new().spawn(move || {
        let client = Client {
            feed,
            dialog_listener: false, shows_tray: false,
            subscribed: false,
            capture_subscribed: false,
            audio_subscribed: false,
            shortcut_capture: 0,
            audio_catalog: None,
            output,
            pending_lines: VecDeque::new(),
            written,
        };
        if inbox.send(Message::Connected(id, client)).is_ok() {
            let _ = read_client(reader, id, &inbox);
            let _ = inbox.send(Message::Disconnected(id));
        }
    })?;
    Ok([reader, writer])
}

fn read_client(stream: impl Read, id: ClientId, inbox: &Inbox) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        reader
            .by_ref()
            .take(contracts::OVERLAY_FRAME_LIMIT as u64)
            .read_until(b'\n', &mut line)?;
        // An export carries the path of every audio file added in Compose.
        if (line.len() > LINE_LIMIT && !line.starts_with(b"capture-overlays set ") && !line.starts_with(b"trim "))
            || line.last() != Some(&b'\n') {
            return Ok(());
        }
        if let Ok(line) = std::str::from_utf8(&line) {
            if inbox
                .send(Message::Line(
                    id,
                    line.trim_end_matches(['\r', '\n']).to_owned(),
                ))
                .is_err()
            {
                return Ok(());
            }
        }
    }
}

#[derive(Clone, Copy)]
enum PendingAudioStart {
    Capture(CaptureMode),
    Recording,
}

/// One owner orders snapshots, backend updates, and client input. Client writes never block it.
pub(super) struct Core {
    advanced_app_audio: bool,
    /// The Windows engine: a capture keeps the settings it started with and has no live audio controls.
    pub(super) native_engine: bool,
    pending_device_audio: Option<PendingAudioStart>,
    supervisor: Supervisor,
    audio: AudioPlan,
    settings: Settings,
    last_audio_frame: Option<String>,
    capture_layout: Option<CaptureLayout>,
    observed_audio: Option<audio_layout::RecordedAudio>,
    clip_layout_issues: audio::AudioNotices,
    #[cfg(target_os = "linux")]
    audio_spool: Arc<Mutex<capture::AudioSpool>>,
    /// Degradations already announced; a restart with the same condition stays quiet.
    audio_notified: Vec<String>,
    #[cfg(any(unix, windows))]
    presence: Option<crate::presence::Presence>,
    #[cfg(any(target_os = "linux", windows))]
    shortcuts: Option<Shortcuts>,
    paused: bool,
    /// Focused known game (for per-game clip folders); `None` = not available.
    game_detector: Option<Box<dyn Fn() -> Option<String> + Send>>,
    /// Structured game-identity detector (for `game-identity` IPC and manual overrides).
    shared_game_detector: Option<crate::game_detection::SharedGameDetector>,
    settings_path: Option<std::path::PathBuf>,
    #[cfg(any(target_os = "linux", windows))]
    control_socket: Option<std::path::PathBuf>,
    /// Windows: the UI closed itself to free memory (or is about to). The overlay process shows its tray icon from this frame.
    #[cfg(windows)]
    tray_frame: Option<String>,
    /// It was told that it can close, and has not been seen gone yet.
    #[cfg(windows)]
    app_closing: bool,
    clips_dir: Option<std::path::PathBuf>,
    default_clips_dir: Option<std::path::PathBuf>,
    output_override: Option<std::path::PathBuf>,
    // Cache the backend's output validation policy so library refreshes never probe the recorder.
    output_override_private: Option<bool>,
    inbox: Receiver<Message>,
    sender: Inbox,
    clients: HashMap<ClientId, Client>,
    #[cfg(target_os = "linux")]
    audio_watch: Option<AudioWatch>,
    /// When to look for the game again (see `poll_game`).
    #[cfg(windows)]
    game_poll: Option<Instant>,
    media: media::Workers,
    chapters: Option<markers::ChapterWorker>,
    /// Replay saves the backend accepted whose clip Core has not filed yet (terminal = `ClipSaved`/`Failed`).
    saves_in_flight: usize,
    /// A shutdown waiting for accepted saves to reach a terminal state: (requester, give-up deadline).
    quitting: Option<(ClientId, Instant)>,
    /// Replay on launch starts here, after Core already answers: the start can wait on the portal picker (no stored
    /// grant yet, e.g. the first 0.4 launch) and must not outlast the launcher's start deadline.
    launch_replay: Option<Instant>,
    /// The launcher finished probing (`launch-ready`): the launch replay starts once the dashboard subscribed, so it
    /// sees the portal-select event and its startup requests are not stuck behind the picker.
    launch_armed: bool,
    marked_recordings: Arc<Mutex<HashSet<std::path::PathBuf>>>,
    finalizing_layouts: Arc<Mutex<HashSet<std::path::PathBuf>>>,
    recovery_session: shadowless_media::recovery::RecoverySession,
    recovery_roots: HashSet<std::path::PathBuf>,
    overlay: Overlay,
    dialog: dialog::Dialog,
    deferred: VecDeque<Message>,
    published: u64,
    /// Saved clips that could not be filed under their game folder: their toast says they stayed in the main folder.
    unfiled: std::collections::HashSet<std::path::PathBuf>,
    /// Timestamped, bounded record of engine audio events and capture outcomes.
    engine_log: crate::engine_log::EngineLog,
    #[cfg(target_os = "linux")]
    input: Option<input::InputService>,
    #[cfg(any(target_os = "linux", windows))]
    update: update::UpdateService,
}

/// Settings for the support report, fail-closed: allowlisted keys with enum or number values are shown; chosen
/// sources, devices, apps, rules and paths only say `<set>`; any other key is only counted.
pub(super) fn report_settings(line: &str) -> String {
    const SHOWN: [&str; 28] = ["audio_mode", "mic_noise_suppression", "communications_audio", "system_gain", "system_mute", "mic_gain", "mic_boost_db", "mic", "replay_secs", "codec", "fps", "autostart", "presence", "clip_while_recording",
        "recovery_retention", "isolate_apps", "game_folders", "audio_routing", "container", "capture_method",
        "video_bitrate_kbps", "resolution", "replay_on_launch", "system_audio", "mic_mute", "audio_codec",
        "audio_bitrate_kbps", "quality"];
    const CHOSEN: [&str; 11] = ["capture_source", "capture_gpu", "output_device", "input_device", "app_audio",
        "app_audio_disabled", "audio_routes", "audio_groups", "audio_rules", "audio_app_choices", "output_root"];
    let enum_like = |v: &str| (1..=16).contains(&v.len())
        && v.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.'));
    let (mut out, mut other) = (Vec::new(), 0);
    for field in line.split_ascii_whitespace() {
        match field.split_once('=') {
            Some((key, value)) if SHOWN.contains(&key) && enum_like(value) => out.push(field.to_owned()),
            Some(("output_device" | "input_device", "default")) => out.push(field.to_owned()),
            Some((key, _)) if SHOWN.contains(&key) || CHOSEN.contains(&key) || key.starts_with("shortcut_") => out.push(format!("{key}=<set>")),
            _ => other += 1,
        }
    }
    if other > 0 {
        out.push(format!("other_fields={other}"));
    }
    out.join(" ")
}

/// The audio state's shape for the support report: top-level booleans and numbers (Core's own keys), and only the
/// size of every string, list or object, whose contents can name apps, devices, files or reasons.
pub(super) fn audio_summary(state: &serde_json::Value) -> String {
    use serde_json::Value;
    let Value::Object(map) = state else { return "<…>".into() };
    map.iter().map(|(key, value)| match value {
        Value::Bool(_) | Value::Number(_) | Value::Null => format!("{key}={value}"),
        Value::Array(list) => format!("{key}=[{}]", list.len()),
        Value::Object(inner) => format!("{key}={{{}}}", inner.len()),
        Value::String(mode) if key == "audio_mode" && contracts::AudioMode::parse(mode).is_some() => format!("{key}={mode}"),
        Value::String(_) => format!("{key}=<…>"),
    }).collect::<Vec<_>>().join(" ")
}

/// The error's variant name only (`Transient`, `EngineCrashed`, ...): variant payloads can carry free text.
fn error_kind(error: &contracts::BackendError) -> String {
    format!("{error:?}").split(['(', ' ', '{']).next().unwrap_or_default().to_owned()
}

fn audio_ack_required(error: &contracts::BackendError) -> bool {
    matches!(error, contracts::BackendError::Transient(reason) if reason == contracts::AUDIO_EXCLUSIONS_ACK_REQUIRED)
}

impl Core {
    pub(super) fn new(
        backend: Box<dyn CaptureBackend>,
        audio: AudioPlan,
    ) -> io::Result<(Self, Inbox)> {
        #[cfg(target_os = "linux")]
        let audio_spool = Arc::new(Mutex::new(capture::AudioSpool::default()));
        #[cfg(target_os = "linux")]
        let launch = Some(Box::new(capture::ArcAudioSpool(audio_spool.clone())) as Box<dyn contracts::CaptureLaunch>);
        #[cfg(not(target_os = "linux"))]
        let launch = None;
        let supervisor = Supervisor::with_capture_launch(
            backend,
            RecoveryPolicy {
                max_attempts: 3,
                initial_delay: Duration::from_millis(250),
                max_delay: Duration::from_secs(2),
            },
            launch,
        );
        let (inbox, messages) = mpsc::sync_channel(INBOX_QUEUE);
        let events = supervisor.subscribe();
        let relay = inbox.clone();
        thread::Builder::new().spawn(move || {
            for event in events {
                if relay.send(Message::Backend(event)).is_err() {
                    break;
                }
            }
        })?;
        Ok((
            Self {
                advanced_app_audio: contracts::ADVANCED_APP_AUDIO,
                native_engine: false,
                pending_device_audio: None,
                supervisor,
                audio,
                settings: Settings::default(),
                last_audio_frame: None,
                capture_layout: None,
                observed_audio: None,
                clip_layout_issues: Default::default(),
                #[cfg(target_os = "linux")]
                audio_spool,
                audio_notified: Vec::new(),
                #[cfg(any(unix, windows))]
                presence: None,
                #[cfg(any(target_os = "linux", windows))]
                shortcuts: None,
                paused: false,
                game_detector: None,
                shared_game_detector: None,
                settings_path: None,
                #[cfg(any(target_os = "linux", windows))]
                control_socket: None,
                #[cfg(windows)]
                tray_frame: None,
                #[cfg(windows)]
                app_closing: false,
                clips_dir: None,
                default_clips_dir: None,
                output_override: None,
                output_override_private: None,
                inbox: messages,
                sender: inbox.clone(),
                clients: HashMap::new(),
                #[cfg(target_os = "linux")]
                audio_watch: crate::audio_devices::recorder().map(|binary| {
                    AudioWatch::new(move || crate::audio_devices::discover_catalog(binary, true))
                }),
                #[cfg(windows)]
                game_poll: None,
                media: media::Workers::default(),
                chapters: None,
                saves_in_flight: 0,
                quitting: None,
                launch_replay: None,
                launch_armed: false,
                marked_recordings: Arc::default(),
                finalizing_layouts: Arc::default(),
                recovery_session: Default::default(),
                recovery_roots: HashSet::new(),
                overlay: Overlay::default(),
                dialog: dialog::Dialog::default(),
                deferred: VecDeque::new(),
                published: 0,
                unfiled: Default::default(),
                engine_log: Default::default(),
                #[cfg(target_os = "linux")]
                input: contracts::INPUT_OVERLAY.then(|| input::InputService::new(
                    inbox.clone(),
                    &std::env::current_exe().ok().and_then(|exe| exe.parent().map(|p| p.to_path_buf())).unwrap_or_default(),
                )),
                #[cfg(any(target_os = "linux", windows))]
                update: update::UpdateService::production(),
            },
            inbox,
        ))
    }

    /// Persist UI-editable settings at `path` and apply the stored ones now.
    /// Discord presence worker; it follows the `presence` setting and capture state.
    #[cfg(any(unix, windows))]
    pub(super) fn with_presence(mut self, presence: crate::presence::Presence) -> Self {
        presence.set_enabled(self.settings.presence == Some(true));
        self.presence = Some(presence);
        self
    }

    #[cfg(any(unix, windows))]
    pub(super) fn with_settings_path(mut self, path: std::path::PathBuf) -> Self {
        #[cfg(any(target_os = "linux", windows))]
        match Settings::preserve_if_damaged(&path) {
            Ok(copy) => {
                if let Some(copy) = copy {
                    eprintln!("shadowless-core: settings did not parse; kept a copy at {}", copy.display());
                }
                if let Err(error) = crate::legacy_migration::migrate_audio_modes_on_start(&path) {
                    eprintln!("shadowless-core: could not convert the previous audio layout: {error}");
                }
            }
            Err(error) => eprintln!("shadowless-core: could not keep a copy of damaged settings: {error}"),
        }
        self.settings = Settings::load(&path);
        self.settings_path = Some(path);
        #[cfg(target_os = "linux")]
        self.sync_input_settings();
        self
    }

    #[cfg(any(target_os = "linux", windows))]
    pub(super) fn with_control_socket(mut self, socket: std::path::PathBuf) -> Self {
        self.control_socket = Some(socket);
        self
    }

    pub(super) fn stage_audio_update(
        &self, settings: &Settings, fields: &[(&str, &str)],
    ) -> io::Result<Option<crate::settings::StagedSettings>> {
        if "settings ".len() + settings.line().len() >= LINE_LIMIT {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "settings exceed the protocol line limit"));
        }
        self.settings_path.as_deref().map(|path| Settings::stage_audio_fields(path, fields)).transpose()
    }

    /// Global shortcuts (portal session + Hyprland binds) for `app_id`; opt-in so tests never touch the desktop.
    #[cfg(any(target_os = "linux", windows))]
    pub(super) fn with_shortcuts(mut self, app_id: &str) -> Self {
        let sender = self.sender.clone();
        self.shortcuts = Some(Shortcuts::start(app_id, &self.settings.shortcuts, move |id| {
            let _ = sender.send(Message::Shortcut(id.to_owned()));
        }));
        self
    }

    pub(super) fn with_game_detector(mut self, detect: impl Fn() -> Option<String> + Send + 'static) -> Self {
        self.game_detector = Some(Box::new(detect));
        self
    }

    pub(super) fn with_shared_game_detector(mut self, detector: crate::game_detection::SharedGameDetector) -> Self {
        let for_folders = detector.clone();
        self.shared_game_detector = Some(detector);
        self.game_detector = Some(Box::new(move || for_folders.detect_display_name()));
        self
    }

    #[cfg(target_os = "linux")]
    fn sync_input_settings(&mut self) {
        let layout = self.settings.look.get("input_layout").map_or("none", String::as_str).to_owned();
        let sidecar = self.settings.look.get("input_sidecar").is_some_and(|v| v == "on");
        if let Some(input) = &mut self.input {
            let released = input.configure(&layout, sidecar);
            for id in released {
                self.publish_input_edge(&id, false);
            }
        }
    }

    /// Grant/revoke: release the compositor surfaces before starting the polkit job.
    #[cfg(target_os = "linux")]
    fn input_access(&mut self, job: impl FnOnce(&mut input::InputService) -> (std::collections::BTreeSet<String>, Result<(), String>)) -> Result<String, contracts::BackendError> {
        if self.input.is_none() {
            return Err(contracts::BackendError::Transient("input is unavailable".into()));
        }
        self.begin_dialog(None)?;
        let (released, result) = job(self.input.as_mut().unwrap());
        for id in released {
            self.publish_input_edge(&id, false);
        }
        if let Err(error) = result {
            self.end_dialog("failed");
            return Err(contracts::BackendError::Transient(error));
        }
        Ok("ok".into())
    }

    #[cfg(target_os = "linux")]
    fn publish_input_edge(&mut self, id: &str, down: bool) {
        self.broadcast(Feed::Overlay, &format!(r#"{{"ev":"input","id":"{id}","down":{down}}}"#));
    }

    #[cfg(target_os = "linux")]
    fn input_edge(&mut self, generation: u64, id: &str, down: bool) {
        if self.input.as_mut().is_some_and(|input| input.accept_edge(generation, id, down)) {
            self.publish_input_edge(id, down);
        }
    }

    /// Tells the input service whether a capture runs (and its mode), so it can follow the sidecar rules.
    #[cfg(target_os = "linux")]
    fn sync_input_capture(&mut self, started: Option<CaptureMode>) {
        let state = self.supervisor.capture_state().ok();
        let (active, recording) = state.map_or((false, false), |s| (s.replay_active || s.recording_active, s.recording_active));
        let buffer = self.settings.replay_secs.unwrap_or(60);
        if let Some(input) = &mut self.input {
            input.capture_changed(active, recording, buffer);
            if let Some(mode) = started {
                input.capture_started(mode == CaptureMode::Recording);
            }
        }
    }

    /// `<clip>.inputs.json` next to a finished clip; a failure is only logged and never affects the clip.
    #[cfg(target_os = "linux")]
    fn write_input_sidecar(&self, clip: &std::path::Path) {
        let recording = clip.file_name().is_some_and(|name| name.to_string_lossy().starts_with("Video"));
        if let Some(input) = &self.input {
            let _ = input.write_clip(clip, recording);
        }
    }

    /// Sanitized support bundle (README, capability report, recent Core log). Never contains clips or settings files.
    fn export_diagnostics(&self, dest: &std::path::Path) -> Result<(), contracts::BackendError> {
        let mut report = vec![
            format!("Shadowless {} (Core {})", shadowless_update::build_label(), env!("CARGO_PKG_VERSION")),
            format!("platform {} {}", std::env::consts::OS, std::env::consts::ARCH),
            format!("capture state {}", shadowless_diagnostics::strip_quoted(&format!("{:?}", self.supervisor.state()))),
        ];
        match self.supervisor.capabilities() {
            Ok(caps) => report.push(format!("capabilities {caps:?}")),
            Err(error) => report.push(format!("capabilities unavailable: {}", error_kind(&error))),
        }
        #[cfg(windows)]
        report.extend(shadowless_engine_win::capture::system_report());
        #[cfg(windows)]
        if let Ok(cap_caps) = self.supervisor.capture_capabilities() {
            if let Some(w) = cap_caps.windows {
                if !w.gpus.is_empty() {
                    let names: Vec<String> = w.gpus.iter().map(|g| format!("{} ({})", g.name, g.kind)).collect();
                    report.push(format!("gpus [{}]", names.join("; ")));
                }
                if let Some(active) = w.active_capture_method {
                    report.push(format!("active_capture_method={active}"));
                }
            }
        }
        if let Ok(state) = self.supervisor.capture_state() {
            report.push(format!("replay_active={} recording_active={}", state.replay_active, state.recording_active));
        }
        report.push(format!("settings {}", report_settings(&self.settings.line())));
        // Audio and input state explain most capture/recovery reports; device and application identifiers are dropped.
        match self.audio_state() {
            Ok(state) => report.push(format!("audio {}", audio_summary(&state))),
            Err(error) => report.push(format!("audio unavailable: {}", error_kind(&error))),
        }
        report.extend(self.engine_log.latest().map(|facts| format!("latest {facts}")));
        #[cfg(target_os = "linux")]
        if let Some(input) = &self.input {
            let mut status: serde_json::Value = serde_json::from_str(&input.status_json()).unwrap_or_default();
            // `detail` is a free-text error message; `source` already says what kind of failure it is.
            if let Some(detail) = status.get_mut("detail").filter(|d| d.as_str().is_some_and(|d| !d.is_empty())) {
                *detail = "<…>".into();
            }
            report.push(format!("input {status}"));
        }
        let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default();
        let host = std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).unwrap_or_default();
        // Every folder Core knows to be private: a path at or below one never leaves the machine, whatever its spelling.
        let layout = crate::paths::current();
        let roots: Vec<String> = ["HOME", "USERPROFILE", "XDG_RUNTIME_DIR"].iter().filter_map(|name| std::env::var(name).ok())
            .chain([self.clips_dir.as_deref(), self.settings.output_root.as_deref(), self.settings_path.as_deref().and_then(std::path::Path::parent)]
                .into_iter().flatten().map(|path| path.to_string_lossy().into_owned()))
            .chain(layout.iter().flat_map(|layout| [&layout.config_dir, &layout.state_dir, &layout.cache_dir]).map(|path| path.to_string_lossy().into_owned()))
            .chain(self.recovery_roots.iter().map(|path| path.to_string_lossy().into_owned()))
            .collect();
        let roots: Vec<&str> = roots.iter().map(String::as_str).collect();
        let entries = shadowless_diagnostics::build_entries(&report, &shadowless_diagnostics::recent_lines(), &[&user, &host], &roots);
        shadowless_diagnostics::write_bundle(dest, &entries).map_err(|e| contracts::BackendError::Transient(format!("could not write the diagnostics bundle: {}", e.kind())))
    }

    /// With `game_folders` on (default), moves a just-saved clip into `<clips>/<game>/` (or `<clips>/Desktop/`
    /// when no game is detected); any failure keeps the clip where it is.
    fn file_clip(&mut self, path: std::path::PathBuf) -> std::path::PathBuf {
        if self.settings.game_folders == Some(false) || self.media.editing() {
            return path;
        }
        let Some(clips) = &self.clips_dir else { return path };
        let game = self
            .game_detector
            .as_ref()
            .and_then(|detect| detect())
            .unwrap_or_else(|| "Desktop".to_owned());
        let result = (|| -> Result<_, shadowless_media::MediaError> {
            let history = self.recovery_config().open(clips)?.list()?;
            Ok(crate::game_folders::file_into_game_folder(clips, &path, &game, |candidate| {
                history.iter().any(|entry| {
                    // Case-insensitive everywhere: a case-insensitive volume (Windows, macOS-like Linux mounts) must not hand a new
                    // save the name an older recovery version is bound to. Over-matching only skips a free name.
                    entry.original_path.to_string_lossy().to_lowercase() == candidate.to_string_lossy().to_lowercase()
                })
            })?)
        })();
        match result {
            Ok(moved) => moved,
            Err(err) => {
                shadowless_diagnostics::notice!("Shadowless: could not file the clip under its game folder: {err}");
                self.unfiled.insert(path.clone());
                path
            }
        }
    }

    /// Folder served by the library and media commands.
    /// True when the stored settings contain an explicit shortcut.
    #[cfg(windows)]
    pub(super) fn has_stored_shortcuts(&self) -> bool {
        self.settings.shortcuts.iter().any(Option::is_some)
    }

    pub(super) fn with_clips_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.default_clips_dir = Some(dir.clone());
        self.clips_dir = Some(dir);
        self
    }

    pub(super) fn change_setting(&mut self, key: &str, value: &str) -> Result<String, contracts::BackendError> {
        if matches!(key, "device_audio_ack" | "capture_overlays") {
            return Err(contracts::BackendError::Unsupported);
        }
        if matches!(key, "capture_source" | "capture_gpu" | "capture_method" | "container" | "video_bitrate_kbps" | "resolution" | "replay_on_launch" | "output_root")
            || (key == "fps" && value.parse::<u32>().is_ok_and(|fps| fps > 144))
        {
            self.apply_capture(&[(key, value)]).map_err(capture::ApplyError::into_backend)?;
            return Ok("ok".into());
        }
        // The native Windows engine: nothing it does not offer may be stored through this command either.
        if self.native_engine && crate::settings::CAPTURE_KEYS.contains(&key) {
            self.apply_capture(&[(key, value)]).map_err(capture::ApplyError::into_backend)?;
            return Ok("ok".into());
        }
        if crate::settings::AUDIO_KEYS.contains(&key) {
            self.apply_audio(&[(key, value)]).map_err(audio::ApplyError::into_backend)?;
            return Ok("ok".into());
        }
        let mut next = self.settings.clone();
        next.set(key, value)
            .map_err(contracts::BackendError::Transient)?;
        #[cfg(any(unix, windows))]
        if let (true, Some(presence)) = (key == "presence", &self.presence) {
            presence.set_enabled(next.presence == Some(true));
        }
        #[cfg(any(target_os = "linux", windows))]
        if key == "autostart" {
            let staged = self.stage_settings(&next).map_err(|e| contracts::BackendError::Transient(e.to_string()))?;
            crate::autostart::apply_with_settings(next.autostart == Some(true), || {
                staged.map_or(Ok(()), crate::settings::StagedSettings::commit)
            }).map_err(contracts::BackendError::Transient)?;
        } else {
            self.persist_settings(&next).map_err(|e| contracts::BackendError::Transient(e.to_string()))?;
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        self.persist_settings(&next).map_err(|e| contracts::BackendError::Transient(e.to_string()))?;
        #[cfg(any(target_os = "linux", windows))]
        if let (true, Some(shortcuts)) = (crate::shortcuts::KEYS.contains(&key), &self.shortcuts) {
            shortcuts.set(&next.shortcuts);
        }
        let look_changed = crate::settings::LOOK_KEYS.contains(&key) || key == "replay_secs";
        self.settings = next;
        #[cfg(target_os = "linux")]
        if key.starts_with("input_") {
            self.sync_input_settings();
        }
        if look_changed {
            let config = self.overlay_config();
            self.broadcast(Feed::Overlay, &config);
        }
        Ok("ok".into())
    }

    #[cfg(test)]
    pub(super) fn run(self) -> io::Result<u64> {
        self.run_until_shutdown(None)
    }

    pub(super) fn run_until_shutdown(mut self, shutdown: Option<&AtomicBool>) -> io::Result<u64> {
        self.load_output_policy();
        match markers::ChapterWorker::start(
            self.media.tools.clone(), self.sender.clone(),
            Arc::clone(&self.marked_recordings), Arc::clone(&self.finalizing_layouts),
        ) {
            Ok(worker) => {
                for root in self.clips_dir.iter().chain(
                    self.default_clips_dir.iter().filter(|root| Some(*root) != self.clips_dir.as_ref()),
                ) {
                    let _ = worker.jobs.send(markers::ChapterJob::Recover(root.clone()));
                }
                self.chapters = Some(worker);
            }
            Err(err) => shadowless_diagnostics::notice!("Shadowless: could not start the chapter worker: {err}"),
        }
        self.sweep_media_staging_on_start();
        self.sweep_recovery_on_start();
        if self.settings.replay_on_launch == Some(true) {
            self.launch_replay = Some(Instant::now() + LAUNCH_REPLAY_FALLBACK);
        }
        let result = self.receive(shutdown);
        self.media.cancel();
        let _ = self.stop_capture_with_layout();
        if let Some(worker) = &self.chapters {
            worker.cancel.cancel();
        }
        // The acknowledgement is sent only after every worker was joined and the Recovery Store sessions ended, so a
        // client that sees "bye" knows nothing is still finalising (and must not kill the process before that).
        let ack = match &result {
            Ok(Some(id)) => self.clients.remove(id),
            _ => None,
        };
        let recovery = self.recovery_config();
        // Release workers posting a completion before joining them at shutdown.
        drop(self.inbox);
        #[cfg(target_os = "linux")]
        if let Some(watch) = &mut self.audio_watch {
            watch.join();
        }
        self.media.join();
        if let Some(worker) = self.chapters.take() {
            drop(worker.jobs);
            let _ = worker.thread.join();
        }
        recovery.end_sessions(self.recovery_roots);
        if let Some(client) = ack {
            let _ = client.output.try_send(capture::bounded_frame("bye".into()));
            // The process may exit as soon as this returns: let the writer drain "bye" first. Dropping the only
            // sender ends its loop; bounded, since a stalled client must not hold up the exit.
            drop(client.output);
            let _ = client.written.recv_timeout(Duration::from_secs(2));
        }
        result.map(|_| self.published)
    }

    /// First step of a client-requested shutdown. The capture is stopped and its result checked BEFORE anything is
    /// cancelled: a recording that could not be finalized must not become a successful quit. Accepted replay saves are
    /// drained (bounded) so their clips are filed. `Some(id)` = proceed with the exit now.
    fn begin_quit(&mut self, id: ClientId) -> Option<ClientId> {
        if self.dialog.active() {
            self.reply(id, format!("err {}", dialog::busy()));
            return None;
        }
        if self.quitting.is_some() { return None; }   // repeated request: the first one is still being settled
        if let Err(error) = self.stop_capture_with_layout() {
            self.reply(id, format!("err Recording could not be finalized: {}", error.to_string().replace(['\r', '\n'], " ")));
            return None;
        }
        if self.saves_in_flight == 0 { return Some(id); }
        self.quitting = Some((id, Instant::now() + SAVE_DRAIN));
        None
    }

    /// Completes or abandons a shutdown that waited for accepted saves.
    fn settle_quit(&mut self) -> Option<ClientId> {
        let (id, give_up) = self.quitting?;
        if self.saves_in_flight == 0 {
            self.quitting = None;
            return Some(id);
        }
        if Instant::now() >= give_up {
            self.quitting = None;
            self.saves_in_flight = 0;
            self.reply(id, "err A replay save was accepted but never reported its clip; nothing was closed".into());
        }
        None
    }

    /// Keeps the detector aware of the game in front while capturing, so a clip saved from the dashboard or after
    /// Alt+Tab is still filed under it. Returns when to look again.
    #[cfg(windows)]
    pub(super) fn poll_game(&mut self, now: Instant) -> Option<Instant> {
        if !self.native_engine || self.settings.game_folders == Some(false)
            || matches!(self.supervisor.state(), State::Stopped | State::Failed)
        {
            self.game_poll = None;
            return None;
        }
        if self.game_poll.is_none_or(|due| due <= now) {
            if let Some(detect) = &self.game_detector {
                detect();
            }
            self.game_poll = Some(now + Duration::from_secs(5));
        }
        self.game_poll
    }

    fn receive(&mut self, shutdown: Option<&AtomicBool>) -> io::Result<Option<ClientId>> {
        while !shutdown_requested(shutdown) {
            if let Some(id) = self.settle_quit() { return Ok(Some(id)); }
            #[cfg(windows)]
            if self.quitting.is_none() {
                self.check_app_gone();
            }
            if !self.dialog.active() {
                if let Some(generation) = self.dialog.recovery.take() {
                    self.recover_with_dialog(generation);
                }
            }
            let now = Instant::now();
            if self.launch_replay.is_some_and(|due| due <= now) {
                self.launch_replay = None;
                if self.quitting.is_none() {
                    if let Err(error) = self.start_capture_with_layout(CaptureMode::Replay) {
                        if !audio_ack_required(&error) {
                            self.overlay_toast("error", "Could not start Instant Replay", &error.to_string());
                            shadowless_diagnostics::notice!("Shadowless: replay on launch: {error}");
                        }
                    }
                }
                continue;
            }
            if self.overlay.toast_until.is_some_and(|deadline| deadline <= now) {
                self.overlay.toast_until = None;
                self.broadcast(Feed::Overlay, TOAST_OFF);
            }
            let deadline = self.overlay.toast_until;
            #[cfg(target_os = "linux")]
            let deadline = deadline.into_iter().chain(self.audio_poll_deadline(now)).min();
            #[cfg(windows)]
            let deadline = deadline.into_iter().chain(self.poll_game(now)).min();
            // OS handlers only set an atomic flag. Keep idle receive interruptible.
            let deadline = deadline
                .into_iter()
                .chain(shutdown.map(|_| now + Duration::from_millis(50)))
                .chain(self.quitting.map(|(_, give_up)| give_up))
                .chain(self.launch_replay)
                .min();
            let message = if let Some(message) = self.deferred.pop_front() {
                message
            } else {
                match deadline {
                    Some(deadline) => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        match self.inbox.recv_timeout(remaining) {
                            Ok(message) => message,
                            Err(RecvTimeoutError::Timeout) => continue,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    None => match self.inbox.recv() {
                        Ok(message) => message,
                        Err(_) => break,
                    },
                }
            };

            if shutdown_requested(shutdown) {
                break;
            }
            match message {
                Message::Connected(id, client) => self.connect_client(id, client),
                Message::Disconnected(id) => self.disconnect_client(id),
                Message::Line(id, line) => match self.clients.get(&id).map(|client| client.feed) {
                    Some(Feed::Overlay) => self.overlay_input(id, &line),
                    Some(Feed::Control) if line == "quit" => {
                        if let Some(id) = self.begin_quit(id) { return Ok(Some(id)); }
                    }
                    // Decided here, on the single thread that admits and tracks every media job, so no client can slip a
                    // Replace/Restore/export in between a caller's "is anything running?" check and this shutdown.
                    Some(Feed::Control) if line == "quit-if-idle" => {
                        if self.media.editing() {
                            self.reply(id, "err busy An export, Replace or Restore is still running".into());
                        } else if let Some(id) = self.begin_quit(id) {
                            return Ok(Some(id));
                        }
                    }
                    Some(Feed::Control) if self.media.pending(id) => {
                        // A deferred reply must precede later replies to this client.
                        let command = if line.trim_ascii() == "cancel-trim" {
                            self.media.cancel_trim();
                            DeferredCommand::CancelAcknowledged
                        } else {
                            DeferredCommand::Line(line)
                        };
                        let client = self.clients.get_mut(&id).unwrap();
                        if client.pending_lines.len() < OUTPUT_QUEUE {
                            client.pending_lines.push_back(command);
                        } else {
                            self.clients.remove(&id);
                            self.media.disconnected(id);
                        }
                    }
                    Some(Feed::Control) => self.control_input(id, &line),
                    None => {}
                },
                Message::Backend(event) => self.publish_backend(event),
                Message::AudioLayoutUnavailable { path, reason } => {
                    // The file is kept and listed; the user is told it does not hold what the recorder reported.
                    if reason == audio_layout::INVENTORY_MISMATCH {
                        self.overlay_toast("error", "Replay audio incomplete", "The saved clip does not match the recorder's audio report. It was kept.");
                    }
                    self.layout_issue(&path, &reason);
                }
                Message::ClipFinalized { path, publish: true, groups_fallback } => self.publish_saved_clip(path, groups_fallback),
                Message::ClipFinalized { publish: false, .. } => self.broadcast(Feed::Control, "event library-changed"),
                Message::FinalizeProgress { path, percent } => {
                    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                    let key = format!("finalize:{}", path.display());
                    self.overlay_toast_keyed("export", &format!("Finishing clip: combining audio tracks {percent}%"), &name, &key);
                }
                #[cfg(target_os = "linux")]
                Message::AudioCatalog(sample) => {
                    if let Some(watch) = &mut self.audio_watch {
                        let diff = watch.finish(Instant::now(), sample);
                        self.publish_audio_catalog_diff(diff);
                    }
                }
                Message::TrimProgress(percent) => {
                    self.broadcast(Feed::Control, &format!("event trim-progress {percent}"));
                }
                Message::ChapterFailed(reason) => self.broadcast(
                    Feed::Control,
                    &format!("event chapters-failed {}", reason.replace(['\r', '\n'], " ")),
                ),
                Message::MediaFinished { kind, result, recovery_changed, library_changed } => {
                    let id = self.finish_media(kind, result, recovery_changed, library_changed);
                    while !self.media.pending(id) {
                        let Some(line) = self
                            .clients
                            .get_mut(&id)
                            .and_then(|c| c.pending_lines.pop_front())
                        else {
                            break;
                        };
                        match line {
                            DeferredCommand::Line(line) => self.control_input(id, &line),
                            DeferredCommand::CancelAcknowledged => self.reply(id, "ok".into()),
                        }
                    }
                }
                Message::Shortcut(id) => self.shortcut_action(&id),
                #[cfg(target_os = "linux")]
                Message::InputEdge { generation, id, down } => {
                    self.input_edge(generation, &id, down);
                }
                #[cfg(target_os = "linux")]
                Message::InputAccessDone { outcome, removing } => {
                    self.end_dialog("done");
                    if let Some(input) = &mut self.input {
                        let released = input.access_finished(&outcome, removing);
                        for id in released {
                            self.publish_input_edge(&id, false);
                        }
                    }
                    self.broadcast(Feed::Control, &input::access_event(&outcome));
                }
                Message::ListenerFailed(err) => return Err(err),
            }
        }
        Ok(None)
    }

    #[cfg(target_os = "linux")]
    fn audio_poll_deadline(&mut self, now: Instant) -> Option<Instant> {
        let watch = self.audio_watch.as_mut()?;
        let active = matches!(self.supervisor.state(), State::Replaying | State::Recording)
            // The resident dashboard is always subscribed, so a subscription alone must not keep discovery polling:
            // only a running capture or a visible dashboard needs fresh sources.
            || self.overlay.interactive;
        let deadline = watch.deadline(now, active)?;
        if deadline <= now {
            let sender = self.sender.clone();
            watch.start(now, move |sample| {
                let _ = sender.send(Message::AudioCatalog(sample));
            });
            return watch.deadline(now, active);
        }
        Some(deadline)
    }

    #[cfg(target_os = "linux")]
    fn publish_audio_catalog_diff(&mut self, diff: CatalogDiff) {
        if diff.is_empty() {
            return;
        }
        self.invalidate_audio_catalog();
        self.broadcast(Feed::Control, "event audio-catalog-changed");

        // GSR can retry an interrupted direct stream for the same device id. Presence
        // alone cannot confirm that samples resumed. If the mic stays silent after
        // reconnecting, check its level and restart capture manually when convenient.
        for (state, entries) in [("missing", diff.removed), ("present", diff.added)] {
            for entry in entries {
                if entry.kind == contracts::AudioEntryKind::Input && entry.id != "default_input" {
                    let id = crate::settings::escape(&entry.id);
                    self.broadcast(Feed::Control, &format!("event audio-source device={id} state={state}"));
                }
            }
        }
    }

    fn invalidate_audio_catalog(&mut self) {
        for client in self.clients.values_mut() {
            client.audio_catalog = None;
        }
    }

    fn shortcut_action(&mut self, id: &str) {
        if self.dialog.active() && id != "toggle-overlay" {
            return;
        }
        let captures: Vec<_> = self.clients.values().filter_map(|c| (c.shortcut_capture != 0).then_some(c.shortcut_capture)).collect();
        if !captures.is_empty() && !self.dialog.active() {
            // The OS can consume a registered shortcut before the focused widget sees it.
            if let Some(slot) = crate::shortcuts::IDS.iter().position(|known| *known == id) {
                let trigger = &crate::shortcuts::effective(&self.settings.shortcuts)[slot];
                if !trigger.is_empty() {
                    for capture in captures {
                        self.broadcast(Feed::Control, &format!("event shortcut-captured {capture} {trigger}"));
                    }
                }
            }
            return;
        }
        let result = match id {
            "save-replay" => {
                let res = self.request_save();
                self.log_capture_command("save", &res);
                res
            }
            "marker" => self.add_marker("").map(drop),
            "toggle-capture" if self.overlay.replay || self.overlay.recording => self.stop_capture_with_layout(),
            "toggle-capture" => self.start_capture_with_layout(CaptureMode::Replay),
            "pause-recording" => self.supervisor.set_paused(!self.paused),
            "toggle-overlay" => {
                self.set_interactive(!self.overlay.interactive);
                Ok(())
            }
            "toggle-mic" if self.native_engine && self.settings.mic == Some(false) => {
                // Neither "muted" nor "active" would be true.
                self.overlay_toast("device", "The microphone is not being recorded", "Turn it on in Settings > Audio.");
                Ok(())
            }
            "toggle-mic" => {
                let next_muted = !self.settings.audio.levels.mic_mute.unwrap_or(false);
                let res = self.change_setting("mic_mute", if next_muted { "on" } else { "off" }).map(drop);
                if res.is_ok() {
                    self.overlay_toast(
                        "device",
                        if next_muted { "Microphone muted" } else { "Microphone active" },
                        "",
                    );
                    let line = self.settings.line();
                    self.broadcast(Feed::Control, &format!("event settings {line}"));
                }
                res
            }
            _ => Ok(()),
        };
        let done_label = if id == "save-replay" { "requested" } else { "done" };
        match &result {
            Ok(()) => shadowless_diagnostics::note_safe(&format!("Shadowless: shortcut {id}: {done_label}"),
                &format!("Shadowless: shortcut {}: {done_label}", crate::shortcuts::action_name(id))),
            Err(err) => shadowless_diagnostics::note_safe(&format!("Shadowless: shortcut {id}: failed ({err:?})"),
                &format!("Shadowless: shortcut {}: failed ({})", crate::shortcuts::action_name(id), error_kind(&err))),
        }
        #[cfg(any(target_os = "linux", windows))]
        if let Some(shortcuts) = &self.shortcuts {
            shortcuts.executed();
        }
        if let Err(err) = result {
            if audio_ack_required(&err) { return; }
            if id == "pause-recording" && matches!(err, contracts::BackendError::NotRunning | contracts::BackendError::NotRecording) {
                self.overlay_toast("pause", "No active recording", "Start a recording to pause or resume.");
                return;
            }
            let operation = match id {
                "save-replay" => "save the clip",
                "marker" => "add the marker",
                "toggle-capture" => "start or stop capture",
                "pause-recording" => "pause or resume",
                "toggle-mic" => "mute or unmute the microphone",
                _ => "run the shortcut",
            };
            let detail = explain(operation, &err);
            if id == "save-replay" {
                self.overlay_toast("error", "Could not save clip", &detail);
            }
            // The UI, which shows the other failures, is closed.
            #[cfg(windows)]
            if id != "save-replay" && !self.has_subscribed_control_client() {
                self.overlay_toast("error", "Shadowless", &detail);
            }
            self.broadcast(Feed::Control, &format!("event failed {detail}"));
        }
    }

    fn control_input(&mut self, id: ClientId, line: &str) {
        if self.capture_input(id, line) || self.audio_input(id, line) {
            return;
        }
        if self.media_input(id, line) || self.recovery_input(id, line) {
            return;
        }
        let reply = match line {
            "subscribe" => {
                self.clients.get_mut(&id).unwrap().subscribed = true;
                if self.launch_armed && self.launch_replay.is_some() { self.launch_replay = Some(Instant::now()); }
                Ok("ok".into())
            }
            "subscribe capture" => {
                self.clients.get_mut(&id).unwrap().capture_subscribed = true;
                Ok("ok".into())
            }
            "subscribe audio" => {
                self.clients.get_mut(&id).unwrap().audio_subscribed = true;
                Ok("ok".into())
            }
            other if other.starts_with("shortcut-capture ") => {
                match other["shortcut-capture ".len()..].parse::<u64>() {
                    Ok(token) => {
                        self.clients.get_mut(&id).unwrap().shortcut_capture = token;
                        Ok("ok".into())
                    }
                    Err(_) => Err(contracts::BackendError::Transient("Invalid shortcut capture token".into())),
                }
            }
            "start" | "start recording" | "start both" => {
                let mode = match line {
                    "start" => CaptureMode::Replay,
                    "start recording" => CaptureMode::Recording,
                    _ => CaptureMode::RecordingWithReplay,
                };
                let result = self.start_capture_with_layout(mode);
                self.log_capture_command(line, &result);
                result.map(|()| "ok".into())
            }
            other if other.starts_with("audio-exclusions-ack ") =>
                self.acknowledge_device_audio(&other["audio-exclusions-ack ".len()..]).map(|()| "ok".into()),
            "audio-exclusions-cancel" => {
                self.pending_device_audio = None;
                Ok("ok".into())
            }
            "record on" | "record off" => self.set_replay_recording(line == "record on").map(|()| "ok".into()),
            "pause on" | "pause off" => self
                .supervisor
                .set_paused(line == "pause on")
                .map(|()| "ok".into()),
            "stop" | "save" => {
                let result = if line == "stop" { self.stop_capture_with_layout() } else { self.request_save() };
                self.log_capture_command(line, &result);
                result.map(|()| "ok".into())
            }
            // Compositor-bound fallback where no GlobalShortcuts portal exists: `core req "shortcut toggle-overlay"`.
            other if other.starts_with("shortcut ") && crate::shortcuts::IDS.contains(&&other["shortcut ".len()..]) => {
                let id = other["shortcut ".len()..].to_owned();
                self.shortcut_action(&id);
                Ok("ok".into())
            }
            // The launcher has no window of its own: its failures use the same notification as every other Core message.
            other if other.starts_with("launcher-error ") => {
                if !self.clients.values().any(|client| client.feed == Feed::Overlay) {
                    return self.reply(id, "err no overlay is connected".into());
                }
                let text = crate::library::decode_token(&other["launcher-error ".len()..]).unwrap_or_default();
                let text: String = text.chars().take(300).collect();
                let (title, detail) = text.split_once(": ").unwrap_or((&text, ""));
                self.overlay_toast("error", title, detail);
                Ok("ok".into())
            }
            "marker" => self.add_marker("").map(|json| format!("marker {json}")),
            other if other.starts_with("marker ") => self.add_marker(&other["marker ".len()..])
                .map(|json| format!("marker {json}")),
            "capture-state" => self.supervisor.capture_state().map(|state| {
                format!("capture-state {}", serde_json::json!({
                    "replay_active": state.replay_active,
                    "recording_active": state.recording_active,
                    "paused": state.paused,
                    "replay_attachable": state.replay_attachable,
                }))
            }),
            other if other.starts_with("diagnostics export ") => {
                match crate::library::decode_token(other["diagnostics export ".len()..].trim())
                    .filter(|d| std::path::Path::new(d).is_absolute() && d.ends_with(".zip"))
                {
                    Some(dest) => self.export_diagnostics(std::path::Path::new(&dest)).map(|()| "ok".into()),
                    None => Err(contracts::BackendError::Transient("diagnostics export needs an absolute .zip destination".into())),
                }
            }
            // Only the launcher's explicit signal: a timed-out probe's queued `caps`, or a resident overlay reconnecting
            // after a Core restart, must not start a picker that blocks the launcher's readiness probe.
            "launch-ready" => {
                self.launch_armed = self.launch_replay.is_some();
                if self.launch_armed {
                    // Normally the dashboard subscribes within a second; the longer fallback covers one that never does.
                    let now = Instant::now();
                    let subscribed = self.clients.values().any(|client| client.subscribed);
                    self.launch_replay = Some(if subscribed { now } else { now + LAUNCH_REPLAY_ARMED_FALLBACK });
                }
                Ok("ok".into())
            }
            "caps" => self.supervisor.capabilities().map(|c| {
                let audio = match self.settings.capture_audio(&self.audio, self.advanced_app_audio).plan.resolve(&c) {
                    Ok(plan) => format_audio_plan(&plan),
                    Err(degraded) => {
                        let reason = match degraded.reason {
                            AudioDegradation::PerAppUnavailable => "PerAppUnavailable".into(),
                            AudioDegradation::SeparateMicUnavailable => {
                                "SeparateMicUnavailable".into()
                            }
                            AudioDegradation::TrackLimit { max } => format!("TrackLimit({max})"),
                        };
                        format!(
                            "{} audio_degraded={reason}",
                            format_audio_plan(&degraded.to)
                        )
                    }
                };
                format!(
                    // `audio=` stays last: it is the free-form tail older readers take to the end of the line.
                    "caps per_app_audio={} tracks={:?} game={} recording={} pause={} combined={} audio={audio}",
                    c.per_app_audio, c.dynamic_audio_tracks, c.game_capture,
                    c.recording, c.pause, c.simultaneous_record_and_replay,
                )
            }),
            "clips-dir" => {
                self.refresh_clips_dir();
                Ok(match &self.clips_dir {
                    Some(dir) => format!("clips-dir {}", crate::library::escape(&dir.to_string_lossy())),
                    None => "clips-dir".into(),
                })
            }
            other if matches!(other.split(' ').next(), Some("library" | "library-games")) => {
                let (command, args) = other.split_once(' ').unwrap_or((other, ""));
                let offset = args.trim().parse().unwrap_or(0);
                if offset == 0 {
                    self.refresh_clips_dir();
                }
                match &self.clips_dir {
                    Some(dir) => crate::library::page_with_metadata(dir, offset, command == "library-games")
                        .map_err(|e| contracts::BackendError::Transient(e.to_string())),
                    None => Err(contracts::BackendError::Unsupported),
                }
            }
            other if other.starts_with("delete ") => match &self.clips_dir {
                // Names arrive percent-escaped like in `library` replies.
                Some(dir) => crate::library::unescape(&other[7..])
                    .ok_or_else(|| contracts::BackendError::Transient("bad name".into()))
                    .and_then(|name| {
                        if self.marker_media_path(&name).is_ok_and(|path| self.finalizing_layouts.lock().unwrap().contains(&path)) {
                            return Err(contracts::BackendError::Transient("The clip's audio layout is still being finalized".into()));
                        }
                        crate::library::trash(dir, &name)
                            .map_err(|e| contracts::BackendError::Transient(e.to_string()))
                    })
                    .map(|()| "ok".into()),
                None => Err(contracts::BackendError::Unsupported),
            },
            "settings" => Ok(format!("settings {}", self.settings.line())),
            "capture-overlays" => Ok(format!("capture-overlays {}", serde_json::to_string(
                &self.settings.capture_overlays.clone().unwrap_or_default()).unwrap())),
            other if other.starts_with("capture-overlays set ") => {
                self.save_capture_overlays(&other["capture-overlays set ".len()..])
            }
            #[cfg(any(target_os = "linux", windows))]
            "shortcuts" => Ok(match &self.shortcuts {
                Some(s) => {
                    let (received, executed) = s.activations();
                    format!(
                        "{} received={received} executed={executed}",
                        s.status().line(&crate::shortcuts::effective(&self.settings.shortcuts))
                    )
                }
                None => format!(
                    "shortcuts none {} note=Global%20shortcuts%20are%20not%20enabled",
                    crate::shortcuts::IDS
                        .iter()
                        .zip(crate::shortcuts::effective(&self.settings.shortcuts))
                        .map(|(id, t)| format!("{id}={},unassigned", crate::settings::escape(&t)))
                        .collect::<Vec<_>>()
                        .join(" ")
                ),
            }),
            #[cfg(target_os = "linux")]
            "input status" => Ok(format!("input {}", self.input.as_ref().map(|i| i.status_json()).unwrap_or_else(|| "{}".into()))),
            #[cfg(target_os = "linux")]
            "input devices" => Ok(format!("input-devices {}", self.input.as_ref().map(|i| i.devices_json()).unwrap_or_else(|| "{}".into()))),
            #[cfg(target_os = "linux")]
            "input retry" => {
                if let Some(input) = &self.input { input.retry(); }
                Ok("ok".into())
            }
            #[cfg(target_os = "linux")]
            "input revoke" => self.input_access(|input| input.revoke()),
            #[cfg(target_os = "linux")]
            other if other.starts_with("input grant ") => {
                let triples: Vec<String> = other["input grant ".len()..].split_whitespace().map(str::to_owned).collect();
                self.input_access(|input| input.grant(&triples))
            }
            #[cfg(any(target_os = "linux", windows))]
            "update status" => Ok(format!("update {}", self.update.status_json())),
            #[cfg(any(target_os = "linux", windows))]
            "update check" => self.update.check().map(|()| "ok".into()).map_err(contracts::BackendError::Transient),
            #[cfg(any(target_os = "linux", windows))]
            other if other.starts_with("update install ") => self.update.install(other["update install ".len()..].trim())
                .map(|()| "ok".into()).map_err(contracts::BackendError::Transient),
            // Outcome of the automatic 0.3 migration at start (`null` when none ran); the app speaks up only on failure.
            "migration status" => {
                let mut state = crate::MIGRATION.get().and_then(|value| serde_json::from_str(value).ok())
                    .unwrap_or(serde_json::Value::Null);
                #[cfg(any(target_os = "linux", windows))]
                if self.settings.audio.mode.is_some() {
                    if let Some(notices) = self.settings_path.as_deref().and_then(crate::legacy_migration::audio_mode_notices) {
                        if state.is_null() {
                            state = serde_json::json!({"state": "migrated", "detail": ""});
                        }
                        state["audio_notices"] = notices;
                    }
                }
                Ok(format!("migration {state}"))
            }
            #[cfg(unix)]
            "audio-devices" => crate::audio_devices::reply().map_err(contracts::BackendError::Transient),
            other if other.starts_with("set ") => {
                let mut f = other[4..].splitn(2, ' ');
                match (f.next(), f.next()) {
                    (Some(k), Some(v)) => self.change_setting(k, v),
                    _ => Err(contracts::BackendError::Transient("usage: set <key> <value>".into())),
                }
            }
            "game-identity status" => {
                let id = self
                    .shared_game_detector
                    .as_ref()
                    .map(|d| d.detect_identity())
                    .unwrap_or_else(|| shadowless_game_identity::GameIdentity::desktop(None, None, false));
                let payload = serde_json::json!({
                    "id": id.id,
                    "display_name": id.display_name,
                    "steam_app_id": id.steam_app_id,
                    "confidence": format!("{:?}", id.confidence),
                    "provenance": format!("{:?}", id.provenance),
                    "exe_name": id.capture_context.exe_name,
                });
                Ok(format!("game-identity {payload}"))
            }
            "game-identity clear-override" => {
                if let Some(d) = &self.shared_game_detector {
                    d.clear_manual_overrides();
                }
                Ok("ok".into())
            }
            other if other.starts_with("game-identity override ") => (|| -> Result<String, contracts::BackendError> {
                let body = other["game-identity override ".len()..].trim();
                let parsed: serde_json::Value = serde_json::from_str(body)
                    .map_err(|_| contracts::BackendError::Transient("usage: game-identity override {\"exe\":...,\"display_name\":...}".into()))?;
                let exe = parsed["exe"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
                let display_name = parsed["display_name"].as_str().map(str::trim).filter(|s| !s.is_empty())
                    .ok_or_else(|| contracts::BackendError::Transient("display_name is required".into()))?
                    .to_owned();
                let steam_app_id = parsed["steam_app_id"].as_u64().and_then(|v| u32::try_from(v).ok());
                if exe.is_none() && steam_app_id.is_none() {
                    return Err(contracts::BackendError::Transient("exe or steam_app_id is required".into()));
                }
                if let Some(d) = &self.shared_game_detector {
                    let id = format!("manual:{}", exe.as_deref().unwrap_or("steam"));
                    d.set_manual_override(shadowless_game_identity::ManualOverride {
                        match_steam_app_id: steam_app_id,
                        match_flatpak_id: None,
                        match_exe_name: exe,
                        id,
                        display_name,
                        steam_app_id,
                    });
                }
                Ok("ok".into())
            })(),
            other if other.starts_with("clip-game ") => (|| -> Result<String, contracts::BackendError> {
                if self.media.editing() {
                    return Err(contracts::BackendError::Transient("Wait for the current export or restore before moving a clip.".into()));
                }
                let body = other["clip-game ".len()..].trim();
                let parsed: serde_json::Value = serde_json::from_str(body)
                    .map_err(|_| contracts::BackendError::Transient("usage: clip-game {\"clip\":...,\"game\":...}".into()))?;
                let clip = parsed["clip"].as_str().unwrap_or("").trim();
                let game = parsed["game"].as_str().unwrap_or("");
                let clips = self.clips_dir.as_deref()
                    .ok_or_else(|| contracts::BackendError::Transient("clips directory is not configured".into()))?;
                let moved = crate::game_folders::recategorize_clip(clips, clip, game)
                    .map_err(|e| contracts::BackendError::Transient(format!("could not recategorize clip: {e}")))?;
                self.broadcast(Feed::Control, "event library-changed");
                Ok(format!("clip-game {moved}"))
            })(),
            "rss" => Ok(format!("rss_kb {}", rss_kb())),
            "dialog begin" => self.begin_dialog(Some(id)).map(|()| "ok".into()),
            "dialog end" if self.dialog.owned_by(id) => {
                self.end_dialog("done");
                Ok("ok".into())
            }
            // For the launcher: a UI that closed itself is not missing, one that crashed is.
            #[cfg(windows)]
            "app-state" => Ok(if self.tray_frame.is_some() { "idle" } else { "open" }.into()),
            #[cfg(windows)]
            other if other.starts_with("app-idle ") => self.app_idle(&other["app-idle ".len()..]),
            #[cfg(windows)]
            "app-stays" => {
                self.app_open();
                Ok("ok".into())
            }
            "interactive on" | "interactive off" => {
                self.set_interactive(line == "interactive on");
                Ok("ok".into())
            }
            other => {
                self.reply(
                    id,
                    format!("err Unsupported({:?})", format!("unknown command {other}")),
                );
                return;
            }
        };
        self.reply(id, reply.unwrap_or_else(|err| match err {
            contracts::BackendError::RecordingPaused => format!("err {err}"),
            _ => format!("err {err:?}"),
        }));
        #[cfg(windows)]
        if line == "subscribe" {
            self.app_open();
        }
        // A dashboard that subscribes after "interactive on" (cold launch, app restart) must still show itself.
        if line == "subscribe" {
            if self.dialog.active() {
                self.reply(id, "event portal-select on".into());
            }
            if self.overlay.interactive {
                self.reply(id, "event interactive on".into());
            }
        }
        if line == "subscribe" && self.pending_device_audio.is_some() {
            if let Some(frame) = self.device_audio_disclosure() {
                self.reply(id, frame);
            }
        }
    }

    fn overlay_input(&mut self, id: ClientId, line: &str) {
        if self.dialog_input(id, line) {
            return;
        }
        let input = Input::parse(line);
        if self.dialog.active() && input != Some(Input::Hello) {
            return;
        }
        match input {
            Some(Input::Save) => {
                if let Err(err) = self.request_save() {
                    self.broadcast(Feed::Control, &format!("event failed {}", explain("save the clip", &err)));
                }
            }
            Some(Input::OpenEditor) => {
                self.broadcast(Feed::Control, "event overlay-action open-editor")
            }
            Some(Input::Closed) => {
                self.set_interactive(false);
                self.broadcast(Feed::Control, "event overlay-closed");
            }
            Some(Input::Hello) => {
                if let Some(client) = self.clients.get_mut(&id) {
                    client.shows_tray = true;
                }
                let config = self.overlay_config();
                self.broadcast(Feed::Overlay, &config);
                #[cfg(windows)]
                if let Some(frame) = self.tray_frame.clone().filter(|_| !self.has_subscribed_control_client()) {
                    self.broadcast(Feed::Overlay, &frame);
                }
            }
            #[cfg(windows)]
            Some(Input::Tray("open")) => self.set_interactive(true),
            #[cfg(windows)]
            Some(Input::Tray(action)) => self.open_app(Some(action)),
            #[cfg(not(windows))]
            Some(Input::Tray(_)) => {}
            Some(Input::GalleryRequest) => {
                let gallery = self.overlay_gallery();
                self.broadcast(Feed::Overlay, &gallery);
            }
            Some(Input::Buffer(secs)) => {
                if let Err(err) = self.change_setting("replay_secs", &secs.to_string()) {
                    self.broadcast(Feed::Control, &format!("event failed {}", explain("change the replay length", &err)));
                }
            }
            Some(Input::Action(action)) => self.overlay_action(action),
            None => {}
        }
    }

    fn log_capture_command(&mut self, command: &str, result: &Result<(), contracts::BackendError>) {
        let outcome = match result {
            Ok(()) => "ok".to_owned(),
            Err(error) => {
                let kind = match error {
                    contracts::BackendError::Unsupported => "Unsupported",
                    contracts::BackendError::NotRunning => "NotRunning",
                    contracts::BackendError::NotRecording => "NotRecording",
                    contracts::BackendError::RecordingPaused => "RecordingPaused",
                    contracts::BackendError::PermissionRequired(_) => "PermissionRequired",
                    contracts::BackendError::EngineCrashed { .. } => "EngineCrashed",
                    contracts::BackendError::Transient(_) => "Transient",
                    contracts::BackendError::UnknownResult { .. } => "UnknownResult",
                };
                let text = error.to_string();
                let codes: String = crate::engine_log::error_codes(&text).iter().map(|code| format!(" {code}")).collect();
                format!("error_kind={kind} error={:?}{codes}", text.chars().filter(|c| !c.is_control()).take(300).collect::<String>())
            }
        };
        // `command` and `error_kind` are fixed internal identifiers (no PII); keep them unquoted so diagnostics retain them.
        self.engine_log.record("capture-command", &format!("command={command} {outcome}"));
    }

    fn request_save(&mut self) -> Result<(), contracts::BackendError> {
        let policy = self.settings.clip_while_recording;
        if policy != ClipWhileRecording::Clip {
            // Sample the file timeline before issuing a potentially slow replay save.
            let marker = match self.supervisor.recording_position() {
                Ok(Some(position)) => Some(self.persist_marker(position, "clip")),
                Ok(None) => None,
                Err(err) if self.supervisor.capture_state()?.recording_active => Some(Err(err)),
                Err(_) => None,
            };
            if let Some(result) = marker {
                if policy == ClipWhileRecording::Marker {
                    return result.map(drop);
                }
                if let Err(err) = result {
                    self.broadcast(Feed::Control, &format!("event failed {}", explain("add the marker", &err)));
                }
            }
        }
        let state = self.supervisor.capture_state()?;
        if !state.replay_active {
            return Err(if state.recording_active {
                contracts::BackendError::Unsupported
            } else {
                contracts::BackendError::NotRunning
            });
        }
        let result = self.supervisor.save_clip();
        if result.is_ok() {
            #[cfg(target_os = "linux")]
            if let Some(input) = &self.input {
                input.replay_save_requested();
            }
            self.saves_in_flight += 1;
            self.broadcast(Feed::Overlay, r#"{"ev":"saving"}"#);
        }
        result
    }

    fn start_capture_with_layout(&mut self, mode: CaptureMode) -> Result<(), contracts::BackendError> {
        if self.dialog.active() {
            return Err(dialog::busy());
        }
        self.launch_replay = None; // an explicit start (request or shortcut) supersedes the launch replay
        self.require_device_audio_ack(PendingAudioStart::Capture(mode))?;
        let started = SystemTime::now();
        let requested = self.settings.capture_audio(&self.audio, self.advanced_app_audio);
        self.validate_group_slots(&requested)?;
        let result = self.start_capture(mode);
        #[cfg(target_os = "linux")]
        if result.is_ok() {
            self.sync_input_capture(Some(mode));
        }
        if result.is_err() {
            if let Some(reason) = self.supervisor.capabilities().ok()
                .and_then(|caps| audio::dynamic_audio_problem(&requested, &caps))
            {
                self.broadcast(Feed::Control, &format!("event audio-degraded {reason}"));
            }
        }
        if result.is_ok() || matches!(result, Err(contracts::BackendError::EngineCrashed { .. })) {
            self.capture_layout = (self.advanced_app_audio && self.settings.audio.mode.is_none())
                .then(|| CaptureLayout::compile(self.settings.effective_groups(), requested.plan, started)).flatten();
            let effective = self.supervisor.audio_status().ok().and_then(|status| status.effective);
            if let Some(layout) = &mut self.capture_layout {
                layout.effective = layout.matches(effective.as_deref());
            }
            self.observed_audio = effective.as_deref()
                .and_then(|audio| audio_layout::RecordedAudio::new(audio, started));
            #[cfg(target_os = "linux")]
            self.observe_active_spool();
        }
        self.publish_audio_state();
        result
    }

    fn device_audio_disclosure(&self) -> Option<String> {
        if self.advanced_app_audio {
            return None;
        }
        let (fingerprint, apps) = self.settings.audio.device_audio_disclosure()?;
        Some(format!("event audio-exclusions {}", serde_json::json!({"fingerprint": fingerprint, "apps": apps})))
    }

    fn require_device_audio_ack(&mut self, start: PendingAudioStart) -> Result<(), contracts::BackendError> {
        if let Some(frame) = self.device_audio_disclosure() {
            self.pending_device_audio = Some(start);
            self.set_interactive(true);
            self.broadcast(Feed::Control, &frame);
            return Err(contracts::BackendError::Transient(contracts::AUDIO_EXCLUSIONS_ACK_REQUIRED.into()));
        }
        self.pending_device_audio = None;
        Ok(())
    }

    fn acknowledge_device_audio(&mut self, fingerprint: &str) -> Result<(), contracts::BackendError> {
        let Some(start) = self.pending_device_audio else {
            return Err(contracts::BackendError::Transient("No audio disclosure is pending".into()));
        };
        if let Some((expected, _)) = self.settings.audio.device_audio_disclosure() {
            if fingerprint != expected {
                return self.require_device_audio_ack(start);
            }
            let mut next = self.settings.clone();
            next.audio.device_audio_ack = Some(expected);
            self.stage_audio_update(&next, &[("device_audio_ack", fingerprint)])
                .and_then(|stage| stage.map_or(Ok(()), crate::settings::StagedSettings::commit))
                .map_err(|error| contracts::BackendError::Transient(error.to_string()))?;
            self.settings = next;
        }
        match start {
            PendingAudioStart::Capture(mode) => self.start_capture_with_layout(mode),
            PendingAudioStart::Recording => self.set_replay_recording(true),
        }
    }

    fn set_replay_recording(&mut self, on: bool) -> Result<(), contracts::BackendError> {
        if on && self.supervisor.capture_state().is_ok_and(|state| state.replay_attachable && !state.recording_active) {
            self.require_device_audio_ack(PendingAudioStart::Recording)?;
        }
        #[cfg(target_os = "linux")]
        let journal = self.has_simultaneous_spool()
            && self.supervisor.capture_state().is_ok_and(|state| state.recording_active != on);
        #[cfg(target_os = "linux")]
        if journal {
            if on {
                self.check_replay_recording_space();
            } else {
                self.spool_transition(crate::spool::State::Stopping);
            }
        }
        let result = self.supervisor.set_recording(on);
        #[cfg(target_os = "linux")]
        if journal {
            match (&result, on) {
                (Ok(()), true) => self.spool_transition(crate::spool::State::Capturing),
                (Ok(()), false) => return self.finish_spool_recording(),
                (Err(error), _) => {
                    self.spool_transition(crate::spool::State::Failed);
                    if !on {
                        self.notify_audio_finalize_failure(error);
                    }
                }
            }
        }
        result
    }

    fn stop_capture_with_layout(&mut self) -> Result<(), contracts::BackendError> {
        self.pending_device_audio = None;
        self.launch_replay = None; // a Stop before the launch replay fired cancels it
        // A backend may report its completed file after the supervisor has stopped
        // accepting events from that session. Sample the continuous recording first.
        // GSR reports a committed clip only after its STOP has succeeded.
        let managed_gsr = self.supervisor.capabilities()?.engine_info.is_some();
        let recording = self.capture_layout.as_ref().filter(|_| !managed_gsr).and_then(|capture| {
            let status = self.supervisor.audio_status().ok()?;
            if !capture.matches(status.effective.as_deref()) {
                return None;
            }
            let path = self.supervisor.recording_position().ok()??.path;
            let path = self.marker_media_path(path.to_str()?).ok()?;
            Some((path, capture.layout.clone()))
        });
        self.stop_capture()?;
        #[cfg(target_os = "linux")]
        self.sync_input_capture(None);
        if let Some((path, layout)) = recording {
            self.queue_clip_layout(path, audio_layout::LayoutSource::Configured(layout), false);
        }
        Ok(())
    }

    fn overlay_action(&mut self, action: &str) {
        let result = match action {
            "replay-toggle" if self.overlay.replay => self.stop_capture_with_layout(),
            "replay-toggle" => self.start_capture_with_layout(CaptureMode::Replay),
            "record-toggle" if self.overlay.replay => self.set_replay_recording(!self.overlay.recording),
            "record-toggle" if self.overlay.recording => self.stop_capture_with_layout(),
            "record-toggle" => self.start_capture_with_layout(CaptureMode::Recording),
            "pause-toggle" => self.supervisor.set_paused(!self.paused),
            "sound-toggle" | "indicator-toggle" => {
                let key = if action == "sound-toggle" { "sound" } else { "indicator" };
                let on = self.settings.look.get(key).map_or(true, |v| v == "on");
                self.change_setting(key, if on { "off" } else { "on" }).map(|_| ())
            }
            view => {
                // Views that live in the main app: Core only relays the request to subscribed UIs.
                self.broadcast(Feed::Control, &format!("event overlay-action {view}"));
                return;
            }
        };
        if let Err(err) = result {
            if audio_ack_required(&err) { return; }
            let operation = match action {
                "replay-toggle" => "toggle Instant Replay",
                "record-toggle" => "start or stop recording",
                _ => "pause or resume",
            };
            let reason = explain(operation, &err);
            self.broadcast(Feed::Control, &format!("event failed {reason}"));
        }
    }

    /// One passive notification for the overlay process (it picks style, size, position and sound).
    pub(super) fn overlay_toast(&mut self, kind: &str, title: &str, detail: &str) {
        self.overlay_toast_keyed(kind, title, detail, "");
    }

    /// A non-empty key updates the overlay's live toast with the same key instead of stacking a new one.
    pub(super) fn overlay_toast_keyed(&mut self, kind: &str, title: &str, detail: &str, key: &str) {
        let frame = format!(
            r#"{{"ev":"toast","kind":"{kind}","title":{},"detail":{},"key":{}}}"#,
            json_str(title),
            json_str(detail),
            json_str(key)
        );
        self.broadcast(Feed::Overlay, &frame);
    }

    pub(super) fn overlay_config(&self) -> String {
        let look = |key: &str, default: &str| self.settings.look.get(key).cloned().unwrap_or_else(|| default.to_owned());
        let on = |key: &str, default: &str| look(key, default) == "on";
        format!(
            r#"{{"ev":"config","indicator":{},"ipos":"{}","nstyle":"{}","nsize":"{}","npos":"{}","nms":{},"sound":{},"hidden":{},"icon":"{}","buffer":{},"limit":{},"paused":{},"mic_muted":{}{}}}"#,
            on("indicator", "on"),
            look("indicator_pos", "top-right"),
            look("notify_style", "tile"),
            look("notify_size", "compact"),
            look("notify_pos", "top-right"),
            look("notify_ms", "3200"),
            on("sound", "on"),
            on("hide_overlay", "off"),
            look("icon", "violet"),
            self.settings.replay_secs_or_default(),
            look("size_limit_mb", "0"),
            self.paused,
            self.settings.audio.levels.mic_mute.unwrap_or(false),
            self.input_hud_fields(),
        )
    }

    /// Live input HUD for the overlay process: the chosen built-in layout as flat geometry (`hw`/`hh` in hundredths of a
    /// layout unit) plus corner, scale and opacity. `"hud":"none"` (the default) shows nothing.
    fn input_hud_fields(&self) -> String {
        if !contracts::INPUT_OVERLAY {
            return r#","hud":"none""#.into();
        }
        let look = |key: &str, default: &str| self.settings.look.get(key).cloned().unwrap_or_else(|| default.to_owned());
        let layout = look("input_layout", "none");
        let Some(geometry) = (layout != "none").then(|| shadowless_input::Layout::builtin(&layout).ok()).flatten() else {
            return r#","hud":"none""#.into();
        };
        format!(
            r#","hud":"{layout}","hcorner":"{}","hscale":{},"hopacity":{},"hw":{},"hh":{},"hkeys":{}"#,
            look("input_corner", "bottom-left"),
            look("input_scale", "100"),
            look("input_opacity", "85"),
            (geometry.width * 100.0).round() as i64,
            (geometry.height * 100.0).round() as i64,
            json_str(&geometry.compact()),
        )
    }

    fn overlay_gallery(&self) -> String {
        let mut items = Vec::new();
        let mut total = 0;
        if let Some(dir) = &self.clips_dir {
            if let Ok(page) = crate::library::page(dir, 0) {
                for token in page.split(' ').skip(1) {
                    if let Some(count) = token.strip_prefix("total=") {
                        total = count.parse().unwrap_or(0);
                    }
                    let mut parts = token.splitn(3, ':');
                    if let (Some(size), Some(mtime), Some(name)) = (parts.next(), parts.next(), parts.next()) {
                        if let (Ok(size), Ok(mtime), Some(name)) = (size.parse::<u64>(), mtime.parse::<u64>(), crate::library::unescape(name)) {
                            if items.len() < 12 {
                                items.push(format!("[{},{size},{mtime}]", json_str(&name)));
                            }
                        }
                    }
                }
            }
        }
        format!(r#"{{"ev":"gallery","total":{total},"items":[{}]}}"#, items.join(","))
    }

    fn publish_backend(&mut self, event: Event) {
        #[cfg(any(unix, windows))]
        if let Some(presence) = &self.presence {
            use crate::presence::PresenceState;
            match &event {
                Event::StateChanged(State::Replaying) => presence.set_state(PresenceState::InstantClip),
                Event::StateChanged(State::Recording) => presence.set_state(PresenceState::Recording),
                Event::StateChanged(_) => presence.set_state(PresenceState::Idle),
                Event::RecordingChanged(true) => presence.set_state(PresenceState::Recording),
                Event::RecordingChanged(false) if self.overlay.replay => presence.set_state(PresenceState::InstantClip),
                Event::PauseChanged(on) => presence.set_state(if *on { PresenceState::Paused } else { PresenceState::Recording }),
                _ => {}
            }
        }
        let control = match event {
            Event::StateChanged(state) => {
                #[cfg(target_os = "linux")]
                self.publish_spool_status();
                self.refresh_clips_dir();
                let replay = state == State::Replaying;
                let recording = state == State::Recording;
                let changed = self.overlay.replay != replay || self.overlay.recording != recording;
                if !recording && self.paused {
                    self.paused = false;
                    self.broadcast(Feed::Control, "event paused false");
                    let config = self.overlay_config();
                    self.broadcast(Feed::Overlay, &config);
                }
                if !changed {
                    return;
                }
                if self.overlay.replay != replay {
                    self.overlay.replay = replay;
                    self.broadcast(Feed::Overlay, &overlay::flag("replay", replay));
                    let detail = format!("Buffer of {} s", self.settings.replay_secs_or_default());
                    self.capture_state_toast(if replay { "replay-on" } else { "replay-off" }, if replay { "Instant Replay on" } else { "Instant Replay off" }, if replay { &detail } else { "The buffer is no longer kept" });
                }
                if self.overlay.recording != recording {
                    self.overlay.recording = recording;
                    self.broadcast(Feed::Overlay, &overlay::flag("recording", recording));
                    self.capture_state_toast(if recording { "rec-on" } else { "rec-off" }, if recording { "Recording started" } else { "Recording stopped" }, "");
                }
                match state {
                    State::Replaying => "event state replaying",
                    State::Recording => "event state recording",
                    _ => "event state stopped",
                }
                .into()
            }
            Event::RecordingChanged(on) => {
                #[cfg(target_os = "linux")]
                if let Some(input) = &self.input {
                    if on { input.recording_started() } else { input.recording_stop_requested() }
                }
                self.overlay.recording = on;
                self.broadcast(Feed::Overlay, &overlay::flag("recording", on));
                self.capture_state_toast(if on { "rec-on" } else { "rec-off" }, if on { "Recording started" } else { "Recording stopped" }, "");
                format!("event recording {on}")
            }
            Event::MarkerAdded { position, label, index } => {
                format!("event marker-added {}", markers::marker_json(&position, &label, index))
            }
            Event::ClipSaved { path, ts } => {
                #[cfg(target_os = "linux")]
                if self.unverified_spool_recording(&path) {
                    return;
                }
                self.saves_in_flight = self.saves_in_flight.saturating_sub(1);
                if !std::fs::metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
                    let reason = "no clip file was written";
                    shadowless_diagnostics::note_safe(
                        &format!("Shadowless: save-replay rejected: {reason} ({})", path.display()),
                        &format!("Shadowless: save-replay rejected: {reason}"),
                    );
                    self.engine_log.record("capture-save", &format!("error={reason:?}"));
                    self.overlay_toast("error", "Could not save clip", "No clip file was written.");
                    self.broadcast(Feed::Control, &format!("event failed Could not save the clip: {reason}"));
                    return;
                }
                let original = path.canonicalize().ok();
                let layout = self.capture_layout.as_ref()
                    .filter(|capture| capture.effective && ts >= capture.started)
                    .and_then(|capture| {
                        self.marker_media_path(path.to_str()?).ok()?;
                        Some(audio_layout::LayoutSource::Configured(capture.layout.clone()))
                    });
                let in_library = path.to_str().is_some_and(|path| self.marker_media_path(path).is_ok());
                let observed = self.observed_audio.as_mut().filter(|audio| in_library && ts >= audio.started)
                    .and_then(|audio| original.as_ref().and_then(|original| audio.for_clip(original)));
                let layout = observed.map(audio_layout::LayoutSource::Observed).or(layout);
                if layout.is_none() && self.supervisor.audio_status().ok().and_then(|status| status.effective)
                    .is_some_and(|audio| audio.config.plan == AudioPlan::Mixed
                        && audio.config.mic_enabled == Some(true) && audio.config.system_enabled != Some(false))
                {
                    shadowless_diagnostics::notice!("Shadowless: clip audio mixes PC and microphone in one ungrouped stream");
                }
                let path = self.file_clip(path);
                #[cfg(target_os = "linux")]
                self.write_input_sidecar(&path);
                let marked = original.is_some_and(|name| self.marked_recordings.lock().unwrap().remove(&name));
                let mut groups_fallback = false;
                if let Some(layout) = layout {
                    groups_fallback = layout.needs_category_mix();
                    if self.queue_clip_layout(path.clone(), layout, true) {
                        return;
                    }
                    self.layout_issue(&path, "The audio layout worker is unavailable");
                }
                if marked {
                    self.queue_recording_chapters(path.clone());
                }
                self.publish_saved_clip(path, groups_fallback);
                return;
            }
            Event::Failed(error) => {
                self.saves_in_flight = self.saves_in_flight.saturating_sub(1);
                let state = self.supervisor.state();
                let replay = state == State::Replaying;
                let recording = state == State::Recording;
                if self.overlay.replay != replay {
                    self.overlay.replay = replay;
                    self.broadcast(Feed::Overlay, &overlay::flag("replay", replay));
                }
                if self.overlay.recording != recording {
                    self.overlay.recording = recording;
                    self.broadcast(Feed::Overlay, &overlay::flag("recording", recording));
                }
                let health = crate::health::classify(&error);
                let detail = if health.detail.is_empty() { health.action.to_owned() } else { format!("{} {}", health.action, health.detail) };
                self.overlay_toast("error", health.title, &detail);
                self.published += 1;
                self.broadcast(Feed::Control, &format!("event capture-health {}", crate::health::event_json(&health)));
                format!("event failed {error:?}")
            }
            Event::AudioDegraded { reason } => {
                self.overlay_toast("device", "Audio device unavailable", &format!("{reason:?}"));
                format!("event audio-degraded {reason:?}")
            }
            Event::PauseChanged(on) => {
                #[cfg(target_os = "linux")]
                if let (true, Some(input)) = (on, &self.input) {
                    input.recording_paused();
                }
                self.paused = on;
                self.overlay_toast(if on { "pause" } else { "resume" }, if on { "Recording paused" } else { "Recording resumed" }, "");
                let config = self.overlay_config();
                self.broadcast(Feed::Overlay, &config);
                format!("event paused {on}")
            }
            Event::DialogRecoveryReady(generation) => {
                self.dialog.recovery = Some(generation);
                return;
            }
            Event::AuthenticationChanged(on) => format!("event authenticating {on}"),
            Event::FinalizationProgress => {
                self.publish_audio("event audio-finalizing", false);
                "event finalization-progress".into()
            }
            Event::AudioRecordingCommitted { .. } => return,
            Event::DynamicAudio(event) => {
                self.engine_log.audio_event(&event);
                if !self.advanced_app_audio {
                    use contracts::DynamicAudioEvent::*;
                    let notice = match &event {
                        Microphone { available: false, .. } | Degraded { reason: "PreferredMicrophoneUnavailable" } =>
                            Some(("Microphone unavailable", "Capture continues. The microphone track may contain silence or audio from the current default input.")),
                        Degraded { reason: "DefaultOutputChanged" } =>
                            Some(("Default output changed", "PC audio follows the new default output. Capture continues.")),
                        _ => None,
                    };
                    if let Some((title, detail)) = notice {
                        self.overlay_toast("device", title, detail);
                    }
                }
                let route_warning_detail = match &event {
                    contracts::DynamicAudioEvent::Terminal(inv) if inv.success && inv.has_route_warnings() => {
                        let names: Vec<String> = inv.omitted.iter()
                            .map(|(title, reason)| format!("{title} ({reason})"))
                            .collect();
                        Some(names.join(", "))
                    }
                    _ => None,
                };
                let frame = self.observed_audio.as_mut().and_then(|audio| audio.event(event));
                if let Some(frame) = frame {
                    if let Some(detail) = route_warning_detail {
                        self.overlay_toast("device", "Replay saved with audio warning", &detail);
                        // Deliver once to every Control or audio subscriber (avoid duplicating for dual subscribers).
                        self.clients.retain(|_, client| {
                            if !client.subscribed && !client.audio_subscribed {
                                return true;
                            }
                            !matches!(client.output.try_send(frame.clone()), Err(std::sync::mpsc::TrySendError::Disconnected(_)))
                        });
                    } else {
                        self.publish_audio(&frame, false);
                    }
                }
                self.publish_audio_state();
                return;
            }
            Event::AudioEffective(effective) => {
                if let (Some(capture), Some(audio)) = (&mut self.capture_layout, effective.as_deref()) {
                    capture.effective = capture.matches(Some(audio));
                }
                if let Some(effective) = effective.as_deref() {
                    if let Some(audio) = &mut self.observed_audio {
                        audio.prefs.clone_from(&effective.config.apps);
                    } else {
                        self.observed_audio = audio_layout::RecordedAudio::new(effective, SystemTime::now());
                    }
                } else {
                    self.observed_audio = None;
                }
                let _ = self.announce_audio_degradation(effective.as_deref());
                self.publish_audio_state();
                return;
            }
            Event::AudioPlanChanged { .. } => return,
            Event::AudioCatalogChanged => {
                self.invalidate_audio_catalog();
                self.publish_audio("event audio-catalog-changed", false);
                return;
            }
            Event::AudioMeters(meters) => {
                self.publish_audio_meters(&meters);
                return;
            }
            Event::CaptureEffective(effective) => {
                let frame = format!("event capture-effective {}", capture::effective_json(effective.as_deref()));
                if frame.len() < LINE_LIMIT {
                    self.clients.retain(|_, client| {
                        !client.capture_subscribed || client.output.try_send(frame.clone()).is_ok()
                    });
                }
                return;
            }
            Event::Warning(message) => {
                self.engine_log.engine_message("engine-warning", &message);
                self.overlay_toast("error", "Capture warning", &message);
                format!("event capture-warning {}", message.replace(['\r', '\n'], " "))
            }
            Event::Diagnostic(message) => {
                self.engine_log.engine_message("engine-diagnostic", &message);
                format!("event diagnostic {}", message.replace(['\r', '\n'], " "))
            }
        };
        self.published += 1;
        self.broadcast(Feed::Control, &control);
    }

    fn publish_saved_clip(&mut self, path: std::path::PathBuf, groups_fallback: bool) {
        self.overlay.toast_until = Some(Instant::now() + TOAST_DURATION);
        self.broadcast(Feed::Overlay, CLIP_SAVED);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let title = self.saved_title(&path);
        let title = if groups_fallback { "Clip saved with original audio tracks" } else { title };
        // Replaces this clip's "combining audio tracks" progress card, if one is showing.
        self.overlay_toast_keyed("saved", title, &name, &format!("finalize:{}", path.display()));
        self.published += 1;
        self.broadcast(Feed::Control, &format!("event clip {}", path.to_string_lossy().replace(['\r', '\n'], " ")));
    }

    /// Legacy parity: a clip whose game filing failed is announced as saved in the main folder.
    pub(super) fn saved_title(&mut self, path: &std::path::Path) -> &'static str {
        if self.unfiled.remove(path) { "Clip saved in main folder" } else { "Clip saved" }
    }

    fn queue_clip_layout(&self, path: std::path::PathBuf, layout: audio_layout::LayoutSource, publish: bool) -> bool {
        let Some(worker) = &self.chapters else { return false };
        let Ok(canonical) = path.canonicalize() else { return false };
        self.finalizing_layouts.lock().unwrap().insert(canonical.clone());
        if worker.jobs.send(markers::ChapterJob::Layout { path: canonical.clone(), layout, publish }).is_err() {
            self.finalizing_layouts.lock().unwrap().remove(&canonical);
            return false;
        }
        true
    }

    pub(super) fn finish_marked_recordings(&mut self) {
        let paths = std::mem::take(&mut *self.marked_recordings.lock().unwrap());
        for path in paths {
            self.queue_recording_chapters(path);
        }
    }

    fn queue_recording_chapters(&self, path: std::path::PathBuf) {
        if let Some(worker) = &self.chapters {
            let _ = worker.jobs.send(markers::ChapterJob::Finish(path));
        }
    }

    fn set_interactive(&mut self, on: bool) {
        #[cfg(target_os = "linux")]
        if on && !self.has_subscribed_control_client() {
            self.spawn_overlay_app();
        }
        #[cfg(windows)]
        if on {
            if !self.has_subscribed_control_client() {
                self.open_app(None);
            } else if self.tray_frame.is_some() {
                // The UI was about to close: it stays, with its own tray icon, or is opened again once it is gone.
                self.broadcast(Feed::Overlay, &overlay::flag("tray", false));
            }
        }
        if self.overlay.interactive != on {
            self.overlay.interactive = on;
            self.broadcast(Feed::Overlay, &overlay::flag("interactive", on));
            // Control clients (the layer-shell dashboard) follow the same flag.
            self.broadcast(Feed::Control, if on { "event interactive on" } else { "event interactive off" });
        }
    }

    /// Starts the UI again. In the background: a UI that is closing has to be gone first.
    #[cfg(windows)]
    fn open_app(&self, tray_action: Option<&'static str>) {
        // Any other Core (the mock backend) has no app beside it.
        let Some(socket) = self.control_socket.clone().filter(|_| self.native_engine) else { return };
        let started = std::thread::Builder::new().name("open-app".into()).spawn(move || {
            if let Err(error) = crate::launcher_windows::open_app(&socket, tray_action) {
                shadowless_diagnostics::notice!("Shadowless: could not open the UI: {error}");
                crate::launcher_windows::app_did_not_open(&socket, &error);
            }
        });
        if let Err(error) = started {
            shadowless_diagnostics::notice!("Shadowless: could not open the UI: {error}");
        }
    }

    /// `app-idle <open> <folder> <settings> <quit>`: the hidden UI asks to close; its translated tray menu stays available.
    #[cfg(windows)]
    fn app_idle(&mut self, labels: &str) -> Result<String, contracts::BackendError> {
        let refused = |why: &str| Err(contracts::BackendError::Transient(why.into()));
        let labels: Vec<_> = labels.split(' ').filter_map(crate::library::decode_token).collect();
        let [open, folder, settings, quit] = labels.as_slice() else { return refused("expected four labels") };
        if self.overlay.interactive {
            return refused("the UI was asked to show");
        }
        if !self.clients.values().any(|client| client.shows_tray) {
            return refused("no overlay is connected to keep the tray icon");
        }
        let frame = format!(r#"{{"ev":"tray","on":true,"open":{},"folder":{},"settings":{},"quit":{}}}"#,
            json_str(open), json_str(folder), json_str(settings), json_str(quit));
        self.broadcast(Feed::Overlay, &frame);
        self.tray_frame = Some(frame);
        self.app_closing = true;
        Ok("ok".into())
    }

    /// A UI is there, with its own tray icon.
    #[cfg(windows)]
    fn app_open(&mut self) {
        if self.tray_frame.take().is_some() {
            self.app_closing = false;
            self.broadcast(Feed::Overlay, &overlay::flag("tray", false));
        }
    }

    /// Once the closing UI is gone, however that was noticed. It may have been asked to show in the meantime.
    #[cfg(windows)]
    fn check_app_gone(&mut self) {
        if !self.app_closing || self.has_subscribed_control_client() {
            return;
        }
        self.app_closing = false;
        let Some(frame) = self.tray_frame.clone() else { return };
        self.broadcast(Feed::Overlay, &frame);
        if self.overlay.interactive {
            self.open_app(None);
        }
    }

    #[cfg(any(target_os = "linux", windows))]
    fn has_subscribed_control_client(&self) -> bool {
        self.clients.values().any(|c| c.feed == Feed::Control && c.subscribed)
    }

    #[cfg(target_os = "linux")]
    fn spawn_overlay_app(&self) {
        let Some(socket) = &self.control_socket else { return };
        let Ok(exe) = std::env::current_exe() else { return };
        let Some(dir) = exe.parent() else { return };
        let app = dir.join("shadowless-app");
        if !app.is_file() { return; }
        let mut cmd = std::process::Command::new(app);
        cmd.args(["--layer", "--resident", "--core"]).arg(socket)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Err(err) = cmd.spawn() {
            shadowless_diagnostics::note_safe(
                &format!("Shadowless: failed to spawn overlay app on demand: {err}"),
                "Shadowless: failed to spawn overlay app on demand",
            );
        } else {
            shadowless_diagnostics::note("Shadowless: spawned overlay app on demand");
        }
    }

    fn broadcast(&mut self, feed: Feed, frame: &str) {
        if frame.len() >= LINE_LIMIT {
            return;
        }
        self.clients.retain(|_, client| {
            client.feed != feed
                || (feed == Feed::Control && !client.subscribed)
                || client.output.try_send(frame.into()).is_ok()
        });
    }

    fn reply(&mut self, id: ClientId, frame: String) {
        let frame = if frame.starts_with("capture-overlays ") && frame.len() < contracts::OVERLAY_FRAME_LIMIT {
            frame
        } else {
            capture::bounded_frame(frame)
        };
        if let Some(client) = self.clients.get(&id) {
            if client.output.try_send(frame).is_err() {
                self.clients.remove(&id);
            }
        }
    }

    fn save_capture_overlays(&mut self, json: &str) -> Result<String, contracts::BackendError> {
        use contracts::BackendError;
        let scene = crate::settings::parse_overlays(json).map_err(BackendError::Transient)?;
        let mut next = self.settings.clone();
        next.capture_overlays = Some(scene.clone());
        self.persist_settings(&next).map_err(|e| BackendError::Transient(e.to_string()))?;
        self.settings = next;
        match self.supervisor.update_overlays(scene) {
            Ok(()) => Ok("ok".into()),
            Err(BackendError::Unsupported) => Ok("saved Capture overlays are unavailable in the current recorder session.".into()),
            Err(error) => Ok(format!("saved Could not update the running capture: {error}")),
        }
    }
}

fn shutdown_requested(shutdown: Option<&AtomicBool>) -> bool {
    shutdown.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// One line saying which operation failed and why, in words (events end up on screen).
/// JSON string literal (quotes, backslashes and control characters escaped).
struct CaptureLayout {
    layout: AudioLayout,
    requested: AudioPlan,
    started: SystemTime,
    effective: bool,
}

impl CaptureLayout {
    fn compile(groups: GroupSet, requested: AudioPlan, started: SystemTime) -> Option<Self> {
        let AudioPlan::Tracks(tracks) = &requested else { return None };
        let mut numbers: Vec<_> = tracks.iter().map(|track| track.number).collect();
        numbers.sort_unstable();
        numbers.dedup();
        if numbers.is_empty() {
            return None;
        }
        let mut layout = AudioLayout { version: 1, groups: Vec::new(), streams: Vec::new() };
        for number in numbers {
            let sources: Vec<_> = tracks.iter().filter(|track| track.number == number).map(|track| {
                match &track.role {
                    TrackRole::Application(app) => contracts::SourceId::App(app.0.clone()),
                    TrackRole::Microphone => contracts::SourceId::Microphone,
                    TrackRole::System => contracts::SourceId::System,
                }
            }).collect();
            let first = sources.first()?;
            let group = groups.groups.iter().find(|group| {
                group.enabled && group.members.contains(first)
                    && sources.iter().all(|source| group.members.contains(source))
            })?;
            if !layout.groups.iter().any(|existing| existing.id == group.id) {
                layout.groups.push(LayoutGroup { id: group.id.clone(), name: group.name.clone(), individual: group.individual });
            }
            layout.streams.push(LayoutStream {
                audio_index: layout.streams.len() as u32,
                group_id: group.id.clone(),
                sources: sources.into_iter().map(|source| match source {
                    contracts::SourceId::App(app) => format!("app:{app}"),
                    contracts::SourceId::Microphone => "mic".into(),
                    contracts::SourceId::System => "system".into(),
                }).collect(),
            });
        }
        Some(Self { layout, requested, started, effective: false })
    }

    fn matches(&self, effective: Option<&EffectiveAudio>) -> bool {
        effective.is_some_and(|audio| {
            audio.config.plan == self.requested && audio.skipped_apps.is_empty()
                && audio.fallback.iter().all(|reason| matches!(reason.as_str(),
                    "IsolationUnavailable" | "DynamicAudioUsesAllOutputs" | "AudioCodecUnavailable"
                    | "AudioBitrateAdjusted" | "AudioBitrateUnavailable"))
        })
    }
}

fn json_str(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn explain(operation: &str, err: &contracts::BackendError) -> String {
    use contracts::BackendError::*;
    let reason = match err {
        Unsupported => "not available in the current capture mode (for example, pause only works while recording)".to_owned(),
        NotRunning => "capture is not running".to_owned(),
        NotRecording | RecordingPaused => err.to_string(),
        PermissionRequired(kind) => format!("permission required ({kind:?})"),
        EngineCrashed { code } => format!("the capture engine stopped (code {code})"),
        Transient(message) => message.clone(),
        UnknownResult { reason, .. } => format!("the result is unknown ({reason})"),
    };
    format!("Could not {operation}: {reason}").replace(['\r', '\n'], " ")
}

fn format_audio_plan(plan: &AudioPlan) -> String {
    let AudioPlan::Tracks(tracks) = plan else {
        return "mixed".into();
    };
    let tracks: Vec<_> = tracks
        .iter()
        .map(|track| {
            let role = match &track.role {
                TrackRole::System => "system".into(),
                TrackRole::Microphone => "mic".into(),
                TrackRole::Application(identity) => {
                    // Keep each capability field within a single whitespace-delimited token.
                    format!(
                        "app:{}",
                        identity
                            .0
                            .escape_default()
                            .to_string()
                            .replace(' ', "\\x20")
                    )
                }
            };
            format!("{}={role}", track.number)
        })
        .collect();
    format!("tracks:{}", tracks.join(","))
}

#[cfg(all(unix, test))]
#[path = "tests.rs"]
pub(super) mod tests;

#[cfg(all(target_os = "linux", test))]
#[path = "../../../gsr-adapter/tests/support/fake_gsr.rs"]
#[allow(dead_code)] // Core uses the media fixture. The adapter tests drive the fake process.
mod spool_fake;

/// A subscribed control client for in-process tests (all platforms; the layout tests use it too).
#[cfg(test)]
fn subscribe(core: &mut Core) -> Receiver<String> {
    let (output, frames) = mpsc::sync_channel(OUTPUT_QUEUE);
    core.clients.insert(0, Client {
        feed: Feed::Control, dialog_listener: false, shows_tray: false, subscribed: false, capture_subscribed: false,
        audio_subscribed: false, shortcut_capture: 0, audio_catalog: None, output, pending_lines: VecDeque::new(),
        written: mpsc::channel().1,
    });
    core.control_input(0, "subscribe");
    frames
}

#[test]
fn a_launcher_error_is_shown_as_an_error_notification() {
    let dir = tempfile::tempdir().unwrap();
    let (mut core, _) = Core::new(Box::new(crate::MockBackend::new(dir.path().into())), AudioPlan::Mixed).unwrap();
    let frames = subscribe(&mut core);
    assert_eq!(frames.try_recv().unwrap(), "ok");
    core.control_input(0, "launcher-error lost");
    assert!(frames.try_recv().unwrap().starts_with("err"), "nobody would see it");
    core.clients.get_mut(&0).unwrap().feed = Feed::Overlay;
    let text = crate::library::escape("Shadowless could not save the clip: capture is \"not\" running");
    core.control_input(0, &format!("launcher-error {text}"));
    let toast: serde_json::Value = serde_json::from_str(&frames.try_recv().unwrap()).unwrap();
    assert_eq!((&toast["ev"], &toast["kind"]), (&"toast".into(), &"error".into()));
    assert_eq!(toast["title"], "Shadowless could not save the clip");
    assert_eq!(toast["detail"], "capture is \"not\" running");
    assert_eq!(frames.try_recv().unwrap(), "ok");
}

#[test]
fn capture_overlay_ipc_validates_and_persists_the_launch_scene() {
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings");
    let (core, _) = Core::new(Box::new(crate::MockBackend::new(dir.path().into())), AudioPlan::Mixed).unwrap();
    let mut core = core.with_settings_path(settings.clone());
    let frames = subscribe(&mut core);
    let scene = serde_json::json!({
        "version": 1, "enabled": true, "layers": [{
            "id": "test", "enabled": true, "path": dir.path().join("team logo.gif"),
            "x": 0.25, "y": 0.1, "width": 0.5, "height": 0.2, "opacity": 75
        }]
    });
    let _ = frames.try_iter().count();
    core.control_input(0, &format!("capture-overlays set {scene}"));
    assert_eq!(frames.try_recv().unwrap(), "ok");
    core.control_input(0, "capture-overlays set {}");
    assert!(frames.try_recv().unwrap().starts_with("err "));
    core.control_input(0, "capture-overlays");
    let reply = frames.try_recv().unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(reply.strip_prefix("capture-overlays ").unwrap()).unwrap(), scene);
    assert_eq!(serde_json::to_value(Settings::load(&settings).requested_capture().overlays).unwrap(), scene);
}

#[cfg(test)]
#[test]
fn device_audio_discloses_explicit_exclusions_and_persists_the_acknowledgement() {
    fn notice(frames: &Receiver<String>) -> serde_json::Value {
        frames.try_iter().find_map(|line| line.strip_prefix("event audio-exclusions ")
            .map(|json| serde_json::from_str(json).unwrap())).expect("pre-capture disclosure")
    }

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("settings");
    let original = concat!("audio_mode=groups\taudio_separate=chat,game  app_audio_disabled=Discord\n",
        "audio_app_choices=%7B%22Browser%22%3A%7B%22game%22%3Afalse%2C%22included%22%3Afalse%7D%7D\n");
    std::fs::write(&path, original).unwrap();
    let open = || {
        let (core, _) = Core::new(Box::new(crate::MockBackend::new(directory.path().into())), AudioPlan::Mixed).unwrap();
        core.with_settings_path(path.clone())
    };
    let mut core = open();
    let frames = subscribe(&mut core);
    assert!(core.start_capture_with_layout(CaptureMode::Replay).is_err());
    assert_eq!(core.supervisor.state(), State::Stopped);
    let first = notice(&frames);
    assert_eq!(first["apps"], serde_json::json!(["Browser", "Discord"]));
    let old = first["fingerprint"].as_str().unwrap();
    core.acknowledge_device_audio(old).unwrap();
    assert_eq!(core.supervisor.state(), State::Replaying);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{original}device_audio_ack={old}\n"));
    core.stop_capture_with_layout().unwrap();
    drop(core);

    let mut core = open();
    core.start_capture_with_layout(CaptureMode::Replay).unwrap();
    core.stop_capture_with_layout().unwrap();
    let frames = subscribe(&mut core);
    core.change_setting("app_audio_disabled", "Discord,Music").unwrap();
    assert!(core.start_capture_with_layout(CaptureMode::Replay).is_err());
    let second = notice(&frames);
    assert_eq!(second["apps"], serde_json::json!(["Browser", "Discord", "Music"]));
    assert_ne!(second["fingerprint"], old);
    assert!(core.acknowledge_device_audio(old).is_err());
    assert_eq!(core.supervisor.state(), State::Stopped);
    core.acknowledge_device_audio(second["fingerprint"].as_str().unwrap()).unwrap();
    core.stop_capture_with_layout().unwrap();
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn disabled_input_starts_no_service_and_leaves_saved_preferences_intact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings");
    let saved = "audio_mode=dual\ninput_layout=qwerty\ninput_sidecar=on\n";
    std::fs::write(&path, saved).unwrap();
    let (core, _) = Core::new(Box::new(crate::MockBackend::new(dir.path().into())), AudioPlan::Mixed).unwrap();
    assert!(core.input.is_none());
    let core = core.with_settings_path(path.clone());
    assert!(core.input.is_none());
    assert_eq!(core.settings.look["input_layout"], "qwerty");
    assert_eq!(core.settings.look["input_sidecar"], "on");
    assert_eq!(std::fs::read_to_string(path).unwrap(), saved);
    let clip = dir.path().join("clip.mp4");
    core.write_input_sidecar(&clip);
    assert!(!shadowless_input::sidecar_path(&clip).exists());
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn disabled_input_rejects_authorization_before_running_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let (mut core, _) = Core::new(Box::new(crate::MockBackend::new(dir.path().into())), AudioPlan::Mixed).unwrap();
    assert!(core.input_access(|_| panic!("authorization job ran")).is_err());
    assert!(!core.dialog.active());
    let frames = subscribe(&mut core);
    assert_eq!(frames.try_recv().unwrap(), "ok");
    for command in ["input grant 1234:5678:keyboard", "input revoke"] {
        core.control_input(0, command);
        assert_eq!(frames.try_recv().unwrap(), r#"err Transient("input is unavailable")"#);
    }
    assert!(frames.try_recv().is_err());
}

#[test]
fn folder_dialog_rejects_a_second_request_and_keeps_overlay_hotkey_intent() {
    let dir = tempfile::tempdir().unwrap();
    let (mut core, _) = Core::new(Box::new(crate::MockBackend::new(dir.path().into())), AudioPlan::Mixed).unwrap();
    let frames = subscribe(&mut core);
    assert_eq!(frames.try_recv().unwrap(), "ok");
    core.set_interactive(true);
    assert_eq!(frames.try_recv().unwrap(), "event interactive on");
    core.control_input(0, "dialog begin");
    assert_eq!(frames.try_recv().unwrap(), "event portal-select on");
    assert_eq!(frames.try_recv().unwrap(), "ok");
    core.control_input(0, "dialog begin");
    assert!(frames.try_recv().unwrap().contains("dialog is already open"));
    core.control_input(0, "start");
    assert!(frames.try_recv().unwrap().contains("dialog is already open"));
    core.shortcut_action("toggle-overlay");
    assert_eq!(frames.try_recv().unwrap(), "event interactive off");
    core.control_input(0, "dialog end");
    assert_eq!(frames.try_recv().unwrap(), "event portal-select off done");
    assert_eq!(frames.try_recv().unwrap(), "ok");
    assert!(!core.overlay.interactive);
    core.shortcut_action("toggle-overlay");
    assert!(core.overlay.interactive);
}

#[test]
fn shortcut_capture_suppresses_actions_until_released_or_disconnected() {
    let dir = tempfile::tempdir().unwrap();
    let (mut core, _) = Core::new(Box::new(crate::MockBackend::new(dir.path().into())), AudioPlan::Mixed).unwrap();
    let frames = subscribe(&mut core);
    assert_eq!(frames.try_recv().unwrap(), "ok");
    for token in [1, 2] {
        core.control_input(0, &format!("shortcut-capture {token}"));
        assert_eq!(frames.try_recv().unwrap(), "ok");
        core.shortcut_action("toggle-overlay");
        assert!(!core.overlay.interactive);
        assert_eq!(frames.try_recv().unwrap(), format!("event shortcut-captured {token} Alt+X"));
        core.control_input(0, "shortcut toggle-overlay");
        assert!(!core.overlay.interactive);
        assert_eq!(frames.try_recv().unwrap(), format!("event shortcut-captured {token} Alt+X"));
        assert_eq!(frames.try_recv().unwrap(), "ok");
    }
    core.control_input(0, "shortcut-capture 0");
    assert_eq!(frames.try_recv().unwrap(), "ok");
    core.control_input(0, "shortcut toggle-overlay");
    assert!(core.overlay.interactive);
    core.control_input(0, "shortcut-capture 3");
    core.clients.remove(&0);
    core.shortcut_action("toggle-overlay");
    assert!(!core.overlay.interactive);
}

#[cfg(all(target_os = "linux", test))]
mod spool_lifecycle_tests {
    use super::*;
    use std::{fs, path::{Path, PathBuf}, process::Command};

    type FakeSink = Arc<Mutex<Option<contracts::EventSink>>>;

    struct FakeRecorder {
        root: PathBuf,
        scenario: &'static str,
        sink: FakeSink,
        launch: Option<contracts::AudioSpoolLaunch>,
        base: Option<PathBuf>,
    }

    impl CaptureBackend for FakeRecorder {
        fn capabilities(&self) -> contracts::Capabilities {
            contracts::Capabilities {
                engine_info: Some(gsr_adapter::parse_engine_info(Some(spool_fake::info(self.scenario)))),
                simultaneous_record_and_replay: true,
                ..Default::default()
            }
        }

        fn start(&mut self, mode: CaptureMode, _: &AudioPlan) -> Result<(), contracts::BackendError> {
            self.launch = contracts::launch_audio_spool();
            if mode == CaptureMode::Recording {
                if let Some(spool) = &self.launch {
                    self.base = Some(spool_fake::write_spool(&spool.directory, &self.root));
                }
            }
            Ok(())
        }

        fn events(&mut self, sink: contracts::EventSink) { *self.sink.lock().unwrap() = Some(sink); }
        fn save_clip(&mut self) -> Result<(), contracts::BackendError> { Err(contracts::BackendError::Unsupported) }
        fn stop(&mut self) { self.launch = None; self.base = None; }

        fn set_recording(&mut self, on: bool) -> Result<(), contracts::BackendError> {
            if on {
                let launch = self.launch.as_ref().unwrap();
                self.base = Some(spool_fake::write_spool(&launch.directory, &self.root));
            } else {
                let launch = self.launch.as_ref().unwrap().clone();
                let events = self.stop_with_events()?;
                self.launch = Some(launch);
                let sink = self.sink.lock().unwrap();
                for event in events {
                    match event {
                        Event::AudioRecordingCommitted { path, streams, inventory, .. } => {
                            (self.launch.as_ref().unwrap().recording_stopped)(path, streams, inventory);
                        }
                        event => sink.as_ref().unwrap()(event),
                    }
                }
            }
            Ok(())
        }

        fn stop_with_events(&mut self) -> Result<Vec<Event>, contracts::BackendError> {
            let Some(launch) = self.launch.take() else { return Ok(Vec::new()) };
            let Some(path) = self.base.take() else { return Ok(Vec::new()) };
            (launch.finalizing)();
            if self.scenario == "spool-reject" {
                return Err(contracts::BackendError::Transient("STOP rejected".into()));
            }
            let receipt_scenario = self.scenario == "spool-normal" || self.scenario.starts_with("spool-receipt") || self.scenario.starts_with("spool-inventory");
            if receipt_scenario || matches!(self.scenario, "spool-durable-commit" | "spool-durable-commit-foreign-stage") {
                fs::copy(self.root.join("final.mkv"), &path).unwrap();
            }
            let engine_dir = launch.directory.join("shadowless-audio-fake");
            if receipt_scenario {
                // `shadowless_audio_commit_cleanup|1`: the journal is retired; the manifest keeps the receipt.
                use std::os::unix::fs::MetadataExt;
                let identity = fs::metadata(&path).unwrap();
                let ino = if self.scenario == "spool-receipt-foreign" { identity.ino().wrapping_add(7) } else { identity.ino() };
                let manifest = engine_dir.join("manifest.json");
                let mut value: serde_json::Value = serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
                value["published_dev"] = identity.dev().into();
                value["published_ino"] = ino.into();
                fs::write(&manifest, value.to_string()).unwrap();
            }
            let inventory = self.scenario.starts_with("spool-inventory").then(|| {
                let mut inventory = contracts::TerminalInventory {
                    kind: contracts::TerminalKind::Recording, path: Some(path.clone()), streams: 2, success: true,
                    reason: None, omitted: Vec::new(), additional_omissions: 0,
                    stems: vec![contracts::TerminalStem {
                        index: 1, title: "App: Synthetic".into(), spool: Some(engine_dir.join("0.mkv")),
                        packets: 10, duration_us: 100_000, status: "included".into(),
                    }],
                };
                match self.scenario {
                    "spool-inventory-foreign-spool" => inventory.stems[0].spool = Some(engine_dir.join("9.mkv")),
                    "spool-inventory-too-long" => inventory.stems[0].duration_us = 3_600_000_000,
                    "spool-inventory-extra-stem" => {
                        let mut extra = inventory.stems[0].clone();
                        extra.index = 2;
                        inventory.stems.push(extra);
                    }
                    _ => {}
                }
                Box::new(inventory)
            });
            if matches!(self.scenario, "spool-durable-commit" | "spool-durable-commit-foreign-stage") {
                use std::os::unix::fs::MetadataExt;
                let identity = fs::metadata(&path).unwrap();
                // The stage is the file that became `base`; a foreign stage identity means the receipt does not describe it.
                let stage_ino = if self.scenario == "spool-durable-commit" { identity.ino() } else { identity.ino().wrapping_add(7) };
                fs::write(launch.directory.join("shadowless-audio-fake/commit.json"), serde_json::json!({
                    "version": 1, "state": "committed", "base": &path,
                    "stage": path.with_extension("dynamic-test"), "stage_dev": identity.dev(), "stage_ino": stage_ino,
                    "base_dev": identity.dev(), "base_ino": identity.ino().wrapping_add(1), "end_us": 1_000_000,
                }).to_string()).unwrap();
            }
            let proof = Event::AudioRecordingCommitted {
                spool: launch.directory, path: path.clone(),
                streams: (self.scenario != "spool-no-event").then_some(2),
                inventory,
            };
            Ok(vec![proof, Event::ClipSaved { path, ts: SystemTime::now() }])
        }
    }

    fn fixture(root: &Path) {
        let generate = |args: &[&str], name| {
            assert!(Command::new("ffmpeg").args(["-nostdin", "-v", "error"])
                .args(args).arg(root.join(name)).status().unwrap().success());
        };
        generate(&["-f", "lavfi", "-i", "color=size=64x64:duration=1", "-c:v", "mpeg4"], "base.mkv");
        generate(&["-f", "lavfi", "-i", "sine=duration=1", "-c:a", "aac"], "stem.mkv");
        generate(&["-i", root.join("base.mkv").to_str().unwrap(), "-i", root.join("stem.mkv").to_str().unwrap(),
            "-c", "copy", "-metadata:s:a:0", "title=App: Synthetic"], "final.mkv");
    }

    fn core(root: &Path, scenario: &'static str, routing: &str) -> (Core, FakeSink) {
        let sink = FakeSink::default();
        let backend = FakeRecorder {
            root: root.to_path_buf(), scenario, sink: sink.clone(),
            launch: None, base: None,
        };
        let (core, _) = Core::new(Box::new(backend), AudioPlan::Mixed).unwrap();
        let mut core = core.with_clips_dir(root.to_path_buf());
        core.advanced_app_audio = true;
        core.settings.set("audio_routing", routing).unwrap();
        (core, sink)
    }

    fn sessions(root: &Path) -> Vec<PathBuf> {
        fs::read_dir(root.join(".shadowless-spool")).unwrap()
            .map(|entry| entry.unwrap().path()).collect()
    }

    fn journal(session: &Path) -> serde_json::Value {
        serde_json::from_slice(&fs::read(session.join("session.json")).unwrap()).unwrap()
    }

    #[test]
    fn successful_recording_stop_verifies_then_removes_the_session() {
        let _serial = crate::test_serial();
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        let (mut core, _) = core(root.path(), "spool-normal", "dynamic");
        core.settings.game_folders = Some(false);
        core.start_capture_with_layout(CaptureMode::Recording).unwrap();
        let dirs = sessions(root.path());
        assert_eq!(dirs.len(), 1);
        let state = journal(&dirs[0]);
        assert_eq!(state["state"], "capturing");
        assert_eq!(state["engine_pin"], "gsr-contract-v1");
        assert_eq!(state["mode"], "recording");
        assert!(state["base"].as_str().is_some_and(|path| Path::new(path).is_file()));
        core.stop_capture_with_layout().unwrap();
        assert!(sessions(root.path()).is_empty());
        assert_eq!(fs::read(state["base"].as_str().unwrap()).unwrap(), fs::read(root.path().join("final.mkv")).unwrap());
    }

    /// Physical-test failure 2026-12-10 (`Audio spool: Not a directory`): Core's clips folder reached through a
    /// symlinked ancestor (the test bundle's `runs/current`). A dynamic recording must start, finish and leave no
    /// session behind, exactly as with the real path.
    #[test]
    fn dynamic_capture_starts_when_the_clips_folder_has_a_symlinked_ancestor() {
        let _serial = crate::test_serial();
        let base = tempfile::tempdir().unwrap();
        let real = base.path().join("runs/20261210-140443/clips");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink("20261210-140443", base.path().join("runs/current")).unwrap();
        let configured = base.path().join("runs/current/clips");
        fixture(&real);
        let (mut core, _) = core(&configured, "spool-normal", "dynamic");
        core.start_capture_with_layout(CaptureMode::Recording).expect("the spool opens through the symlinked ancestor");
        assert_eq!(sessions(&real).len(), 1);
        core.stop_capture_with_layout().unwrap();
        assert!(sessions(&real).is_empty());
    }

    #[test]
    fn reconnected_migrated_clips_become_active_on_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let fallback = dir.path().join("default");
        fs::create_dir(&fallback).unwrap();
        let target = dir.path().join("removable");
        let chosen = dir.path().join("custom-clips");
        std::os::unix::fs::symlink(&target, &chosen).unwrap();
        let legacy = dir.path().join("Shadowless.conf");
        fs::write(&legacy, format!("[General]\noutputDirectory={}\n", chosen.display())).unwrap();
        let settings = dir.path().join("core-settings");
        let profile = Settings::lock_profile(&settings).unwrap();
        profile.migrate_legacy(&legacy, Some(&fallback));
        assert_eq!(Settings::load(&settings).output_root.as_deref(), Some(chosen.as_path()));

        let (core, _) = Core::new(Box::new(crate::MockBackend::new(fallback.clone())), AudioPlan::Mixed).unwrap();
        let mut core = core.with_clips_dir(fallback.clone()).with_settings_path(settings.clone());
        core.load_output_policy();
        assert_eq!(core.clips_dir.as_deref(), Some(fallback.as_path()));

        let replies = subscribe(&mut core);
        assert_eq!(replies.try_recv().unwrap(), "ok");
        fs::create_dir(&target).unwrap();
        core.control_input(0, "clips-dir");
        assert_eq!(replies.try_recv().unwrap(), "event library-changed");
        assert_eq!(
            replies.try_recv().unwrap(),
            format!("clips-dir {}", crate::library::escape(&target.to_string_lossy())),
        );
        fs::remove_dir(&target).unwrap();
        core.control_input(0, "library");
        assert_eq!(replies.try_recv().unwrap(), "event library-changed");
        assert!(replies.try_recv().unwrap().starts_with("library "));
        assert_eq!(core.clips_dir.as_deref(), Some(fallback.as_path()));

        fs::create_dir(&target).unwrap();
        core.start_capture(CaptureMode::Recording).unwrap();
        assert_eq!(core.clips_dir.as_deref(), Some(target.as_path()));
        assert_eq!(core.supervisor.effective_capture().unwrap().unwrap().config.output_root.as_deref(), Some(target.as_path()));
        assert_eq!(Settings::load(&settings).output_root.as_deref(), Some(chosen.as_path()));
    }

    #[test]
    fn switching_the_output_folder_journals_it_for_spool_discovery() {
        let _serial = crate::test_serial();
        let (anchor, first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let new_core = || {
            let (core, _) = Core::new(Box::new(crate::MockBackend::new(anchor.path().to_owned())), AudioPlan::Mixed).unwrap();
            core.with_clips_dir(anchor.path().to_owned())
        };
        let mut core = new_core();
        core.output_override_private = Some(false);
        for dir in [first.path(), second.path()] {
            core.settings.output_root = Some(dir.to_owned());
            core.refresh_clips_dir();
            assert_eq!(core.clips_dir.as_deref(), Some(dir));
        }
        drop(core);
        let roots = crate::spool::previous_roots(anchor.path()).unwrap();
        for dir in [first.path(), second.path()] {
            assert!(roots.iter().any(|root| root == dir), "{dir:?} missing from {roots:?}");
        }
    }

    #[test]
    fn durable_engine_commit_matching_the_published_file_is_cleaned() {
        // The receipt names the stage that became the clip (base_ino is the pre-remux original, so it differs by design).
        let _serial = crate::test_serial();
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        let (mut core, _) = core(root.path(), "spool-durable-commit", "dynamic");
        let frames = subscribe(&mut core);
        core.start_capture_with_layout(CaptureMode::Recording).unwrap();
        let session = sessions(root.path()).pop().unwrap();
        core.stop_capture_with_layout().unwrap();
        assert!(!session.join("shadowless-audio-fake/commit.json").exists());
        assert!(!session.join("shadowless-audio-fake/0.mkv").exists());
        assert!(frames.try_iter().any(|line| line.starts_with("event clip ")));
    }

    #[test]
    fn publication_receipt_and_terminal_inventory_authorize_cleanup() {
        for scenario in ["spool-receipt", "spool-inventory"] {
            let _serial = crate::test_serial();
            let root = tempfile::tempdir().unwrap();
            fixture(root.path());
            let (mut core, _) = core(root.path(), scenario, "dynamic");
            let frames = super::subscribe(&mut core);
            core.start_capture_with_layout(CaptureMode::Recording).unwrap();
            let session = sessions(root.path()).pop().unwrap();
            core.stop_capture_with_layout().unwrap();
            assert!(!session.exists(), "{scenario}");
            assert!(frames.try_iter().any(|line| line.starts_with("event clip ")), "{scenario}");
        }
    }

    #[test]
    fn rejected_receipts_and_inventories_preserve_the_spool() {
        for scenario in [
            "spool-receipt-foreign", "spool-inventory-foreign-spool", "spool-inventory-too-long", "spool-inventory-extra-stem",
        ] {
            let _serial = crate::test_serial();
            let root = tempfile::tempdir().unwrap();
            fixture(root.path());
            let (mut core, _) = core(root.path(), scenario, "dynamic");
            let frames = super::subscribe(&mut core);
            core.start_capture_with_layout(CaptureMode::Recording).unwrap();
            let session = sessions(root.path()).pop().unwrap();
            assert!(core.stop_capture_with_layout().is_err(), "{scenario}");
            assert!(session.join("shadowless-audio-fake/0.mkv").is_file(), "{scenario}");
            assert!(session.join("shadowless-audio-fake/manifest.json").is_file(), "{scenario}");
            assert!(!frames.try_iter().any(|line| line.starts_with("event clip ")), "{scenario}");
        }
    }

    #[test]
    fn durable_engine_commit_for_a_foreign_stage_is_retained() {
        let _serial = crate::test_serial();
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        let (mut core, _) = core(root.path(), "spool-durable-commit-foreign-stage", "dynamic");
        let frames = subscribe(&mut core);
        core.start_capture_with_layout(CaptureMode::Recording).unwrap();
        let session = sessions(root.path()).pop().unwrap();
        assert!(core.stop_capture_with_layout().is_err());
        assert!(session.join("shadowless-audio-fake/commit.json").is_file());
        assert!(session.join("shadowless-audio-fake/0.mkv").is_file());
        assert!(!frames.try_iter().any(|line| line.starts_with("event clip ")));
    }

    #[test]
    fn rejected_stop_retains_recoverable_inputs_and_notifies() {
        let _serial = crate::test_serial();
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        let (mut core, _) = core(root.path(), "spool-reject", "dynamic");
        let frames = subscribe(&mut core);
        core.start_capture_with_layout(CaptureMode::Recording).unwrap();
        assert!(core.stop_capture_with_layout().is_err());
        assert!(frames.try_iter().any(|frame| frame == "event recovery-changed"));
        assert_failed(root.path());
    }

    #[test]
    fn mismatched_streams_or_missing_finalize_proof_retain_the_spool() {
        let _serial = crate::test_serial();
        for scenario in ["spool-invalid-file", "spool-no-event"] {
            let root = tempfile::tempdir().unwrap();
            fixture(root.path());
            let (mut core, _) = core(root.path(), scenario, "dynamic");
            core.start_capture_with_layout(CaptureMode::Recording).unwrap();
            assert!(core.stop_capture_with_layout().is_err());
            assert_failed(root.path());
        }
    }

    #[test]
    fn crash_releases_the_lease_and_retry_uses_a_fresh_directory() {
        let _serial = crate::test_serial();
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        let (mut core, sink) = core(root.path(), "spool-normal", "dynamic");
        let frames = subscribe(&mut core);
        core.start_capture_with_layout(CaptureMode::Recording).unwrap();
        let first = sessions(root.path()).pop().unwrap();
        sink.lock().unwrap().as_ref().unwrap()(Event::Failed(contracts::BackendError::EngineCrashed { code: 42 }));
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let event = core.inbox.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            if let Message::Backend(event) = event {
                core.publish_backend(event);
            }
            if sessions(root.path()).len() == 2 { break; }
        }
        assert_eq!(journal(&first)["state"], "failed");
        assert!(frames.try_iter().any(|frame| frame == "event recovery-changed"));
        assert_eq!(crate::spool::scan(root.path()).unwrap()[0].class, crate::spool::Class::Recoverable);
        core.stop_capture_with_layout().unwrap();
        assert_eq!(sessions(root.path()), [first]);
    }

    #[test]
    fn disk_warning_allows_dynamic_capture_to_start() {
        let _serial = crate::test_serial();
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        let (mut core, _) = core(root.path(), "spool-normal", "dynamic");
        core.audio_spool.lock().unwrap().free_space_override = Some(1);
        let frames = subscribe(&mut core);
        core.start_capture_with_layout(CaptureMode::Recording).unwrap();
        assert!(frames.try_iter().any(|frame| frame.starts_with("event capture-health ") && frame.contains("audio-spool-space")));
        assert_eq!(core.supervisor.state(), State::Recording);
        core.stop_capture_with_layout().unwrap();
    }

    #[test]
    fn startup_subscription_replays_orphan_notification_and_dismiss_keeps_inputs() {
        let _serial = crate::test_serial();
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        let (mut core, _) = core(root.path(), "spool-replay", "dynamic");
        let existing = subscribe(&mut core);
        assert_eq!(existing.try_recv().unwrap(), "ok");
        let orphan = crate::spool::open_session(root.path()).unwrap();
        let dir = orphan.env_value().to_path_buf();
        let base = spool_fake::write_spool(&dir, root.path());
        drop(orphan);
        core.sweep_recovery_on_start();
        assert!(existing.try_iter().any(|frame| frame == "event recovery-changed"));
        let frames = subscribe(&mut core);
        assert_eq!(frames.try_iter().collect::<Vec<_>>(), ["ok", "event recovery-changed"]);
        let id = dir.file_name().unwrap().to_str().unwrap();
        core.control_input(0, &format!("recovery spool-dismiss {id}"));
        assert!(frames.try_iter().any(|frame| frame == "ok"));
        assert!(crate::spool::scan(root.path()).unwrap().is_empty());
        assert!(dir.join("shadowless-audio-fake/0.mkv").is_file());
        assert!(base.is_file());
    }

    #[test]
    fn concurrent_replay_sessions_are_distinct_and_static_opens_none() {
        let _serial = crate::test_serial();
        let root = tempfile::tempdir().unwrap();
        let (mut first, _) = core(root.path(), "spool-replay", "dynamic");
        let (mut second, _) = core(root.path(), "spool-replay", "dynamic");
        let (mut static_capture, _) = core(root.path(), "spool-replay", "static");
        static_capture.start_capture_with_layout(CaptureMode::Replay).unwrap();
        assert!(!root.path().join(".shadowless-spool").exists());
        first.start_capture_with_layout(CaptureMode::Replay).unwrap();
        let first_session = sessions(root.path()).pop().unwrap();
        second.start_capture_with_layout(CaptureMode::Replay).unwrap();
        assert_eq!(sessions(root.path()).len(), 2);
        assert_eq!(journal(&first_session)["mode"], "replay");
        assert!(crate::spool::scan(root.path()).unwrap().is_empty());
        second.stop_capture_with_layout().unwrap();
        assert_eq!(sessions(root.path()), [first_session]);
        first.stop_capture_with_layout().unwrap();
        assert!(sessions(root.path()).is_empty());
    }

    #[test]
    fn stopping_a_recording_beside_replay_verifies_only_that_recording() {
        let _serial = crate::test_serial();
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        let (mut core, _) = core(root.path(), "spool-normal", "dynamic");
        core.audio_spool.lock().unwrap().free_space_override = Some(1);
        let frames = subscribe(&mut core);
        core.start_capture_with_layout(CaptureMode::RecordingWithReplay).unwrap();
        assert!(!frames.try_iter().any(|frame| frame.contains("audio-spool-space")));
        let session = sessions(root.path()).pop().unwrap();
        assert_eq!(journal(&session)["mode"], "recording-with-replay");
        core.set_replay_recording(true).unwrap();
        assert!(frames.try_iter().any(|frame| frame.contains("audio-spool-space")));
        let base = journal(&session)["base"].as_str().unwrap().to_owned();
        core.set_replay_recording(false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while session.join("shadowless-audio-fake").exists() {
            let message = core.inbox.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            if let Message::Backend(event) = message { core.publish_backend(event); }
        }
        assert_eq!(journal(&session)["state"], "capturing");
        assert_eq!(journal(&session)["base"], serde_json::Value::Null);
        assert_eq!(core.supervisor.state(), State::Replaying);
        assert!(Path::new(&base).is_file());
        core.stop_capture_with_layout().unwrap();
        assert!(sessions(root.path()).is_empty());
    }

    #[test]
    fn record_off_reports_verification_failure_without_stopping_replay() {
        let _serial = crate::test_serial();
        let root = tempfile::tempdir().unwrap();
        fixture(root.path());
        let (mut core, _) = core(root.path(), "spool-no-event", "dynamic");
        core.start_capture_with_layout(CaptureMode::RecordingWithReplay).unwrap();
        core.set_replay_recording(true).unwrap();
        assert!(core.set_replay_recording(false).is_err());
        assert_eq!(core.supervisor.state(), State::Replaying);
        assert!(core.stop_capture_with_layout().is_err());
        assert_failed(root.path());
    }

    fn assert_failed(root: &Path) {
        let session = sessions(root).pop().unwrap();
        let state = journal(&session);
        assert_eq!(state["state"], "failed");
        assert_eq!(fs::read(state["base"].as_str().unwrap()).unwrap(), fs::read(root.join("base.mkv")).unwrap());
        assert!(session.join("shadowless-audio-fake/0.mkv").is_file());
        assert_eq!(crate::spool::scan(root).unwrap()[0].class, crate::spool::Class::Recoverable);
    }

}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    fn fixture(path: &Path) -> bool {
        let tools = shadowless_media::ToolPaths::default();
        if [&tools.ffmpeg, &tools.ffprobe].iter().any(|tool| {
            !Command::new(tool).arg("-version").output().is_ok_and(|result| result.status.success())
        }) {
            return false;
        }
        assert!(Command::new(&tools.ffmpeg).args([
            "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=64x64:duration=1",
            "-f", "lavfi", "-i", "sine=duration=1", "-c:v", "mpeg4", "-c:a", "aac",
        ]).arg(path).status().unwrap().success());
        true
    }

    #[test]
    fn observed_layout_is_embedded_from_synthetic_final_streams() {
        let temp = tempfile::tempdir().unwrap();
        let tools = shadowless_media::ToolPaths::default();
        let root = temp.path().canonicalize().unwrap();
        let clip = root.join("dynamic.mkv");
        if [&tools.ffmpeg, &tools.ffprobe].iter().any(|tool| {
            !Command::new(tool).arg("-version").output().is_ok_and(|result| result.status.success())
        }) { return; }
        assert!(Command::new(&tools.ffmpeg).args([
            "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=64x64:duration=1",
            "-f", "lavfi", "-i", "sine=duration=1", "-map", "0:v",
            "-map", "1:a", "-map", "1:a", "-map", "1:a", "-c:v", "mpeg4", "-c:a", "aac",
            "-metadata:s:a:0", "title=Microphone", "-metadata:s:a:1", "title=PC (other)",
            "-metadata:s:a:2", "title=App (off): Discord",
        ]).arg(&clip).status().unwrap().success());
        let (core, _) = Core::new(Box::new(crate::MockBackend::new(root.clone())), AudioPlan::Mixed).unwrap();
        let mut core = core.with_clips_dir(root.clone());
        // Audio-layout fixtures keep a fixed output path; game-folder moves are tested separately.
        core.settings.game_folders = Some(false);
        core.advanced_app_audio = true;
        core.chapters = Some(markers::ChapterWorker::start(
            tools.clone(), core.sender.clone(), Arc::clone(&core.marked_recordings), Arc::clone(&core.finalizing_layouts),
        ).unwrap());
        core.publish_backend(Event::AudioEffective(Some(Box::new(EffectiveAudio {
            config: contracts::AudioConfig { routing: contracts::AudioRouting::Dynamic, ..Default::default() },
            fallback: Vec::new(), skipped_apps: Vec::new(),
        }))));
        core.publish_backend(Event::DynamicAudio(contracts::DynamicAudioEvent::Overflow { name: "Overflow App".into() }));
        core.publish_backend(Event::ClipSaved { path: clip.clone(), ts: SystemTime::now() });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let message = core.inbox.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
            if let Message::AudioLayoutUnavailable { reason, .. } = &message {
                panic!("layout unavailable: {reason}");
            }
            if let Message::ClipFinalized { path, publish, .. } = message {
                assert_eq!(path, clip);
                assert!(publish);
                break;
            }
        }
        let service = shadowless_media::MediaService::new(&root, tools).unwrap();
        let probe = service.probe(&clip, &shadowless_media::CancellationToken::new()).unwrap();
        let layout = probe.audio_layout.unwrap();
        assert_eq!(layout.streams[1].sources, ["system", "unknown mixed sources"]);
        // The excluded app's stem is not kept in the saved clip (stream copy of the rest).
        assert_eq!(layout.streams.len(), 2);
        assert_eq!(probe.streams.iter().filter(|s| s.kind == shadowless_media::StreamKind::Audio).count(), 2);
        assert!(!probe.streams.iter().any(|stream| stream.title().is_some_and(|t| t.contains("Discord"))));
        let worker = core.chapters.take().unwrap();
        drop(worker.jobs);
        worker.thread.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_groups_finalization_checks_inventory_and_keeps_the_clip_on_mix_failure() {
        let tools = shadowless_media::ToolPaths::default();
        if [&tools.ffmpeg, &tools.ffprobe].iter().any(|tool| {
            !Command::new(tool)
                .arg("-version")
                .output()
                .is_ok_and(|result| result.status.success())
        }) {
            return;
        }
        for (invalid_inventory, tool_failure) in [(false, false), (true, false), (false, true)] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let clip = root.join("Replay.mkv");
            assert!(Command::new(&tools.ffmpeg)
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=64x64:duration=1",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=1",
                    "-map",
                    "0:v",
                    "-map",
                    "1:a",
                    "-map",
                    "1:a",
                    "-c:v",
                    "mpeg4",
                    "-c:a",
                    "aac",
                    "-metadata:s:a:0",
                    "title=PC (other)",
                    "-metadata:s:a:1",
                    "title=App: Discord",
                ])
                .arg(&clip)
                .status()
                .unwrap()
                .success());
            let original = std::fs::read(&clip).unwrap();
            let (core, _) = Core::new(
                Box::new(crate::MockBackend::new(root.clone())),
                AudioPlan::Mixed,
            )
            .unwrap();
            let mut core = core.with_clips_dir(root.clone());
            // Audio-layout fixtures keep a fixed output path; game-folder moves are tested separately.
            core.settings.game_folders = Some(false);
            core.advanced_app_audio = true;
            let mut worker_tools = tools.clone();
            if tool_failure {
                worker_tools.ffmpeg = "false".into();
            }
            core.chapters = Some(
                markers::ChapterWorker::start(
                    worker_tools,
                    core.sender.clone(),
                    Arc::clone(&core.marked_recordings),
                    Arc::clone(&core.finalizing_layouts),
                )
                .unwrap(),
            );
            let mut config = contracts::AudioConfig {
                mic_enabled: Some(false),
                ..Default::default()
            };
            config.set_mode_layout(contracts::AudioMode::Groups, Default::default());
            core.publish_backend(Event::AudioEffective(Some(Box::new(EffectiveAudio {
                config,
                fallback: Vec::new(),
                skipped_apps: Vec::new(),
            }))));
            let stems = ["PC (other)", "App: Discord"]
                .into_iter()
                .enumerate()
                .map(|(index, title)| contracts::TerminalStem {
                    index: index as u32 + 1,
                    title: title.into(),
                    spool: None,
                    packets: 10,
                    duration_us: 900_000,
                    status: "included".into(),
                })
                .collect();
            core.publish_backend(Event::DynamicAudio(contracts::DynamicAudioEvent::Terminal(
                Box::new(contracts::TerminalInventory {
                    kind: contracts::TerminalKind::Replay,
                    path: Some(clip.clone()),
                    streams: if invalid_inventory { 4 } else { 3 },
                    success: true,
                    reason: None,
                    stems,
                    omitted: Vec::new(),
                    additional_omissions: 0,
                }),
            )));
            core.publish_backend(Event::ClipSaved {
                path: clip.clone(),
                ts: SystemTime::now(),
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut failure = None;
            loop {
                match core
                    .inbox
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                {
                    Message::AudioLayoutUnavailable { path, reason } => {
                        assert_eq!(path, clip);
                        failure = Some(reason);
                    }
                    Message::ClipFinalized {
                        path,
                        publish,
                        groups_fallback,
                    } => {
                        assert_eq!(path, clip);
                        assert_eq!(publish, !invalid_inventory);
                        assert_eq!(groups_fallback, invalid_inventory || tool_failure);
                        break;
                    }
                    _ => {}
                }
            }
            if invalid_inventory || tool_failure {
                assert!(failure.is_some());
                assert_eq!(
                    failure.as_deref() == Some(audio_layout::INVENTORY_MISMATCH),
                    invalid_inventory
                );
                assert_eq!(std::fs::read(&clip).unwrap(), original);
            } else {
                assert!(failure.is_none());
                let probe = shadowless_media::MediaService::new(&root, tools.clone())
                    .unwrap()
                    .probe(&clip, &shadowless_media::CancellationToken::new())
                    .unwrap();
                let layout = probe.audio_layout.unwrap();
                assert_eq!(
                    layout
                        .groups
                        .iter()
                        .map(|group| group.name.as_str())
                        .collect::<Vec<_>>(),
                    ["PC", "Game", "Chat", "Music"]
                );
                assert_eq!(layout.streams[2].sources, ["app:Discord"]);
            }
            let worker = core.chapters.take().unwrap();
            drop(worker.jobs);
            worker.thread.join().unwrap();
        }
    }

    #[test]
    fn replay_contradicting_its_terminal_inventory_is_kept_but_not_announced() {
        let tools = shadowless_media::ToolPaths::default();
        if [&tools.ffmpeg, &tools.ffprobe].iter().any(|tool| {
            !Command::new(tool).arg("-version").output().is_ok_and(|result| result.status.success())
        }) { return; }
        for matching in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let clip = root.join("Replay.mkv");
            assert!(Command::new(&tools.ffmpeg).args([
                "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=64x64:duration=1", "-f", "lavfi", "-i", "sine=duration=1",
                "-map", "0:v", "-map", "1:a", "-map", "1:a", "-c:v", "mpeg4", "-c:a", "aac",
                "-metadata:s:a:0", "title=PC (other)", "-metadata:s:a:1", "title=App: Game",
            ]).arg(&clip).status().unwrap().success());
            let (core, _) = Core::new(Box::new(crate::MockBackend::new(root.clone())), AudioPlan::Mixed).unwrap();
            let mut core = core.with_clips_dir(root.clone());
            // Audio-layout fixtures keep a fixed output path; game-folder moves are tested separately.
            core.settings.game_folders = Some(false);
            core.advanced_app_audio = true;
            core.chapters = Some(markers::ChapterWorker::start(
                tools.clone(), core.sender.clone(), Arc::clone(&core.marked_recordings), Arc::clone(&core.finalizing_layouts),
            ).unwrap());
            core.publish_backend(Event::AudioEffective(Some(Box::new(EffectiveAudio {
                config: contracts::AudioConfig { routing: contracts::AudioRouting::Dynamic, ..Default::default() },
                fallback: Vec::new(), skipped_apps: Vec::new(),
            }))));
            let stem = |index, title: &str| contracts::TerminalStem {
                index, title: title.into(), spool: None, packets: 10, duration_us: 900_000, status: "included".into(),
            };
            // The mismatching report claims a third audio stream the saved file does not have.
            let mut stems = vec![stem(1, "PC (other)"), stem(2, "App: Game")];
            if !matching { stems.push(stem(3, "App: Voice")); }
            core.publish_backend(Event::DynamicAudio(contracts::DynamicAudioEvent::Terminal(Box::new(contracts::TerminalInventory {
                kind: contracts::TerminalKind::Replay, path: Some(clip.clone()), streams: stems.len() as u32 + 1,
                success: true, reason: None, stems, omitted: Vec::new(), additional_omissions: 0,
            }))));
            let frames = super::subscribe(&mut core);
            core.publish_backend(Event::ClipSaved { path: clip.clone(), ts: SystemTime::now() });
            // Run Core's own event loop until the worker's outcome has been handled.
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let timer = { let stop = stop.clone(); std::thread::spawn(move || { std::thread::sleep(Duration::from_secs(3)); stop.store(true, std::sync::atomic::Ordering::SeqCst); }) };
            core.receive(Some(&stop)).unwrap();
            timer.join().unwrap();
            let frames: Vec<String> = frames.try_iter().collect();
            let has = |prefix: &str| frames.iter().any(|line| line.starts_with(prefix));
            assert_eq!(has("event clip "), matching, "matching={matching}: {frames:?}");
            assert_eq!(has("event audio-layout-unavailable"), !matching, "{frames:?}");
            assert!(frames.iter().any(|line| line.contains(audio_layout::INVENTORY_MISMATCH)) != matching, "{frames:?}");
            if !matching {
                assert!(has("event library-changed"), "the kept clip is listed: {frames:?}");
            }
            assert!(clip.is_file(), "the clip is always kept");
            let worker = core.chapters.take().unwrap();
            drop(worker.jobs);
            worker.thread.join().unwrap();
        }
    }

    #[test]
    fn degraded_replay_is_published_and_forwards_audio_degraded_to_control_clients() {
        let tools = shadowless_media::ToolPaths::default();
        if [&tools.ffmpeg, &tools.ffprobe].iter().any(|tool| {
            !Command::new(tool).arg("-version").output().is_ok_and(|result| result.status.success())
        }) {
            eprintln!("skipped: ffmpeg/ffprobe unavailable");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let clip = root.join("Replay-degraded.mkv");
        assert!(Command::new(&tools.ffmpeg).args([
            "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=64x64:duration=1", "-f", "lavfi", "-i", "sine=duration=1",
            "-map", "0:v", "-map", "1:a", "-map", "1:a", "-c:v", "mpeg4", "-c:a", "aac",
            "-metadata:s:a:0", "title=PC (other)", "-metadata:s:a:1", "title=App: Zen",
        ]).arg(&clip).status().unwrap().success());
        let (core, _) = Core::new(Box::new(crate::MockBackend::new(root.clone())), AudioPlan::Mixed).unwrap();
        let mut core = core.with_clips_dir(root.clone());
        // Audio-layout fixtures keep a fixed output path; game-folder moves are tested separately.
        core.settings.game_folders = Some(false);
        core.advanced_app_audio = true;
        core.chapters = Some(markers::ChapterWorker::start(
            tools.clone(), core.sender.clone(), Arc::clone(&core.marked_recordings), Arc::clone(&core.finalizing_layouts),
        ).unwrap());
        core.publish_backend(Event::AudioEffective(Some(Box::new(EffectiveAudio {
            config: contracts::AudioConfig { routing: contracts::AudioRouting::Dynamic, ..Default::default() },
            fallback: Vec::new(), skipped_apps: Vec::new(),
        }))));
        let frames = super::subscribe(&mut core);
        let stem = |index, title: &str| contracts::TerminalStem {
            index, title: title.into(), spool: None, packets: 10, duration_us: 900_000, status: "included".into(),
        };
        core.publish_backend(Event::DynamicAudio(contracts::DynamicAudioEvent::Terminal(Box::new(contracts::TerminalInventory {
            kind: contracts::TerminalKind::Replay,
            path: Some(clip.clone()),
            streams: 3,
            success: true,
            reason: None,
            stems: vec![stem(1, "PC (other)"), stem(2, "App: Zen")],
            omitted: vec![("Zen".into(), "route-unavailable".into())],
            additional_omissions: 0,
        }))));
        core.publish_backend(Event::ClipSaved { path: clip.clone(), ts: SystemTime::now() });
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let timer = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
            })
        };
        core.receive(Some(&stop)).unwrap();
        timer.join().unwrap();
        let frames: Vec<String> = frames.try_iter().collect();
        assert!(frames.iter().any(|line| line.starts_with("event clip ")), "clip must be published: {frames:?}");
        let degraded = frames.iter()
            .find_map(|line| line.strip_prefix("event audio-degraded "))
            .expect("Control client must receive event audio-degraded");
        let payload: serde_json::Value = serde_json::from_str(degraded).unwrap();
        assert_eq!(payload["reason"], "ReplayAudioRouteUnavailable");
        assert_eq!(payload["path"], clip.to_string_lossy().as_ref());
        assert_eq!(payload["sources"][0]["name"], "Zen");
        assert_eq!(payload["sources"][0]["reason"], "route-unavailable");
        assert!(clip.is_file(), "degraded replay clip must be kept on disk");
        let worker = core.chapters.take().unwrap();
        drop(worker.jobs);
        worker.thread.join().unwrap();
    }

    #[test]
    fn finalization_uses_session_groups_and_skips_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let clip = root.join("replay.mp4");
        if !fixture(&clip) { return; }
        let degraded = root.join("fallback.mp4");
        std::fs::copy(&clip, &degraded).unwrap();
        let (core, _) = Core::new(Box::new(crate::MockBackend::new(root.clone())), AudioPlan::Mixed).unwrap();
        let mut core = core.with_clips_dir(root.clone());
        // Audio-layout fixtures keep a fixed output path; game-folder moves are tested separately.
        core.settings.game_folders = Some(false);
        core.advanced_app_audio = true;
        let tools = shadowless_media::ToolPaths::default();
        let service = shadowless_media::MediaService::new(&root, tools.clone()).unwrap();
        core.chapters = Some(markers::ChapterWorker::start(
            tools, core.sender.clone(), Arc::clone(&core.marked_recordings), Arc::clone(&core.finalizing_layouts),
        ).unwrap());
        core.settings.set("audio_groups", "game,Game,game,ei,app:Disabled.exe;mic,Old,mic,ec,mic").unwrap();
        core.settings.set("app_audio_disabled", "Disabled.exe").unwrap();
        core.start_capture_with_layout(CaptureMode::Replay).unwrap();
        let effective = core.supervisor.audio_status().unwrap().effective.unwrap();
        core.publish_backend(Event::AudioEffective(Some(effective.clone())));
        core.settings.set("audio_groups", "mic,New,mic,ec,mic").unwrap();
        core.publish_backend(Event::ClipSaved { path: clip.clone(), ts: SystemTime::now() });
        let await_layout = |core: &Core, expected: &Path, publish_clip| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let message = core.inbox.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap();
                if let Message::ClipFinalized { path, publish, .. } = message {
                    assert_eq!(path, expected);
                    assert_eq!(publish, publish_clip);
                    break;
                }
            }
        };
        await_layout(&core, &clip, true);
        let cancel = shadowless_media::CancellationToken::new();
        let layout = service.probe(&clip, &cancel).unwrap().audio_layout.unwrap();
        assert_eq!(layout.groups[0].name, "Old");
        assert_eq!(layout.streams[0].sources, ["mic"]);

        let mut effective = effective;
        effective.fallback.push("SyntheticFallback".into());
        core.publish_backend(Event::AudioEffective(Some(effective)));
        core.publish_backend(Event::ClipSaved { path: degraded.clone(), ts: SystemTime::now() });
        assert!(core.finalizing_layouts.lock().unwrap().is_empty());
        assert_eq!(service.probe(&degraded, &cancel).unwrap().audio_layout, None);

        core.stop_capture_with_layout().unwrap();
        core.start_capture_with_layout(CaptureMode::Recording).unwrap();
        let recording = core.supervisor.recording_position().unwrap().unwrap().path;
        std::fs::copy(&degraded, &recording).unwrap();
        core.stop_capture_with_layout().unwrap();
        await_layout(&core, &recording, false);
        let layout = service.probe(&recording, &cancel).unwrap().audio_layout.unwrap();
        assert_eq!(layout.groups[0].name, "New");
        let worker = core.chapters.take().unwrap();
        drop(worker.jobs);
        worker.thread.join().unwrap();
    }
}

#[cfg(all(target_os = "linux", test))]
mod audio_watch_tests {
    use super::*;
    use contracts::{AudioEntry, AudioEntryKind};

    #[test]
    fn catalog_diff_invalidates_snapshots_and_reports_microphones_on_control_only() {
        let (mut core, _) = Core::new(
            Box::new(crate::MockBackend::new(std::path::PathBuf::new())),
            AudioPlan::Mixed,
        ).unwrap();
        let entry = |kind, id: &str| AudioEntry {
            kind,
            id: id.into(),
            label: id.into(),
            is_default: false,
        };
        let mut add_client = |id, feed, subscribed| {
            let (output, frames) = mpsc::sync_channel(OUTPUT_QUEUE);
            core.clients.insert(id, Client {
                feed,
                dialog_listener: false, shows_tray: false,
                subscribed,
                capture_subscribed: false,
                audio_subscribed: false,
                shortcut_capture: 0,
                audio_catalog: Some(vec![]),
                output,
                pending_lines: VecDeque::new(),
                written: mpsc::channel().1,
            });
            frames
        };
        let control = add_client(0, Feed::Control, true);
        let request = add_client(1, Feed::Control, false);
        let overlay = add_client(2, Feed::Overlay, true);
        core.publish_audio_catalog_diff(CatalogDiff::default());
        assert!(control.try_recv().is_err());
        assert!(core.clients[&0].audio_catalog.is_some());

        core.publish_audio_catalog_diff(CatalogDiff {
            removed: vec![entry(AudioEntryKind::Input, "USB Mic%")],
            added: vec![
                entry(AudioEntryKind::Input, "new mic"),
                entry(AudioEntryKind::Input, "default_input"),
                entry(AudioEntryKind::Application, "Browser"),
            ],
            changed: vec![entry(AudioEntryKind::Input, "renamed")],
        });
        assert_eq!(control.try_iter().collect::<Vec<_>>(), [
            "event audio-catalog-changed",
            "event audio-source device=USB%20Mic%25 state=missing",
            "event audio-source device=new%20mic state=present",
        ]);
        assert!(core.clients.values().all(|client| client.audio_catalog.is_none()));
        assert!(request.try_recv().is_err());
        assert!(overlay.try_recv().is_err());
    }
}

#[cfg(test)]
mod capture_layout_tests {
    use super::*;
    use contracts::{AppIdentity, AudioTrack, GroupSet};
    use std::num::NonZeroU8;

    fn tracks() -> AudioPlan {
        let app = |n: u8, name: &str| AudioTrack { number: NonZeroU8::new(n).unwrap(), role: TrackRole::Application(AppIdentity(name.into())) };
        AudioPlan::Tracks(vec![app(1, "SlTone1"), app(2, "SlTone2")])
    }

    /// The recording-time layout (and with it the tag and the stream names) exists only when the plan that GSR runs
    /// is the one the configured groups compile to. A plan injected another way (for example the CLI
    /// `--audio tracks:` override of `core serve`, used by the 2026-12-09 physical harness) does not match the
    /// stored groups: no layout is stored, the clip keeps plain "Track N" streams and nothing misleading is written.
    #[test]
    fn layout_exists_only_for_a_plan_that_matches_the_configured_groups() {
        let AudioPlan::Tracks(list) = tracks() else { unreachable!() };
        let matching = CaptureLayout::compile(GroupSet::from_routes(&list), tracks(), SystemTime::now()).expect("groups derived from the same plan");
        assert_eq!(matching.layout.streams.len(), 2);
        assert_eq!(matching.layout.streams[0].sources, ["app:SlTone1"]);
        assert!(!matching.effective, "becomes effective only after the backend confirms the plan");
        assert!(CaptureLayout::compile(GroupSet::defaults(), tracks(), SystemTime::now()).is_none(), "plan unrelated to the stored groups");
        assert!(CaptureLayout::compile(GroupSet::defaults(), AudioPlan::Mixed, SystemTime::now()).is_none(), "mixed capture has no layout");
    }
}

#[test]
#[cfg(windows)]
fn an_idle_ui_leaves_its_tray_menu_to_the_overlay() {
    let (mut core, _) = Core::new(Box::new(crate::MockBackend::new(std::env::temp_dir())), AudioPlan::Mixed).unwrap();
    let app = subscribe(&mut core);
    assert_eq!(app.try_recv().unwrap(), "ok");
    core.control_input(0, "app-idle Abrir Carpeta Ajustes Salir%20%22ya%22");
    assert!(app.try_recv().unwrap().starts_with("err"), "no overlay: the tray icon would be lost");
    let (output, overlay) = mpsc::sync_channel(OUTPUT_QUEUE);
    core.clients.insert(1, Client {
        feed: Feed::Overlay, dialog_listener: false, shows_tray: false, subscribed: false, capture_subscribed: false,
        audio_subscribed: false, shortcut_capture: 0, audio_catalog: None, output, pending_lines: VecDeque::new(),
        written: mpsc::channel().1,
    });
    core.control_input(0, "app-idle Abrir Carpeta Ajustes Salir%20%22ya%22");
    assert!(app.try_recv().unwrap().starts_with("err"), "the UI's own overlay feed shows no tray icon");
    core.overlay_input(1, r#"{"ev":"hello"}"#);
    overlay.try_iter().for_each(drop);
    core.control_input(0, "app-idle Abrir Carpeta Ajustes Salir%20%22ya%22");
    assert_eq!(app.try_recv().unwrap(), "ok");
    let tray: serde_json::Value = serde_json::from_str(&overlay.try_recv().unwrap()).unwrap();
    assert_eq!((&tray["ev"], &tray["on"], &tray["quit"]), (&"tray".into(), &true.into(), &"Salir \"ya\"".into()));

    // Something kept it open after all.
    core.control_input(0, "app-stays");
    assert_eq!(app.try_recv().unwrap(), "ok");
    assert_eq!(overlay.try_iter().collect::<Vec<_>>(), [r#"{"ev":"tray","on":false}"#]);
    assert!(core.tray_frame.is_none() && !core.app_closing);
    core.control_input(0, "app-idle Abrir Carpeta Ajustes Salir%20%22ya%22");
    assert_eq!(app.try_recv().unwrap(), "ok");
    overlay.try_iter().for_each(drop);

    // Asked to show while it was closing: its icon goes, comes back if the UI did close, and the next UI takes over.
    core.control_input(0, "interactive on");
    let frames: Vec<_> = overlay.try_iter().collect();
    assert!(frames.iter().any(|frame| frame == r#"{"ev":"tray","on":false}"#), "{frames:?}");
    core.clients.remove(&0); // as a broadcast to its dead pipe does
    core.check_app_gone();
    assert!(overlay.try_iter().any(|frame| frame.contains(r#""ev":"tray","on":true"#)));
    assert!(core.overlay.interactive, "the UI that opens next shows itself");
    let _next = subscribe(&mut core);
    assert!(overlay.try_iter().any(|frame| frame == r#"{"ev":"tray","on":false}"#));
    core.control_input(0, "app-idle a b c d");
    core.control_input(0, "app-state");
    assert!(core.tray_frame.is_none(), "never while it is asked to show");
}
