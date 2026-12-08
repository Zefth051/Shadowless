mod protocol;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use windows::EngineHostConfig;

use contracts::{EngineHostState, RecoveryPolicy};
use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

trait ProcessSpawner: Send + 'static {
    type Process: HostProcess;

    /// Returns a ready process after connecting and validating the handshake.
    fn spawn(&mut self) -> io::Result<Self::Process>;
}

trait HostProcess {
    fn identity(&self) -> (u32, &str);
    fn check(&mut self) -> io::Result<()>;
    fn shutdown(&mut self);
}

/// Owns a host session and its restart budget. Dropping it stops supervision and the host.
pub struct EngineHostSupervisor {
    state: Arc<Mutex<EngineHostState>>,
    stop: Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl EngineHostSupervisor {
    #[cfg(windows)]
    /// Starts supervision in the background. Launch and handshake failures appear in `state()`.
    pub fn start(config: EngineHostConfig) -> io::Result<Self> {
        let recovery = config.recovery;
        Self::start_with(windows::WindowsSpawner::new(config)?, recovery)
    }

    fn start_with(spawner: impl ProcessSpawner, recovery: RecoveryPolicy) -> io::Result<Self> {
        let (stop, stopped) = mpsc::channel();
        let state = Arc::new(Mutex::new(EngineHostState::Starting));
        let worker = thread::Builder::new().name("engine-host".into()).spawn({
            let state = state.clone();
            move || supervise(spawner, recovery, stopped, &state)
        })?;
        Ok(Self {
            state,
            stop,
            worker: Some(worker),
        })
    }

    pub fn state(&self) -> EngineHostState {
        self.state.lock().unwrap().clone()
    }

    /// Waits for any in-progress startup and gives an active host a bounded graceful shutdown.
    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for EngineHostSupervisor {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn supervise(
    mut spawner: impl ProcessSpawner,
    recovery: RecoveryPolicy,
    stopped: Receiver<()>,
    state: &Mutex<EngineHostState>,
) {
    let mut delay = recovery.initial_delay.min(recovery.max_delay);
    for launch in 0..=recovery.max_attempts {
        if stopped.try_recv() != Err(TryRecvError::Empty) {
            return;
        }
        let failure = match spawner.spawn() {
            Err(err) => err,
            Ok(mut child) => {
                let (pid, engine) = child.identity();
                *state.lock().unwrap() = EngineHostState::Ready {
                    pid,
                    engine: engine.into(),
                };
                loop {
                    if stopped.recv_timeout(POLL_INTERVAL) != Err(RecvTimeoutError::Timeout) {
                        child.shutdown();
                        return;
                    }
                    if let Err(err) = child.check() {
                        break err;
                    }
                }
            }
        };

        let reason = failure.to_string();
        if launch == recovery.max_attempts {
            *state.lock().unwrap() = EngineHostState::Failed { reason };
            return;
        }
        *state.lock().unwrap() = EngineHostState::Restarting {
            attempt: launch + 1,
            reason,
        };
        if stopped.recv_timeout(delay) != Err(RecvTimeoutError::Timeout) {
            return;
        }
        delay = delay.saturating_mul(2).min(recovery.max_delay);
    }
}

#[cfg(test)]
mod tests;
