use super::overlay::{self, Input, Overlay, CLIP_SAVED, TOAST_OFF};
use crate::rss_kb;
use crate::settings::Settings;
#[cfg(target_os = "linux")]
use crate::shortcuts_linux::Shortcuts;
#[cfg(windows)]
use crate::shortcuts_windows::Shortcuts;
use contracts::{
    AudioDegradation, AudioPlan, CaptureBackend, CaptureMode, Event, RecoveryPolicy, State,
    Supervisor, TrackRole,
};
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

const LINE_LIMIT: usize = 4096;
const TOAST_DURATION: Duration = Duration::from_millis(2500);
const OUTPUT_QUEUE: usize = 32;

#[path = "media.rs"]
mod media;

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
    MediaFinished(media::Kind, Result<String, String>),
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
    #[cfg(unix)]
    presence: Option<crate::presence::Presence>,
    #[cfg(any(target_os = "linux", windows))]
    shortcuts: Option<Shortcuts>,
    paused: bool,
    settings_path: Option<std::path::PathBuf>,
    clips_dir: Option<std::path::PathBuf>,
    inbox: Receiver<Message>,
    sender: Inbox,
    clients: HashMap<ClientId, Client>,
    media: media::Workers,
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
                #[cfg(unix)]
                presence: None,
                #[cfg(any(target_os = "linux", windows))]
                shortcuts: None,
                paused: false,
                settings_path: None,
                clips_dir: None,
                inbox: messages,
                sender: inbox.clone(),
                clients: HashMap::new(),
                media: media::Workers::default(),
                overlay: Overlay::default(),
                published: 0,
            },
            inbox,
        ))
    }

    /// Persist UI-editable settings at `path` and apply the stored ones now.
    /// Discord presence worker; it follows the `presence` setting and capture state.
    #[cfg(unix)]
    pub(super) fn with_presence(mut self, presence: crate::presence::Presence) -> Self {
        presence.set_enabled(self.settings.presence == Some(true));
        self.presence = Some(presence);
        self
    }

    #[cfg(unix)]
    pub(super) fn with_settings_path(mut self, path: std::path::PathBuf) -> Self {
        self.settings = Settings::load(&path);
        if let Some(plan) = self.settings.audio_plan() {
            self.audio = plan;
        }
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

    /// Folder served by the library and media commands.
    pub(super) fn with_clips_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.clips_dir = Some(dir);
        self
    }

    fn change_setting(&mut self, key: &str, value: &str) -> Result<String, contracts::BackendError> {
        let mut next = self.settings.clone();
        next.set(key, value)
            .map_err(contracts::BackendError::Transient)?;
        #[cfg(unix)]
        if let (true, Some(presence)) = (key == "presence", &self.presence) {
            presence.set_enabled(next.presence == Some(true));
        }
        #[cfg(target_os = "linux")]
        if key == "autostart" {
            crate::autostart::apply(next.autostart == Some(true)).map_err(contracts::BackendError::Transient)?;
        }
        if let Some(path) = &self.settings_path {
            next.save(path)
                .map_err(|e| contracts::BackendError::Transient(e.to_string()))?;
        }
        #[cfg(any(target_os = "linux", windows))]
        if let (true, Some(shortcuts)) = (crate::shortcuts::KEYS.contains(&key), &self.shortcuts) {
            shortcuts.set(&next.shortcuts);
        }
        if let (true, Some(plan)) = (key == "mic" || key == "app_audio", next.audio_plan()) {
            self.audio = plan;
        }
        self.settings = next;
        Ok("ok".into())
    }

    pub(super) fn run(mut self) -> io::Result<u64> {
        let result = self.receive();
        self.media.cancel();
        let _ = self.supervisor.stop();
        if let Ok(Some(id)) = result {
            self.reply(id, "bye".into());
        }
        // Release workers posting a completion before joining them at shutdown.
        drop(self.inbox);
        self.media.join();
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
                Message::MediaFinished(kind, result) => {
                    let id = self.finish_media(kind, result);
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
            "save-replay" => self.supervisor.save_clip(),
            "toggle-capture" if self.overlay.replay || self.overlay.recording => self.supervisor.stop(),
            "toggle-capture" => self.supervisor.start(CaptureMode::Replay, self.audio.clone()),
            "pause-recording" => self.supervisor.set_paused(!self.paused),
            "toggle-overlay" => {
                self.set_interactive(!self.overlay.interactive);
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(err) = result {
            self.broadcast(Feed::Control, &format!("event failed {err:?}"));
        }
    }

    fn control_input(&mut self, id: ClientId, line: &str) {
        if self.media_input(id, line) {
            return;
        }
        let reply = match line {
            "subscribe" => {
                self.clients.get_mut(&id).unwrap().subscribed = true;
                Ok("ok".into())
            }
            "start" => self
                .supervisor
                .start(CaptureMode::Replay, self.audio.clone())
                .map(|()| "ok".into()),
            "start recording" => self
                .supervisor
                .start(CaptureMode::Recording, self.audio.clone())
                .map(|()| "ok".into()),
            "start both" => self
                .supervisor
                .start(CaptureMode::RecordingWithReplay, self.audio.clone())
                .map(|()| "ok".into()),
            "record on" | "record off" => self
                .supervisor
                .set_recording(line == "record on")
                .map(|()| "ok".into()),
            "pause on" | "pause off" => self
                .supervisor
                .set_paused(line == "pause on")
                .map(|()| "ok".into()),
            "stop" => self.supervisor.stop().map(|()| "ok".into()),
            "save" => self.supervisor.save_clip().map(|()| "ok".into()),
            "caps" => self.supervisor.capabilities().map(|c| {
                let audio = match self.audio.resolve(&c) {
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
            other if other == "library" || other.starts_with("library ") => {
                let offset = other[7.min(other.len())..].trim().parse().unwrap_or(0);
                match &self.clips_dir {
                    Some(dir) => crate::library::page(dir, offset)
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
                Some(s) => s.status().line(&crate::shortcuts::effective(&self.settings.shortcuts)),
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
        self.reply(id, reply.unwrap_or_else(|err| format!("err {err:?}")));
    }

    fn overlay_input(&mut self, line: &str) {
        match Input::parse(line) {
            Some(Input::Save) => {
                if let Err(err) = self.supervisor.save_clip() {
                    self.broadcast(Feed::Control, &format!("event failed {err:?}"));
                }
            }
            Some(Input::OpenEditor) => {
                self.broadcast(Feed::Control, "event overlay-action open-editor")
            }
            Some(Input::Closed) => {
                self.set_interactive(false);
                self.broadcast(Feed::Control, "event overlay-closed");
            }
            None => {}
        }
    }

    fn publish_backend(&mut self, event: Event) {
        #[cfg(unix)]
        if let Some(presence) = &self.presence {
            use crate::presence::PresenceState;
            match &event {
                Event::StateChanged(State::Replaying) => presence.set_state(PresenceState::InstantClip),
                Event::StateChanged(State::Recording) => presence.set_state(PresenceState::Recording),
                Event::StateChanged(_) => presence.set_state(PresenceState::Idle),
                Event::PauseChanged(on) => presence.set_state(if *on { PresenceState::Paused } else { PresenceState::Recording }),
                _ => {}
            }
        }
        let control = match event {
            Event::StateChanged(state) => {
                let replay = state == State::Replaying;
                let recording = state == State::Recording;
                let changed = self.overlay.replay != replay || self.overlay.recording != recording;
                if !changed {
                    return;
                }
                if self.overlay.replay != replay {
                    self.overlay.replay = replay;
                    self.broadcast(Feed::Overlay, &overlay::flag("replay", replay));
                }
                if self.overlay.recording != recording {
                    self.overlay.recording = recording;
                    self.broadcast(Feed::Overlay, &overlay::flag("recording", recording));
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
                format!("event recording {on}")
            }
            Event::ClipSaved { path, .. } => {
                self.overlay.toast_until = Some(Instant::now() + TOAST_DURATION);
                self.broadcast(Feed::Overlay, CLIP_SAVED);
                format!(
                    "event clip {}",
                    path.to_string_lossy().replace(['\r', '\n'], " ")
                )
            }
            Event::Failed(error) => format!("event failed {error:?}"),
            Event::AudioDegraded { reason } => format!("event audio-degraded {reason:?}"),
            Event::PauseChanged(on) => {
                self.paused = on;
                format!("event paused {on}")
            }
            Event::AuthenticationChanged(on) => format!("event authenticating {on}"),
            Event::FinalizationProgress => "event finalization-progress".into(),
            Event::Diagnostic(message) => {
                format!("event diagnostic {}", message.replace(['\r', '\n'], " "))
            }
        };
        self.published += 1;
        self.broadcast(Feed::Control, &control);
    }

    fn set_interactive(&mut self, on: bool) {
        if self.overlay.interactive != on {
            self.overlay.interactive = on;
            self.broadcast(Feed::Overlay, &overlay::flag("interactive", on));
        }
    }

    fn broadcast(&mut self, feed: Feed, frame: &str) {
        self.clients.retain(|_, client| {
            client.feed != feed
                || (feed == Feed::Control && !client.subscribed)
                || client.output.try_send(frame.into()).is_ok()
        });
    }

    fn reply(&mut self, id: ClientId, frame: String) {
        if let Some(client) = self.clients.get(&id) {
            if client.output.try_send(frame).is_err() {
                self.clients.remove(&id);
            }
        }
    }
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
