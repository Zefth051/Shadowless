use crate::{
    AudioDegradation, AudioPlan, BackendError, Capabilities, CaptureBackend, CaptureMode, Event,
    CaptureCapabilities, CaptureConfig, EffectiveCapture, State,
};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
pub struct RecoveryPolicy {
    /// Total relaunches per explicit start, including successful relaunches.
    pub max_attempts: u32,
    pub initial_delay: Duration,
    pub max_delay: Duration,
}

/// Live changes of a running session.
#[derive(Debug, Clone, Copy)]
enum Control {
    Recording(bool),
    Paused(bool),
}

type Reply<T = ()> = Sender<Result<T, BackendError>>;

enum Message {
    Start(CaptureMode, AudioPlan, Option<Box<CaptureConfig>>, Reply),
    SaveClip(Reply),
    Control(Control, Reply),
    Stop(Reply),
    Capabilities(Reply<Capabilities>),
    CaptureCapabilities(Reply<CaptureCapabilities>),
    EffectiveCapture(Reply<Option<Box<EffectiveCapture>>>),
    Subscribe(Sender<Event>),
    EngineEvent(u64, Event),
    Shutdown,
}

pub struct Supervisor {
    inbox: Sender<Message>,
    state: Arc<Mutex<State>>,
    worker: Option<JoinHandle<()>>,
}

impl Supervisor {
    pub fn new(backend: impl CaptureBackend, policy: RecoveryPolicy) -> Self {
        let (inbox, messages) = mpsc::channel();
        let state = Arc::new(Mutex::new(State::Stopped));
        let worker = Worker {
            backend,
            policy,
            inbox: inbox.clone(),
            state: Arc::clone(&state),
            subscribers: Vec::new(),
            session: None,
            effective_capture: None,
            generation: 0,
            attempts: 0,
            retry: None,
            next_delay: policy.initial_delay.min(policy.max_delay),
        };
        Self {
            inbox,
            state,
            worker: Some(thread::spawn(move || worker.run(messages))),
        }
    }

    pub fn state(&self) -> State {
        *self.state.lock().unwrap()
    }

    /// The first event is a snapshot of the state at subscription time.
    pub fn subscribe(&self) -> Receiver<Event> {
        let (subscriber, events) = mpsc::channel();
        let _ = self.inbox.send(Message::Subscribe(subscriber));
        events
    }

    pub fn start(&self, mode: CaptureMode, saved_audio: AudioPlan) -> Result<(), BackendError> {
        self.request(|reply| Message::Start(mode, saved_audio, None, reply))
    }

    pub fn start_configured(
        &self,
        mode: CaptureMode,
        saved_audio: AudioPlan,
        config: CaptureConfig,
    ) -> Result<(), BackendError> {
        self.request(|reply| Message::Start(mode, saved_audio, Some(Box::new(config)), reply))
    }

    pub fn capture_capabilities(&self) -> Result<CaptureCapabilities, BackendError> {
        self.request(Message::CaptureCapabilities)
    }

    pub fn effective_capture(&self) -> Result<Option<Box<EffectiveCapture>>, BackendError> {
        self.request(Message::EffectiveCapture)
    }

    pub fn save_clip(&self) -> Result<(), BackendError> {
        // Recovery can be waiting for a backend launch as well as for a timer.
        if !self.state().is_capturing() {
            return Err(BackendError::NotRunning);
        }
        self.request(Message::SaveClip)
    }

    /// Start or stop the regular recording of a `RecordingWithReplay` session.
    pub fn set_recording(&self, on: bool) -> Result<(), BackendError> {
        self.control(Control::Recording(on))
    }

    /// Pause or resume a `Recording` session.
    pub fn set_paused(&self, paused: bool) -> Result<(), BackendError> {
        self.control(Control::Paused(paused))
    }

    fn control(&self, control: Control) -> Result<(), BackendError> {
        if !self.state().is_capturing() {
            return Err(BackendError::NotRunning);
        }
        self.request(|reply| Message::Control(control, reply))
    }

    pub fn stop(&self) -> Result<(), BackendError> {
        self.request(Message::Stop)
    }

    pub fn capabilities(&self) -> Result<Capabilities, BackendError> {
        self.request(Message::Capabilities)
    }

    fn request<T>(&self, message: impl FnOnce(Reply<T>) -> Message) -> Result<T, BackendError> {
        let (reply, result) = mpsc::channel();
        if self.inbox.send(message(reply)).is_ok() {
            if let Ok(result) = result.recv() {
                return result;
            }
        }
        Err(BackendError::Transient("capture supervisor stopped".into()))
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.inbox.send(Message::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Session {
    mode: CaptureMode,
    saved_audio: AudioPlan,
    config: Option<Box<CaptureConfig>>,
    reported_degradation: Option<AudioDegradation>,
}

struct Worker<B> {
    backend: B,
    policy: RecoveryPolicy,
    inbox: Sender<Message>,
    state: Arc<Mutex<State>>,
    subscribers: Vec<Sender<Event>>,
    session: Option<Session>,
    effective_capture: Option<Box<EffectiveCapture>>,
    generation: u64,
    attempts: u32,
    retry: Option<(Instant, Duration)>,
    next_delay: Duration,
}

impl<B: CaptureBackend> Worker<B> {
    fn run(mut self, messages: Receiver<Message>) {
        loop {
            let received = match self.retry {
                Some((since, delay)) => {
                    let remaining = delay.saturating_sub(since.elapsed());
                    if remaining.is_zero() {
                        Err(RecvTimeoutError::Timeout)
                    } else {
                        messages.recv_timeout(remaining)
                    }
                }
                None => messages.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };

            match received {
                Ok(Message::Start(mode, audio, config, reply)) => {
                    let _ = reply.send(self.start(mode, audio, config));
                }
                Ok(Message::SaveClip(reply)) => {
                    let _ = reply.send(self.save_clip());
                }
                Ok(Message::Control(control, reply)) => {
                    let _ = reply.send(self.control(control));
                }
                Ok(Message::Stop(reply)) => {
                    self.retry = None;
                    self.session = None;
                    self.backend.stop();
                    self.set_state(State::Stopped);
                    let _ = reply.send(Ok(()));
                }
                Ok(Message::Capabilities(reply)) => {
                    let _ = reply.send(Ok(self.backend.capabilities()));
                }
                Ok(Message::CaptureCapabilities(reply)) => {
                    let _ = reply.send(Ok(self.backend.capture_capabilities()));
                }
                Ok(Message::EffectiveCapture(reply)) => {
                    let _ = reply.send(Ok(self.effective_capture.clone()));
                }
                Ok(Message::Subscribe(subscriber)) => {
                    if subscriber.send(Event::StateChanged(self.state())).is_ok() {
                        self.subscribers.push(subscriber);
                    }
                }
                Ok(Message::EngineEvent(generation, event)) => self.engine_event(generation, event),
                Err(RecvTimeoutError::Timeout) => {
                    self.retry = None;
                    self.attempts += 1;
                    if let Err(error) = self.launch() {
                        self.handle_failure(error);
                    }
                }
                Ok(Message::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        self.backend.stop();
    }

    fn start(
        &mut self,
        mode: CaptureMode,
        saved_audio: AudioPlan,
        config: Option<Box<CaptureConfig>>,
    ) -> Result<(), BackendError> {
        if self.session.is_some() {
            return Err(BackendError::Transient(
                "capture session already active".into(),
            ));
        }
        self.attempts = 0;
        self.next_delay = self.policy.initial_delay.min(self.policy.max_delay);
        self.session = Some(Session {
            mode,
            saved_audio,
            config,
            reported_degradation: None,
        });
        self.set_state(State::Starting);
        let result = self.launch();
        match &result {
            Err(error @ BackendError::EngineCrashed { .. }) => self.handle_failure(error.clone()),
            Err(_) => {
                self.backend.stop();
                self.session = None;
                self.set_state(State::Stopped);
            }
            Ok(()) => {}
        }
        result
    }

    fn launch(&mut self) -> Result<(), BackendError> {
        let session = self.session.as_mut().expect("launch requires a session");
        let capabilities = self.backend.capabilities();
        if session.mode == CaptureMode::RecordingWithReplay
            && !capabilities.simultaneous_record_and_replay
        {
            return Err(BackendError::Unsupported);
        }
        let (audio, degradation) = match session.saved_audio.resolve(&capabilities) {
            Ok(plan) => (plan, None),
            Err(degraded) => (degraded.to, Some(degraded.reason)),
        };

        // A late exit or completion from an old engine must not affect a new launch.
        self.generation += 1;
        let generation = self.generation;
        let inbox = self.inbox.clone();
        self.backend.events(Arc::new(move |event| {
            let _ = inbox.send(Message::EngineEvent(generation, event));
        }));
        let effective = if let Some(config) = &session.config {
            self.backend.start_configured(session.mode, &audio, config)?
        } else {
            self.backend.start(session.mode, &audio)?;
            None
        };

        let state = match session.mode {
            CaptureMode::Replay => State::Replaying,
            CaptureMode::Recording | CaptureMode::RecordingWithReplay => State::Recording,
        };
        let previous = std::mem::replace(&mut session.reported_degradation, degradation);
        if let Some(reason) = degradation.filter(|&reason| Some(reason) != previous) {
            self.broadcast(Event::AudioDegraded { reason });
        }
        self.set_state(state);
        if let Some(effective) = effective {
            self.effective_capture = Some(Box::new(effective));
            self.broadcast(Event::CaptureEffective(self.effective_capture.clone()));
        }
        Ok(())
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        if !self.state().is_capturing() {
            return Err(BackendError::NotRunning);
        }
        let result = self.backend.save_clip();
        if let Err(error @ BackendError::EngineCrashed { .. }) = &result {
            self.handle_failure(error.clone());
        }
        result
    }

    fn control(&mut self, control: Control) -> Result<(), BackendError> {
        if !self.state().is_capturing() {
            return Err(BackendError::NotRunning);
        }
        let result = match control {
            Control::Recording(on) => self.backend.set_recording(on),
            Control::Paused(paused) => self.backend.set_paused(paused),
        };
        if let Err(error @ BackendError::EngineCrashed { .. }) = &result {
            self.handle_failure(error.clone());
        }
        result
    }

    fn engine_event(&mut self, generation: u64, event: Event) {
        if generation != self.generation || !self.state().is_capturing() {
            return;
        }
        match event {
            Event::Failed(error) => self.handle_failure(error),
            Event::StateChanged(state) if state.is_capturing() => self.set_state(state),
            Event::StateChanged(_) => {}
            Event::CaptureEffective(effective) => {
                self.effective_capture = effective.clone();
                self.broadcast(Event::CaptureEffective(effective));
            }
            event => self.broadcast(event),
        }
    }

    fn handle_failure(&mut self, error: BackendError) {
        if matches!(error, BackendError::EngineCrashed { .. })
            && self.attempts < self.policy.max_attempts
        {
            self.set_state(State::Recovering);
            self.backend.stop();
            self.retry = Some((Instant::now(), self.next_delay));
            self.next_delay = self.next_delay.saturating_mul(2).min(self.policy.max_delay);
        } else {
            self.session = None;
            self.set_state(State::Failed);
            self.backend.stop();
            self.broadcast(Event::Failed(error));
        }
    }

    fn state(&self) -> State {
        *self.state.lock().unwrap()
    }

    fn set_state(&mut self, state: State) {
        let previous = std::mem::replace(&mut *self.state.lock().unwrap(), state);
        if !state.is_capturing() && self.effective_capture.take().is_some() {
            self.broadcast(Event::CaptureEffective(None));
        }
        if previous != state {
            self.broadcast(Event::StateChanged(state));
        }
    }

    fn broadcast(&mut self, event: Event) {
        self.subscribers
            .retain(|sub| sub.send(event.clone()).is_ok());
    }
}
