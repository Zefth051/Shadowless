use super::overlay::{self, Input, Overlay, CLIP_SAVED, TOAST_OFF};
use crate::rss_kb;
use crate::settings::{ClipWhileRecording, Settings};
#[cfg(target_os = "linux")]
use crate::shortcuts_linux::Shortcuts;
#[cfg(windows)]
use crate::shortcuts_windows::Shortcuts;
use contracts::{
    AudioDegradation, AudioPlan, CaptureBackend, CaptureMode, Event, RecoveryPolicy, State,
    Supervisor, TrackRole,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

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
    pending_lines: VecDeque<String>,
}

type ClientId = u64;

pub(super) enum Message {
    Connected(ClientId, Client),
    Disconnected(ClientId),
    Line(ClientId, String),
    Backend(Event),
    TrimProgress(u8),
    ChapterFailed(String),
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
    media: media::Workers,
    chapters: Option<markers::ChapterWorker>,
    marked_recordings: Arc<Mutex<HashSet<std::path::PathBuf>>>,
    recovery_session: shadowless_media::recovery::RecoverySession,
    recovery_roots: HashSet<std::path::PathBuf>,
    filing_blockers: usize,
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
                media: media::Workers::default(),
                chapters: None,
                marked_recordings: Arc::default(),
                recovery_session: Default::default(),
                recovery_roots: HashSet::new(),
                filing_blockers: 0,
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
        if self.settings.game_folders != Some(true) || self.filing_blockers != 0 {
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
        if matches!(key, "capture_source" | "container" | "video_bitrate_kbps" | "resolution" | "replay_on_launch" | "output_root")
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

    pub(super) fn run(mut self) -> io::Result<u64> {
        self.load_output_override();
        match markers::ChapterWorker::start(self.media.tools.clone(), self.sender.clone(), Arc::clone(&self.marked_recordings)) {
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
        self.sweep_recovery_on_start();
        if self.settings.replay_on_launch == Some(true) {
            if let Err(error) = self.start_capture(CaptureMode::Replay) {
                self.overlay_toast("error", "Could not start Instant Replay", &error.to_string());
                eprintln!("Shadowless: replay on launch: {error}");
            }
        }
        let result = self.receive();
        self.media.cancel();
        let _ = self.supervisor.stop();
        if let Some(worker) = &self.chapters {
            worker.cancel.cancel();
        }
        if let Ok(Some(id)) = result {
            self.reply(id, "bye".into());
        }
        let recovery = self.recovery_config();
        // Release workers posting a completion before joining them at shutdown.
        drop(self.inbox);
        self.media.join();
        if let Some(worker) = self.chapters.take() {
            drop(worker.jobs);
            let _ = worker.thread.join();
        }
        recovery.end_sessions(self.recovery_roots);
        result.map(|_| self.published)
    }

    fn receive(&mut self) -> io::Result<Option<ClientId>> {
        loop {
            let message = match self.overlay.toast_until {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        self.overlay.toast_until = None;
                        self.broadcast(Feed::Overlay, TOAST_OFF);
                        continue;
                    }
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
                        let client = self.clients.get_mut(&id).unwrap();
                        if client.pending_lines.len() < OUTPUT_QUEUE {
                            client.pending_lines.push_back(line);
                        } else {
                            self.clients.remove(&id);
                            self.media.disconnected(id);
                        }
                    }
                    Some(Feed::Control) => self.control_input(id, &line),
                    None => {}
                },
                Message::Backend(event) => self.publish_backend(event),
                Message::TrimProgress(percent) => {
                    self.broadcast(Feed::Control, &format!("event trim-progress {percent}"));
                }
                Message::ChapterFailed(reason) => self.broadcast(
                    Feed::Control,
                    &format!("event chapters-failed {}", reason.replace(['\r', '\n'], " ")),
                ),
                Message::MediaFinished { kind, result, recovery_changed, library_changed } => {
                    if matches!(kind, media::Kind::Trim | media::Kind::Recovery) {
                        self.filing_blockers -= 1;
                    }
                    let id = self.finish_media(kind, result, recovery_changed, library_changed);
                    while !self.media.pending(id) {
                        let Some(line) = self
                            .clients
                            .get_mut(&id)
                            .and_then(|c| c.pending_lines.pop_front())
                        else {
                            break;
                        };
                        self.control_input(id, &line);
                    }
                }
                Message::Shortcut(id) => self.shortcut_action(&id),
                Message::ListenerFailed(err) => return Err(err),
            }
        }
        Ok(None)
    }

    fn shortcut_action(&mut self, id: &str) {
        let result = match id {
            "save-replay" => self.request_save(),
            "marker" => self.add_marker("").map(drop),
            "toggle-capture" if self.overlay.replay || self.overlay.recording => self.stop_capture(),
            "toggle-capture" => self.start_capture(CaptureMode::Replay),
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
            // Keep paths still while an editor worker can create or consume a version.
            if matches!(line.split_ascii_whitespace().next(), Some("trim" | "export" | "merge" | "recovery"))
                && self.media.pending(id)
            {
                self.filing_blockers += 1;
            }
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
            "start" => self.start_capture(CaptureMode::Replay)
                .map(|()| "ok".into()),
            "start recording" => self.start_capture(CaptureMode::Recording)
                .map(|()| "ok".into()),
            "start both" => self.start_capture(CaptureMode::RecordingWithReplay)
                .map(|()| "ok".into()),
            "record on" | "record off" => self
                .supervisor
                .set_recording(line == "record on")
                .map(|()| "ok".into()),
            "pause on" | "pause off" => self
                .supervisor
                .set_paused(line == "pause on")
                .map(|()| "ok".into()),
            "stop" => self.stop_capture().map(|()| "ok".into()),
            "save" => self.request_save().map(|()| "ok".into()),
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

    fn overlay_action(&mut self, action: &str) {
        let result = match action {
            "replay-toggle" if self.overlay.replay => self.stop_capture(),
            "replay-toggle" => self.start_capture(CaptureMode::Replay),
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
            Event::ClipSaved { path, .. } => {
                let original = path.canonicalize().ok();
                let path = self.file_clip(path);
                if original.is_some_and(|name| self.marked_recordings.lock().unwrap().remove(&name)) {
                    self.queue_recording_chapters(path.clone());
                }
                self.overlay.toast_until = Some(Instant::now() + TOAST_DURATION);
                self.broadcast(Feed::Overlay, CLIP_SAVED);
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                self.overlay_toast("saved", "Clip saved", &name);
                format!(
                    "event clip {}",
                    path.to_string_lossy().replace(['\r', '\n'], " ")
                )
            }
            Event::Failed(error) => {
                self.overlay_toast("error", "Capture error", &format!("{error:?}"));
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
                let _ = self.announce_audio_degradation(effective.as_deref());
                self.publish_audio_state();
                return;
            }
            Event::AudioPlanChanged { .. } => return,
            Event::AudioCatalogChanged => {
                for client in self.clients.values_mut() {
                    client.audio_catalog = None;
                }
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

/// One line saying which operation failed and why, in words (events end up on screen).
/// JSON string literal (quotes, backslashes and control characters escaped).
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
