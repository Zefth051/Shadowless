use crate::{backend_io, Adapter, Request};
use contracts::{
    AudioPlan, BackendError, Capabilities, CaptureBackend, CaptureMode, Event, EventSink,
    CaptureCapabilities, CaptureConfig, EffectiveCapture, PermissionKind,
};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::Duration,
};

type CommandFactory = dyn FnMut(CaptureMode, &AudioPlan, &CaptureConfig) -> Result<Command, BackendError> + Send;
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
    capture_probe: Option<Box<dyn Fn() -> CaptureCapabilities + Send>>,
    replay_override: Option<u32>,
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
        mut command: impl FnMut(CaptureMode, &AudioPlan) -> Result<Command, BackendError> + Send + 'static,
        capabilities: Capabilities,
        output: PathBuf,
        startup_timeout: Duration,
        command_timeout: Duration,
    ) -> Self {
        Self::new_inner(
            Box::new(move |mode, audio, _| command(mode, audio)),
            capabilities, output, startup_timeout, command_timeout,
        )
    }

    /// Construct a recorder with capture catalog discovery and a factory for
    /// resolved configurations.
    pub fn configured(
        command: impl FnMut(CaptureMode, &AudioPlan, &CaptureConfig) -> Result<Command, BackendError> + Send + 'static,
        capabilities: Capabilities,
        output: PathBuf,
        startup_timeout: Duration,
        command_timeout: Duration,
        probe: impl Fn() -> CaptureCapabilities + Send + 'static,
        replay_override: Option<u32>,
    ) -> Self {
        let mut backend = Self::new_inner(
            Box::new(command), capabilities, output, startup_timeout, command_timeout,
        );
        backend.capture_probe = Some(Box::new(probe));
        backend.replay_override = replay_override;
        backend
    }

    fn new_inner(
        command: Box<CommandFactory>,
        capabilities: Capabilities,
        output: PathBuf,
        startup_timeout: Duration,
        command_timeout: Duration,
    ) -> Self {
        Self {
            command,
            capabilities,
            capture_probe: None,
            replay_override: None,
            output,
            startup_timeout,
            command_timeout,
            sink: None,
            session: None,
            #[cfg(test)]
            test_transport: None,
        }
    }

    pub fn resolve_capture(&self, config: &CaptureConfig) -> Option<EffectiveCapture> {
        self.capture_probe.as_ref().map(|probe| {
            crate::capture::resolve(&probe(), config, &self.output, self.replay_override)
        })
    }

    /// Use the resolved configuration and, for portal capture, Core's token handoff.
    pub fn start_resolved(
        &mut self,
        mode: CaptureMode,
        audio: &AudioPlan,
        mut effective: EffectiveCapture,
        token: Option<&Path>,
    ) -> Result<EffectiveCapture, BackendError> {
        let config = effective.config.clone();
        self.start_session(mode, audio, &config, token, Some(&mut effective))?;
        Ok(effective)
    }

    /// The caller owns the private handoff file and the portal session lease.
    /// For this entry point the factory leaves source and restore flags unset.
    pub fn start_with_portal_token(
        &mut self,
        mode: CaptureMode,
        audio: &AudioPlan,
        token_file: &Path,
    ) -> Result<(), BackendError> {
        self.start_session(mode, audio, &CaptureConfig::default(), Some(token_file), None)
    }

    fn start_session(
        &mut self,
        mode: CaptureMode,
        audio: &AudioPlan,
        config: &CaptureConfig,
        portal: Option<&Path>,
        effective: Option<&mut EffectiveCapture>,
    ) -> Result<(), BackendError> {
        if self.session.is_some() {
            return Err(BackendError::Transient("GSR session already active".into()));
        }
        if mode == CaptureMode::RecordingWithReplay
            && !self.capabilities.simultaneous_record_and_replay
        {
            return Err(BackendError::Unsupported);
        }
        let mut command = (self.command)(mode, audio, config)?;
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
        } else if config.source.as_deref() == Some("portal") || uses_portal_source(&command) {
            return Err(BackendError::PermissionRequired(
                PermissionKind::ScreenCastPortal,
            ));
        }

        let mut adapter = Adapter::spawn(command, mode, config.output_root.as_ref().unwrap_or(&self.output).clone(), self.command_timeout)?;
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
        let effective = effective.map(|effective| {
            adapter.drain_markers();
            for event in &adapter.events {
                crate::capture::observe_fallback(event, effective);
            }
            effective.clone()
        });
        let (requests, inbox) = mpsc::channel();
        let sink = self.sink.clone();
        let worker = thread::Builder::new()
            .spawn(move || run_session(adapter, inbox, sink, effective))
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

    fn capture_capabilities(&self) -> CaptureCapabilities {
        self.capture_probe.as_ref().map(|probe| probe()).unwrap_or_default()
    }

    fn start_configured(
        &mut self,
        mode: CaptureMode,
        audio: &AudioPlan,
        config: &CaptureConfig,
    ) -> Result<Option<EffectiveCapture>, BackendError> {
        if let Some(effective) = self.resolve_capture(config) {
            self.start_resolved(mode, audio, effective, None).map(Some)
        } else {
            self.start(mode, audio)?;
            Ok(None)
        }
    }

    fn events(&mut self, sink: EventSink) {
        self.sink = Some(sink);
    }

    fn start(&mut self, mode: CaptureMode, audio: &AudioPlan) -> Result<(), BackendError> {
        let config = CaptureConfig::default();
        if let Some(effective) = self.resolve_capture(&config) {
            return self.start_resolved(mode, audio, effective, None).map(drop);
        }
        self.start_session(mode, audio, &config, None, None)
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

fn run_session(
    mut adapter: Adapter, inbox: Receiver<Job>, sink: Option<EventSink>,
    mut effective: Option<EffectiveCapture>,
) {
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
                let _ = forward_events(&mut adapter, sink.as_ref(), effective.as_mut());
                break;
            }
        }
        if forward_events(&mut adapter, sink.as_ref(), effective.as_mut()) {
            break;
        }
    }
}

fn forward_events(
    adapter: &mut Adapter, sink: Option<&EventSink>, mut effective: Option<&mut EffectiveCapture>,
) -> bool {
    match adapter.poll_events() {
        Ok(events) => {
            if let Some(sink) = sink {
                for event in events {
                    if let Some(config) = effective.as_deref_mut() {
                        if crate::capture::observe_fallback(&event, config) {
                            sink(Event::CaptureEffective(Some(Box::new(config.clone()))));
                        }
                    }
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
