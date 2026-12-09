mod protocol;
#[cfg(any(windows, test))]
mod replay;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use windows::EngineHostConfig;

#[cfg(windows)]
pub(crate) fn replay_backend(
    config: EngineHostConfig,
    outcomes: contracts::EventSink,
) -> io::Result<Box<dyn contracts::CaptureBackend>> {
    let mut settings = config.replay_settings.clone();
    let object = settings.as_object_mut().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected EngineHost replay settings object",
        )
    })?;
    if !object.contains_key("outputDirectory") {
        let profile = std::env::var_os("USERPROFILE").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Windows user profile is unavailable",
            )
        })?;
        let directory = std::path::PathBuf::from(profile)
            .join("Videos")
            .join("Shadowless");
        let path = directory.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Replay output path must be Unicode",
            )
        })?;
        object.insert("outputDirectory".into(), path.into());
    }
    let organize = config.organize_replays_by_game;
    let spawner = windows::WindowsSpawner::for_replay(config)?;
    let backend = replay::ReplayBackend::new(spawner, settings, organize, outcomes)?;
    Ok(Box::new(backend))
}

use contracts::{EngineHostState, RecoveryPolicy};
use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const DEFAULT_STABLE_PERIOD: Duration = Duration::from_secs(60);

trait ProcessSpawner: Send + 'static {
    type Process: HostProcess;

    /// Returns a ready process after connecting and validating the handshake.
    fn spawn(&mut self) -> io::Result<Self::Process>;
}

trait HostProcess {
    fn identity(&self) -> (u32, &str);
    fn check(&mut self) -> io::Result<()>;
    fn shutdown(&mut self);

    #[cfg(any(windows, test))]
    fn exchange(&mut self, _request: &serde_json::Value) -> io::Result<serde_json::Value> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(any(windows, test))]
    fn failure(&self) -> contracts::BackendError {
        contracts::BackendError::EngineCrashed { code: -1 }
    }

    #[cfg(windows)]
    fn capabilities(&mut self) -> io::Result<serde_json::Value> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

enum Command {
    Stop,
    #[cfg(windows)]
    Capabilities(Sender<io::Result<serde_json::Value>>),
}

/// Owns a host session and its restart budget. Dropping it stops supervision and the host.
pub struct EngineHostSupervisor {
    state: Arc<Mutex<EngineHostState>>,
    commands: Sender<Command>,
    worker: Option<JoinHandle<()>>,
}

impl EngineHostSupervisor {
    #[cfg(windows)]
    /// Starts supervision in the background. Launch and handshake failures appear in `state()`.
    pub fn start(config: EngineHostConfig) -> io::Result<Self> {
        let recovery = config.recovery;
        let stable_period = config.stable_period;
        Self::start_with(
            windows::WindowsSpawner::new(config)?,
            recovery,
            stable_period,
            Instant::now,
        )
    }

    fn start_with(
        spawner: impl ProcessSpawner,
        recovery: RecoveryPolicy,
        stable_period: Duration,
        now: impl Fn() -> Instant + Send + 'static,
    ) -> io::Result<Self> {
        let (commands, inbox) = mpsc::channel();
        let state = Arc::new(Mutex::new(EngineHostState::Starting));
        let worker = thread::Builder::new().name("engine-host".into()).spawn({
            let state = state.clone();
            move || supervise(spawner, recovery, stable_period, now, inbox, &state)
        })?;
        Ok(Self {
            state,
            commands,
            worker: Some(worker),
        })
    }

    pub fn state(&self) -> EngineHostState {
        self.state.lock().unwrap().clone()
    }

    #[cfg(windows)]
    /// Queries the connected host over its existing pipe session.
    pub fn capabilities(&self) -> io::Result<serde_json::Value> {
        if !matches!(self.state(), EngineHostState::Ready { .. }) {
            return Err(host_unavailable());
        }
        let (reply, result) = mpsc::channel();
        self.commands
            .send(Command::Capabilities(reply))
            .map_err(|_| host_unavailable())?;
        result.recv().map_err(|_| host_unavailable())?
    }

    /// Waits for any in-progress startup and gives an active host a bounded graceful shutdown.
    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for EngineHostSupervisor {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn supervise(
    mut spawner: impl ProcessSpawner,
    recovery: RecoveryPolicy,
    stable_period: Duration,
    now: impl Fn() -> Instant,
    inbox: Receiver<Command>,
    state: &Mutex<EngineHostState>,
) {
    let initial_delay = recovery.initial_delay.min(recovery.max_delay);
    let mut delay = initial_delay;
    let mut attempts = 0;
    let mut wait = Duration::ZERO;
    while wait_to_launch(&inbox, wait) {
        let reason = match spawner.spawn() {
            Err(err) => err.to_string(),
            Ok(mut child) => {
                let (pid, engine) = child.identity();
                let ready_since = now();
                *state.lock().unwrap() = EngineHostState::Ready {
                    pid,
                    engine: engine.into(),
                };
                let reason = loop {
                    match inbox.recv_timeout(POLL_INTERVAL) {
                        Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => {
                            child.shutdown();
                            return;
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        #[cfg(windows)]
                        Ok(Command::Capabilities(reply)) => {
                            let result = child.capabilities();
                            let failure = result.as_ref().err().map(ToString::to_string);
                            let _ = reply.send(result);
                            if let Some(reason) = failure {
                                break reason;
                            }
                        }
                    }
                    if let Err(err) = child.check() {
                        break err.to_string();
                    }
                };
                if now().duration_since(ready_since) >= stable_period {
                    attempts = 0;
                    delay = initial_delay;
                }
                reason
            }
        };

        if attempts == recovery.max_attempts {
            *state.lock().unwrap() = EngineHostState::Failed { reason };
            return;
        }
        attempts += 1;
        *state.lock().unwrap() = EngineHostState::Restarting {
            attempt: attempts,
            reason,
        };
        wait = delay;
        delay = delay.saturating_mul(2).min(recovery.max_delay);
    }
}

// The Windows-only `Capabilities` arm continues the loop; without it (Linux) Clippy sees a single pass.
#[cfg_attr(not(windows), allow(clippy::never_loop))]
fn wait_to_launch(inbox: &Receiver<Command>, delay: Duration) -> bool {
    let since = Instant::now();
    loop {
        match inbox.recv_timeout(delay.saturating_sub(since.elapsed())) {
            Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => return true,
            #[cfg(windows)]
            Ok(Command::Capabilities(reply)) => {
                let _ = reply.send(Err(host_unavailable()));
            }
        }
    }
}

#[cfg(windows)]
fn host_unavailable() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "EngineHost is not ready")
}

#[cfg(test)]
mod tests;
