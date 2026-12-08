use crate::{
    AudioApplyError, AudioCapabilities, AudioCommit, AudioConfig, AudioDegradation, AudioEntry,
    AudioPlan, AudioStatus, EffectiveAudio, BackendError, Capabilities, CaptureBackend, CaptureMode, Event,
    CaptureCapabilities, CaptureConfig, CaptureState, EffectiveCapture, RecordingPosition, State,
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
    CaptureState(Reply<CaptureState>),
    RecordingPosition(Reply<Option<RecordingPosition>>),
    Control(Control, Reply),
    Stop(Reply),
    Capabilities(Reply<Capabilities>),
    CaptureCapabilities(Reply<CaptureCapabilities>),
    EffectiveCapture(Reply<Option<Box<EffectiveCapture>>>),
    AudioCapabilities(Reply<AudioCapabilities>),
    AudioCatalog(Reply<Vec<AudioEntry>>),
    AudioStatus(Reply<AudioStatus>),
    AudioApply(Box<AudioConfig>, AudioCommit, Sender<Result<(), AudioApplyError>>),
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
            capture_state: CaptureState::default(),
            effective_capture: None,
            effective_audio: None,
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

    pub fn audio_capabilities(&self) -> Result<AudioCapabilities, BackendError> {
        self.request(Message::AudioCapabilities)
    }

    pub fn audio_catalog(&self) -> Result<Vec<AudioEntry>, BackendError> {
        self.request(Message::AudioCatalog)
    }

    pub fn audio_status(&self) -> Result<AudioStatus, BackendError> {
        self.request(Message::AudioStatus)
    }

    pub fn apply_audio(&self, requested: AudioConfig, commit: AudioCommit) -> Result<(), AudioApplyError> {
        let disconnected = || AudioApplyError::Backend(
            BackendError::Transient("capture supervisor stopped".into())
        );
        let (reply, result) = mpsc::channel();
        self.inbox.send(Message::AudioApply(Box::new(requested), commit, reply))
            .map_err(|_| disconnected())?;
        result.recv().map_err(|_| disconnected())?
    }

    pub fn capture_state(&self) -> Result<CaptureState, BackendError> {
        self.request(Message::CaptureState)
    }

    pub fn recording_position(&self) -> Result<Option<RecordingPosition>, BackendError> {
        self.request(Message::RecordingPosition)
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
    capture_state: CaptureState,
    effective_capture: Option<Box<EffectiveCapture>>,
    effective_audio: Option<Box<EffectiveAudio>>,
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
                Ok(Message::CaptureState(reply)) => {
                    let _ = reply.send(Ok(self.capture_state));
                }
                Ok(Message::RecordingPosition(reply)) => {
                    let position = if !self.capture_state.recording_active {
                        Ok(None)
                    } else if self.capture_state.paused {
                        Err(BackendError::RecordingPaused)
                    } else {
                        self.backend.recording_position()
                    };
                    let _ = reply.send(position);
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
                Ok(Message::AudioCapabilities(reply)) => {
                    let _ = reply.send(self.backend.audio_capabilities());
                }
                Ok(Message::AudioCatalog(reply)) => {
                    let _ = reply.send(self.backend.audio_catalog());
                }
                Ok(Message::AudioStatus(reply)) => {
                    let _ = reply.send(Ok(AudioStatus {
                        effective: self.effective_audio.clone(),
                        session: self.session.as_ref()
                            .and_then(|s| s.config.as_ref()?.audio.clone())
                            .map(Box::new),
                    }));
                }
                Ok(Message::AudioApply(requested, commit, reply)) => {
                    let _ = reply.send(self.apply_audio(&requested, commit));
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
        let mut config = session.config.clone();
        let effective_audio = config.as_mut().and_then(|config| {
            let requested = config.audio.as_ref()?;
            let effective = self.backend.resolve_audio(requested, &capabilities);
            config.audio = Some(effective.config.clone());
            Some(Box::new(effective))
        });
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
        let audio = effective_audio.as_ref().map_or(&audio, |state| &state.config.plan);
        let effective = if let Some(config) = &config {
            self.backend.start_configured(session.mode, audio, config)?
        } else {
            self.backend.start(session.mode, audio)?;
            None
        };

        let state = match session.mode {
            CaptureMode::Replay | CaptureMode::RecordingWithReplay => State::Replaying,
            CaptureMode::Recording => State::Recording,
        };
        let previous = std::mem::replace(&mut session.reported_degradation, degradation);
        if let Some(reason) = degradation.filter(|&reason| Some(reason) != previous) {
            self.broadcast(Event::AudioDegraded { reason });
        }
        self.set_state(state);
        if effective_audio.is_some() {
            self.effective_audio = effective_audio;
            self.broadcast(Event::AudioEffective(self.effective_audio.clone()));
        }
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
        if result.is_ok() {
            match control {
                Control::Recording(on) => {
                    self.capture_state.recording_active = on;
                    if !on {
                        self.capture_state.paused = false;
                    }
                }
                Control::Paused(paused) => self.capture_state.paused = paused,
            }
        } else if let Err(error @ BackendError::EngineCrashed { .. }) = &result {
            self.handle_failure(error.clone());
        }
        result
    }

    fn apply_audio(&mut self, requested: &AudioConfig, commit: AudioCommit) -> Result<(), AudioApplyError> {
        let Some(mut candidate) = self.effective_audio.as_deref().cloned() else {
            return commit().map_err(AudioApplyError::Persist);
        };
        let Some(mut session) = self.session.as_ref().and_then(|s| s.config.as_ref()?.audio.clone()) else {
            return commit().map_err(AudioApplyError::Persist);
        };
        let changed = requested.changed_keys(&session);
        if changed.iter().all(|key| !matches!(*key,
            "system_gain" | "system_mute" | "mic_gain" | "mic_mute" | "mic_boost_db" |
            "output_device" | "input_device"
        )) {
            return commit().map_err(AudioApplyError::Persist);
        }
        let caps = self.backend.audio_capabilities().map_err(AudioApplyError::Backend)?;
        let mut live = false;
        macro_rules! replace_live {
            ($cap:ident, $($($field:ident).+),+ $(,)?) => {
                if caps.$cap {
                    $(if requested.$($field).+ != session.$($field).+ {
                        session.$($field).+ = requested.$($field).+.clone();
                        candidate.config.$($field).+ = requested.$($field).+.clone();
                        live = true;
                    })+
                }
            }
        }
        replace_live!(live_levels, levels.system_gain, levels.system_mute, levels.mic_gain,
            levels.mic_mute, levels.mic_boost_db);
        replace_live!(live_devices, output_device, input_device);
        if !live {
            return commit().map_err(AudioApplyError::Persist);
        }

        let previous = &self.effective_audio.as_ref().unwrap().config;
        if let Err(error) = self.backend.update_audio(previous, &candidate.config) {
            self.fence_audio_error(&error);
            return Err(AudioApplyError::Backend(error));
        }

        if let Err(error) = commit() {
            if self.backend.update_audio(&candidate.config, previous).is_err() {
                // The committed preferences remain authoritative. Rebuild from them
                // if the backend cannot restore the previous controls in place.
                self.handle_failure(BackendError::EngineCrashed { code: -1 });
            }
            return Err(AudioApplyError::Persist(error));
        }
        self.session.as_mut().unwrap().config.as_mut().unwrap().audio = Some(session);
        self.effective_audio = Some(Box::new(candidate));
        self.broadcast(Event::AudioEffective(self.effective_audio.clone()));
        Ok(())
    }

    fn fence_audio_error(&mut self, error: &BackendError) {
        match error {
            BackendError::EngineCrashed { .. } => self.handle_failure(error.clone()),
            BackendError::UnknownResult { .. } => {
                self.handle_failure(BackendError::EngineCrashed { code: -1 })
            }
            _ => {}
        }
    }

    fn engine_event(&mut self, generation: u64, event: Event) {
        if generation != self.generation || !self.state().is_capturing() {
            return;
        }
        match event {
            Event::Failed(error) => self.handle_failure(error),
            Event::StateChanged(state) if state.is_capturing() => self.set_state(state),
            Event::StateChanged(_) => {}
            Event::RecordingChanged(on) => {
                self.capture_state.recording_active = on;
                if !on {
                    self.capture_state.paused = false;
                }
                self.broadcast(Event::RecordingChanged(on));
            }
            Event::PauseChanged(on) => {
                self.capture_state.paused = on && self.capture_state.recording_active;
                self.broadcast(Event::PauseChanged(on));
            }
            Event::AudioPlanChanged { plan, fallback } => {
                if let Some(effective) = &mut self.effective_audio {
                    let mut changed = effective.config.plan != plan;
                    if let AudioPlan::Tracks(tracks) = &plan {
                        effective.config.system_enabled = Some(tracks.iter()
                            .any(|track| track.role == crate::TrackRole::System));
                        effective.config.mic_enabled = Some(tracks.iter()
                            .any(|track| track.role == crate::TrackRole::Microphone));
                    }
                    effective.config.plan = plan;
                    if let Some(reason) = fallback.filter(|reason| !effective.fallback.contains(reason)) {
                        effective.fallback.push(reason);
                        changed = true;
                    }
                    if changed {
                        self.broadcast(Event::AudioEffective(self.effective_audio.clone()));
                    }
                }
            }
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
        if !state.is_capturing() && self.effective_audio.take().is_some() {
            self.broadcast(Event::AudioEffective(None));
            self.broadcast(Event::AudioMeters(Vec::new()));
        }
        if previous != state {
            self.capture_state = CaptureState {
                replay_active: state == State::Replaying,
                recording_active: state == State::Recording,
                paused: false,
            };
            self.broadcast(Event::StateChanged(state));
        }
    }

    fn broadcast(&mut self, event: Event) {
        self.subscribers
            .retain(|sub| sub.send(event.clone()).is_ok());
    }
}
