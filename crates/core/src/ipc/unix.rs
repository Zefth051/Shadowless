use super::{overlay, overlay_socket_path, socket};
use crate::rss_kb;
use contracts::{AudioPlan, CaptureBackend, CaptureMode, Event, RecoveryPolicy, State, Supervisor};
use overlay::{Input, Overlay, CLIP_SAVED, TOAST_OFF};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

const LINE_LIMIT: usize = 4096;
const TOAST_DURATION: Duration = Duration::from_millis(2500);

/// Serve control commands at `socket` and overlay JSON lines at `overlay_socket_path(socket)`.
/// Both sockets require a private parent directory, created if absent. An explicit control
/// `quit` ends the server and returns its count of published backend events.
pub fn serve_with_audio(
    socket: &Path,
    backend: Box<dyn CaptureBackend>,
    audio: AudioPlan,
) -> io::Result<u64> {
    let _directory = socket::lock_directory(socket)?;
    let control = socket::Socket::bind(socket)?;
    let overlay = socket::Socket::bind(&overlay_socket_path(socket))?;
    let (core, inbox) = Core::new(backend, audio)?;

    for (socket, feed) in [(&control, Feed::Control), (&overlay, Feed::Overlay)] {
        let listener = socket.listener.try_clone()?;
        let inbox = inbox.clone();
        thread::Builder::new().spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let _ = attach(stream, feed, inbox.clone());
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) => {
                        let _ = inbox.send(Message::ListenerFailed(err));
                        break;
                    }
                }
            }
        })?;
    }
    core.run()
}

/// Send a single control command.
pub fn request(socket: &Path, line: &str) -> io::Result<String> {
    let mut stream = UnixStream::connect(socket)?;
    writeln!(stream, "{line}")?;
    let mut reply = String::new();
    if BufReader::new(stream).read_line(&mut reply)? == 0 {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "Core closed the connection",
        ));
    }
    Ok(reply.trim().into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Feed {
    Control,
    Overlay,
}

struct Client {
    feed: Feed,
    subscribed: bool,
    output: SyncSender<String>,
}

type ClientId = u64;

enum Message {
    Connected(ClientId, Client),
    Disconnected(ClientId),
    Line(ClientId, String),
    Backend(Event),
    ListenerFailed(io::Error),
}

type Inbox = SyncSender<Message>;

fn attach(stream: UnixStream, feed: Feed, inbox: Inbox) -> io::Result<()> {
    let writer = stream.try_clone()?;
    writer.set_write_timeout(Some(Duration::from_secs(1)))?;
    attach_io(stream, writer, feed, inbox, |writer| {
        // Wake the reader after a write error, slow client eviction, or server shutdown.
        let _ = writer.shutdown(Shutdown::Both);
    })
}

fn attach_io<W: Write + Send + 'static>(
    reader: impl Read + Send + 'static,
    mut writer: W,
    feed: Feed,
    inbox: Inbox,
    shutdown: impl FnOnce(W) + Send + 'static,
) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let (output, frames) = mpsc::sync_channel::<String>(32);
    thread::Builder::new().spawn(move || {
        for mut frame in frames {
            frame.push('\n');
            if writer.write_all(frame.as_bytes()).is_err() {
                break;
            }
        }
        shutdown(writer);
    })?;
    thread::Builder::new().spawn(move || {
        let client = Client {
            feed,
            subscribed: false,
            output,
        };
        if inbox.send(Message::Connected(id, client)).is_ok() {
            let _ = read_client(reader, id, &inbox);
            let _ = inbox.send(Message::Disconnected(id));
        }
    })?;
    Ok(())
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

/// One owner orders snapshots, backend updates, and client input. Socket writes never block it.
struct Core {
    supervisor: Supervisor,
    audio: AudioPlan,
    inbox: Receiver<Message>,
    clients: HashMap<ClientId, Client>,
    overlay: Overlay,
    published: u64,
}

impl Core {
    fn new(backend: Box<dyn CaptureBackend>, audio: AudioPlan) -> io::Result<(Self, Inbox)> {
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
                inbox: messages,
                clients: HashMap::new(),
                overlay: Overlay::default(),
                published: 0,
            },
            inbox,
        ))
    }

    fn run(mut self) -> io::Result<u64> {
        let result = self.receive();
        let _ = self.supervisor.stop();
        if let Some(id) = result? {
            self.reply(id, "bye".into());
        }
        Ok(self.published)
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
                }
                Message::Line(id, line) => match self.clients.get(&id).map(|client| client.feed) {
                    Some(Feed::Overlay) => self.overlay_input(&line),
                    Some(Feed::Control) if line == "quit" => return Ok(Some(id)),
                    Some(Feed::Control) => self.control_input(id, &line),
                    None => {}
                },
                Message::Backend(event) => self.publish_backend(event),
                Message::ListenerFailed(err) => return Err(err),
            }
        }
        Ok(None)
    }

    fn control_input(&mut self, id: ClientId, line: &str) {
        let reply = match line {
            "subscribe" => {
                self.clients.get_mut(&id).unwrap().subscribed = true;
                Ok("ok".into())
            }
            "start" => self
                .supervisor
                .start(CaptureMode::Replay, self.audio.clone())
                .map(|()| "ok".into()),
            "stop" => self.supervisor.stop().map(|()| "ok".into()),
            "save" => self.supervisor.save_clip().map(|()| "ok".into()),
            "caps" => self.supervisor.capabilities().map(|c| {
                format!(
                    "caps per_app_audio={} tracks={:?} game={}",
                    c.per_app_audio, c.dynamic_audio_tracks, c.game_capture
                )
            }),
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
            Event::PauseChanged(on) => format!("event paused {on}"),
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

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
