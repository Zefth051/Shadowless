use crate::{backend_io, Adapter, Request};
use contracts::{
    AppAudioPreferences, AudioCapabilities, AudioConfig, AudioEntry, AudioRouting, AudioTrack,
    DynamicAudioEvent, EffectiveAudio, AudioPlan, BackendError, Capabilities, CaptureBackend, CaptureMode, Event, EventSink, TrackRole,
    CaptureCapabilities, CaptureConfig, EffectiveCapture, PermissionKind,
};
use std::{
    cell::{Cell, RefCell},
    fs::{File, Metadata},
    os::{fd::AsRawFd, unix::{fs::MetadataExt, process::CommandExt}},
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::Duration,
};

type CommandFactory = dyn FnMut(CaptureMode, &AudioPlan, &CaptureConfig) -> Result<Command, BackendError> + Send;
type AudioProbe = dyn Fn(bool) -> Result<Vec<AudioEntry>, BackendError> + Send;

type EngineProbe = dyn Fn(&Path) -> contracts::EngineInfo + Send;

struct ProbedRecorder {
    file: File,
    executable: PathBuf,
    before_probe: Metadata,
    /// The pinned inode's bytes when it was opened, read through the held descriptor.
    content: Vec<u8>,
    info: contracts::EngineInfo,
}

/// Larger "recorders" are refused rather than snapshotted (includes embedded DeepFilterNet3_ll model).
const MAX_RECORDER_BYTES: u64 = 96 << 20;

fn pinned_bytes(file: &File) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let len = file.metadata()?.len();
    if len > MAX_RECORDER_BYTES {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "The recorder executable is unexpectedly large"));
    }
    let mut bytes = vec![0; len as usize];
    file.read_exact_at(&mut bytes, 0)?;
    Ok(bytes)
}

impl ProbedRecorder {
    fn open(path: &Path, probe: &EngineProbe) -> Result<Self, BackendError> {
        let file = File::open(path).map_err(backend_io)?;
        let before_probe = file.metadata().map_err(backend_io)?;
        if !before_probe.is_file() {
            return Err(BackendError::Transient("The recorder executable is not a regular file".into()));
        }
        // Use the same open inode for the probe and exec, including if an update
        // replaces the path or retargets its symlink while Core is resident.
        let content = pinned_bytes(&file).map_err(backend_io)?;
        let executable = PathBuf::from(format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd()));
        let info = probe(&executable);
        let recorder = Self { file, executable, before_probe, content, info };
        recorder.check_unchanged()?;
        Ok(recorder)
    }

    fn check_unchanged(&self) -> Result<(), BackendError> {
        let after = self.file.metadata().map_err(backend_io)?;
        let before = &self.before_probe;
        // The pinned inode's bytes catch an in-place rewrite even with size and modification time restored. An
        // update that atomically replaces the path leaves the pinned inode (and its bytes) untouched, so it is fine.
        let identity = |m: &std::fs::Metadata| (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec());
        if identity(&after) != identity(before) || pinned_bytes(&self.file).map_err(backend_io)? != self.content {
            return Err(BackendError::Transient("The recorder changed during launch. Try starting capture again.".into()));
        }
        Ok(())
    }

    /// The configured path still names the pinned inode. After an update replaced the path, a snapshot taken
    /// earlier (for example by a capabilities probe minutes before the start) is stale: re-probe instead.
    fn still_at(&self, path: &Path) -> bool {
        let pinned = (self.before_probe.dev(), self.before_probe.ino());
        std::fs::metadata(path).is_ok_and(|now| (now.dev(), now.ino()) == pinned)
    }

    fn command(&self, original: &Command) -> Command {
        let mut command = Command::new(&self.executable);
        command.arg0("shadowless-gsr");
        command.args(original.get_args());
        for (key, value) in original.get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        if let Some(dir) = original.get_current_dir() {
            command.current_dir(dir);
        }
        command
    }
}

struct AudioDiscovery {
    catalog: Box<AudioProbe>,
    supports_apps: Box<dyn Fn() -> contracts::AppAudioSupport + Send>,
}
type Reply = Sender<Result<(), BackendError>>;

/// What the session worker can be asked to do: save the replay, or forward another request.
enum Job {
    Save(Reply),
    Send(Request, Reply),
    RecordingPosition(Sender<Result<Option<contracts::RecordingPosition>, BackendError>>),
    UpdateApps(AppAudioPreferences, Reply),
    UpdateOverlays(contracts::OverlayScene, Reply),
}

/// A restartable backend. The factory builds a fresh recorder command for the
/// requested mode and resolved audio plan on every launch.
pub struct GsrBackend {
    command: Box<CommandFactory>,
    capabilities: Capabilities,
    audio_discovery: Option<AudioDiscovery>,
    capture_probe: Option<Box<dyn Fn() -> CaptureCapabilities + Send>>,
    group_routing_default: bool,
    dynamic_audio_default: bool,
    engine_probe: Option<(PathBuf, Box<EngineProbe>)>,
    pending_probe: RefCell<Option<Result<ProbedRecorder, BackendError>>>,
    last_engine: RefCell<Option<contracts::EngineInfo>>,
    last_app_support: Cell<Option<contracts::AppAudioSupport>>,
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

    /// Enable the bundled recorder's private PCM level control and catalog.
    pub fn with_audio_discovery(
        mut self,
        probe: impl Fn(bool) -> Result<Vec<AudioEntry>, BackendError> + Send + 'static,
        supports_apps: impl Fn() -> contracts::AppAudioSupport + Send + 'static,
    ) -> Self {
        self.audio_discovery = Some(AudioDiscovery {
            catalog: Box::new(probe),
            supports_apps: Box::new(supports_apps),
        });
        self
    }

    pub fn with_group_routing(mut self, by_default: bool) -> Self {
        self.group_routing_default = by_default;
        self
    }

    pub fn with_dynamic_audio_default(mut self, enabled: bool) -> Self {
        self.dynamic_audio_default = enabled;
        self
    }

    /// The command factory for a managed recorder must use this binary path.
    pub fn with_engine_probe(
        mut self, binary: PathBuf, probe: impl Fn(&Path) -> contracts::EngineInfo + Send + 'static,
    ) -> Self {
        self.engine_probe = Some((binary, Box::new(probe)));
        self
    }

    fn probe_recorder(&self) -> Option<Result<ProbedRecorder, BackendError>> {
        let (path, probe) = self.engine_probe.as_ref()?;
        let result = ProbedRecorder::open(path, probe.as_ref());
        self.last_engine.replace(Some(result.as_ref().map_or_else(
            |_| contracts::EngineInfo::default(), |recorder| recorder.info.clone(),
        )));
        Some(result)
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
            group_routing_default: false,
            dynamic_audio_default: false,
            engine_probe: None,
            pending_probe: RefCell::new(None),
            last_engine: RefCell::new(None),
            last_app_support: Cell::new(None),
            audio_discovery: None,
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
        let pending = self.pending_probe.get_mut().take();
        // The capabilities this start was planned with came from that snapshot. If the configured path no longer
        // names it (an update replaced the engine since), the plan may not fit the new engine: refuse this start;
        // the next one probes the new engine and plans with its capabilities. The old engine never runs.
        if let (Some(Ok(recorder)), Some((path, _))) = (&pending, &self.engine_probe) {
            if !recorder.still_at(path) {
                self.last_engine.replace(None);
                self.last_app_support.set(None);
                return Err(BackendError::Transient("The recorder was updated. Start capture again.".into()));
            }
        }
        let probed = pending.or_else(|| self.probe_recorder()).transpose()?;
        let caps = self.capabilities();
        let engine = caps.engine_info.as_ref();
        let apps = config.audio.as_ref()
            .filter(|audio| audio.routing == AudioRouting::Dynamic).map(|audio| &audio.apps);
        if apps.is_some() {
            if let Some(reason) = engine
                .map_or(Some("DynamicAudioContractMissing"), contracts::EngineInfo::dynamic_problem)
            {
                return Err(BackendError::Transient(format!("Dynamic audio cannot start ({reason}). Select static audio or use a compatible Shadowless recorder.")));
            }
        }
        let mut command = (self.command)(mode, audio, config)?;
        if let Some(recorder) = &probed {
            let (binary, _) = self.engine_probe.as_ref().expect("managed recorder path");
            if command.get_program() != binary.as_os_str() {
                return Err(BackendError::Transient("The recorder command does not use the probed executable".into()));
            }
            recorder.check_unchanged()?;
            command = recorder.command(&command);
        }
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

        let output = config.output_root.as_ref().unwrap_or(&self.output);
        let mut spool = None;
        let managed_spool = contracts::launch_audio_spool();
        if engine.is_some_and(|engine| engine.contract_version == Some(1)) {
            command.env("SHADOWLESS_GSR_PARENT_PID", std::process::id().to_string());
        }
        if let Some(apps) = apps {
            // Dynamic audio only ever writes into a spool Core leased for this launch: Core's lease is what keeps
            // the session from recovery and cleanup until it verified the result.
            let path = managed_spool.as_ref().map(|spool| spool.directory.clone()).ok_or_else(|| {
                BackendError::Transient("Dynamic audio needs Core's spool lease (DynamicAudioLeaseMissing)".into())
            })?;
            command.env("SHADOWLESS_DYNAMIC_AUDIO", "1")
                .env("SHADOWLESS_AUDIO_SPOOL_DIR", &path)
                .env("SHADOWLESS_GAME_AUDIO_APP", apps.selected_game.as_deref().unwrap_or_default());
            spool = Some(path);
        }
        let gain_roles = config.audio.as_ref().map_or_else(Default::default, |audio| crate::audio::gain_roles(audio, engine));
        if let Some(audio) = &config.audio {
            if crate::audio::managed_microphone(audio)
                && engine.is_some_and(|engine| engine.supports_live_gain() || engine.mic_hotplug && engine.contract_version == Some(1))
            {
                command.env("SHADOWLESS_MICROPHONE_SOURCE", audio.input_device.as_deref()
                    .filter(|id| !id.is_empty()).unwrap_or("default_input"));
            }
        }
        if gain_roles.game || gain_roles.music {
            command.env("SHADOWLESS_FOUR_TRACK_AUDIO", "1");
        }
        let live_levels = config.audio.as_ref().filter(|_| gain_roles.any()).map(|audio| &audio.levels);
        let default_scene = contracts::OverlayScene::default();
        let overlays = engine.is_some_and(|info| info.capture_overlays)
            .then(|| config.overlays.as_ref().unwrap_or(&default_scene));
        let mut adapter = Adapter::spawn_configured(
            command, mode, output.clone(), self.command_timeout, live_levels, apps, overlays,
        )?;
        adapter.device_audio = config.audio.as_ref().is_some_and(|audio| audio.routing == AudioRouting::Device);
        adapter.managed_spool = managed_spool;
        // Older engines lack these bits: their sessions keep the v1 evidence rules and are never reported
        // as acknowledged (`audio_ready`) or inventoried (`terminal_inventory`).
        let require_ready = apps.is_some() && engine.is_some_and(|engine| engine.audio_ready);
        adapter.terminal_inventory = apps.is_some() && engine.is_some_and(|engine| engine.terminal_inventory);
        let levels_path = live_levels.map(|_| adapter.recorder.levels_path());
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
        if require_ready {
            let spool = spool.as_deref().ok_or_else(|| BackendError::Transient("Dynamic audio spool is unavailable".into()))?;
            adapter.await_audio_ready(spool, self.startup_timeout)?;
        }
        if let Some(recorder) = &probed {
            recorder.check_unchanged()?;
        }
        let effective = effective.map(|effective| {
            adapter.drain_markers();
            for event in &adapter.events {
                crate::capture::observe_fallback(event, effective);
            }
            effective.clone()
        });
        let (requests, inbox) = mpsc::channel();
        let sink = self.sink.clone();
        if let Some(path) = spool {
            adapter.events.insert(0, Event::DynamicAudio(DynamicAudioEvent::SpoolOpened(path)));
        }
        let app_support = self.last_app_support.take().or_else(|| {
            self.audio_discovery.as_ref().map(|discovery| (discovery.supports_apps)())
        });
        let worker = thread::Builder::new()
            .spawn(move || run_session(adapter, inbox, sink, effective))
            .map_err(backend_io)?;
        self.session = Some(Session { requests, worker, levels_path, gain_roles, app_support });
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
    fn update_overlays(&mut self, scene: &contracts::OverlayScene) -> Result<(), BackendError> {
        self.job(|reply| Job::UpdateOverlays(scene.clone(), reply))
    }
    fn capabilities(&self) -> Capabilities {
        if contracts::probing_capture_launch() {
            self.pending_probe.replace(self.probe_recorder());
        }
        let mut caps = self.capabilities.clone();
        if let Some(engine) = self.last_engine.borrow().as_ref() {
            caps.engine_info = Some(engine.clone());
        }
        caps
    }

    fn capture_capabilities(&self) -> CaptureCapabilities {
        self.capture_probe.as_ref().map(|probe| probe()).unwrap_or_default()
    }

    fn audio_capabilities(&self) -> Result<AudioCapabilities, BackendError> {
        let mut caps = if let Some(discovery) = &self.audio_discovery {
            let support = self.session.as_ref().and_then(|session| session.app_support)
                .unwrap_or_else(|| (discovery.supports_apps)());
            crate::audio::capabilities(self.capabilities(), support)
        } else {
            self.capabilities().into()
        };
        if let Some(session) = &self.session {
            caps.live_gain_roles = Some(session.gain_roles);
            caps.live_levels = session.gain_roles.any();
        }
        Ok(caps)
    }

    fn audio_catalog(&self) -> Result<Vec<AudioEntry>, BackendError> {
        let discovery = self.audio_discovery.as_ref().ok_or(BackendError::Unsupported)?;
        let apps = self.capabilities.per_app_audio && (discovery.supports_apps)() != contracts::AppAudioSupport::Unsupported;
        (discovery.catalog)(apps)
    }

    fn resolve_audio(&self, requested: &AudioConfig, caps: &Capabilities) -> EffectiveAudio {
        use contracts::AppAudioSupport::{Unconfirmed, Unsupported};
        let mut requested = requested.clone();
        let mut audio_caps = AudioCapabilities::from(caps.clone());
        let mut skipped_apps = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        let engine = caps.engine_info.as_ref();
        let default_grouped = self.group_routing_default && requested.routing == AudioRouting::Auto
            && !requested.explicit_routes && !matches!(&requested.plan, AudioPlan::Tracks(tracks)
                if tracks.is_empty() || tracks.iter().any(|track| matches!(track.role, TrackRole::Application(_))));
        let problem = engine.map_or(Some("DynamicAudioContractMissing"), contracts::EngineInfo::dynamic_problem);
        if default_grouped || matches!(requested.routing, AudioRouting::Dynamic | AudioRouting::Static) {
            let (system, mic) = group_sources(&requested);
            let wanted_dynamic = requested.routing == AudioRouting::Dynamic;
            let selected_output = requested.output_device.as_ref().is_some_and(|device| !device.is_empty());
            // As in 0.3's dynamic mode, a selected output never downgrades per-application capture: it covers every
            // output and reports DynamicAudioUsesAllOutputs below.
            let dynamic = system && (wanted_dynamic || default_grouped && self.dynamic_audio_default && problem.is_none());
            if system && default_grouped && self.dynamic_audio_default && !dynamic {
                notes.push("ReducedCapabilityStaticAudio".into());
                notes.extend(problem.map(str::to_owned));
            }
            if dynamic {
                notes.extend(problem.map(str::to_owned));
                if selected_output {
                    notes.push("DynamicAudioUsesAllOutputs".into());
                    requested.output_device = None;
                }
            }
            requested.routing = if dynamic { AudioRouting::Dynamic } else { AudioRouting::Static };
            set_group_tracks(&mut requested, system, mic);
        }
        if let Some(discovery) = &self.audio_discovery {
            let support = (discovery.supports_apps)();
            self.last_app_support.set(Some(support));
            audio_caps = crate::audio::capabilities(caps.clone(), support);
            if let AudioPlan::Tracks(tracks) = &mut requested.plan {
                let has_apps = tracks.iter().any(|track| matches!(track.role, TrackRole::Application(_)));
                match (has_apps, support) {
                    // Confirmed, or an old recorder that cannot say: capture them, report the uncertainty.
                    (true, Unconfirmed) => notes.push("ApplicationAudioUnconfirmed".into()),
                    // Explicitly unavailable: those tracks are skipped. Never replaced by system audio, the other tracks
                    // keep their routing, and the stored settings are untouched.
                    (true, Unsupported) => {
                        for track in tracks.iter() {
                            if let TrackRole::Application(app) = &track.role {
                                skipped_apps.push(app.0.clone());
                            }
                        }
                        tracks.retain(|track| !matches!(track.role, TrackRole::Application(_)));
                        notes.push("ApplicationAudioUnavailable".into());
                    }
                    _ => {}
                }
            }
        }
        let mut effective = requested.resolve(caps, &audio_caps);
        effective.skipped_apps = skipped_apps;
        // Notes come first so a plan degradation unrelated to applications is still reported after them.
        notes.append(&mut effective.fallback);
        effective.fallback = notes;
        if let Some(discovery) = &self.audio_discovery {
            let (system, mic) = crate::audio::enabled_sources(&effective.config);
            if system || mic {
                match (discovery.catalog)(false) {
                    Ok(catalog) => {
                        let recover_mic = engine.is_some_and(|engine| engine.contract_version == Some(1) && engine.mic_hotplug)
                            && crate::audio::managed_microphone(&effective.config);
                        crate::audio::resolve_devices(&mut effective, &catalog, recover_mic);
                    }
                    Err(_) => effective.fallback.push("DeviceCatalogUnavailable".into()),
                }
            }
            if matches!(effective.config.routing, AudioRouting::Dynamic | AudioRouting::Static) {
                let (system, mic) = crate::audio::enabled_sources(&effective.config);
                let system = system || effective.config.routing == AudioRouting::Dynamic;
                set_group_tracks(&mut effective.config, system, mic);
            }
            let (system, mic) = crate::audio::enabled_sources(&effective.config);
            effective.config.system_enabled = Some(system);
            effective.config.mic_enabled = Some(mic);
            crate::audio::resolve_isolation(&mut effective);
            let levels = &mut effective.config.levels;
            levels.system_gain.get_or_insert(100);
            levels.system_mute.get_or_insert(false);
            levels.mic_gain.get_or_insert(100);
            levels.mic_mute.get_or_insert(false);
            levels.mic_boost_db.get_or_insert(0);
            levels.mic_noise_suppression.get_or_insert(false);
            levels.mic_auto_sensitivity.get_or_insert(true);
            levels.mic_sensitivity_db.get_or_insert(-45);
            effective.config.codec.get_or_insert_with(|| "opus".into());
            effective.config.bitrate_kbps.get_or_insert(0);
        }
        let roles = crate::audio::gain_roles(&effective.config, engine);
        crate::audio::report_unavailable_gains(&mut effective, roles);
        effective
    }

    fn update_audio(&mut self, previous: &AudioConfig, candidate: &AudioConfig) -> Result<(), BackendError> {
        let session = self.session.as_ref().ok_or(BackendError::NotRunning)?;
        let path = session.levels_path.as_deref();
        let levels_changed = previous.levels != candidate.levels;
        if levels_changed {
            if let Some(key) = candidate.changed_keys(previous).into_iter().find(|key| !session.gain_roles.supports(key)) {
                return Err(BackendError::Transient(format!("{key} is unsupported by the active recorder audio plan")));
            }
            crate::audio::write_levels(path.ok_or(BackendError::Unsupported)?, &candidate.levels).map_err(backend_io)?;
        }
        if previous.apps != candidate.apps {
            if let Err(error) = self.job(|reply| Job::UpdateApps(candidate.apps.clone(), reply)) {
                if levels_changed {
                    if let Some(path) = path {
                        crate::audio::write_levels(path, &previous.levels)
                            .map_err(|_| BackendError::EngineCrashed { code: -1 })?;
                    }
                }
                return Err(error);
            }
        }
        Ok(())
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
            self.start_session(mode, audio, config, None, None)?;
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

    fn recording_position(&mut self) -> Result<Option<contracts::RecordingPosition>, BackendError> {
        if self.capabilities().engine_info.as_ref().is_some_and(|info| !info.recording_position || info.contract_version != Some(1)) {
            return Ok(None);
        }
        let session = self.session.as_ref().ok_or(BackendError::NotRunning)?;
        let (reply, result) = mpsc::channel();
        session.requests.send(Job::RecordingPosition(reply)).map_err(|_| BackendError::NotRunning)?;
        result.recv().map_err(|_| BackendError::NotRunning)?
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
        let _ = self.stop_finalized();
    }

    fn stop_finalized(&mut self) -> Result<(), BackendError> {
        let events = self.stop_with_events()?;
        if let Some(sink) = &self.sink {
            for event in events { sink(event); }
        }
        Ok(())
    }

    fn stop_with_events(&mut self) -> Result<Vec<Event>, BackendError> {
        let Some(session) = self.session.take() else { return Ok(Vec::new()) };
        drop(session.requests);
        // The worker sends GSR its Stop and returns whether the recording/replay was finalized and its file published.
        session.worker.join().unwrap_or_else(|_| Err(BackendError::Transient("The recorder session ended unexpectedly".into())))
    }
}

fn group_sources(config: &AudioConfig) -> (bool, bool) {
    let (system, mic) = crate::audio::enabled_sources(config);
    (config.system_enabled.unwrap_or(system), config.mic_enabled.unwrap_or(mic))
}

fn set_group_tracks(config: &mut AudioConfig, system: bool, mic: bool) {
    let mut tracks = Vec::new();
    config.track_names.clear();
    for (enabled, role, title) in [
        (mic, TrackRole::Microphone, "Microphone"),
        (system, TrackRole::System, if config.routing == AudioRouting::Dynamic { "PC (other)" } else { "PC" }),
    ] {
        if enabled {
            let number = std::num::NonZeroU8::new(tracks.len() as u8 + 1).unwrap();
            tracks.push(AudioTrack { number, role });
            config.track_names.push((number, title.into()));
        }
    }
    config.plan = AudioPlan::Tracks(tracks);
    config.isolate_apps = false;
    config.system_enabled = Some(system);
    config.mic_enabled = Some(mic);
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
    levels_path: Option<PathBuf>,
    gain_roles: contracts::LiveGainRoles,
    app_support: Option<contracts::AppAudioSupport>,
    requests: Sender<Job>,
    worker: JoinHandle<Result<Vec<Event>, BackendError>>,
}

fn run_session(
    mut adapter: Adapter, inbox: Receiver<Job>, sink: Option<EventSink>,
    mut effective: Option<EffectiveCapture>,
) -> Result<Vec<Event>, BackendError> {
    loop {
        match inbox.recv_timeout(Duration::from_millis(25)) {
            Ok(Job::RecordingPosition(reply)) => {
                let _ = reply.send(adapter.recording_position());
            }
            Ok(Job::Save(reply)) => {
                let _ = reply.send(adapter.send(Request::SaveReplay { seconds: None, restart_replay: None }));
            }
            Ok(Job::Send(request, reply)) => {
                let result = adapter.send(request);
                if request == Request::StopReplayRecording && result.is_ok() {
                    if let Some(spool) = &adapter.managed_spool {
                        adapter.events.retain(|event| match event {
                            Event::AudioRecordingCommitted { path, streams, inventory, .. } => {
                                (spool.recording_stopped)(path.clone(), *streams, inventory.clone());
                                false
                            }
                            _ => true,
                        });
                    }
                }
                let _ = reply.send(result);
            }
            Ok(Job::UpdateApps(apps, reply)) => {
                let _ = reply.send(adapter.recorder.update_apps(&apps).map_err(backend_io));
            }
            Ok(Job::UpdateOverlays(scene, reply)) => {
                let _ = reply.send(adapter.recorder.update_overlays(&scene));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                let stopped = adapter.stop_session();
                if let Err(error) = &stopped {
                    if let Some(sink) = &sink {
                        sink(Event::Diagnostic(error.to_string()));
                    }
                    adapter.events.retain(|event| !matches!(event,
                        Event::AudioRecordingCommitted { .. } | Event::ClipSaved { .. }
                    ));
                    let _ = forward_events(&mut adapter, sink.as_ref(), effective.as_mut());
                }
                return stopped.and_then(|()| adapter.poll_events());
            }
        }
        if forward_events(&mut adapter, sink.as_ref(), effective.as_mut()) {
            return Err(BackendError::NotRunning);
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

#[cfg(test)]
mod pinning_tests {
    use super::*;
    use std::io::{Seek, Write};

    #[test]
    fn an_in_place_rewrite_with_restored_size_and_mtime_is_detected() {
        let dir = std::env::temp_dir().join(format!("gsr-pinning-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("recorder");
        std::fs::write(&path, b"patched engine").unwrap();
        let untouched = ProbedRecorder::open(&path, &|_: &Path| contracts::EngineInfo::default());
        assert!(untouched.is_ok_and(|recorder| recorder.check_unchanged().is_ok()));
        let target = path.clone();
        let rewrite = move |_: &Path| {
            let modified = std::fs::metadata(&target).unwrap().modified().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
            let mut file = std::fs::OpenOptions::new().write(true).open(&target).unwrap();
            file.seek(std::io::SeekFrom::Start(0)).unwrap();
            file.write_all(b"stock   engine").unwrap(); // same size
            file.set_modified(modified).unwrap(); // mtime restored
            contracts::EngineInfo::default()
        };
        let error = ProbedRecorder::open(&path, &rewrite).err().expect("the rewrite is detected");
        assert!(error.to_string().contains("changed during launch"), "{error}");

        // An update that atomically replaces the path keeps the pinned inode intact: the launch proceeds with it.
        std::fs::write(&path, b"patched engine").unwrap();
        let target = path.clone();
        let replace = move |_: &Path| {
            let staged = target.with_extension("new");
            std::fs::write(&staged, b"updated engine v2").unwrap();
            std::fs::rename(&staged, &target).unwrap();
            contracts::EngineInfo::default()
        };
        let recorder = ProbedRecorder::open(&path, &replace).expect("atomic replacement keeps the pinned inode");
        assert!(recorder.check_unchanged().is_ok());
        // ...but the snapshot no longer matches the configured path, so a launch re-probes the new engine.
        assert!(!recorder.still_at(&path), "replaced path is detected");
        let fresh = ProbedRecorder::open(&path, &|_: &Path| contracts::EngineInfo::default()).unwrap();
        assert!(fresh.still_at(&path) && fresh.content == b"updated engine v2");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
