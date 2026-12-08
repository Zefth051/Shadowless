//! Linux control and supervision for GPU Screen Recorder sessions.

#[cfg(unix)]
mod audio;
#[cfg(unix)]
mod backend;
#[cfg(unix)]
mod capture;
#[cfg(unix)]
mod process;
#[cfg(all(unix, test))]
mod tests;
#[cfg(any(unix, test))]
mod wire;

#[cfg(unix)]
pub use backend::GsrBackend;
#[cfg(unix)]
pub use capture::capture_capabilities;
pub use contracts::{BackendError, Capabilities, CaptureMode, Event, PermissionKind, State};

#[cfg(unix)]
use process::Recorder;
#[cfg(unix)]
use std::{
    fs,
    io::{self, ErrorKind},
    os::unix::{net::UnixStream, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    sync::mpsc::TryRecvError,
    thread,
    time::{Duration, Instant, SystemTime},
};

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    SaveReplay {
        seconds: Option<u32>,
        restart_replay: Option<bool>,
    },
    StartReplayRecording,
    ToggleReplayRecording,
    StopReplayRecording,
    SetPaused(bool),
    TogglePause,
    RecordingPosition,
    Stop,
}

#[cfg(unix)]
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Owns the child and serializes mutations through exclusive access to `send`.
#[cfg(unix)]
pub struct Adapter {
    recorder: Recorder,
    mode: CaptureMode,
    output: PathBuf,
    timeout: Duration,
    next_id: i64,
    uncertainty: Option<BackendError>,
    exit: Option<ExitStatus>,
    events: Vec<Event>,
    recording_save_failed: bool,
    authenticating: bool,
    #[cfg(test)]
    test_transport: Option<PathBuf>,
}

#[cfg(unix)]
impl Adapter {
    /// Launch a caller-configured recorder, appending an adapter-owned `-ipc` path.
    /// The caller supplies capture arguments and an existing clip output directory.
    pub fn spawn(
        command: Command,
        mode: CaptureMode,
        output: PathBuf,
        timeout: Duration,
    ) -> Result<Self, BackendError> {
        Self::spawn_configured(command, mode, output, timeout, None)
    }

    fn spawn_configured(
        command: Command,
        mode: CaptureMode,
        output: PathBuf,
        timeout: Duration,
        levels: Option<&contracts::AudioLevels>,
    ) -> Result<Self, BackendError> {
        if command.get_args().any(|arg| arg == "-ipc") {
            return Err(BackendError::Transient(
                "The adapter supplies the GSR IPC path".into(),
            ));
        }
        let output = fs::canonicalize(output).map_err(backend_io)?;
        if !output.is_dir() || timeout.is_zero() {
            return Err(BackendError::Transient(
                "GSR requires an output directory and a positive command timeout".into(),
            ));
        }

        Ok(Self {
            recorder: Recorder::spawn(command, levels).map_err(backend_io)?,
            mode,
            output,
            timeout,
            next_id: 1,
            uncertainty: None,
            exit: None,
            events: Vec::new(),
            recording_save_failed: false,
            authenticating: false,
            #[cfg(test)]
            test_transport: None,
        })
    }

    /// Wait for a connectable socket. This only establishes listener availability.
    pub fn wait_for_listener(&mut self, timeout: Duration) -> Result<(), BackendError> {
        let started = Instant::now();
        let socket = self.recorder.socket();
        loop {
            self.ensure_running()?;
            if self.listener_available(&socket)? {
                return Ok(());
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(BackendError::Transient(
                    "GSR listener did not appear before the deadline".into(),
                ));
            }
            thread::sleep(POLL_INTERVAL.min(remaining));
        }
    }

    fn listener_available(&self, socket: &Path) -> Result<bool, BackendError> {
        #[cfg(test)]
        if let Some(path) = &self.test_transport {
            return Ok(path.is_dir());
        }
        match UnixStream::connect(socket) {
            Ok(_) => Ok(true),
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(false)
            }
            Err(err) => Err(backend_io(err)),
        }
    }

    fn wait_for_ready(&mut self, timeout: Duration) -> Result<(), BackendError> {
        let started = Instant::now();
        self.wait_for_listener(timeout)?;
        let probe = self.probe(timeout.saturating_sub(started.elapsed()));
        self.ensure_running()?;
        probe
    }

    fn probe(&self, timeout: Duration) -> Result<(), BackendError> {
        #[cfg(test)]
        if let Some(path) = &self.test_transport {
            return tests::probe(path, timeout);
        }
        wire::probe(&self.recorder.socket(), timeout)
    }

    /// Send exactly one mutation, waiting for its complete, correlated reply.
    /// Queued acknowledgements are distinct from the corresponding log events.
    pub fn send(&mut self, request: Request) -> Result<(), BackendError> {
        self.ensure_running()?;
        if let Some(error) = &self.uncertainty {
            return Err(error.clone());
        }
        self.validate_request(request)?;
        let id = self.next_id;
        self.next_id = id.checked_add(1).unwrap_or(1);
        let result = self.send_request(id, request);
        if let Err(error @ BackendError::UnknownResult { .. }) = &result {
            self.uncertainty = Some(error.clone());
        }
        result
    }

    /// Drain published clips and parsed markers, and check for an unexpected child exit.
    pub fn poll_events(&mut self) -> Result<Vec<Event>, BackendError> {
        self.drain_markers();
        if self.exit.is_none() {
            if let Some(status) = self.recorder.try_wait().map_err(backend_io)? {
                let _ = self.report_exit(status, false);
            }
        }
        Ok(std::mem::take(&mut self.events))
    }

    fn ensure_running(&mut self) -> Result<(), BackendError> {
        if self.exit.is_some() {
            return Err(BackendError::NotRunning);
        }
        if let Some(status) = self.recorder.try_wait().map_err(backend_io)? {
            return Err(self
                .report_exit(status, false)
                .expect_err("unexpected exit"));
        }
        Ok(())
    }

    fn validate_request(&self, request: Request) -> Result<(), BackendError> {
        let supported = match request {
            Request::SaveReplay { .. } => self.mode != CaptureMode::Recording,
            Request::StartReplayRecording
            | Request::ToggleReplayRecording
            | Request::StopReplayRecording => self.mode == CaptureMode::RecordingWithReplay,
            Request::SetPaused(_) | Request::TogglePause => self.mode == CaptureMode::Recording,
            Request::RecordingPosition | Request::Stop => true,
        };
        if !supported {
            return Err(BackendError::Unsupported);
        }
        if let Request::SaveReplay {
            seconds: Some(seconds),
            ..
        } = request
        {
            if seconds == 0 || seconds > i32::MAX as u32 {
                return Err(BackendError::Transient(
                    "Invalid GSR replay duration".into(),
                ));
            }
        }
        Ok(())
    }

    fn recording_position(&mut self) -> Result<Option<contracts::RecordingPosition>, BackendError> {
        if self.mode == CaptureMode::Replay {
            return Ok(None);
        }
        self.ensure_running()?;
        let id = self.next_id;
        self.next_id = id.checked_add(1).unwrap_or(1);
        // A failed read cannot leave a mutation pending or fence subsequent recording commands.
        let reply = self.reply(id, Request::RecordingPosition)?;
        if reply.as_deref() == Some("idle") {
            return Ok(None);
        }
        let invalid = || BackendError::Transient("GSR did not report a valid recording position".into());
        let (micros, path) = reply.as_deref().and_then(|line| line.split_once(' ')).ok_or_else(invalid)?;
        let elapsed = Duration::from_micros(micros.parse().map_err(|_| invalid())?);
        let path = fs::canonicalize(path).map_err(backend_io)?;
        if !path.starts_with(&self.output) || !path.is_file() {
            return Err(invalid());
        }
        Ok(Some(contracts::RecordingPosition { path, elapsed }))
    }

    fn send_request(&mut self, id: i64, request: Request) -> Result<(), BackendError> {
        let data = self.reply(id, request)?;
        if request == Request::Stop {
            self.finish_stop(id)?;
            if self.mode == CaptureMode::Recording && self.recording_save_failed {
                return Err(BackendError::Transient(
                    "GSR failed to finalize the recording".into(),
                ));
            }
        }

        if matches!(
            request,
            Request::SaveReplay { .. } | Request::StopReplayRecording
        ) || (request == Request::Stop && self.mode == CaptureMode::Recording)
        {
            self.publish_clip(data)?;
        }
        Ok(())
    }

    fn reply(&self, id: i64, request: Request) -> Result<Option<String>, BackendError> {
        #[cfg(test)]
        if let Some(path) = &self.test_transport {
            return tests::exchange(path, id, request, self.timeout);
        }
        wire::exchange(&self.recorder.socket(), id, request, self.timeout)
    }

    fn publish_clip(&mut self, data: Option<String>) -> Result<(), BackendError> {
        let path = data
            .as_deref()
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .and_then(|path| fs::canonicalize(path).ok())
            .filter(|path| path.starts_with(&self.output))
            .filter(|path| fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0))
            .ok_or_else(|| {
                BackendError::Transient(
                    "GSR did not confirm a nonempty clip in the output directory".into(),
                )
            })?;
        self.events.push(Event::ClipSaved {
            path,
            ts: SystemTime::now(),
        });
        Ok(())
    }

    fn finish_stop(&mut self, id: i64) -> Result<(), BackendError> {
        let started = Instant::now();
        loop {
            let logs_closed = self.drain_markers();
            if let Some(status) =
                self.recorder
                    .try_wait()
                    .map_err(|err| BackendError::UnknownResult {
                        id,
                        reason: format!("Cannot determine GSR exit status: {err}"),
                    })?
            {
                // The exit status is conclusive on failure. On success, let both
                // pipes finish so a finalization failure cannot race publication.
                if !status.success() || logs_closed {
                    return self.report_exit(status, true);
                }
            }
            let remaining = self.timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(BackendError::UnknownResult {
                    id,
                    reason: "GSR did not finish shutdown before the deadline".into(),
                });
            }
            thread::sleep(POLL_INTERVAL.min(remaining));
        }
    }

    fn drain_markers(&mut self) -> bool {
        loop {
            let event = match self.recorder.logs.try_recv() {
                Ok(event) => event,
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => return true,
            };
            if self.exit.is_some() && !matches!(event, Event::Diagnostic(_)) {
                continue;
            }
            match &event {
                Event::Diagnostic(line) if line == "gsr error: Failed to save recording" => {
                    self.recording_save_failed = true;
                }
                Event::AuthenticationChanged(pending) => self.authenticating = *pending,
                _ => {}
            }
            self.events.push(event);
        }
    }

    fn report_exit(&mut self, status: ExitStatus, expected: bool) -> Result<(), BackendError> {
        self.exit = Some(status);
        if self.authenticating {
            self.authenticating = false;
            self.events.push(Event::AuthenticationChanged(false));
        }
        if expected && status.success() {
            self.events.push(Event::StateChanged(State::Stopped));
            return Ok(());
        }
        let error = BackendError::EngineCrashed {
            code: status
                .code()
                .unwrap_or_else(|| -status.signal().unwrap_or(1)),
        };
        self.events.push(Event::Failed(error.clone()));
        Err(error)
    }
}

#[cfg(unix)]
fn backend_io(err: io::Error) -> BackendError {
    BackendError::Transient(err.to_string())
}
