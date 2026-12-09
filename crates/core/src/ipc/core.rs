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
const OUTPUT_QUEUE: usize = 32;

#[path = "audio.rs"]
mod audio;

#[path = "capture.rs"]
mod capture;

#[path = "markers.rs"]
mod markers;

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
    subscribed: bool,
    capture_subscribed: bool,
    audio_subscribed: bool,
    audio_catalog: Option<Vec<contracts::AudioEntry>>,
    output: SyncSender<String>,
    pending_lines: VecDeque<DeferredCommand>,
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
    ClipFinalized { path: std::path::PathBuf, publish: bool },
    MediaFinished {
        kind: media::Kind,
        result: Result<String, String>,
        recovery_changed: bool,
        library_changed: bool,
    },
    ListenerFailed(io::Error),
    /// A global shortcut fired (action id).
    Shortcut(String),
}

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
    let writer = thread::Builder::new().spawn(move || {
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
            subscribed: false,
            capture_subscribed: false,
            audio_subscribed: false,
            audio_catalog: None,
            output,
            pending_lines: VecDeque::new(),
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
            .take((LINE_LIMIT + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if line.len() > LINE_LIMIT || line.last() != Some(&b'\n') {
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

/// One owner orders snapshots, backend updates, and client input. Client writes never block it.
pub(super) struct Core {
    supervisor: Supervisor,
    audio: AudioPlan,
    settings: Settings,
    last_audio_frame: Option<String>,
    capture_layout: Option<CaptureLayout>,
    /// Degradations already announced; a restart with the same condition stays quiet.
    audio_notified: Vec<String>,
    #[cfg(any(unix, windows))]
    presence: Option<crate::presence::Presence>,
    #[cfg(any(target_os = "linux", windows))]
    shortcuts: Option<Shortcuts>,
    paused: bool,
    /// Focused known game (for per-game clip folders); `None` = not available.
    game_detector: Option<Box<dyn Fn() -> Option<String> + Send>>,
    settings_path: Option<std::path::PathBuf>,
    clips_dir: Option<std::path::PathBuf>,
    default_clips_dir: Option<std::path::PathBuf>,
    output_override: Option<std::path::PathBuf>,
    inbox: Receiver<Message>,
    sender: Inbox,
    clients: HashMap<ClientId, Client>,
    #[cfg(target_os = "linux")]
    audio_watch: Option<AudioWatch>,
    media: media::Workers,
    chapters: Option<markers::ChapterWorker>,
    marked_recordings: Arc<Mutex<HashSet<std::path::PathBuf>>>,
    finalizing_layouts: Arc<Mutex<HashSet<std::path::PathBuf>>>,
    recovery_session: shadowless_media::recovery::RecoverySession,
    recovery_roots: HashSet<std::path::PathBuf>,
    overlay: Overlay,
    published: u64,
}

impl Core {
    pub(super) fn new(
        backend: Box<dyn CaptureBackend>,
        audio: AudioPlan,
    ) -> io::Result<(Self, Inbox)> {
        let supervisor = Supervisor::new(
            backend,
            RecoveryPolicy {
                max_attempts: 3,
                initial_delay: Duration::from_millis(250),
                max_delay: Duration::from_secs(2),
            },
        );
        let (inbox, messages) = mpsc::sync_channel(64);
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
                supervisor,
                audio,
                settings: Settings::default(),
                last_audio_frame: None,
                capture_layout: None,
                audio_notified: Vec::new(),
                #[cfg(any(unix, windows))]
                presence: None,
                #[cfg(any(target_os = "linux", windows))]
                shortcuts: None,
                paused: false,
                game_detector: None,
                settings_path: None,
                clips_dir: None,
                default_clips_dir: None,
                output_override: None,
                inbox: messages,
                sender: inbox.clone(),
                clients: HashMap::new(),
                #[cfg(target_os = "linux")]
                audio_watch: crate::audio_devices::recorder().map(|binary| {
                    AudioWatch::new(move || crate::audio_devices::discover_catalog(binary, true))
                }),
                media: media::Workers::default(),
                chapters: None,
                marked_recordings: Arc::default(),
                finalizing_layouts: Arc::default(),
                recovery_session: Default::default(),
                recovery_roots: HashSet::new(),
                overlay: Overlay::default(),
                published: 0,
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
        self.settings = Settings::load(&path);
        self.settings_path = Some(path);
        self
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

    /// With `game_folders` on, moves a just-saved clip into `<clips>/<game>/`; any failure keeps the clip where it is.
    fn file_clip(&self, path: std::path::PathBuf) -> std::path::PathBuf {
        if self.settings.game_folders != Some(true) || self.media.editing() {
            return path;
        }
        let (Some(detect), Some(clips)) = (&self.game_detector, &self.clips_dir) else { return path };
        let Some(game) = detect() else { return path };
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
                eprintln!("Shadowless: could not file the clip under its game folder: {err}");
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

    fn change_setting(&mut self, key: &str, value: &str) -> Result<String, contracts::BackendError> {
        if matches!(key, "capture_source" | "capture_gpu" | "capture_method" | "container" | "video_bitrate_kbps" | "resolution" | "replay_on_launch" | "output_root")
            || (key == "fps" && value.parse::<u32>().is_ok_and(|fps| fps > 144))
        {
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
            crate::autostart::apply(next.autostart == Some(true)).map_err(contracts::BackendError::Transient)?;
        }
        self.persist_settings(&next).map_err(|e| contracts::BackendError::Transient(e.to_string()))?;
        #[cfg(any(target_os = "linux", windows))]
        if let (true, Some(shortcuts)) = (crate::shortcuts::KEYS.contains(&key), &self.shortcuts) {
            shortcuts.set(&next.shortcuts);
        }
        let look_changed = crate::settings::LOOK_KEYS.contains(&key) || key == "replay_secs";
        self.settings = next;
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
        self.load_output_override();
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
            Err(err) => eprintln!("Shadowless: could not start the chapter worker: {err}"),
        }
        self.sweep_media_staging_on_start();
        self.sweep_recovery_on_start();
        if self.settings.replay_on_launch == Some(true) && !shutdown_requested(shutdown) {
            if let Err(error) = self.start_capture_with_layout(CaptureMode::Replay) {
                self.overlay_toast("error", "Could not start Instant Replay", &error.to_string());
                eprintln!("Shadowless: replay on launch: {error}");
            }
        }
        let result = self.receive(shutdown);
        self.media.cancel();
        let _ = self.stop_capture_with_layout();
        if let Some(worker) = &self.chapters {
            worker.cancel.cancel();
        }
        if let Ok(Some(id)) = result {
            self.reply(id, "bye".into());
        }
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
        result.map(|_| self.published)
    }

    fn receive(&mut self, shutdown: Option<&AtomicBool>) -> io::Result<Option<ClientId>> {
        while !shutdown_requested(shutdown) {
            let now = Instant::now();
            if self.overlay.toast_until.is_some_and(|deadline| deadline <= now) {
                self.overlay.toast_until = None;
                self.broadcast(Feed::Overlay, TOAST_OFF);
            }
            let deadline = self.overlay.toast_until;
            #[cfg(target_os = "linux")]
            let deadline = deadline.into_iter().chain(self.audio_poll_deadline(now)).min();
            // OS handlers only set an atomic flag. Keep idle receive interruptible.
            let deadline = deadline
                .into_iter()
                .chain(shutdown.map(|_| now + Duration::from_millis(50)))
                .min();
            let message = match deadline {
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
            };

            if shutdown_requested(shutdown) {
                break;
            }
            match message {
                Message::Connected(id, client) => {
                    if client.feed == Feed::Overlay {
                        for frame in self.overlay.snapshot() {
                            let _ = client.output.try_send(frame);
                        }
                    }
                    self.clients.insert(id, client);
                }
                Message::Disconnected(id) => {
                    self.clients.remove(&id);
                    self.media.disconnected(id);
                }
                Message::Line(id, line) => match self.clients.get(&id).map(|client| client.feed) {
                    Some(Feed::Overlay) => self.overlay_input(&line),
                    Some(Feed::Control) if line == "quit" => return Ok(Some(id)),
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
                Message::ClipFinalized { path, publish: true } => self.publish_saved_clip(path),
                Message::ClipFinalized { publish: false, .. } => self.broadcast(Feed::Control, "event library-changed"),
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
        let result = match id {
            "save-replay" => self.request_save(),
            "marker" => self.add_marker("").map(drop),
            "toggle-capture" if self.overlay.replay || self.overlay.recording => self.stop_capture_with_layout(),
            "toggle-capture" => self.start_capture_with_layout(CaptureMode::Replay),
            "pause-recording" => self.supervisor.set_paused(!self.paused),
            "toggle-overlay" => {
                self.set_interactive(!self.overlay.interactive);
                Ok(())
            }
            _ => Ok(()),
        };
        match &result {
            Ok(()) => eprintln!("Shadowless: shortcut {id}: done"),
            Err(err) => eprintln!("Shadowless: shortcut {id}: failed ({err:?})"),
        }
        #[cfg(any(target_os = "linux", windows))]
        if let Some(shortcuts) = &self.shortcuts {
            shortcuts.executed();
        }
        if let Err(err) = result {
            let operation = match id {
                "save-replay" => "save the clip",
                "marker" => "add the marker",
                "toggle-capture" => "start or stop capture",
                "pause-recording" => "pause or resume",
                _ => "run the shortcut",
            };
            self.broadcast(Feed::Control, &format!("event failed {}", explain(operation, &err)));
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
            "start" => self.start_capture_with_layout(CaptureMode::Replay)
                .map(|()| "ok".into()),
            "start recording" => self.start_capture_with_layout(CaptureMode::Recording)
                .map(|()| "ok".into()),
            "start both" => self.start_capture_with_layout(CaptureMode::RecordingWithReplay)
                .map(|()| "ok".into()),
            "record on" | "record off" => self
                .supervisor
                .set_recording(line == "record on")
                .map(|()| "ok".into()),
            "pause on" | "pause off" => self
                .supervisor
                .set_paused(line == "pause on")
                .map(|()| "ok".into()),
            "stop" => self.stop_capture_with_layout().map(|()| "ok".into()),
            "save" => self.request_save().map(|()| "ok".into()),
            // Compositor-bound fallback where no GlobalShortcuts portal exists: `core req "shortcut toggle-overlay"`.
            other if other.starts_with("shortcut ") && crate::shortcuts::IDS.contains(&&other["shortcut ".len()..]) => {
                let id = other["shortcut ".len()..].to_owned();
                self.shortcut_action(&id);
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
                }))
            }),
            "caps" => self.supervisor.capabilities().map(|c| {
                let audio = match self.settings.requested_audio(&self.audio).plan.resolve(&c) {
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
                    "caps per_app_audio={} tracks={:?} game={} audio={audio}",
                    c.per_app_audio, c.dynamic_audio_tracks, c.game_capture
                )
            }),
            other if matches!(other.split(' ').next(), Some("library" | "library-games")) => {
                let (command, args) = other.split_once(' ').unwrap_or((other, ""));
                let offset = args.trim().parse().unwrap_or(0);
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
            #[cfg(unix)]
            "audio-devices" => crate::audio_devices::reply().map_err(contracts::BackendError::Transient),
            other if other.starts_with("set ") => {
                let mut f = other[4..].splitn(2, ' ');
                match (f.next(), f.next()) {
                    (Some(k), Some(v)) => self.change_setting(k, v),
                    _ => Err(contracts::BackendError::Transient("usage: set <key> <value>".into())),
                }
            }
            "rss" => Ok(format!("rss_kb {}", rss_kb())),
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
    }

    fn overlay_input(&mut self, line: &str) {
        match Input::parse(line) {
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
                let config = self.overlay_config();
                self.broadcast(Feed::Overlay, &config);
            }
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
        let result = self.supervisor.save_clip();
        if result.is_ok() {
            self.broadcast(Feed::Overlay, r#"{"ev":"saving"}"#);
        }
        result
    }

    fn start_capture_with_layout(&mut self, mode: CaptureMode) -> Result<(), contracts::BackendError> {
        let started = SystemTime::now();
        let requested = self.settings.requested_audio(&self.audio);
        self.validate_group_slots(&requested)?;
        let result = self.start_capture(mode);
        if result.is_ok() || matches!(result, Err(contracts::BackendError::EngineCrashed { .. })) {
            self.capture_layout = if requested.explicit_routes {
                CaptureLayout::compile(self.settings.effective_groups(), requested.plan, started)
            } else {
                None
            };
        }
        result
    }

    fn stop_capture_with_layout(&mut self) -> Result<(), contracts::BackendError> {
        // A backend may report its completed file after the supervisor has stopped
        // accepting events from that session. Sample the continuous recording first.
        let recording = self.capture_layout.as_ref().and_then(|capture| {
            let status = self.supervisor.audio_status().ok()?;
            if !capture.matches(status.effective.as_deref()) {
                return None;
            }
            let path = self.supervisor.recording_position().ok()??.path;
            let path = self.marker_media_path(path.to_str()?).ok()?;
            Some((path, capture.layout.clone()))
        });
        self.stop_capture()?;
        if let Some((path, layout)) = recording {
            self.queue_clip_layout(path, layout, false);
        }
        Ok(())
    }

    fn overlay_action(&mut self, action: &str) {
        let result = match action {
            "replay-toggle" if self.overlay.replay => self.stop_capture_with_layout(),
            "replay-toggle" => self.start_capture_with_layout(CaptureMode::Replay),
            "record-toggle" => self.supervisor.set_recording(!self.overlay.recording),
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
        let frame = format!(
            r#"{{"ev":"toast","kind":"{kind}","title":{},"detail":{}}}"#,
            json_str(title),
            json_str(detail)
        );
        self.broadcast(Feed::Overlay, &frame);
    }

    fn overlay_config(&self) -> String {
        let look = |key: &str, default: &str| self.settings.look.get(key).cloned().unwrap_or_else(|| default.to_owned());
        let on = |key: &str, default: &str| look(key, default) == "on";
        format!(
            r#"{{"ev":"config","indicator":{},"ipos":"{}","nstyle":"{}","nsize":"{}","npos":"{}","nms":{},"sound":{},"icon":"{}","buffer":{},"limit":{},"paused":{}}}"#,
            on("indicator", "on"),
            look("indicator_pos", "top-right"),
            look("notify_style", "tile"),
            look("notify_size", "compact"),
            look("notify_pos", "top-right"),
            look("notify_ms", "3200"),
            on("sound", "on"),
            look("icon", "violet"),
            self.settings.replay_secs_or_default(),
            look("size_limit_mb", "0"),
            self.paused,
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
                    self.overlay_toast(if replay { "replay-on" } else { "replay-off" }, if replay { "Instant Replay on" } else { "Instant Replay off" }, if replay { &detail } else { "The buffer is no longer kept" });
                }
                if self.overlay.recording != recording {
                    self.overlay.recording = recording;
                    self.broadcast(Feed::Overlay, &overlay::flag("recording", recording));
                    self.overlay_toast(if recording { "rec-on" } else { "rec-off" }, if recording { "Recording started" } else { "Recording stopped" }, "");
                }
                match state {
                    State::Replaying => "event state replaying",
                    State::Recording => "event state recording",
                    _ => "event state stopped",
                }
                .into()
            }
            Event::RecordingChanged(on) => {
                self.overlay.recording = on;
                self.broadcast(Feed::Overlay, &overlay::flag("recording", on));
                self.overlay_toast(if on { "rec-on" } else { "rec-off" }, if on { "Recording started" } else { "Recording stopped" }, "");
                format!("event recording {on}")
            }
            Event::MarkerAdded { position, label, index } => {
                format!("event marker-added {}", markers::marker_json(&position, &label, index))
            }
            Event::ClipSaved { path, ts } => {
                let original = path.canonicalize().ok();
                let layout = self.capture_layout.as_ref()
                    .filter(|capture| capture.effective && ts >= capture.started)
                    .and_then(|capture| {
                        self.marker_media_path(path.to_str()?).ok()?;
                        Some(capture.layout.clone())
                    });
                if layout.is_none() {
                    // Why this clip carries no recording-time layout (visible in Core's log; no file content is read).
                    let why = match &self.capture_layout {
                        None => "no layout was compiled at capture start (mixed audio, or the plan does not match the configured groups)",
                        Some(capture) if !capture.effective => "the backend never confirmed the requested audio plan as effective (fallback, skipped app, or no AudioEffective event)",
                        Some(_) => "the clip predates this capture or lies outside the clips folder",
                    };
                    eprintln!("Shadowless: no audio layout written for {}: {why}", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
                }
                let path = self.file_clip(path);
                let marked = original.is_some_and(|name| self.marked_recordings.lock().unwrap().remove(&name));
                if let Some(layout) = layout {
                    if self.queue_clip_layout(path.clone(), layout, true) {
                        return;
                    }
                }
                if marked {
                    self.queue_recording_chapters(path.clone());
                }
                self.publish_saved_clip(path);
                return;
            }
            Event::Failed(error) => {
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
                self.paused = on;
                self.overlay_toast(if on { "pause" } else { "resume" }, if on { "Recording paused" } else { "Recording resumed" }, "");
                let config = self.overlay_config();
                self.broadcast(Feed::Overlay, &config);
                format!("event paused {on}")
            }
            Event::AuthenticationChanged(on) => format!("event authenticating {on}"),
            Event::FinalizationProgress => "event finalization-progress".into(),
            Event::AudioEffective(effective) => {
                if let Some(capture) = &mut self.capture_layout {
                    capture.effective = capture.matches(effective.as_deref());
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
            Event::Diagnostic(message) => {
                format!("event diagnostic {}", message.replace(['\r', '\n'], " "))
            }
        };
        self.published += 1;
        self.broadcast(Feed::Control, &control);
    }

    fn publish_saved_clip(&mut self, path: std::path::PathBuf) {
        self.overlay.toast_until = Some(Instant::now() + TOAST_DURATION);
        self.broadcast(Feed::Overlay, CLIP_SAVED);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.overlay_toast("saved", "Clip saved", &name);
        self.published += 1;
        self.broadcast(Feed::Control, &format!("event clip {}", path.to_string_lossy().replace(['\r', '\n'], " ")));
    }

    fn queue_clip_layout(&self, path: std::path::PathBuf, layout: AudioLayout, publish: bool) -> bool {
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
        if self.overlay.interactive != on {
            self.overlay.interactive = on;
            self.broadcast(Feed::Overlay, &overlay::flag("interactive", on));
            // Control clients (the layer-shell dashboard) follow the same flag.
            self.broadcast(Feed::Control, if on { "event interactive on" } else { "event interactive off" });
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
        let frame = capture::bounded_frame(frame);
        if let Some(client) = self.clients.get(&id) {
            if client.output.try_send(frame).is_err() {
                self.clients.remove(&id);
            }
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
                    "IsolationUnavailable" | "AudioCodecUnavailable"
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
mod tests;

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
    fn finalization_uses_session_groups_and_skips_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let clip = root.join("replay.mp4");
        if !fixture(&clip) { return; }
        let degraded = root.join("fallback.mp4");
        std::fs::copy(&clip, &degraded).unwrap();
        let (core, _) = Core::new(Box::new(crate::MockBackend::new(root.clone())), AudioPlan::Mixed).unwrap();
        let mut core = core.with_clips_dir(root.clone());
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
                if let Message::ClipFinalized { path, publish } = message {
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
                subscribed,
                capture_subscribed: false,
                audio_subscribed: false,
                audio_catalog: Some(vec![]),
                output,
                pending_lines: VecDeque::new(),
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
