use crate::model::{scan_clips, ClipFile, Connection, Dashboard};
use crate::Action;
use shadowless_client::{ShortcutStatus, AudioDevices, Capabilities, CaptureState, Client, CoreEvent, Receiver, StreamKind};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, Thread};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(30);
const RETRY_DELAY: Duration = Duration::from_secs(1);
const EVENT_BATCH: usize = 32;
/// Concurrent picture/waveform jobs (each is one ffmpeg at a time).
const MEDIA_SLOTS: usize = 2;
/// One budget for the whole process, so reconnecting never multiplies the concurrent ffmpeg jobs.
static MEDIA_SLOTS_SHARED: std::sync::OnceLock<Arc<AtomicUsize>> = std::sync::OnceLock::new();
// Use a token so replies for a canceled capture cannot affect a later one.
static SHORTCUT_CAPTURE: AtomicU64 = AtomicU64::new(0);

pub fn want_shortcut_capture(active: bool) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let token = if active { u64::from(std::process::id()) << 32 | NEXT.fetch_add(1, Ordering::Relaxed) } else { 0 };
    SHORTCUT_CAPTURE.store(token, Ordering::SeqCst);
}

pub fn is_current_shortcut_capture(token: u64) -> bool {
    token != 0 && SHORTCUT_CAPTURE.load(Ordering::SeqCst) == token
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameIdentityStatus {
    pub display_name: String,
    pub exe_name: String,
    pub is_override: bool,
}

pub enum Update {
    GameIdentity(GameIdentityStatus),
    Dashboard(Dashboard),
    CaptureOverlays(shadowless_client::OverlayScene),
    CaptureOverlaysSaved(Result<Option<String>, String>),
    /// Settings → Input / About: update, input and device state from Core.
    System(crate::system_page::SystemStatus),
    /// A diagnostics export finished: the written bundle or a user-facing error.
    DiagnosticsDone(Result<PathBuf, String>),
    /// The polkit input-access setup finished (user-facing outcome).
    InputAccess(String),
    /// Core's interactive flag changed (the layer-shell dashboard shows or hides itself).
    Overlay(bool),
    /// Core keeps the tray icon: the hidden UI can close.
    #[cfg(windows)]
    Unload,
    /// Core's socket is gone (quit or crash); a resident app ends with it.
    CoreGone,
    /// Result of the shutdown request (`None` = Core said bye).
    /// Core's answer to shutdown attempt `.0`.
    Quit(u64, Option<String>),
    /// The folder Core really uses for the library and new clips.
    ClipsDir(Option<PathBuf>),
    Connected(Dashboard, SyncSender<Command>),
    ActionFinished(Dashboard),
    Toast(String),
    AudioExclusions { fingerprint: String, apps: Vec<String> },
    AudioDegraded { reason: String, path: String, sources: Vec<(String, String)> },
    Clips(Vec<ClipFile>, String),
    Settings(Vec<(String, String)>),
    Audio(AudioDevices),
    /// Selectable monitors (id, label), the recording GPU line and the encoders the recorder reports.
    Displays(Vec<(String, String)>, String, Vec<String>),
    /// What the Windows recorder host advertises for GPU and capture method (`None` on every other backend).
    WinCaps(Option<shadowless_client::WindowsCaptureCapabilities>),
    /// The audio groups in force and the recorder's track limit.
    /// Recorder limits the audio settings summary depends on.
    AudioLimits(crate::audio_plan::Limits),
    /// What the running capture really records for application audio (`None`: Core could not say).
    AudioStatus(Option<AudioStatus>),
    Shortcuts(ShortcutStatus),
    ShortcutCaptureReady(u64),
    ShortcutCaptured(u64, String),
    Editor(EditorUpdate),
    /// Real contents of the recovery store (list + usage straight from Core).
    Recovery(RecoverySnapshot),
    RecoveryFailed(String),
}

#[derive(Debug, Clone, Default)]
pub struct RecoverySnapshot {
    pub entries: Vec<shadowless_client::RecoveryEntry>,
    pub usage: shadowless_client::RecoveryUsage,
}

/// Application-audio facts taken from Core's effective audio state, never from the saved settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioStatus {
    /// A capture is running, so `captured`/`skipped` describe it.
    pub running: bool,
    pub captured: Vec<String>,
    pub skipped: Vec<String>,
    /// The recorder could not confirm application capture; the tracks are attempted anyway.
    pub unconfirmed: bool,
    /// Saved audio settings differ from the running capture.
    pub restart_required: bool,
    /// Core's routing notes for the running capture (e.g. ReducedCapabilityStaticAudio, DynamicAudioUsesAllOutputs).
    pub fallback: Vec<String>,
}

pub enum ExportFailure {
    /// Core refused before changing anything: not enough free space (bytes).
    Insufficient { needed: u64, available: u64 },
    Other(String),
}

fn export_failure(error: &io::Error) -> ExportFailure {
    match error.get_ref().and_then(|inner| inner.downcast_ref::<shadowless_client::InsufficientSpace>()) {
        Some(space) => ExportFailure::Insufficient { needed: space.needed, available: space.available },
        None => ExportFailure::Other(error.to_string()),
    }
}

pub enum EditorUpdate {
    /// `audio`: absolute stream index and a display label per audio track.
    Probed { generation: u64, duration_ms: u64, audio: Vec<u32>, titles: Vec<Option<String>>, keyframe_cut: bool, thumbs: usize, layout: Option<shadowless_client::AudioLayout> },
    Keyframes { generation: u64, result: Result<Vec<u64>, String> },
    /// Waveform picture of audio track `pos` (position in the Probed list).
    Wave { generation: u64, pos: usize, path: PathBuf },
    /// Markers/chapters found for the clip (ms, label), from Core `markers` (journal sidecar; embedded chapters when Core reads them).
    Markers { generation: u64, rows: Vec<(i64, String)> },
    /// Timeline picture `index` of `THUMBS`, a cached JPEG generated by Core on demand.
    Thumb { generation: u64, index: usize, path: PathBuf },
    /// Gallery metadata of one clip (duration and picture, either may be missing when the clip cannot be read).
    /// Recovery history preview of one stored version (`None`s: it could not be read; the UI then stops asking).
    RecoveryPreview { id: String, duration_ms: Option<u64>, thumb: Option<PathBuf> },
    GalleryItem { generation: u64, name: String, tag: String, duration_ms: Option<u64>, thumb: Option<PathBuf> },
    /// Zoom-aware detail strip for the visible window: a new `generation` obsoletes every earlier one.
    DetailStart { clip: u64, generation: u64, from_ms: u64, to_ms: u64, count: usize },
    Detail { clip: u64, generation: u64, index: usize, path: PathBuf },
    /// Progress of a running trim/replace. The UI shows it only while one of ITS OWN jobs is active.
    Progress(u8),
    /// Terminal result of the export this UI submitted as `job`: the reply on the requesting connection, which Core
    /// sends only after the output is published (or the job failed or was cancelled). Control-feed `trim-done` /
    /// `trim-failed` events are broadcasts for every client and are deliberately not used for this.
    Outcome { job: u64, result: Result<String, ExportFailure> },
}

/// What the UI can ask Core to do.
pub enum Command {
    CaptureOverlays(shadowless_client::OverlayScene),
    AudioExclusionsResponse(Option<String>),
    Action(Action),
    /// The layer-shell dashboard was closed locally: tell Core so the next hotkey press opens it again.
    OverlayClosed,
    /// The hidden UI wants to close itself: Core keeps the tray menu available with these translated labels.
    #[cfg(windows)]
    AppIdle { open: String, folder: String, settings: String, quit: String },
    /// Core agreed, but something came up meanwhile: the UI keeps its own tray icon.
    #[cfg(windows)]
    AppStays,
    /// Bring the overlay back after a native dialog (folder picker) hid it.
    OverlayOpen,
    /// Full shutdown: Core stops capture, cancels/finishes its own jobs and exits.
    Quit { force: bool, attempt: u64 },
    Setting(String, String),
    Delete(String),
    SetClipGame { name: String, game: String },
    RefreshGameIdentity,
    SetGameOverride { exe: String, display_name: String },
    ClearGameOverride,
    /// `req`: the editor-open request id; every result for this clip carries it.
    Probe { name: String, req: u64, thumbs: usize },
    /// Gallery metadata for the visible clips; newest request wins, an empty list only cancels (`generation` bumps).
    GalleryThumbs { names: Vec<(String, String)>, generation: u64 },
    /// Pictures for the visible window `[from_ms, to_ms]`, `count` of them; replaces any request still running.
    DetailThumbs { name: String, req: u64, from_ms: u64, to_ms: u64, count: usize },
    Trim { job: u64, name: String, start_ms: u64, end_ms: u64, tracks: Option<Vec<u32>>, options: shadowless_client::ExportOptions },
    /// Replace the original (temp -> verify -> original to recovery store -> atomic replace).
    RecoveryRefresh,
    /// Duration + picture for these stored versions (at most 12, one at a time; the newest request wins).
    RecoveryPreviews { ids: Vec<String>, generation: u64 },
    RecoveryRestore(String),
    RecoverySaveCopy(String),
    RecoveryDelete(String),
    RecoveryEmpty(String),
    Merge(Vec<String>),
    CancelTrim,
    RefreshLibrary,
    /// Devices may have been plugged in or out since they were listed.
    #[cfg(windows)]
    RefreshAudioDevices,
    RefreshShortcuts,
    /// Re-read update/input/device state for Settings → Input and About.
    RefreshSystem,
    UpdateCheck,
    /// Install the update version the user confirmed.
    UpdateInstall(String),
    DiagnosticsExport(PathBuf),
    InputGrant(Vec<String>),
    InputRevoke,
    InputRetry,
}

/// Overview pictures: at least `THUMBS`, up to `THUMBS_MAX` for wide windows (about one per 85 px of timeline, i.e. one 16:9 tile).
/// Newest gallery request (UI bumps it to cancel: no queue needed, so a full command queue can never swallow a cancellation).
pub static GALLERY_LATEST: AtomicU64 = AtomicU64::new(0);

/// The visibility the UI last asked for: 0 = nothing asked yet, 1 = shown, 2 = hidden. The command queue holds one entry
/// and a visibility message must never be lost, so the UI records the wish here and the worker reconciles it with Core on
/// its next turn (the final state wins, duplicates collapse, no extra polling: the loop already wakes periodically).
static OVERLAY_WANT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Brings Core's idea of the overlay visibility in line with what the UI last asked for. Only the final wish matters
/// (hide-show-hide collapses into one message, a repeated wish sends nothing), and a failed delivery is simply retried on
/// the next turn because `applied` is only updated on success.
fn reconcile_overlay(want: u8, applied: &mut u8, mut deliver: impl FnMut(bool) -> io::Result<()>) -> io::Result<()> {
    if want == 0 || want == *applied { return Ok(()); }
    deliver(want == 1)?;
    *applied = want;
    Ok(())
}

#[cfg(test)]
mod overlay_tests {
    use super::*;

    #[test]
    fn only_the_final_wish_is_delivered_and_a_failed_delivery_is_retried() {
        let mut applied = 0;
        let mut sent = Vec::new();
        // Nothing wished yet: nothing sent.
        reconcile_overlay(0, &mut applied, |s| { sent.push(s); Ok(()) }).unwrap();
        // Hide was wished but the wake-up was dropped and delivery fails once (queue/connection trouble).
        assert!(reconcile_overlay(2, &mut applied, |_| Err(io::Error::other("busy"))).is_err());
        assert_eq!(applied, 0, "a failed delivery leaves the wish pending");
        // Show, hide, show again before the next turn: the next turn sees only the last wish.
        reconcile_overlay(1, &mut applied, |s| { sent.push(s); Ok(()) }).unwrap();
        assert_eq!(sent, [true]);
        // Duplicate events do nothing.
        reconcile_overlay(1, &mut applied, |s| { sent.push(s); Ok(()) }).unwrap();
        assert_eq!(sent, [true]);
        // Hide after show is delivered exactly once.
        reconcile_overlay(2, &mut applied, |s| { sent.push(s); Ok(()) }).unwrap();
        reconcile_overlay(2, &mut applied, |s| { sent.push(s); Ok(()) }).unwrap();
        assert_eq!(sent, [true, false]);
    }

    #[test]
    fn a_close_after_core_reopened_the_dashboard_is_delivered() {
        let want = std::sync::atomic::AtomicU8::new(0);
        let mut applied = 0;
        let mut sent = Vec::new();
        // Closed by the user: delivered.
        want.store(2, Ordering::SeqCst);
        reconcile_overlay(want.load(Ordering::SeqCst), &mut applied, |s| { sent.push(s); Ok(()) }).unwrap();
        // Core opens it again (shortcut): nothing to send, the stale wish is dropped.
        adopt_core_overlay(true, &want, &mut applied);
        reconcile_overlay(want.load(Ordering::SeqCst), &mut applied, |s| { sent.push(s); Ok(()) }).unwrap();
        // Closed by the user again: must reach Core.
        want.store(2, Ordering::SeqCst);
        reconcile_overlay(want.load(Ordering::SeqCst), &mut applied, |s| { sent.push(s); Ok(()) }).unwrap();
        assert_eq!(sent, [false, false]);
        // Core closes it itself: the UI's echo of that close sends nothing.
        adopt_core_overlay(false, &want, &mut applied);
        want.store(2, Ordering::SeqCst);
        reconcile_overlay(want.load(Ordering::SeqCst), &mut applied, |s| { sent.push(s); Ok(()) }).unwrap();
        assert_eq!(sent, [false, false]);
    }
}

/// Core changed the visibility itself (shortcut, tray, launcher): that is now what Core knows, and an older wish from the
/// UI is stale. Without this a close after a shortcut-open was never sent (Core still believed the dashboard open).
fn adopt_core_overlay(on: bool, want: &std::sync::atomic::AtomicU8, applied: &mut u8) {
    want.store(0, Ordering::SeqCst);
    *applied = if on { 1 } else { 2 };
}

/// The UI asked to be shown and Core may not know yet.
#[cfg(windows)]
pub fn overlay_wanted() -> bool {
    OVERLAY_WANT.load(Ordering::SeqCst) == 1
}

pub fn want_overlay(shown: bool) {
    OVERLAY_WANT.store(if shown { 1 } else { 2 }, Ordering::SeqCst);
}

/// Retry a Core call that was rejected as busy (its slot is taken by background work such as gallery pictures or previews):
/// bounded (about 1.3 s in total), so a foreground action waits briefly instead of failing.
fn retry_busy<T>(mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for attempt in 0..6u64 {
        match call() {
            Err(e) if crate::media_jobs::is_busy(&e) && e.raw_os_error().is_none() => thread::sleep(Duration::from_millis(60 * (attempt + 1))),
            other => return other,
        }
    }
    call()
}

pub const THUMBS: usize = 8;
pub const THUMBS_MAX: usize = 24;

/// How many overview pictures fit a window of `width` logical pixels (bounded: each is one cached ffmpeg frame).
pub fn overview_thumbs(width: f32) -> usize {
    (((width - 190.0).max(0.0) / 85.0).ceil() as usize).clamp(THUMBS, THUMBS_MAX)
}

type Publish = dyn Fn(Update) -> bool;

pub struct Worker {
    stop: Arc<AtomicBool>,
    thread: Thread,
}

impl Worker {
    pub fn start(
        endpoint: Result<PathBuf, String>,
        clips_dir: Option<PathBuf>,
        exit_when_core_gone: bool,
        publish: impl Fn(Update) -> bool + Send + 'static,
    ) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let handle = thread::Builder::new()
            .name("shadowless-app-io".into())
            .spawn(move || {
                run(endpoint, clips_dir.as_deref(), &worker_stop, &publish, exit_when_core_gone);
            })?;
        Ok(Self {
            stop,
            thread: handle.thread().clone(),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // A Core request can be in flight. Window shutdown never waits for its reply.
        self.stop.store(true, Ordering::Relaxed);
        self.thread.unpark();
    }
}

fn run(
    endpoint: Result<PathBuf, String>,
    clips_dir: Option<&Path>,
    stop: &AtomicBool,
    publish: &Publish,
    exit_when_core_gone: bool,
) {
    let mut dashboard = Dashboard::default();
    if let Err(err) = &endpoint {
        dashboard.error.clone_from(err);
    }
    if !publish(Update::Dashboard(dashboard.clone())) || !publish_clips(clips_dir, publish) {
        return;
    }
    let Ok(endpoint) = endpoint else { return };

    while !stop.load(Ordering::Relaxed) {
        match Session::open(&endpoint) {
            Ok(mut session) => {
                dashboard.connected(session.caps, session.capture);
                match session.run(&mut dashboard, clips_dir, stop, publish) {
                    Ok(()) => return,
                    Err(err) => dashboard.disconnected(
                        Connection::Reconnecting,
                        format!("Connection to Core lost. Retrying. ({err})"),
                    ),
                }
            }
            // Nothing listens any more (not a busy or evicting Core): the resident app ends with Core.
            Err(err) if exit_when_core_gone && matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
                publish(Update::CoreGone);
                return;
            }
            Err(err) => dashboard.disconnected(
                Connection::Offline,
                format!("Core is unavailable. Retrying. ({err})"),
            ),
        }
        if stop.load(Ordering::Relaxed) || !publish(Update::Dashboard(dashboard.clone())) {
            break;
        }
        thread::park_timeout(RETRY_DELAY);
    }
}

struct Session {
    endpoint: PathBuf,
    commands: Client,
    control: Receiver<CoreEvent>,
    overlay: Receiver<CoreEvent>,
    caps: Capabilities,
    capture: CaptureState,
    detail_generation: Arc<AtomicU64>,
    recovery_preview_generation: Arc<AtomicU64>,
    outbox: Arc<Mutex<Vec<EditorUpdate>>>,
    clip_generation: Arc<AtomicU64>,
    media_slots: Arc<AtomicUsize>,
    /// The visibility last delivered to Core (see `OVERLAY_WANT`).
    overlay_applied: u8,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Session teardown obsoletes every detached picture/waveform job (they compare against this and stop).
        self.clip_generation.store(u64::MAX, Ordering::SeqCst);
        self.detail_generation.store(u64::MAX, Ordering::SeqCst);
        GALLERY_LATEST.fetch_add(1, Ordering::SeqCst);
        self.recovery_preview_generation.store(u64::MAX, Ordering::SeqCst);
    }
}

impl Session {
    fn open(endpoint: &Path) -> io::Result<Self> {
        let mut commands = Client::reconnect(endpoint)?;
        let caps = commands.caps()?;
        let control = Client::connect(endpoint)?.subscribe()?;
        let overlay = Client::connect_overlay(endpoint)?.subscribe()?;
        // Core sends replay and recording first in every overlay snapshot.
        let snapshot_timeout = Duration::from_secs(1);
        let flags = (
            overlay.recv_timeout(snapshot_timeout),
            overlay.recv_timeout(snapshot_timeout),
        );
        let (Ok(CoreEvent::Replay(replay)), Ok(CoreEvent::Recording(recording))) = flags else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Missing Core capture state",
            ));
        };
        let state = if (replay && caps.combined) || (recording && caps.pause) {
            commands.capture_state()?
        } else {
            CaptureState::default()
        };
        let capture = CaptureState {
            replay_active: replay,
            recording_active: recording,
            replay_attachable: state.replay_active && state.replay_attachable,
            paused: state.recording_active && state.paused,
        };
        Ok(Self {
            endpoint: endpoint.to_path_buf(),
            commands,
            control,
            overlay,
            caps,
            capture,
            detail_generation: Arc::default(),
            recovery_preview_generation: Arc::default(),
            outbox: Arc::default(),
            clip_generation: Arc::default(),
            media_slots: MEDIA_SLOTS_SHARED.get_or_init(Arc::default).clone(),
            overlay_applied: 0,
        })
    }

    /// Ask Core for its clip library; fall back to scanning the local folder when Core
    /// does not serve one (older Core, or a backend without a clips folder).
    fn publish_library(&mut self, clips_dir: Option<&Path>, publish: &Publish) -> io::Result<bool> {
        // Core knows the EFFECTIVE folder (launch folder, or the validated output_root once applied); an older Core falls back to the launch option.
        let effective: Option<PathBuf> = self.commands.clips_dir().ok().flatten();
        let clips_dir = effective.as_deref().or(clips_dir);
        if !publish(Update::ClipsDir(clips_dir.map(Path::to_path_buf))) { return Ok(false); }
        let mut clips = Vec::new();
        let mut offset = 0;
        loop {
            let page = match self.commands.library_page(offset) {
                Ok(page) => page,
                Err(err) if err.kind() == io::ErrorKind::Other && err.raw_os_error().is_none() => {
                    return Ok(publish_clips(clips_dir, publish));
                }
                Err(err) => return Err(err),
            };
            clips.extend(page.clips.into_iter().map(|c| ClipFile {
                path: clips_dir.map_or_else(|| PathBuf::from(&c.name), |d| d.join(&c.name)),
                mode: match c.mode {
                    shadowless_client::LibraryMode::Recording => "Recording",
                    shadowless_client::LibraryMode::InstantReplay => "Instant Replay",
                    shadowless_client::LibraryMode::Clip => "Clip",
                },
                game: c.game.clone(),
                name: c.name.clone(),
                bytes: c.bytes,
                modified: std::time::UNIX_EPOCH + Duration::from_secs(c.modified_secs),
            }));
            match page.next {
                Some(next) if next > offset && clips.len() < 5000 => offset = next,
                _ => break,
            }
        }
        let message = if clips.is_empty() { "No clips found".into() } else { String::new() };
        Ok(publish(Update::Clips(clips, message)))
    }

    /// Device discovery is best effort: a recorder without it leaves the pickers on "Default".
    /// Best effort like audio discovery: a recorder without a catalog leaves "Automatic" only.
    fn publish_displays(&mut self, publish: &Publish) -> bool {
        use shadowless_client::CaptureCatalogEntry as E;
        let (mut monitors, mut gpu, mut encoders, mut offset) = (Vec::new(), String::new(), Vec::new(), 0usize);
        while let Ok(page) = self.commands.capture_catalog(offset) {
            for entry in page.entries {
                match entry {
                    E::Monitor { id, name, width, height, primary, selectable } if selectable => {
                        let label = format!("{name} · {width}x{height}{}", if primary == Some(true) { " · primary" } else { "" });
                        monitors.push((id, label));
                    }
                    E::Gpu { name, .. } => gpu = name,
                    E::Encoder { id } => encoders.push(id),
                    _ => {}
                }
            }
            match page.next { Some(next) => offset = next, None => break }
        }
        publish(Update::Displays(monitors, gpu, encoders)) && self.publish_win_caps(publish)
    }

    fn publish_win_caps(&mut self, publish: &Publish) -> bool {
        let windows = self.commands.capture_capabilities().ok().and_then(|caps| caps.windows);
        publish(Update::WinCaps(windows))
    }

    fn load_audio_devices(&mut self) -> shadowless_client::AudioDevices {
        if let Ok(devices) = self.commands.audio_devices() {
            return devices;
        }
        let mut out = shadowless_client::AudioDevices::default();
        let mut offset = 0;
        for _ in 0..32 {
            let Ok(page) = self.commands.audio_catalog(offset) else { break };
            for entry in page.entries {
                match entry.kind {
                    shadowless_client::AudioEntryKind::Output | shadowless_client::AudioEntryKind::Input => {
                        out.devices.push((entry.id, entry.label));
                    }
                    shadowless_client::AudioEntryKind::Application => out.apps.push(entry.label),
                }
            }
            match page.next { Some(next) => offset = next, None => break }
        }
        out
    }

    fn publish_audio(&mut self, publish: &Publish) -> bool {
        if !self.publish_displays(publish) { return false; }
        let limits = self.commands.audio_capabilities().ok().map(|c| crate::audio_plan::Limits {
            max_tracks: c.max_tracks.unwrap_or(if cfg!(windows) { 6 } else { 64 }),
            per_app: c.per_app,
            windows: cfg!(windows),
        });
        let devices = self.load_audio_devices();
        publish(Update::Audio(devices))
            && limits.map_or(true, |limits| publish(Update::AudioLimits(limits)))
            && self.publish_audio_status(publish)
    }

    fn publish_audio_status(&mut self, publish: &Publish) -> bool {
        use shadowless_client::{AudioPlan, AudioTrackSource};
        let status = self.commands.effective_audio().ok().map(|state| {
            let mut status = AudioStatus { restart_required: !state.restart_required.is_empty(), ..AudioStatus::default() };
            if let Some(effective) = state.effective {
                status.running = true;
                status.unconfirmed = effective.fallback.iter().any(|r| r == "ApplicationAudioUnconfirmed");
                status.skipped = effective.skipped_apps;
                status.fallback = effective.fallback;
                if let AudioPlan::Tracks(tracks) = &effective.plan {
                    status.captured = tracks.iter().filter_map(|t| match &t.source {
                        AudioTrackSource::Application(app) => Some(app.clone()),
                        _ => None,
                    }).collect();
                }
            }
            status
        });
        publish(Update::AudioStatus(status))
    }

    fn publish_system(&mut self, publish: &Publish) -> bool {
        use crate::system_page::{parse_devices, parse_input, parse_update, SystemStatus};
        let mut ask = |line: &str| self.commands.request(line).unwrap_or_default();
        let update = parse_update(&ask("update status"));
        let input = if shadowless_client::INPUT_OVERLAY { parse_input(&ask("input status")) } else { None };
        let devices = if input.is_some() { parse_devices(&ask("input devices")) } else { Vec::new() };
        publish(Update::System(SystemStatus { update, input, devices }))
    }

    /// A Core verb answered `ok` or `err <reason>`; the reason surfaces through the action error line.
    fn verb(&mut self, line: &str) -> io::Result<()> {
        let reply = self.commands.request(line)?;
        if reply == "ok" { Ok(()) } else { Err(io::Error::other(reply.strip_prefix("err ").unwrap_or(&reply).to_owned())) }
    }

    fn publish_shortcuts(&mut self, publish: &Publish) -> bool {
        publish(Update::Shortcuts(self.commands.shortcuts().unwrap_or_default()))
    }

    fn publish_game_identity(&mut self, publish: &Publish) {
        let Ok(reply) = self.commands.request("game-identity status") else { return };
        let Some(body) = reply.strip_prefix("game-identity ") else { return };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else { return };
        let status = GameIdentityStatus {
            display_name: v["display_name"].as_str().unwrap_or("Desktop").to_owned(),
            exe_name: v["exe_name"].as_str().unwrap_or_default().to_owned(),
            is_override: v["provenance"].as_str() == Some("ManualOverride"),
        };
        let _ = publish(Update::GameIdentity(status));
    }

    /// Every recovery entry (follows the continuation offsets; bounded so a corrupt index cannot loop forever).
    fn all_recovery_entries(&mut self) -> io::Result<Vec<shadowless_client::RecoveryEntry>> {
        let mut entries = Vec::new();
        let mut offset = 0;
        for _ in 0..1000 {
            let page = retry_busy(|| self.commands.recovery_list(offset))?;
            entries.extend(page.entries);
            match page.next {
                Some(next) if next > offset => offset = next,
                _ => break,
            }
        }
        Ok(entries)
    }

    fn publish_recovery(&mut self, publish: &Publish) {
        match (self.all_recovery_entries(), retry_busy(|| self.commands.recovery_usage())) {
            (Ok(entries), Ok(usage)) => { publish(Update::Recovery(RecoverySnapshot { entries, usage })); }
            (Err(e), _) | (_, Err(e)) => { publish(Update::RecoveryFailed(e.to_string())); }
        }
    }

    fn publish_recovery_after(&mut self, publish: &Publish, result: &io::Result<()>) {
        if let Err(e) = result { publish(Update::RecoveryFailed(e.to_string())); }
        self.publish_recovery(publish);
    }

    /// `<stem> (recovered)[ n].<ext>` next to the original; never overwrites an existing file.
    fn recovery_copy_path(&mut self, id: &str) -> io::Result<PathBuf> {
        let entry = self.all_recovery_entries()?.into_iter().find(|e| e.version_id == id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Version not found"))?;
        let dir = entry.original_path.parent().map(Path::to_path_buf).unwrap_or_default();
        let stem = entry.original_path.file_stem().and_then(|s| s.to_str()).unwrap_or("clip").to_owned();
        let ext = entry.original_path.extension().and_then(|s| s.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
        for n in 0.. {
            let tag = if n == 0 { String::new() } else { format!(" {n}") };
            let path = dir.join(format!("{stem} (recovered){tag}{ext}"));
            if path.symlink_metadata().is_err() { return Ok(path); }
        }
        unreachable!()
    }

    fn publish_settings(&mut self, publish: &Publish) -> io::Result<bool> {
        Ok(publish(Update::Settings(self.commands.settings()?)))
    }

    fn run(
        &mut self,
        dashboard: &mut Dashboard,
        clips_dir: Option<&Path>,
        stop: &AtomicBool,
        publish: &Publish,
    ) -> io::Result<()> {
        // A fresh channel per connection keeps queued commands on their original session.
        let (send, actions) = mpsc::sync_channel(1);
        if !publish(Update::Connected(dashboard.clone(), send))
            || !self.publish_library(clips_dir, publish)?
            || !self.publish_settings(publish)?
            || !self.publish_audio(publish)
            || !self.publish_shortcuts(publish)
        {
            return Ok(());
        }
        if let Ok(scene) = self.commands.capture_overlays() {
            if !publish(Update::CaptureOverlays(scene)) { return Ok(()); }
        }
        self.publish_game_identity(publish);
        // A successful 0.3 upgrade is silent; only a migration that could not run safely is worth a word.
        if let Some(notice) = crate::system_page::migration_notice(&self.commands.request("migration status").unwrap_or_default()) {
            if !publish(Update::Toast(notice)) { return Ok(()); }
        }
        // History must be visible right after startup, not only after the first recovery event.
        self.publish_recovery(publish);

        let mut shortcut_capture = 0;
        let mut dialog_active = false;
        while !stop.load(Ordering::Relaxed) {
            let wanted = SHORTCUT_CAPTURE.load(Ordering::SeqCst);
            if wanted != shortcut_capture {
                // The widget accepts the first key only after Core has gated global activations.
                self.verb(&format!("shortcut-capture {wanted}"))?;
                shortcut_capture = wanted;
                if wanted != 0 && !publish(Update::ShortcutCaptureReady(wanted)) { return Ok(()); }
            }
            for _ in 0..EVENT_BATCH {
                let Some(event) = next_event(&self.overlay, "capture state")? else {
                    break;
                };
                let replay_started = event == CoreEvent::Replay(true);
                if dashboard.capture_event(event) {
                    if replay_started && dashboard.can_start_combined() {
                        let state = self.commands.capture_state()?;
                        dashboard.replay_attachable = state.replay_active && state.replay_attachable;
                    }
                    if !publish(Update::Dashboard(dashboard.clone())) {
                        return Ok(());
                    }
                    // Start/stop/restart changes what is really being recorded.
                    self.publish_audio_status(publish);
                    if cfg!(windows) { self.publish_win_caps(publish); }
                }
            }
            let ready: Vec<EditorUpdate> = std::mem::take(&mut *self.outbox.lock().unwrap_or_else(|e| e.into_inner()));
            for update in ready {
                if !publish(Update::Editor(update)) {
                    return Ok(());
                }
            }
            for _ in 0..EVENT_BATCH {
                let Some(event) = next_event(&self.control, "control")? else {
                    break;
                };
                let event = match event {
                    CoreEvent::TrimProgress(pct) => {
                        if !publish(Update::Editor(EditorUpdate::Progress(pct))) {
                            return Ok(());
                        }
                        continue;
                    }
                    // Broadcast outcomes belong to whichever client started the job; ours arrive as `EditorUpdate::Outcome`.
                    CoreEvent::TrimDone(_) | CoreEvent::TrimFailed(_) => continue,
                    CoreEvent::AudioCatalogChanged => {
                        // Sources appeared or disappeared: refresh the detected list; assignments stay as they are.
                        if !self.publish_audio(publish) {
                            return Ok(());
                        }
                        continue;
                    }
                    CoreEvent::AudioSource { .. } => continue,
                    CoreEvent::Other(line) if line.starts_with("event audio-degraded ") => {
                        if let Some((reason, path, sources)) = parse_audio_degraded_event(&line) {
                            if !publish(Update::AudioDegraded { reason, path, sources }) {
                                return Ok(());
                            }
                        }
                        continue;
                    }
                    CoreEvent::Other(line) if line.starts_with("event audio-exclusions ") => {
                        let data: serde_json::Value = serde_json::from_str(&line["event audio-exclusions ".len()..])
                            .map_err(io::Error::other)?;
                        if let (Some(fingerprint), Some(apps)) = (data["fingerprint"].as_str(), data["apps"].as_array()) {
                            let apps = apps.iter().filter_map(|app| app.as_str().map(str::to_owned)).collect();
                            if !publish(Update::AudioExclusions { fingerprint: fingerprint.into(), apps }) {
                                return Ok(());
                            }
                        }
                        continue;
                    }
                    CoreEvent::PortalSelect { active, .. } => {
                        dialog_active = active;
                        continue;
                    }
                    CoreEvent::Interactive(on) => {
                        adopt_core_overlay(on, &OVERLAY_WANT, &mut self.overlay_applied);
                        if !dialog_active && !publish(Update::Overlay(on)) {
                            return Ok(());
                        }
                        continue;
                    }
                    CoreEvent::Other(line) if line.starts_with("event input-access ") => {
                        let message = crate::system_page::access_message(&line).unwrap_or_default();
                        if !publish(Update::InputAccess(message)) || !self.publish_system(publish) {
                            return Ok(());
                        }
                        continue;
                    }
                    CoreEvent::Other(line) if line.starts_with("event shortcut-captured ") => {
                        if let Some((token, trigger)) = line["event shortcut-captured ".len()..].split_once(' ') {
                            if let Ok(token) = token.parse() {
                                if !publish(Update::ShortcutCaptured(token, trigger.into())) { return Ok(()); }
                            }
                        }
                        continue;
                    }
                    ev if ev.is_recovery_changed() => {
                        self.publish_recovery(publish);
                        continue;
                    }
                    CoreEvent::LibraryChanged => {
                        if !self.publish_library(clips_dir, publish)? {
                            return Ok(());
                        }
                        continue;
                    }
                    event => event,
                };
                let toast = dashboard.control_event(event);
                if !publish(Update::Dashboard(dashboard.clone())) {
                    return Ok(());
                }
                if let Some(toast) = toast {
                    if !publish(Update::Toast(toast)) || !self.publish_library(clips_dir, publish)? {
                        return Ok(());
                    }
                }
            }

            if let Err(err) = reconcile_overlay(OVERLAY_WANT.load(Ordering::SeqCst), &mut self.overlay_applied, |shown| self.commands.set_interactive(shown)) {
                eprintln!("Shadowless: could not tell Core about the overlay visibility (retrying on the next turn): {err}");
            }
            match actions.recv_timeout(POLL_INTERVAL) {
                Ok(command) => {
                    let started = std::time::Instant::now();
                    let (label, result) = match command {
                        Command::Action(Action::StartReplay) if dashboard.can_start_combined() => {
                            ("start replay", self.commands.start_replay_and_recording())
                        }
                        Command::Action(Action::StartReplay) => {
                            ("start replay", self.commands.start())
                        }
                        Command::Action(action @ (Action::StartRecording | Action::StopRecording | Action::AttachRecording | Action::DetachRecording))
                            if dashboard.recording_action() != Some(action) => ("change recording", Ok(())),
                        Command::Action(action @ (Action::Pause | Action::Resume))
                            if dashboard.pause_action() != Some(action) => ("change recording pause", Ok(())),
                        Command::Action(Action::StartRecording) => {
                            ("start recording", self.commands.start_recording())
                        }
                        Command::Action(Action::StopRecording) => ("stop recording", self.commands.stop()),
                        Command::Action(Action::AttachRecording) => ("start recording", self.commands.set_recording(true)),
                        Command::Action(Action::DetachRecording) => ("stop recording", self.commands.set_recording(false)),
                        Command::Action(Action::Pause) => {
                            ("pause the recording", self.commands.set_paused(true))
                        }
                        Command::Action(Action::Resume) => {
                            ("resume the recording", self.commands.set_paused(false))
                        }
                        Command::Action(Action::Stop) => ("stop capture", self.commands.stop()),
                        Command::Action(Action::SaveClip) => ("save clip", self.commands.save()),
                        Command::AudioExclusionsResponse(fingerprint) => {
                            let command = fingerprint.map_or_else(|| "audio-exclusions-cancel".into(),
                                |fingerprint| format!("audio-exclusions-ack {fingerprint}"));
                            ("respond to the audio notice", self.verb(&command))
                        }
                        Command::Delete(name) => {
                            let result = self.commands.delete_clip(&name);
                            if result.is_ok() && !self.publish_library(clips_dir, publish)? {
                                return Ok(());
                            }
                            ("move the clip to the Trash", result)
                        }
                        Command::SetClipGame { name, game } => {
                            let payload = serde_json::json!({ "clip": name, "game": game });
                            let result = self
                                .commands
                                .request(&format!("clip-game {payload}"))
                                .and_then(|reply| {
                                    if reply.starts_with("clip-game ") {
                                        Ok(())
                                    } else {
                                        Err(io::Error::other(reply.strip_prefix("err ").unwrap_or(&reply).to_owned()))
                                    }
                                });
                            if result.is_ok() && !self.publish_library(clips_dir, publish)? {
                                return Ok(());
                            }
                            ("change the clip's game folder", result)
                        }
                        Command::RefreshGameIdentity => {
                            self.publish_game_identity(publish);
                            continue;
                        }
                        Command::SetGameOverride { exe, display_name } => {
                            let payload = serde_json::json!({ "exe": exe, "display_name": display_name });
                            let result = self.verb(&format!("game-identity override {payload}"));
                            self.publish_game_identity(publish);
                            ("set the game override", result)
                        }
                        Command::ClearGameOverride => {
                            let result = self.verb("game-identity clear-override");
                            self.publish_game_identity(publish);
                            ("clear the game override", result)
                        }
                        Command::Probe { name, req, thumbs } => {
                            let endpoint = self.endpoint.clone();
                            let result = retry_busy(|| self.commands.probe(&name)).map(|info| {
                                let audio: Vec<_> = info.streams.iter().filter(|s| s.kind == StreamKind::Audio)
                                    .map(|s| s.index).collect();
                                let duration_ms = u64::try_from(info.duration.as_millis()).unwrap_or(0);
                                let ext = Path::new(&name).extension().and_then(|ext| ext.to_str()).unwrap_or("");
                                let keyframe_cut = !ext.eq_ignore_ascii_case("mp4") && !ext.eq_ignore_ascii_case("mov");
                                let wave_targets = audio.clone();
                                let titles: Vec<Option<String>> = info.streams.iter().filter(|s| s.kind == StreamKind::Audio).map(|s| s.title().map(str::to_owned)).collect();
                                // A new clip obsoletes every picture/waveform still being produced for the previous one.
                                let generation = req;
                                self.clip_generation.store(req, Ordering::SeqCst);
                                publish(Update::Editor(EditorUpdate::Probed { generation, duration_ms, audio, titles, keyframe_cut, thumbs, layout: info.audio_layout.clone() }));
                                if keyframe_cut {
                                    let endpoint = self.endpoint.clone();
                                    let outbox = self.outbox.clone();
                                    let name = name.clone();
                                    thread::spawn(move || {
                                        let result = Client::connect(&endpoint)
                                            .and_then(|mut client| client.keyframes_ms(&name))
                                            .map_err(|error| error.to_string());
                                        outbox.lock().unwrap_or_else(|e| e.into_inner()).push(EditorUpdate::Keyframes { generation, result });
                                    });
                                }
                                let latest = self.clip_generation.clone();
                                let outbox = self.outbox.clone();
                                let slots = self.media_slots.clone();
                                // The slow part (ffmpeg per picture / waveform) runs OFF the command loop, on its own connection,
                                // with at most MEDIA_SLOTS such jobs alive at once; obsolete jobs stop before their next item.
                                let job = crate::media_jobs::ClipJob { name: name.clone(), duration_ms, waves: wave_targets, generation, thumbs };
                                thread::spawn(move || {
                                    let obsolete = || latest.load(Ordering::SeqCst) != generation;
                                    let Some(_slot) = crate::media_jobs::acquire(&slots, MEDIA_SLOTS, &obsolete, &|| thread::sleep(Duration::from_millis(50))) else { return };
                                    let Ok(client) = Client::connect(&endpoint) else { return };
                                    let mut source = ClientSource(client);
                                    let mut push = |update: EditorUpdate| outbox.lock().unwrap_or_else(|e| e.into_inner()).push(update);
                                    crate::media_jobs::run_clip_job(&mut source, &job, &obsolete, &mut push);
                                });
                            });
                            ("read the clip", result)
                        }
                        Command::GalleryThumbs { names, generation } => {
                            // The UI already made this the newest request (GALLERY_LATEST); an older job sees that and stops
                            // before its next clip. An empty list never reaches here (cancel = bumping the static).
                            let endpoint = self.endpoint.clone();
                            let outbox = self.outbox.clone();
                            let slots = self.media_slots.clone();
                            let job = crate::media_jobs::GalleryJob { names, generation };
                            thread::spawn(move || {
                                let obsolete = || GALLERY_LATEST.load(Ordering::SeqCst) != generation;
                                // One slot only: gallery work never takes both slots, so editor jobs always have room.
                                let Some(_slot) = crate::media_jobs::acquire(&slots, 1, &obsolete, &|| thread::sleep(Duration::from_millis(50))) else { return };
                                let Ok(client) = Client::connect(&endpoint) else { return };
                                let mut source = ClientSource(client);
                                let mut push = |update: EditorUpdate| outbox.lock().unwrap_or_else(|e| e.into_inner()).push(update);
                                crate::media_jobs::run_gallery_job(&mut source, &job, &obsolete, &mut push);
                            });
                            ("read gallery pictures", Ok(()))
                        }
                        Command::DetailThumbs { name, req, from_ms, to_ms, count } => {
                            // Latest request wins: an older thread sees a newer generation and stops before its next picture.
                            let generation = self.detail_generation.fetch_add(1, Ordering::SeqCst) + 1;
                            let clip = req;
                            let latest_clip = self.clip_generation.clone();
                            let latest = self.detail_generation.clone();
                            let endpoint = self.endpoint.clone();
                            let outbox = self.outbox.clone();
                            let count = count.clamp(1, 32);
                            let outbox2 = outbox.clone();
                            let push = move |update: EditorUpdate| outbox.lock().unwrap_or_else(|e| e.into_inner()).push(update);
                            push(EditorUpdate::DetailStart { clip, generation, from_ms, to_ms, count });
                            let slots = self.media_slots.clone();
                            thread::spawn(move || {
                                let obsolete = || latest.load(Ordering::SeqCst) != generation || latest_clip.load(Ordering::SeqCst) != clip;
                                let Some(_slot) = crate::media_jobs::acquire(&slots, MEDIA_SLOTS, &obsolete, &|| thread::sleep(Duration::from_millis(50))) else { return };
                                let Ok(client) = Client::connect(&endpoint) else { return };
                                let mut source = ClientSource(client);
                                let mut push = |update: EditorUpdate| outbox2.lock().unwrap_or_else(|e| e.into_inner()).push(update);
                                crate::media_jobs::run_detail_job(&mut source, &name, clip, generation, from_ms, to_ms, count, &obsolete, &mut push);
                            });
                            ("read detail pictures", Ok(()))
                        }
                        Command::Trim { job, name, start_ms, end_ms, tracks, options } => {
                            // Own connection: the reply arrives when the job ends (output published, failed or cancelled)
                            // and must not block this loop. That reply is the one authoritative outcome of THIS job.
                            let endpoint = self.endpoint.clone();
                            let outbox = self.outbox.clone();
                            thread::spawn(move || {
                                let tracks = tracks.as_deref();
                                eprintln!(
                                    "Shadowless: trim job={job} overwrite={} quick_copy={} name={name}",
                                    options.overwrite, options.quick_copy
                                );
                                let result = Client::connect(&endpoint)
                                    .and_then(|mut c| c.export(&name, start_ms, end_ms, tracks, &options));
                                match &result {
                                    Ok(saved) => eprintln!("Shadowless: trim job={job} ok saved={saved}"),
                                    Err(err) => eprintln!("Shadowless: trim job={job} failed: {err}"),
                                }
                                let result = result.map_err(|err| export_failure(&err));
                                outbox.lock().unwrap_or_else(|e| e.into_inner()).push(EditorUpdate::Outcome { job, result });
                            });
                            ("trim the clip", Ok(()))
                        }
                        Command::RecoveryRefresh => {
                            self.publish_recovery(publish);
                            ("read the recovery store", Ok(()))
                        }
                        Command::RecoveryPreviews { ids, generation } => {
                            self.recovery_preview_generation.store(generation, Ordering::SeqCst);
                            let latest = self.recovery_preview_generation.clone();
                            let endpoint = self.endpoint.clone();
                            let outbox = self.outbox.clone();
                            // Own connection and thread: ffmpeg must not block the command loop (restore/delete stay responsive).
                            thread::spawn(move || {
                                let obsolete = || latest.load(Ordering::SeqCst) != generation;
                                let Ok(mut client) = Client::connect(&endpoint) else { return };
                                for id in ids.into_iter().take(12) {
                                    let mut found = None;
                                    let mut transient = false;
                                    for attempt in 0..5u64 {
                                        if obsolete() { return; }
                                        match client.recovery_preview(&id) {
                                            Ok(preview) => { found = Some(preview); transient = false; break; }
                                            // Core has one recovery slot shared with restore/delete: bounded backoff, no storm.
                                            Err(e) if crate::media_jobs::is_busy(&e) && e.raw_os_error().is_none() => {
                                                transient = true;
                                                thread::sleep(Duration::from_millis(100 * (attempt + 1)));
                                            }
                                            Err(_) => { transient = false; break; }
                                        }
                                    }
                                    // Still busy after the bounded retries: say nothing, so the next refresh asks again
                                    // (a permanent failure is reported once and cached as "no preview").
                                    if transient && found.is_none() { continue; }
                                    let update = EditorUpdate::RecoveryPreview {
                                        id,
                                        duration_ms: found.as_ref().map(|p| p.duration_ms),
                                        thumb: found.map(|p| p.thumb),
                                    };
                                    outbox.lock().unwrap_or_else(|e| e.into_inner()).push(update);
                                }
                            });
                            ("read recovery previews", Ok(()))
                        }
                        Command::RecoveryRestore(id) => {
                            let result = retry_busy(|| self.commands.recovery_restore(&id, None));
                            self.publish_recovery_after(publish, &result);
                            ("restore the version", result)
                        }
                        Command::RecoverySaveCopy(id) => {
                            let result = self.recovery_copy_path(&id).and_then(|p| retry_busy(|| self.commands.recovery_restore(&id, Some(&p))));
                            self.publish_recovery_after(publish, &result);
                            ("save a copy of the version", result)
                        }
                        Command::RecoveryDelete(id) => {
                            let result = retry_busy(|| self.commands.recovery_delete(&id));
                            self.publish_recovery_after(publish, &result);
                            ("delete the version", result)
                        }
                        Command::RecoveryEmpty(token) => {
                            let result = retry_busy(|| self.commands.recovery_empty(&token));
                            self.publish_recovery_after(publish, &result);
                            ("empty the recovery store", result)
                        }
                        Command::Merge(names) => {
                            let endpoint = self.endpoint.clone();
                            thread::spawn(move || {
                                let refs: Vec<&str> = names.iter().map(String::as_str).collect();
                                if let Err(err) = Client::connect(&endpoint).and_then(|mut c| c.merge(&refs)) {
                                    eprintln!("Shadowless: merge request failed: {err}");
                                }
                            });
                            ("merge the clips", Ok(()))
                        }
                        Command::CancelTrim => {
                            let endpoint = self.endpoint.clone();
                            thread::spawn(move || {
                                let _ = Client::connect(&endpoint).and_then(|mut c| c.cancel_trim());
                            });
                            ("cancel the trim", Ok(()))
                        }
                        // A wake-up only: the visibility itself is reconciled from `OVERLAY_WANT` before the next command.
                        Command::OverlayClosed | Command::OverlayOpen => ("update the overlay", Ok(())),
                        #[cfg(windows)]
                        Command::AppIdle { open, folder, settings, quit } => {
                            let labels = [open, folder, settings, quit].map(|label| shadowless_client::escape_setting(&label)).join(" ");
                            match self.commands.request(&format!("app-idle {labels}")) {
                                Ok(reply) if reply == "ok" => if !publish(Update::Unload) { return Ok(()); },
                                // Asked again after the next idle period; a lost connection shows itself on the next command.
                                refused => eprintln!("shadowless-app: staying open: {refused:?}"),
                            }
                            continue;
                        }
                        #[cfg(windows)]
                        Command::AppStays => {
                            if let Err(error) = self.commands.request("app-stays") {
                                eprintln!("shadowless-app: could not take the tray icon back: {error}");
                            }
                            continue;
                        }
                        Command::Quit { force, attempt } => {
                            // Without force Core refuses while an export/Replace/Restore runs (decided atomically in Core).
                            let reply = self.commands.request(if force { "quit" } else { "quit-if-idle" });
                            let result = match reply {
                                Ok(reply) if reply == "bye" => Ok(()),
                                Ok(reply) => Err(io::Error::other(reply.strip_prefix("err ").unwrap_or(&reply).to_string())),
                                Err(error) => Err(error),
                            };
                            if !publish(Update::Quit(attempt, result.as_ref().err().map(ToString::to_string))) { return Ok(()); }
                            ("shut down Shadowless", result)
                        }
                        Command::Setting(key, value) => {
                            let result = self.commands.set_setting(&key, &value);
                            if result.is_ok() {
                                self.publish_settings(publish)?;
                                self.publish_audio_status(publish);
                            }
                            // Also after a rejection: the field must show what Core really has.
                            if key.starts_with("shortcut_") {
                                self.publish_shortcuts(publish);
                            }
                            ("change setting", result)
                        }
                        Command::CaptureOverlays(scene) => {
                            let result = self.commands.set_capture_overlays(&scene)
                                .map_err(|error| plain_core_error(&error.to_string()));
                            if !publish(Update::CaptureOverlaysSaved(result)) { return Ok(()); }
                            ("save capture overlays", Ok(()))
                        }
                        Command::RefreshLibrary => {
                            if !self.publish_library(clips_dir, publish)? {
                                return Ok(());
                            }
                            ("refresh clips", Ok(()))
                        }
                        #[cfg(windows)]
                        Command::RefreshAudioDevices => {
                            let devices = self.load_audio_devices();
                            if !devices.devices.is_empty() && !publish(Update::Audio(devices)) {
                                return Ok(());
                            }
                            // Nobody waits for it, and an error on screen is not about this.
                            continue;
                        }
                        Command::RefreshShortcuts => {
                            self.publish_shortcuts(publish);
                            ("refresh shortcuts", Ok(()))
                        }
                        Command::RefreshSystem => {
                            self.publish_system(publish);
                            ("refresh the status", Ok(()))
                        }
                        Command::UpdateCheck => {
                            let result = self.verb("update check");
                            self.publish_system(publish);
                            ("check for updates", result)
                        }
                        Command::UpdateInstall(version) => {
                            let result = self.verb(&format!("update install {version}"));
                            self.publish_system(publish);
                            ("install the update", result)
                        }
                        Command::DiagnosticsExport(path) => {
                            let line = format!("diagnostics export {}", shadowless_client::escape_setting(&path.to_string_lossy()));
                            let result = self.verb(&line);
                            let outcome = result.as_ref().map(|()| path.clone()).map_err(|e| plain_core_error(&e.to_string()));
                            if !publish(Update::DiagnosticsDone(outcome)) { return Ok(()); }
                            ("export diagnostics", Ok(()))
                        }
                        Command::InputGrant(triples) => {
                            let result = self.verb(&format!("input grant {}", triples.join(" ")));
                            self.publish_system(publish);
                            ("grant input access", result)
                        }
                        Command::InputRevoke => {
                            let result = self.verb("input revoke");
                            self.publish_system(publish);
                            ("revoke input access", result)
                        }
                        Command::InputRetry => {
                            let result = self.verb("input retry");
                            self.publish_system(publish);
                            ("retry the input devices", result)
                        }
                    };
                    if std::env::var_os("SHADOWLESS_TRACE_WORKER").is_some() {
                        eprintln!("worker-trace: {label} took {} ms", started.elapsed().as_millis());
                    }
                    match result {
                        Ok(()) => dashboard.error.clear(),
                        Err(err) if plain_core_error(&err.to_string()) == shadowless_client::AUDIO_EXCLUSIONS_ACK_REQUIRED =>
                            dashboard.error.clear(),
                        // The client maps a rejected Core command to an Other error.
                        // (a Core "busy" rejection is `WouldBlock` without an OS error: recoverable, not a dead session)
                        Err(err)
                            if (err.kind() == io::ErrorKind::Other || crate::media_jobs::is_busy(&err))
                                && err.raw_os_error().is_none() =>
                        {
                            dashboard.error = format!("Could not {label}: {}", plain_core_error(&err.to_string()));
                        }
                        Err(err) => {
                            return Err(io::Error::new(
                                err.kind(),
                                format!("Could not {label}: {err}"),
                            ))
                        }
                    }
                    if !publish(Update::ActionFinished(dashboard.clone())) {
                        return Ok(());
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
        Ok(())
    }
}

/// Core answers a failed command with `err <Debug of the error>` (`Transient("...")`). Users must never see that wrapper:
/// this unwraps the Rust Debug string literal into plain text and leaves everything else untouched.
pub(crate) fn plain_core_error(text: &str) -> String {
    for wrapper in ["Transient(", "Unsupported("] {
        if let Some(rest) = text.strip_prefix(wrapper).and_then(|r| r.strip_suffix(')')) {
            if let Some(body) = rest.strip_prefix('"').and_then(|b| b.strip_suffix('"')) {
                let mut out = String::new();
                let mut chars = body.chars();
                while let Some(c) = chars.next() {
                    if c != '\\' { out.push(c); continue; }
                    match chars.next() {
                        Some('n' | 'r' | 't') => out.push(' '),
                        Some('u') => {
                            let hex: String = chars.by_ref().skip_while(|c| *c == '{').take_while(|c| *c != '}').collect();
                            if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) { out.push(ch); }
                        }
                        Some(other) => out.push(other),
                        None => {}
                    }
                }
                return out;
            }
        }
    }
    text.to_owned()
}

#[cfg(test)]
mod plain_error_tests {
    use super::plain_core_error;

    #[test]
    fn debug_wrappers_never_reach_the_user() {
        assert_eq!(
            plain_core_error(r#"Transient("/srv/clips/Vídeos \"x\"/a b must be a folder you own")"#),
            r#"/srv/clips/Vídeos "x"/a b must be a folder you own"#
        );
        assert_eq!(plain_core_error(r#"Transient("caf\u{e9}")"#), "café");
        assert_eq!(plain_core_error("A trim is already running"), "A trim is already running");
    }
}

fn next_event(receiver: &Receiver<CoreEvent>, feed: &str) -> io::Result<Option<CoreEvent>> {
    match receiver.try_recv() {
        Ok(event) => Ok(Some(event)),
        Err(TryRecvError::Empty) => Ok(None),
        Err(TryRecvError::Disconnected) => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("Core {feed} feed closed"),
        )),
    }
}

fn publish_clips(directory: Option<&Path>, publish: &Publish) -> bool {
    let (clips, message) = match directory {
        Some(path) => match scan_clips(path) {
            Ok(clips) if clips.is_empty() => (clips, "No clips found".into()),
            Ok(clips) => (clips, String::new()),
            Err(err) => (
                Vec::new(),
                format!("Could not read clips from {}: {err}", path.display()),
            ),
        },
        None => (
            Vec::new(),
            "No clips folder configured. Launch with --clips-dir to choose a folder.".into(),
        ),
    };
    publish(Update::Clips(clips, message))
}

/// The real Core connection as a media source for `media_jobs`.
struct ClientSource(Client);

impl crate::media_jobs::MediaSource for ClientSource {
    fn thumbnail(&mut self, name: &str, at_ms: u64) -> io::Result<PathBuf> {
        self.0.thumbnail(name, at_ms, 160)
    }
    fn waveform(&mut self, name: &str, stream: u32) -> io::Result<PathBuf> {
        self.0.waveform(name, stream, 640, 40)
    }
    fn duration_ms(&mut self, name: &str) -> io::Result<u64> {
        Ok(u64::try_from(self.0.probe(name)?.duration.as_millis()).unwrap_or(0))
    }
    fn markers(&mut self, name: &str) -> io::Result<Vec<(i64, String)>> {
        Ok(self.0.markers(name)?.into_iter().map(|m| ((m.t * 1000.0).round() as i64, m.label)).collect())
    }
}

#[cfg(test)]
mod retry_tests {
    use super::retry_busy;
    use std::io;

    #[test]
    fn busy_is_retried_a_bounded_number_of_times_and_other_errors_are_not() {
        let mut calls = 0;
        let ok = retry_busy(|| { calls += 1; if calls < 3 { Err(io::Error::new(io::ErrorKind::WouldBlock, "busy")) } else { Ok(calls) } });
        assert_eq!(ok.unwrap(), 3);
        let mut calls = 0;
        let err = retry_busy::<()>(|| { calls += 1; Err(io::Error::other("rejected")) }).unwrap_err();
        assert_eq!((calls, err.to_string()), (1, "rejected".to_owned()));
        let mut calls = 0;
        assert!(retry_busy::<()>(|| { calls += 1; Err(io::Error::new(io::ErrorKind::WouldBlock, "busy")) }).is_err());
        assert_eq!(calls, 7, "six waits then one last attempt, never unbounded");
    }
}

#[cfg(all(test, unix))] // Unix socket permissions
mod core_gone_tests {
    use super::*;

    /// The release launcher starts the resident app beside Core; after `--quit` the app must not keep retrying
    /// forever (an orphan, then a second resident app at the next launch).
    #[test]
    fn a_resident_app_stops_when_core_is_gone_and_a_window_keeps_retrying() {
        let dir = tempfile::tempdir().unwrap();
        // Core's socket directory is private; the client refuses any other before it looks for the socket.
        std::fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let missing = dir.path().join("core.sock");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let stop = AtomicBool::new(false);
        run(Ok(missing.clone()), None, &stop, &move |update| {
            let mut seen = log.lock().unwrap();
            seen.push(matches!(update, Update::CoreGone));
            seen.len() < 10 // a regression ends the loop instead of hanging the suite
        }, true);
        assert_eq!(seen.lock().unwrap().last(), Some(&true), "resident: CoreGone published, then run returns");

        let windowed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = windowed.clone();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_after = stop.clone();
        run(Ok(missing), None, &stop, &move |update| {
            assert!(!matches!(update, Update::CoreGone), "a window shows 'Core is unavailable' and retries");
            if count.fetch_add(1, Ordering::SeqCst) >= 2 { stop_after.store(true, Ordering::SeqCst); }
            true
        }, false);
        assert!(windowed.load(Ordering::SeqCst) >= 3);
    }

    #[test]
    fn parse_audio_degraded_handles_valid_and_malformed_payloads() {
        let valid = r#"event audio-degraded {"reason":"route-unavailable","path":"/clips/game.mkv","sources":[{"name":"Discord","reason":"no-stream"},{"name":"Spotify","reason":"fallback-pc"}]}"#;
        let (reason, path, sources) = parse_audio_degraded_event(valid).expect("valid payload");
        assert_eq!(reason, "route-unavailable");
        assert_eq!(path, "/clips/game.mkv");
        assert_eq!(
            sources,
            vec![
                ("Discord".to_string(), "no-stream".to_string()),
                ("Spotify".to_string(), "fallback-pc".to_string()),
            ]
        );
        assert!(parse_audio_degraded_event("event audio-degraded {not json").is_none());
        assert!(parse_audio_degraded_event(r#"event audio-degraded {"path":"/clips/a.mkv"}"#).is_none());
        assert!(parse_audio_degraded_event(r#"event other {"reason":"x"}"#).is_none());
    }
}

/// Parse Core's `event audio-degraded <json>` line (`{reason, path, sources:[{name,reason}]}`).
/// Returns `None` on malformed JSON or missing required fields so bad payloads are ignored safely.
pub(crate) fn parse_audio_degraded_event(line: &str) -> Option<(String, String, Vec<(String, String)>)> {
    let payload = line.strip_prefix("event audio-degraded ")?;
    let data: serde_json::Value = serde_json::from_str(payload).ok()?;
    let reason = data["reason"].as_str()?.trim().to_string();
    if reason.is_empty() {
        return None;
    }
    let path = data["path"].as_str().unwrap_or("").to_string();
    let sources = data["sources"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    let name = s["name"].as_str()?.trim();
                    let why = s["reason"].as_str().unwrap_or("").trim();
                    (!name.is_empty()).then(|| (name.to_string(), why.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    Some((reason, path, sources))
}
