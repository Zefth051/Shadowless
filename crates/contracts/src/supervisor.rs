use crate::{
    AudioApplyError, AudioCapabilities, AudioCommit, AudioConfig, AudioDegradation, AudioEntry,
    AudioPlan, AudioStatus, EffectiveAudio, BackendError, Capabilities, CaptureBackend, CaptureMode, Event,
    CaptureCapabilities, CaptureConfig, CaptureState, EffectiveCapture, RecordingPosition, State,
};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::{cell::{Cell, RefCell}, path::PathBuf};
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

/// Core resources associated with an individual backend launch, including retries.
pub trait CaptureLaunch: Send {
    fn prepare(&mut self, mode: CaptureMode, caps: &Capabilities, config: &CaptureConfig) -> Result<Option<AudioSpoolLaunch>, BackendError>;
    fn started(&mut self);
    /// The backend has released the engine and it can no longer write.
    fn aborted(&mut self);
}

/// Record-off proof: output path, stream count and (engines with terminal inventory) the inventory.
pub type RecordingStopped = Arc<dyn Fn(PathBuf, Option<u32>, Option<Box<crate::TerminalInventory>>) + Send + Sync>;

#[derive(Clone)]
pub struct AudioSpoolLaunch {
    pub directory: PathBuf,
    pub finalizing: Arc<dyn Fn() + Send + Sync>,
    pub recording_stopped: RecordingStopped,
}

thread_local! {
    static PROBING_CAPTURE_LAUNCH: Cell<bool> = const { Cell::new(false) };
    static LAUNCH_SPOOL: RefCell<Option<AudioSpoolLaunch>> = const { RefCell::new(None) };
}

/// Launch-only context for synchronous backend wrappers such as the portal
/// adapter. Each supervisor has its own worker thread and each attempt gets
/// a fresh lease. This path is never part of capture preferences or readback.
pub fn launch_audio_spool() -> Option<AudioSpoolLaunch> {
    LAUNCH_SPOOL.with(|spool| spool.borrow().clone())
}

/// Runs `launch` with `spool` as the launch's Core lease (the supervisor does this around every start; tests and
/// synchronous wrappers use it to provide a real lease instead of none).
pub fn with_launch_audio_spool<R>(spool: Option<AudioSpoolLaunch>, launch: impl FnOnce() -> R) -> R {
    // Restores the previous lease on every exit, including a nested call and an unwinding panic.
    struct Restore(Option<AudioSpoolLaunch>);
    impl Drop for Restore {
        fn drop(&mut self) {
            LAUNCH_SPOOL.with(|path| path.replace(self.0.take()));
        }
    }
    let _restore = Restore(LAUNCH_SPOOL.with(|path| path.replace(spool)));
    launch()
}

/// Lets a backend refresh launch capabilities through a synchronous wrapper
/// while keeping ordinary capability queries free of process launches.
pub fn probing_capture_launch() -> bool {
    PROBING_CAPTURE_LAUNCH.get()
}

enum Message {
    Start(CaptureMode, AudioPlan, Option<Box<CaptureConfig>>, bool, Reply),
    DialogRecovery(u64, bool, Reply),
    SaveClip(Reply),
    SetReplaySecs(u32, Reply),
    CaptureState(Reply<CaptureState>),
    RecordingPosition(Reply<Option<RecordingPosition>>),
    Control(Control, Reply),
    Stop(bool, Reply<Vec<Event>>),
    Capabilities(Reply<Capabilities>),
    CaptureCapabilities(Reply<CaptureCapabilities>),
    EffectiveCapture(Reply<Option<Box<EffectiveCapture>>>),
    AudioCapabilities(Reply<AudioCapabilities>),
    AudioCatalog(Reply<Vec<AudioEntry>>),
    AudioStatus(Reply<AudioStatus>),
    AudioApply(Box<AudioConfig>, AudioCommit, Sender<Result<(), AudioApplyError>>),
    Overlays(crate::OverlayScene, Reply),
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
        Self::with_capture_launch(backend, policy, None)
    }

    pub fn with_capture_launch(
        backend: impl CaptureBackend, policy: RecoveryPolicy, launch: Option<Box<dyn CaptureLaunch>>,
    ) -> Self {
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
            backend_audio_fallback: None,
            generation: 0,
            attempts: 0,
            retry: None,
            dialog_recovery: None,
            next_delay: policy.initial_delay.min(policy.max_delay),
            launch,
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
        self.request(|reply| Message::Start(mode, saved_audio, None, false, reply))
    }

    pub fn start_configured(
        &self,
        mode: CaptureMode,
        saved_audio: AudioPlan,
        config: CaptureConfig,
    ) -> Result<(), BackendError> {
        self.request(|reply| Message::Start(mode, saved_audio, Some(Box::new(config)), false, reply))
    }

    /// Start a capture that may use a system dialog. Any subsequent retry also needs the
    /// IPC owner's permission after the overlay is hidden.
    pub fn start_with_dialog(
        &self,
        mode: CaptureMode,
        saved_audio: AudioPlan,
        config: CaptureConfig,
    ) -> Result<Receiver<Result<(), BackendError>>, BackendError> {
        self.enqueue(|reply| Message::Start(mode, saved_audio, Some(Box::new(config)), true, reply))
    }

    pub fn finish_dialog_recovery(
        &self, generation: u64, allowed: bool,
    ) -> Result<Receiver<Result<(), BackendError>>, BackendError> {
        self.enqueue(|reply| Message::DialogRecovery(generation, allowed, reply))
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

    pub fn update_overlays(&self, scene: crate::OverlayScene) -> Result<(), BackendError> {
        self.request(|reply| Message::Overlays(scene, reply))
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

    /// Updates the active replay buffer length without restarting capture.
    pub fn set_replay_secs(&self, secs: u32) -> Result<(), BackendError> {
        self.request(|reply| Message::SetReplaySecs(secs, reply))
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
        self.request(|reply| Message::Stop(false, reply)).map(drop)
    }

    pub fn stop_with_events(&self) -> Result<Vec<Event>, BackendError> {
        self.request(|reply| Message::Stop(true, reply))
    }

    pub fn capabilities(&self) -> Result<Capabilities, BackendError> {
        self.request(Message::Capabilities)
    }

    fn request<T>(&self, message: impl FnOnce(Reply<T>) -> Message) -> Result<T, BackendError> {
        self.enqueue(message)?.recv()
            .map_err(|_| BackendError::Transient("capture supervisor stopped".into()))?
    }

    fn enqueue<T>(&self, message: impl FnOnce(Reply<T>) -> Message) -> Result<Receiver<Result<T, BackendError>>, BackendError> {
        let (reply, result) = mpsc::channel();
        self.inbox.send(message(reply))
            .map_err(|_| BackendError::Transient("capture supervisor stopped".into()))?;
        Ok(result)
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
    needs_dialog: bool,
}

struct Worker<B> {
    backend: B,
    launch: Option<Box<dyn CaptureLaunch>>,
    policy: RecoveryPolicy,
    inbox: Sender<Message>,
    state: Arc<Mutex<State>>,
    subscribers: Vec<Sender<Event>>,
    session: Option<Session>,
    capture_state: CaptureState,
    effective_capture: Option<Box<EffectiveCapture>>,
    effective_audio: Option<Box<EffectiveAudio>>,
    backend_audio_fallback: Option<String>,
    generation: u64,
    attempts: u32,
    retry: Option<(Instant, Duration)>,
    dialog_recovery: Option<u64>,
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
                Ok(Message::Start(mode, audio, config, needs_dialog, reply)) => {
                    let _ = reply.send(self.start(mode, audio, config, needs_dialog));
                }
                Ok(Message::DialogRecovery(generation, allowed, reply)) => {
                    let result = if self.dialog_recovery == Some(generation) {
                        self.dialog_recovery = None;
                        if allowed {
                            self.retry_launch()
                        } else {
                            self.handle_failure(BackendError::Transient("Could not hide the overlay for capture recovery".into()));
                            Ok(())
                        }
                    } else {
                        Err(BackendError::NotRunning)
                    };
                    let _ = reply.send(result);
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
                Ok(Message::SetReplaySecs(secs, reply)) => {
                    if let Some(config) = self.session.as_mut().and_then(|s| s.config.as_mut()) {
                        config.replay_secs = Some(secs);
                    }
                    let result = if self.state().is_capturing() {
                        self.backend.set_replay_secs(secs)
                    } else {
                        Ok(())
                    };
                    let _ = reply.send(result);
                }
                Ok(Message::Control(control, reply)) => {
                    let _ = reply.send(self.control(control));
                }
                Ok(Message::Stop(collect, reply)) => {
                    self.retry = None;
                    self.dialog_recovery = None;
                    self.session = None;
                    let result = self.backend.stop_with_events().map(|events| {
                        let events = events.into_iter().filter(|event| !matches!(event, Event::StateChanged(_)));
                        if collect {
                            events.collect()
                        } else {
                            for event in events { self.broadcast(event); }
                            Vec::new()
                        }
                    });
                    self.set_state(State::Stopped);
                    let _ = reply.send(result);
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
                Ok(Message::Overlays(scene, reply)) => {
                    if let Some(config) = self.session.as_mut().and_then(|s| s.config.as_mut()) {
                        config.overlays = Some(scene.clone());
                    }
                    let result = if self.state().is_capturing() {
                        self.backend.update_overlays(&scene)
                    } else {
                        Ok(())
                    };
                    let _ = reply.send(result);
                }
                Ok(Message::Subscribe(subscriber)) => {
                    if subscriber.send(Event::StateChanged(self.state())).is_ok() {
                        self.subscribers.push(subscriber);
                    }
                }
                Ok(Message::EngineEvent(generation, event)) => self.engine_event(generation, event),
                Err(RecvTimeoutError::Timeout) => {
                    self.retry = None;
                    if self.session.as_ref().is_some_and(|s| s.needs_dialog) {
                        self.dialog_recovery = Some(self.generation);
                        self.broadcast(Event::DialogRecoveryReady(self.generation));
                    } else {
                        let _ = self.retry_launch();
                    }
                }
                Ok(Message::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        self.backend.stop();
        if let Some(launch) = &mut self.launch { launch.aborted(); }
    }

    fn retry_launch(&mut self) -> Result<(), BackendError> {
        self.attempts += 1;
        let result = self.launch();
        if let Err(error) = &result {
            self.handle_failure(error.clone());
        }
        result
    }

    fn start(
        &mut self,
        mode: CaptureMode,
        saved_audio: AudioPlan,
        config: Option<Box<CaptureConfig>>,
        needs_dialog: bool,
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
            needs_dialog,
        });
        self.set_state(State::Starting);
        let result = self.launch();
        match &result {
            Err(error @ BackendError::EngineCrashed { .. }) => self.handle_failure(error.clone()),
            Err(_) => {
                self.backend.stop();
                if let Some(launch) = &mut self.launch { launch.aborted(); }
                self.session = None;
                self.set_state(State::Stopped);
            }
            Ok(()) => {}
        }
        result
    }

    fn launch(&mut self) -> Result<(), BackendError> {
        let session = self.session.as_mut().expect("launch requires a session");
        let capabilities = PROBING_CAPTURE_LAUNCH.with(|probing| {
            probing.set(true);
            let caps = self.backend.capabilities();
            probing.set(false);
            caps
        });
        if session.mode == CaptureMode::RecordingWithReplay
            && !capabilities.simultaneous_record_and_replay
        {
            return Err(BackendError::Unsupported);
        }
        let mut config = session.config.clone();
        let requested_audio = config.as_ref().and_then(|config| config.audio.clone());
        let mut effective_audio = config.as_mut().and_then(|config| {
            let mut requested = config.audio.clone()?;
            if capabilities.engine_info.is_none() && requested.routing != crate::AudioRouting::Device {
                requested.routing = crate::AudioRouting::Auto;
            }
            let effective = self.backend.resolve_audio(&requested, &capabilities);
            config.audio = Some(effective.config.clone());
            Some(Box::new(effective))
        });
        if let Some(reason) = effective_audio.as_ref()
            .filter(|audio| audio.config.routing == crate::AudioRouting::Dynamic)
            .and_then(|_| capabilities.engine_info.as_ref())
            .and_then(crate::EngineInfo::dynamic_problem)
        {
            return Err(BackendError::Transient(format!("Dynamic audio cannot start ({reason}).")));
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
        let spool = match (&mut self.launch, &mut config) {
            (Some(launch), Some(config)) => match launch.prepare(session.mode, &capabilities, config) {
                // Automatic routing never blocks capture: without a usable dynamic-audio spool it starts on static
                // audio (the user's own devices) and reports it. An explicit dynamic request still fails.
                Err(_) if requested_audio.as_ref().is_some_and(|audio| audio.routing == crate::AudioRouting::Auto)
                    && config.audio.as_ref().is_some_and(|audio| audio.routing == crate::AudioRouting::Dynamic) =>
                {
                    let mut requested = requested_audio.clone().expect("checked above");
                    requested.routing = crate::AudioRouting::Static;
                    let mut effective = self.backend.resolve_audio(&requested, &capabilities);
                    effective.fallback.splice(0..0, ["ReducedCapabilityStaticAudio".into(), "AudioSpoolUnavailable".into()]);
                    config.audio = Some(effective.config.clone());
                    effective_audio = Some(Box::new(effective));
                    launch.prepare(session.mode, &capabilities, config)?
                }
                result => result?,
            },
            _ => None,
        };
        let audio = effective_audio.as_ref().map_or(&audio, |state| &state.config.plan);
        let effective = if let Some(config) = &config {
            with_launch_audio_spool(spool, || self.backend.start_configured(session.mode, audio, config))?
        } else {
            self.backend.start(session.mode, audio)?;
            None
        };
        if let Some(launch) = &mut self.launch { launch.started(); }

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
            self.backend_audio_fallback = None;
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
        if let Err(error @ (BackendError::EngineCrashed { .. } | BackendError::NotRunning)) = &result {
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
        } else if let Err(error) = &result {
            match error {
                BackendError::EngineCrashed { .. } => self.handle_failure(error.clone()),
                BackendError::UnknownResult { .. } if self.backend.capabilities().engine_info.is_some() => {
                    // Do not keep advertising a fenced recorder as active.
                    self.handle_failure(error.clone());
                }
                _ => {}
            }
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
            "mic_noise_suppression" | "mic_auto_sensitivity" | "mic_sensitivity_db" |
            "game_gain" | "game_mute" | "music_gain" | "music_mute" |
            "output_device" | "input_device" | "communications_audio" | "audio_rules" | "audio_app_choices" | "app_audio_disabled"
        )) {
            return commit().map_err(AudioApplyError::Persist);
        }
        let caps = self.backend.audio_capabilities().map_err(AudioApplyError::Backend)?;
        if let Some(key) = caps.live_gain_roles.and_then(|roles| changed.iter().find(|key| !roles.supports(key))) {
            return Err(AudioApplyError::UnsupportedGain(key));
        }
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
            levels.mic_mute, levels.mic_boost_db,
            levels.mic_noise_suppression, levels.mic_auto_sensitivity, levels.mic_sensitivity_db);
        if caps.engine_info.is_some() {
            replace_live!(live_levels, levels.game_gain, levels.game_mute, levels.music_gain, levels.music_mute);
        }
        if candidate.config.routing == crate::AudioRouting::Dynamic {
            replace_live!(live_app_choices, apps.choices, apps.rules, apps.disabled);
        }
        replace_live!(live_devices, output_device, input_device, communications);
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
        if generation != self.generation {
            return;
        }
        if !self.state().is_capturing() {
            if self.state() == State::Stopped && matches!(event,
                Event::ClipSaved { .. } | Event::DynamicAudio(_) | Event::FinalizationProgress | Event::Diagnostic(_))
            {
                self.broadcast(event);
            }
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
                    // The backend's live notice can change or clear. Keep independent launch notices.
                    let fallback = fallback.filter(|reason| {
                        self.backend_audio_fallback.as_ref() == Some(reason) || !effective.fallback.contains(reason)
                    });
                    if self.backend_audio_fallback != fallback {
                        if let Some(previous) = &self.backend_audio_fallback {
                            effective.fallback.retain(|reason| reason != previous);
                        }
                        effective.fallback.extend(fallback.iter().cloned());
                        self.backend_audio_fallback = fallback;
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
        self.backend.stop();
        if let Some(launch) = &mut self.launch { launch.aborted(); }
        if matches!(error, BackendError::EngineCrashed { .. })
            && self.attempts < self.policy.max_attempts
        {
            self.set_state(State::Recovering);
            self.retry = Some((Instant::now(), self.next_delay));
            self.next_delay = self.next_delay.saturating_mul(2).min(self.policy.max_delay);
        } else {
            self.session = None;
            self.set_state(State::Failed);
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
            self.backend_audio_fallback = None;
            self.broadcast(Event::AudioEffective(None));
            self.broadcast(Event::AudioMeters(Vec::new()));
        }
        if previous != state {
            self.capture_state = CaptureState {
                replay_active: state == State::Replaying,
                recording_active: state == State::Recording,
                paused: false,
                replay_attachable: state == State::Replaying
                    && self.session.as_ref().is_some_and(|session| session.mode == CaptureMode::RecordingWithReplay),
            };
            self.broadcast(Event::StateChanged(state));
        }
    }

    fn broadcast(&mut self, event: Event) {
        self.subscribers
            .retain(|sub| sub.send(event.clone()).is_ok());
    }
}

#[cfg(test)]
mod lease_scope_tests {
    use super::*;
    use std::path::Path;

    fn lease(dir: &str) -> Option<AudioSpoolLaunch> {
        Some(AudioSpoolLaunch { directory: dir.into(), finalizing: Arc::new(|| {}), recording_stopped: Arc::new(|_, _, _| {}) })
    }
    fn current() -> Option<PathBuf> {
        launch_audio_spool().map(|spool| spool.directory)
    }

    #[test]
    fn nested_calls_and_panics_restore_the_previous_lease() {
        with_launch_audio_spool(lease("/outer"), || {
            with_launch_audio_spool(lease("/inner"), || assert_eq!(current().as_deref(), Some(Path::new("/inner"))));
            assert_eq!(current().as_deref(), Some(Path::new("/outer")), "the outer lease survives a nested call");
        });
        assert_eq!(current(), None);
        let caught = std::panic::catch_unwind(|| with_launch_audio_spool(lease("/panicked"), || panic!("launch failed")));
        assert!(caught.is_err());
        assert_eq!(current(), None, "no stale lease after a caught panic");
    }
}
