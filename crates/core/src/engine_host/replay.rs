use super::{HostProcess, ProcessSpawner, POLL_INTERVAL};
use contracts::{
    AppIdentity, AudioCapabilities, AudioConfig, AudioDegradation, AudioEntry, AudioPlan, AudioTrack, BackendError, Capabilities,
    CaptureBackend, CaptureCapabilities, CaptureConfig, CaptureMode, EffectiveCapture, Event, EventSink, TrackRole,
};
use serde_json::{json, Value};
use std::io;
use std::num::NonZeroU8;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime};

#[path = "replay_capture.rs"]
mod capture;
#[path = "replay_audio.rs"]
mod audio;

type Reply<T> = Sender<T>;

enum Command {
    Capabilities(Reply<Result<Value, BackendError>>),
    AudioCatalog(Reply<Result<Vec<AudioEntry>, BackendError>>),
    UpdateAudio(Value, Reply<Result<(), BackendError>>),
    Start(Value, Option<Box<EffectiveCapture>>, EventSink, Reply<Result<(), BackendError>>),
    Save(Reply<Result<(), BackendError>>),
    Stop(Reply<()>),
}

/// The capture supervisor owns recovery. This worker owns one pipe and child
/// at a time and serializes both commands and status polling.
pub(super) struct ReplayBackend {
    commands: Option<Sender<Command>>,
    worker: Option<JoinHandle<()>>,
    settings: Value,
    sink: Option<EventSink>,
}

impl ReplayBackend {
    pub(super) fn new(
        spawner: impl ProcessSpawner,
        settings: Value,
        organize_by_game: bool,
        outcomes: EventSink,
    ) -> io::Result<Self> {
        if !settings["outputDirectory"]
            .as_str()
            .is_some_and(|path| Path::new(path).is_absolute())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "EngineHost requires an absolute outputDirectory",
            ));
        }
        let (commands, inbox) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("engine-host-replay".into())
            .spawn(move || run(spawner, inbox, organize_by_game, &outcomes))?;
        Ok(Self {
            commands: Some(commands),
            worker: Some(worker),
            settings,
            sink: None,
        })
    }

    fn command<T>(&self, command: impl FnOnce(Reply<T>) -> Command) -> Result<T, BackendError> {
        let (reply, result) = mpsc::channel();
        let disconnected = || BackendError::EngineCrashed { code: -1 };
        self.commands
            .as_ref()
            .ok_or_else(disconnected)?
            .send(command(reply))
            .map_err(|_| disconnected())?;
        result.recv().map_err(|_| disconnected())
    }
}

impl ReplayBackend {
    fn start_with(
        &self,
        mode: CaptureMode,
        audio: &AudioPlan,
        mut settings: Value,
        effective: Option<Box<EffectiveCapture>>,
    ) -> Result<(), BackendError> {
        if mode != CaptureMode::Replay {
            return Err(BackendError::Unsupported);
        }
        apply_audio_plan(&mut settings, audio)?;
        let sink = self.sink.clone().unwrap_or_else(|| std::sync::Arc::new(|_| {}));
        self.command(|reply| Command::Start(settings, effective, sink, reply))?
    }
}

impl CaptureBackend for ReplayBackend {
    fn capabilities(&self) -> Capabilities {
        audio::base_capabilities(&self.command(Command::Capabilities).and_then(|r| r).unwrap_or_default())
    }

    fn capture_capabilities(&self) -> CaptureCapabilities {
        capture::capabilities(&self.command(Command::Capabilities).and_then(|r| r).unwrap_or_default(), &self.settings)
    }

    fn audio_capabilities(&self) -> Result<AudioCapabilities, BackendError> {
        self.command(Command::Capabilities)?.map(|host| audio::capabilities(&host))
    }

    fn audio_catalog(&self) -> Result<Vec<AudioEntry>, BackendError> {
        self.command(Command::AudioCatalog)?
    }

    fn resolve_audio(&self, requested: &AudioConfig, caps: &Capabilities) -> contracts::EffectiveAudio {
        let audio_caps = self.audio_capabilities().unwrap_or_default();
        audio::resolve(requested, caps, &audio_caps, &self.settings)
    }

    fn update_audio(&mut self, previous: &AudioConfig, candidate: &AudioConfig) -> Result<(), BackendError> {
        self.command(|reply| Command::UpdateAudio(audio::changed_controls(previous, candidate), reply))?
    }

    fn start(&mut self, mode: CaptureMode, audio: &AudioPlan) -> Result<(), BackendError> {
        self.start_with(mode, audio, self.settings.clone(), None)
    }

    fn start_configured(
        &mut self, mode: CaptureMode, audio: &AudioPlan, config: &CaptureConfig,
    ) -> Result<Option<EffectiveCapture>, BackendError> {
        if mode != CaptureMode::Replay {
            return Err(BackendError::Unsupported);
        }
        let mut settings = self.settings.clone();
        if let Some(audio) = &config.audio {
            audio::prepare(&mut settings, audio);
        }
        let caps = capture::capabilities(&self.command(Command::Capabilities)??, &settings);
        let effective = capture::prepare(&mut settings, &caps, config);
        self.start_with(mode, audio, settings, Some(Box::new(effective.clone())))?;
        Ok(Some(effective))
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        self.command(Command::Save)?
    }

    fn stop(&mut self) {
        let _ = self.command(Command::Stop);
    }

    fn events(&mut self, sink: EventSink) {
        self.sink = Some(sink);
    }
}

impl Drop for ReplayBackend {
    fn drop(&mut self) {
        self.commands.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run<S: ProcessSpawner>(
    mut spawner: S,
    inbox: Receiver<Command>,
    organize_by_game: bool,
    outcomes: &EventSink,
) {
    let mut host: Option<Session<S::Process>> = None;
    let mut next_poll = Instant::now() + POLL_INTERVAL;
    loop {
        if Instant::now() >= next_poll {
            if let Some(session) = host.as_mut() {
                if let Err(error) = session.poll(organize_by_game, outcomes) {
                    lose(&mut host, &error, outcomes);
                }
            }
            next_poll = Instant::now() + POLL_INTERVAL;
        }
        match inbox.recv_timeout(next_poll.saturating_duration_since(Instant::now())) {
            Ok(Command::Capabilities(reply)) => {
                let result = connect(&mut spawner, &mut host).and_then(Session::capabilities);
                let capabilities = result.map_err(|error| lose(&mut host, &error, outcomes));
                let _ = reply.send(capabilities);
            }
            Ok(Command::AudioCatalog(reply)) => {
                let result = connect(&mut spawner, &mut host).and_then(Session::audio_catalog);
                // Optional telemetry failures must leave a running capture alone.
                let _ = reply.send(result.unwrap_or_else(|error| Err(BackendError::Transient(error.to_string()))));
            }
            Ok(Command::UpdateAudio(settings, reply)) => {
                let result = match host.as_mut().filter(|host| host.sink.is_some()) {
                    Some(session) if audio::supports_controls(&settings, &session.audio_caps) => {
                        let result = session.mutate("replay-audio-update", Some(settings));
                        finish_mutation(result, &mut host, outcomes).map(drop)
                    }
                    Some(_) => Err(BackendError::Unsupported),
                    None => Err(BackendError::NotRunning),
                };
                let _ = reply.send(result);
            }
            Ok(Command::Start(settings, effective, sink, reply)) => {
                let expected_codec = settings["codec"].as_str().unwrap_or("h264").to_owned();
                let result = match connect(&mut spawner, &mut host) {
                    Ok(session) => session.mutate("replay-start", Some(settings)),
                    Err(error) => {
                        let _ = reply.send(Err(lose(&mut host, &error, outcomes)));
                        continue;
                    }
                };
                let result = finish_mutation(result, &mut host, outcomes);
                if result.is_ok() {
                    let session = host.as_mut().unwrap();
                    session.sink = Some(sink);
                    session.effective = effective.map(|config| (config, expected_codec));
                }
                let _ = reply.send(result.map(|_| ()));
            }
            Ok(Command::Save(reply)) => {
                let result = save(&mut host, organize_by_game, outcomes);
                let _ = reply.send(result);
            }
            Ok(Command::Stop(reply)) => {
                stop(&mut host, organize_by_game, outcomes);
                let _ = reply.send(());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                stop(&mut host, organize_by_game, outcomes);
                return;
            }
        }
    }
}

fn connect<'a, S: ProcessSpawner>(
    spawner: &mut S,
    host: &'a mut Option<Session<S::Process>>,
) -> io::Result<&'a mut Session<S::Process>> {
    if host.is_none() {
        let mut session = Session::new(spawner.spawn()?);
        // Core always starts a fresh child. Never adopt an existing capture.
        let status = session.status()?;
        if status["lastRequestId"] != 0 || status["replay"]["state"] != "stopped" {
            return Err(invalid("Expected a fresh EngineHost replay session"));
        }
        *host = Some(session);
    }
    Ok(host.as_mut().unwrap())
}

fn save<P: HostProcess>(
    host: &mut Option<Session<P>>,
    organize_by_game: bool,
    outcomes: &EventSink,
) -> Result<(), BackendError> {
    let session = host
        .as_mut()
        .filter(|host| host.sink.is_some())
        .ok_or(BackendError::NotRunning)?;
    // The host retains one save record. Consume it before another mutation
    // can replace it, including when a second save arrives between polls.
    if let Err(error) = session.poll(organize_by_game, outcomes) {
        return Err(lose(host, &error, outcomes));
    }
    if session.pending.is_some() || session.save_fenced {
        return Err(BackendError::Transient("save-pending".into()));
    }
    let result = session.mutate("replay-save", None);
    let id = finish_mutation(result, host, outcomes)?;
    host.as_mut().unwrap().pending = Some(id);
    Ok(())
}

fn stop<P: HostProcess>(
    host: &mut Option<Session<P>>,
    organize_by_game: bool,
    outcomes: &EventSink,
) {
    let Some(mut session) = host.take() else {
        return;
    };
    if session.sink.take().is_some() {
        // Even an acknowledged stop failure may have a finalized save to
        // report. An unacknowledged stop fences the pipe completely.
        let result = session.mutate("replay-stop", None);
        match result {
            Ok(reply) => {
                if let Err(error) = reply {
                    outcomes(Event::Failed(error));
                }
                if let Err(error) = session.observe_status(organize_by_game, outcomes, true) {
                    session.report_loss(&error, outcomes);
                    return; // dropping the Windows child closes the job
                }
            }
            Err((id, error)) => {
                session.report_loss(&error, outcomes);
                outcomes(Event::Failed(unknown(id, &error)));
                return;
            }
        }
    }
    session.process.shutdown();
}

type Mutation = Result<Result<i64, BackendError>, (i64, io::Error)>;

fn finish_mutation<P: HostProcess>(
    result: Mutation,
    host: &mut Option<Session<P>>,
    outcomes: &EventSink,
) -> Result<i64, BackendError> {
    match result {
        Ok(reply) => reply,
        Err((id, error)) => {
            lose(host, &error, outcomes);
            Err(unknown(id, &error))
        }
    }
}

fn lose<P: HostProcess>(
    host: &mut Option<Session<P>>,
    reason: &io::Error,
    outcomes: &EventSink,
) -> BackendError {
    if let Some(mut session) = host.take() {
        let error = session.process.failure();
        session.report_loss(reason, outcomes);
        // Drop the job before allowing recovery to spawn a replacement.
        let sink = session.sink.take();
        drop(session);
        if let Some(sink) = sink {
            sink(Event::Failed(error.clone()));
        }
        error
    } else {
        outcomes(Event::Diagnostic(format!("EngineHost: {reason}")));
        BackendError::EngineCrashed { code: -1 }
    }
}

struct Session<P> {
    process: P,
    sink: Option<EventSink>,
    generation: i64,
    last_id: i64,
    last_mutation: i64,
    pending: Option<i64>,
    save_fenced: bool,
    state: Option<String>,
    audio: Option<(AudioPlan, Option<AudioDegradation>)>,
    audio_fallback: Option<String>,
    audio_catalog_revision: Option<u64>,
    audio_caps: AudioCapabilities,
    effective: Option<(Box<EffectiveCapture>, String)>,
}

impl<P: HostProcess> Session<P> {
    fn new(process: P) -> Self {
        Self {
            process,
            sink: None,
            generation: 0,
            last_id: 0,
            last_mutation: 0,
            pending: None,
            save_fenced: false,
            state: None,
            audio: None,
            audio_fallback: None,
            audio_catalog_revision: None,
            audio_caps: AudioCapabilities::default(),
            effective: None,
        }
    }

    fn next_id(&mut self) -> io::Result<i64> {
        self.last_id = self
            .last_id
            .checked_add(1)
            .ok_or_else(|| invalid("EngineHost request IDs exhausted"))?;
        Ok(self.last_id)
    }

    fn mutate(&mut self, command: &str, settings: Option<Value>) -> Mutation {
        let id = self.next_id().map_err(|error| (self.last_id, error))?;
        let mut request = json!({"cmd": command, "id": id, "generation": self.generation});
        if let Some(settings) = settings {
            request["settings"] = settings;
        }
        if request.to_string().len() > super::protocol::MAX_LINE_BYTES {
            return Ok(Err(BackendError::Transient(
                "EngineHost request exceeds 64 KiB".into(),
            )));
        }
        let reply = self
            .process
            .exchange(&request)
            .map_err(|error| (id, error))?;
        let accepted = reply["ev"] == command;
        let generation = if accepted && command == "replay-start" {
            self.generation
                .checked_add(1)
                .ok_or_else(|| (id, invalid("EngineHost generations exhausted")))?
        } else {
            self.generation
        };
        correlate(&reply, id, generation).map_err(|error| (id, error))?;
        if accepted {
            self.generation = generation;
            self.last_mutation = id;
            Ok(Ok(id))
        } else if reply["ev"] == "error" {
            let code = reply["code"]
                .as_str()
                .ok_or_else(|| (id, invalid("Missing EngineHost error code")))?;
            if matches!(
                code,
                "invalid-request-id" | "duplicate-or-old-request" | "stale-generation"
            ) {
                return Err((
                    id,
                    invalid(format!("EngineHost rejected request fence: {code}")),
                ));
            }
            self.last_mutation = id;
            Ok(Err(host_error(&reply)))
        } else {
            Err((id, invalid(format!("Expected EngineHost {command} reply"))))
        }
    }

    fn capabilities(&mut self) -> io::Result<Value> {
        let mut reply = self.process.exchange(&json!({"cmd": "caps"}))?;
        let caps = &reply["caps"];
        if reply["ev"] != "caps" || !caps.is_object() {
            return Err(invalid("Expected EngineHost caps reply"));
        }
        self.audio_caps = audio::capabilities(caps);
        Ok(reply["caps"].take())
    }

    fn audio_catalog(&mut self) -> io::Result<Result<Vec<AudioEntry>, BackendError>> {
        let caps = audio::capabilities(&self.capabilities()?);
        if !caps.endpoints && !caps.applications {
            return Ok(Err(BackendError::Unsupported));
        }
        let id = self.next_id()?;
        let reply = self.process.exchange(&json!({"cmd": "audio-catalog", "id": id}))?;
        correlate(&reply, id, self.generation)?;
        match reply["ev"].as_str() {
            Some("audio-catalog") => Ok(audio::catalog(&reply["entries"], &caps)),
            Some("error") => Ok(Err(host_error(&reply))),
            _ => Err(invalid("Expected EngineHost audio-catalog reply")),
        }
    }

    fn status(&mut self) -> io::Result<Value> {
        let id = self.next_id()?;
        let reply = self.process.exchange(&json!({"cmd": "status", "id": id}))?;
        correlate(&reply, id, self.generation)?;
        if reply["ev"] != "status"
            || reply["pid"] != self.process.identity().0
            || reply["lastRequestId"] != self.last_mutation
            || !reply["replay"].is_object()
        {
            return Err(invalid(
                "Expected EngineHost status for this child and request fence",
            ));
        }
        Ok(reply)
    }

    fn poll(&mut self, organize_by_game: bool, outcomes: &EventSink) -> io::Result<()> {
        self.process.check()?;
        if self.sink.is_some() {
            self.observe_status(organize_by_game, outcomes, false)?;
        }
        Ok(())
    }

    fn observe_status(
        &mut self,
        organize_by_game: bool,
        outcomes: &EventSink,
        stopping: bool,
    ) -> io::Result<()> {
        let reply = self.status()?;
        let replay = &reply["replay"];
        self.observe_save(replay, organize_by_game, outcomes)?;
        let state = replay["state"]
            .as_str()
            .ok_or_else(|| invalid("Missing EngineHost replay state"))?;
        if stopping {
            if state != "stopped" || self.pending.is_some() {
                return Err(invalid("EngineHost did not settle replay on stop"));
            }
            return Ok(());
        }
        match state {
            // libobs can report an inactive encoder while the output starts.
            // The host applies the health grace period and reports faults.
            "active" | "inactive" | "waiting-for-hook" | "paused" => {}
            "faulted" => {
                return Err(io::Error::other(
                    replay["fault"]
                        .as_str()
                        .unwrap_or("EngineHost replay faulted"),
                ));
            }
            _ => {
                return Err(invalid(format!(
                    "Unexpected EngineHost replay state: {state}"
                )))
            }
        }
        if self.state.as_deref() != Some(state) {
            let was_paused = self.state.as_deref() == Some("paused");
            if was_paused != (state == "paused") {
                outcomes(Event::PauseChanged(!was_paused));
            }
            if state == "waiting-for-hook" {
                outcomes(Event::Diagnostic(
                    "Replay is waiting for a game hook".into(),
                ));
            }
            self.state = Some(state.into());
        }
        if let Some((config, expected_codec)) = &mut self.effective {
            let codec = replay["codec"].as_str().filter(|codec| {
                ["h264", "hevc", "av1"].contains(codec)
            });
            if config.config.codec.as_deref() != codec {
                config.config.codec = codec.map(str::to_owned);
                config.adjusted.retain(|&key| key != "codec");
                if codec.is_some_and(|codec| codec != expected_codec) {
                    config.adjusted.push("codec");
                }
                if let Some(sink) = &self.sink {
                    sink(Event::CaptureEffective(Some(config.clone())));
                }
            }
        }
        let audio = effective_audio(replay)?;
        let fallback = replay["audioFallback"].as_str().filter(|code| code.len() <= 64);
        if self.audio.as_ref() != Some(&audio) || self.audio_fallback.as_deref() != fallback {
            let summary = format!("Effective Windows audio plan: {:?}", audio.0);
            outcomes(Event::Diagnostic(summary.chars().take(1000).collect()));
            if let Some(reason) = audio.1 {
                outcomes(Event::AudioDegraded { reason });
            }
            self.audio_fallback = fallback.map(str::to_owned);
            if let Some(sink) = &self.sink {
                sink(Event::AudioPlanChanged { plan: audio.0.clone(), fallback: self.audio_fallback.clone() });
            }
            self.audio = Some(audio);
        }
        if let Some(sink) = &self.sink {
            if self.audio_caps.catalog_changes {
                if let Some(revision) = reply["audioCatalogRevision"].as_u64() {
                    if self.audio_catalog_revision.replace(revision) != Some(revision) {
                        sink(Event::AudioCatalogChanged);
                    }
                }
            }
            if self.audio_caps.meters {
                if let Some(meters) = audio::meters(&replay["audioMeters"]) {
                    sink(Event::AudioMeters(meters));
                }
            }
        }
        Ok(())
    }

    fn observe_save(
        &mut self,
        replay: &Value,
        organize_by_game: bool,
        outcomes: &EventSink,
    ) -> io::Result<()> {
        let Some(id) = self.pending else {
            return Ok(());
        };
        let save = &replay["save"];
        if save["id"] != id {
            return Err(invalid("EngineHost status lost the accepted save record"));
        }
        match save["state"].as_str() {
            Some("pending") => return Ok(()),
            Some("completed") => match finalized_path(save, organize_by_game, outcomes) {
                Ok(path) => outcomes(Event::ClipSaved {
                    path,
                    ts: SystemTime::now(),
                }),
                Err(error) => outcomes(Event::Failed(BackendError::Transient(error.to_string()))),
            },
            Some("failed") => outcomes(Event::Failed(host_error(&save["error"]))),
            Some("unknown-result") => {
                self.save_fenced = true;
                outcomes(Event::Failed(BackendError::UnknownResult {
                    id,
                    reason: host_error(&save["error"]).to_string(),
                }));
            }
            _ => return Err(invalid("Invalid EngineHost save result")),
        }
        self.pending = None;
        Ok(())
    }

    fn report_loss(&mut self, reason: &io::Error, outcomes: &EventSink) {
        if let Some(id) = self.pending.take() {
            outcomes(Event::Failed(unknown(id, reason)));
        }
        outcomes(Event::Diagnostic(format!("EngineHost: {reason}")));
    }
}

fn correlate(reply: &Value, id: i64, generation: i64) -> io::Result<()> {
    if reply["id"] != id || reply["generation"] != generation {
        return Err(invalid(format!(
            "EngineHost reply does not match request {id}, generation {generation}"
        )));
    }
    Ok(())
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

fn unknown(id: i64, reason: &io::Error) -> BackendError {
    BackendError::UnknownResult {
        id,
        reason: reason.to_string(),
    }
}

fn host_error(reply: &Value) -> BackendError {
    let code = reply["code"].as_str().unwrap_or("engine-host-error");
    match code {
        "replay-disabled" => BackendError::NotRunning,
        "unsupported" => BackendError::Unsupported,
        _ => BackendError::Transient(match reply["detail"].as_str() {
            Some(detail) => format!("{code}: {detail}"),
            None => code.into(),
        }),
    }
}

fn apply_audio_plan(settings: &mut Value, audio: &AudioPlan) -> Result<(), BackendError> {
    let AudioPlan::Tracks(tracks) = audio else {
        return Ok(());
    };
    let mut system = false;
    let mut microphone = None;
    let mut applications = Vec::new();
    for track in tracks {
        let number = track.number.get();
        if number > 6 {
            return Err(BackendError::Transient(
                "Windows replay supports tracks 1 through 6".into(),
            ));
        }
        match &track.role {
            TrackRole::System => system = true,
            TrackRole::Microphone => microphone = Some(number),
            TrackRole::Application(app) => {
                applications.push(json!({"executable": app.0, "track": number}))
            }
        }
    }
    settings["audioRoutingMode"] = json!("advanced");
    settings["captureSystemAudio"] = json!(system);
    settings["captureMicrophone"] = json!(microphone.is_some());
    settings["advancedMicrophoneTrack"] = json!(microphone.unwrap_or(1));
    settings["processAudioRoutes"] = json!(applications);
    Ok(())
}

fn effective_audio(replay: &Value) -> io::Result<(AudioPlan, Option<AudioDegradation>)> {
    let audio = &replay["audio"];
    let plan = match audio["mode"].as_str() {
        Some("mixed") => AudioPlan::Mixed,
        Some("tracks") => {
            let tracks = audio["tracks"]
                .as_array()
                .ok_or_else(|| invalid("Missing effective Windows audio tracks"))?;
            AudioPlan::Tracks(
                tracks
                    .iter()
                    .map(|track| {
                        let number = track["number"]
                            .as_u64()
                            .filter(|n| (1..=6).contains(n))
                            .and_then(|n| NonZeroU8::new(n as u8))
                            .ok_or_else(|| invalid("Invalid Windows audio track number"))?;
                        let role = match track["role"].as_str() {
                            Some("system") => TrackRole::System,
                            Some("microphone") => TrackRole::Microphone,
                            Some("application") => TrackRole::Application(AppIdentity(
                                track["executable"]
                                    .as_str()
                                    .ok_or_else(|| invalid("Missing Windows app audio identity"))?
                                    .into(),
                            )),
                            _ => return Err(invalid("Invalid Windows audio track role")),
                        };
                        Ok(AudioTrack { number, role })
                    })
                    .collect::<io::Result<Vec<_>>>()?,
            )
        }
        _ => return Err(invalid("Missing effective Windows audio plan")),
    };
    let reason = match replay["audioFallback"].as_str() {
        Some("NoFreeSystemTrack") => Some(AudioDegradation::TrackLimit { max: 6 }),
        Some("UnsupportedWindowsVersion" | "SourceUnavailable") => {
            Some(AudioDegradation::PerAppUnavailable)
        }
        _ => None,
    };
    Ok((plan, reason))
}

fn finalized_path(
    save: &Value,
    organize_by_game: bool,
    outcomes: &EventSink,
) -> io::Result<PathBuf> {
    let source = PathBuf::from(
        save["path"]
            .as_str()
            .ok_or_else(|| invalid("Missing finalized replay path"))?,
    );
    if !source.is_absolute()
        || !source
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
    {
        return Err(invalid(format!(
            "Finalized replay is unavailable: {}",
            source.display()
        )));
    }
    if organize_by_game {
        if let Some(folder) = save["gameExecutable"].as_str().and_then(game_folder) {
            match route_clip(&source, &folder) {
                Ok(path) => return Ok(path),
                Err(error) => {
                    outcomes(Event::Diagnostic(format!("Replay routing failed: {error}")))
                }
            }
        }
    }
    Ok(source)
}

fn game_folder(executable: &str) -> Option<String> {
    let filename = executable.rsplit(['/', '\\']).next()?;
    let name = Path::new(filename).file_stem()?.to_str()?;
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .take(80)
        .collect();
    let safe = safe.trim_matches([' ', '.']);
    let device = safe.split('.').next()?.to_ascii_uppercase();
    let numbered_device = ["COM", "LPT"].iter().any(|prefix| {
        device.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    if safe.is_empty()
        || numbered_device
        || matches!(device.as_str(), "CON" | "NUL" | "AUX" | "PRN")
    {
        Some("Game".into())
    } else {
        Some(safe.into())
    }
}

fn route_clip(source: &Path, folder: &str) -> io::Result<PathBuf> {
    let parent = source
        .parent()
        .ok_or_else(|| invalid("Missing replay directory"))?;
    let file = source
        .file_name()
        .ok_or_else(|| invalid("Missing replay file name"))?;
    let directory = parent.join(folder);
    std::fs::create_dir_all(&directory)?;
    for index in 1..=100 {
        let destination = if index == 1 {
            directory.join(file)
        } else {
            let mut name = source.file_stem().unwrap_or(file).to_os_string();
            name.push(format!("_{index}"));
            if let Some(extension) = source.extension() {
                name.push(".");
                name.push(extension);
            }
            directory.join(name)
        };
        match move_clip(source, &destination) {
            Ok(()) => return Ok(destination),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "No available replay destination",
    ))
}

#[cfg(windows)]
fn move_clip(source: &Path, destination: &Path) -> io::Result<()> {
    use crate::win_security::wide;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let source = wide(source.as_os_str())?;
    let destination = wide(destination.as_os_str())?;
    // SAFETY: both paths are nul-terminated. Zero flags prohibit replacing
    // an existing file or emulating a cross-volume move with copy and delete.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn move_clip(source: &Path, destination: &Path) -> io::Result<()> {
    // The production adapter runs on Windows. Exercise non-replacing moves
    // over real fixture files on Unix.
    std::fs::hard_link(source, destination)?;
    if let Err(error) = std::fs::remove_file(source) {
        let _ = std::fs::remove_file(destination);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
