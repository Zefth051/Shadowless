use crate::model::{scan_clips, ClipFile, Connection, Dashboard};
use crate::Action;
use shadowless_client::{AudioDevices, Capabilities, Client, CoreEvent, Receiver, StreamKind};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread::{self, Thread};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(30);
const RETRY_DELAY: Duration = Duration::from_secs(1);
const EVENT_BATCH: usize = 32;

pub enum Update {
    Dashboard(Dashboard),
    Connected(Dashboard, SyncSender<Command>),
    ActionFinished(Dashboard),
    Toast(String),
    Clips(Vec<ClipFile>, String),
    Settings(Vec<(String, String)>),
    Audio(AudioDevices),
    Editor(EditorUpdate),
}

pub enum EditorUpdate {
    Probed { duration_ms: u64, audio_tracks: usize },
    Progress(u8),
    Done(String),
    Failed(String),
}

/// What the UI can ask Core to do.
pub enum Command {
    Action(Action),
    Setting(String, String),
    Delete(String),
    Probe(String),
    Trim { name: String, start_ms: u64, end_ms: u64, audio: bool, precise: bool },
    Merge(Vec<String>),
    CancelTrim,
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
        publish: impl Fn(Update) -> bool + Send + 'static,
    ) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let handle = thread::Builder::new()
            .name("shadowless-app-io".into())
            .spawn(move || {
                run(endpoint, clips_dir.as_deref(), &worker_stop, &publish);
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
                dashboard.connected(session.caps, session.replay, session.recording);
                match session.run(&mut dashboard, clips_dir, stop, publish) {
                    Ok(()) => return,
                    Err(err) => dashboard.disconnected(
                        Connection::Reconnecting,
                        format!("Connection to Core lost. Retrying. ({err})"),
                    ),
                }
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
    replay: bool,
    recording: bool,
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
        Ok(Self {
            endpoint: endpoint.to_path_buf(),
            commands,
            control,
            overlay,
            caps,
            replay,
            recording,
        })
    }

    /// Ask Core for its clip library; fall back to scanning the local folder when Core
    /// does not serve one (older Core, or a backend without a clips folder).
    fn publish_library(&mut self, clips_dir: Option<&Path>, publish: &Publish) -> io::Result<bool> {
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
    fn publish_audio(&mut self, publish: &Publish) -> bool {
        publish(Update::Audio(self.commands.audio_devices().unwrap_or_default()))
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
        {
            return Ok(());
        }

        while !stop.load(Ordering::Relaxed) {
            for _ in 0..EVENT_BATCH {
                let Some(event) = next_event(&self.overlay, "capture state")? else {
                    break;
                };
                if dashboard.capture_event(event) && !publish(Update::Dashboard(dashboard.clone()))
                {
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
                    CoreEvent::TrimDone(name) => {
                        if !publish(Update::Editor(EditorUpdate::Done(name))) {
                            return Ok(());
                        }
                        continue;
                    }
                    CoreEvent::TrimFailed(reason) => {
                        if !publish(Update::Editor(EditorUpdate::Failed(reason))) {
                            return Ok(());
                        }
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

            match actions.recv_timeout(POLL_INTERVAL) {
                Ok(command) => {
                    let (label, result) = match command {
                        Command::Action(Action::StartReplay) => {
                            ("start replay", self.commands.start())
                        }
                        Command::Action(Action::StartRecording) => {
                            ("start recording", self.commands.start_recording())
                        }
                        Command::Action(Action::Pause) => {
                            ("pause the recording", self.commands.set_paused(true))
                        }
                        Command::Action(Action::Resume) => {
                            ("resume the recording", self.commands.set_paused(false))
                        }
                        Command::Action(Action::Stop) => ("stop capture", self.commands.stop()),
                        Command::Action(Action::SaveClip) => ("save clip", self.commands.save()),
                        Command::Delete(name) => {
                            let result = self.commands.delete_clip(&name);
                            if result.is_ok() && !self.publish_library(clips_dir, publish)? {
                                return Ok(());
                            }
                            ("move the clip to the Trash", result)
                        }
                        Command::Probe(name) => {
                            let result = self.commands.probe(&name).map(|info| {
                                let audio_tracks = info
                                    .streams
                                    .iter()
                                    .filter(|s| s.kind == StreamKind::Audio)
                                    .count();
                                let duration_ms = u64::try_from(info.duration.as_millis()).unwrap_or(0);
                                publish(Update::Editor(EditorUpdate::Probed { duration_ms, audio_tracks }));
                            });
                            ("read the clip", result)
                        }
                        Command::Trim { name, start_ms, end_ms, audio, precise } => {
                            // Own connections: the trim reply arrives when it finishes and must not
                            // block this loop; progress and the outcome come from the control feed.
                            let endpoint = self.endpoint.clone();
                            thread::spawn(move || {
                                let tracks: Option<&[u32]> = if audio { None } else { Some(&[]) };
                                if let Err(err) = Client::connect(&endpoint)
                                    .and_then(|mut c| c.trim_mode(&name, start_ms, end_ms, tracks, precise))
                                {
                                    eprintln!("Shadowless: trim request failed: {err}");
                                }
                            });
                            ("trim the clip", Ok(()))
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
                        Command::Setting(key, value) => {
                            let result = self.commands.set_setting(&key, &value);
                            if result.is_ok() {
                                self.publish_settings(publish)?;
                            }
                            ("change setting", result)
                        }
                    };
                    match result {
                        Ok(()) => dashboard.error.clear(),
                        // The client maps a rejected Core command to an Other error.
                        Err(err)
                            if err.kind() == io::ErrorKind::Other
                                && err.raw_os_error().is_none() =>
                        {
                            dashboard.error = format!("Could not {label}: {err}");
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
