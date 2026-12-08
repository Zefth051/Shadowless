use crate::{backend_io, Adapter, Request};
use contracts::{
    AudioPlan, BackendError, Capabilities, CaptureBackend, CaptureMode, Event, EventSink,
    PermissionKind,
};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::Duration,
};

type CommandFactory = dyn FnMut(CaptureMode, &AudioPlan) -> Result<Command, BackendError> + Send;
type Reply = Sender<Result<(), BackendError>>;

/// What the session worker can be asked to do: save the replay, or forward another request.
enum Job {
    Save(Reply),
    Send(Request, Reply),
}

/// A restartable backend. The factory builds a fresh recorder command for the
/// requested mode and resolved audio plan on every launch.
pub struct GsrBackend {
    command: Box<CommandFactory>,
    capabilities: Capabilities,
    output: PathBuf,
    startup_timeout: Duration,
    command_timeout: Duration,
    sink: Option<EventSink>,
    session: Option<Session>,
    #[cfg(test)]
    pub(crate) test_transport: Option<PathBuf>,
}

impl GsrBackend {
    pub fn new(
        command: impl FnMut(CaptureMode, &AudioPlan) -> Result<Command, BackendError> + Send + 'static,
        capabilities: Capabilities,
        output: PathBuf,
        startup_timeout: Duration,
        command_timeout: Duration,
    ) -> Self {
        Self {
            command: Box::new(command),
            capabilities,
            output,
            startup_timeout,
            command_timeout,
            sink: None,
            session: None,
            #[cfg(test)]
            test_transport: None,
        }
    }

    /// The caller owns the private handoff file and the portal session lease.
    /// For this entry point the factory leaves source and restore flags unset.
    pub fn start_with_portal_token(
        &mut self,
        mode: CaptureMode,
        audio: &AudioPlan,
        token_file: &Path,
    ) -> Result<(), BackendError> {
        self.start_session(mode, audio, Some(token_file))
    }

    fn start_session(
        &mut self,
        mode: CaptureMode,
        audio: &AudioPlan,
        portal: Option<&Path>,
    ) -> Result<(), BackendError> {
        if self.session.is_some() {
            return Err(BackendError::Transient("GSR session already active".into()));
        }
        if mode == CaptureMode::RecordingWithReplay
            && !self.capabilities.simultaneous_record_and_replay
        {
            return Err(BackendError::Unsupported);
        }
        let mut command = (self.command)(mode, audio)?;
        if command
            .get_args()
            .any(|arg| arg == "-restore-portal-session" || arg == "-portal-session-token-filepath")
        {
            return Err(BackendError::Transient(
                "Core supplies GSR portal restore flags".into(),
            ));
        }
        if let Some(path) = portal {
            if command.get_args().any(|arg| arg == "-w") {
                return Err(BackendError::Transient(
                    "Core supplies the GSR portal capture source".into(),
                ));
            }
            command
                .args([
                    "-w",
                    "portal",
                    "-restore-portal-session",
                    "yes",
                    "-portal-session-token-filepath",
                ])
                .arg(path);
        } else if uses_portal_source(&command) {
            return Err(BackendError::PermissionRequired(
                PermissionKind::ScreenCastPortal,
            ));
        }

        let mut adapter = Adapter::spawn(command, mode, self.output.clone(), self.command_timeout)?;
        #[cfg(test)]
        {
            adapter.test_transport = self.test_transport.clone();
        }
        adapter
            .wait_for_ready(self.startup_timeout)
            .map_err(|error| match error {
                BackendError::EngineCrashed { code: 60 } if portal.is_some() => {
                    BackendError::PermissionRequired(PermissionKind::ScreenCastPortal)
                }
                // A failed portal launch can require interaction again. Leave retry to the client.
                BackendError::EngineCrashed { .. } if portal.is_some() => {
                    BackendError::Transient(error.to_string())
                }
                error => error,
            })?;
        let (requests, inbox) = mpsc::channel();
        let sink = self.sink.clone();
        let worker = thread::Builder::new()
            .spawn(move || run_session(adapter, inbox, sink))
            .map_err(backend_io)?;
        self.session = Some(Session { requests, worker });
        Ok(())
    }
}

fn uses_portal_source(command: &Command) -> bool {
    command
        .get_args()
        .zip(command.get_args().skip(1))
        .any(|(flag, value)| {
            flag == "-w"
                && value
                    .as_encoded_bytes()
                    .split(|&b| b == b'|')
                    .any(|source| source.split(|&b| b == b';').next() == Some(b"portal"))
        })
}

impl CaptureBackend for GsrBackend {
    fn capabilities(&self) -> Capabilities {
        self.capabilities.clone()
    }

    fn events(&mut self, sink: EventSink) {
        self.sink = Some(sink);
    }

    fn start(&mut self, mode: CaptureMode, audio: &AudioPlan) -> Result<(), BackendError> {
        self.start_session(mode, audio, None)
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        self.job(|reply| Job::Save(reply))
    }

    fn set_recording(&mut self, on: bool) -> Result<(), BackendError> {
        self.job(|reply| {
            Job::Send(
                if on { Request::StartReplayRecording } else { Request::StopReplayRecording },
                reply,
            )
        })
    }

    fn set_paused(&mut self, paused: bool) -> Result<(), BackendError> {
        self.job(|reply| Job::Send(Request::SetPaused(paused), reply))
    }

    fn stop(&mut self) {
        if let Some(session) = self.session.take() {
            drop(session.requests);
            let _ = session.worker.join();
        }
    }
}

impl GsrBackend {
    fn job(&self, job: impl FnOnce(Reply) -> Job) -> Result<(), BackendError> {
        let session = self.session.as_ref().ok_or(BackendError::NotRunning)?;
        let (reply, result) = mpsc::channel();
        session.requests.send(job(reply)).map_err(|_| BackendError::NotRunning)?;
        result.recv().map_err(|_| BackendError::NotRunning)?
    }
}

impl Drop for GsrBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Session {
    requests: Sender<Job>,
    worker: JoinHandle<()>,
}

fn run_session(mut adapter: Adapter, inbox: Receiver<Job>, sink: Option<EventSink>) {
    loop {
        match inbox.recv_timeout(Duration::from_millis(25)) {
            Ok(job) => {
                let (request, reply) = match job {
                    Job::Save(reply) => (
                        Request::SaveReplay { seconds: None, restart_replay: None },
                        reply,
                    ),
                    Job::Send(request, reply) => (request, reply),
                };
                let _ = reply.send(adapter.send(request));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                if let Err(error) = adapter.send(Request::Stop) {
                    if let Some(sink) = &sink {
                        sink(Event::Diagnostic(error.to_string()));
                    }
                }
                let _ = forward_events(&mut adapter, sink.as_ref());
                break;
            }
        }
        if forward_events(&mut adapter, sink.as_ref()) {
            break;
        }
    }
}

fn forward_events(adapter: &mut Adapter, sink: Option<&EventSink>) -> bool {
    match adapter.poll_events() {
        Ok(events) => {
            if let Some(sink) = sink {
                for event in events {
                    sink(event);
                }
            }
            adapter.exit.is_some()
        }
        Err(error) => {
            if let Some(sink) = sink {
                sink(Event::Failed(error));
            }
            true
        }
    }
}
