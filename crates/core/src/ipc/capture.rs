use super::{ClientId, Core, Feed, LINE_LIMIT};
use crate::settings::{Settings, CAPTURE_KEYS};
use contracts::{BackendError, CaptureCapabilities, CaptureMode, EffectiveCapture, Range, State};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

#[cfg(target_os = "linux")]
use crate::spool::{self, SpoolSession, State as SpoolState};
#[cfg(target_os = "linux")]
use std::{path::PathBuf, sync::{Arc, Mutex}};
#[cfg(target_os = "linux")]
use std::time::Instant;

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct AudioSpool {
    root: Option<PathBuf>,
    active: Option<SpoolSession>,
    mode: Option<CaptureMode>,
    recording_stop: Option<(PathBuf, Option<u32>, Option<Box<contracts::TerminalInventory>>)>,
    rejected: BTreeSet<PathBuf>,
    scan_roots: BTreeSet<PathBuf>,
    warning: Option<(Option<u64>, u64)>,
    notice_until: Option<Instant>,
    #[cfg(test)]
    pub(super) free_space_override: Option<u64>,
}

#[cfg(target_os = "linux")]
impl contracts::CaptureLaunch for ArcAudioSpool {
    fn prepare(
        &mut self, mode: CaptureMode, caps: &contracts::Capabilities, config: &contracts::CaptureConfig,
    ) -> Result<Option<contracts::AudioSpoolLaunch>, BackendError> {
        if !config.audio.as_ref().is_some_and(|audio| audio.routing == contracts::AudioRouting::Dynamic) {
            return Ok(None);
        }
        let engine = caps.engine_info.as_ref().filter(|info| info.dynamic_problem().is_none())
            .ok_or_else(|| BackendError::Transient("Dynamic audio requires a compatible recorder".into()))?;
        let mut state = self.0.lock().unwrap();
        let root = config.output_root.clone().or_else(|| state.root.clone())
            .ok_or_else(|| BackendError::Transient("Dynamic audio requires a clips directory".into()))?;
        if mode == CaptureMode::Recording {
            state.check_space(&root, config.video_bitrate_kbps);
        }
        let mut session = spool::open_session(&root).map_err(spool_error)?;
        // The recorder appends its own directory and file names below the session (PATH_MAX 4096 there): refuse here,
        // where automatic routing can still fall back to static audio, instead of the recorder failing at launch.
        if session.env_value().as_os_str().len() > SPOOL_PATH_BUDGET {
            return Err(spool_error("the clips folder path is too long for per-app audio"));
        }
        let pin = format!("gsr-contract-v{}", engine.contract_version.expect("compatible contract"));
        session.set_context(&pin, mode).map_err(spool_error)?;
        let path = session.env_value().to_path_buf();
        state.rejected.clear();
        state.active = Some(session);
        state.mode = Some(mode);
        state.recording_stop = None;
        let state = Arc::clone(&self.0);
        let recording = Arc::clone(&state);
        let directory = path.clone();
        Ok(Some(contracts::AudioSpoolLaunch {
            directory: path.clone(),
            finalizing: Arc::new(move || {
                let mut spool = state.lock().unwrap();
                if spool.active.as_ref().is_some_and(|session| session.env_value() == path) {
                    spool.transition(SpoolState::Finalizing);
                }
            }),
            recording_stopped: Arc::new(move |path, streams, inventory| {
                let mut spool = recording.lock().unwrap();
                if spool.active.as_ref().is_some_and(|session| session.env_value() == directory) {
                    spool.recording_stop = Some((path, streams, inventory));
                }
            }),
        }))
    }

    fn started(&mut self) {
        self.0.lock().unwrap().transition(SpoolState::Capturing);
    }

    fn aborted(&mut self) {
        self.0.lock().unwrap().fail();
    }
}

#[cfg(target_os = "linux")]
pub(super) struct ArcAudioSpool(pub(super) Arc<Mutex<AudioSpool>>);

#[cfg(target_os = "linux")]
impl AudioSpool {
    fn check_space(&mut self, clips: &Path, video_kbps: Option<u32>) {
        let free = disk_space(clips).ok().map(|(free, _, _)| free);
        #[cfg(test)]
        let free = self.free_space_override.or(free);
        let needed = spool_space_estimate(video_kbps);
        self.warning = free.is_none_or(|bytes| bytes < needed).then_some((free, needed));
    }

    fn transition(&mut self, next: SpoolState) {
        if let Some(session) = &mut self.active {
            let base = session.manifests().ok().and_then(|manifests| {
                let mut bases = manifests.into_iter().filter_map(|m| m.base);
                bases.next().filter(|_| bases.next().is_none())
            });
            if let Err(error) = session.transition(next, base.as_deref()) {
                shadowless_diagnostics::notice!("Shadowless: could not update the audio spool journal: {error}");
                if base.is_some() {
                    let _ = session.transition(next, None);
                }
            }
        }
    }

    fn fail(&mut self) {
        self.transition(SpoolState::Failed);
        if let Some(session) = self.active.take() {
            self.scan_roots.insert(session.clips_root().to_path_buf());
        }
    }
}

#[cfg(target_os = "linux")]
#[cfg(target_os = "linux")]
const SPOOL_PATH_BUDGET: usize = 4096 - 512;

fn spool_error(error: impl std::fmt::Display) -> BackendError {
    BackendError::Transient(format!("Audio spool: {error}"))
}

#[cfg(target_os = "linux")]
fn spool_space_estimate(video_kbps: Option<u32>) -> u64 {
    // Reserve an initial minute plus a second copy for stream-copy finalization.
    let kbps = u64::from(video_kbps.unwrap_or(0).max(100_000)) + 66 * 512;
    2 * 60 * kbps * 1_000 / 8 + 64 * 1024 * 1024
}

/// Capture settings besides the audio ones that a running capture does not take (see `capture_lock`).
const LOCKED_KEYS: [&str; 9] = [
    "capture_gpu", "capture_method", "capture_source", "codec", "container", "fps", "video_bitrate_kbps", "resolution",
    "replay_storage",
];

/// The audio settings the Windows engine takes while it captures.
const LIVE_AUDIO_KEYS: [&str; 8] = [
    "system_gain", "system_mute", "mic_gain", "mic_mute", "mic_boost_db", "output_device", "input_device", "communications_audio",
];

pub(super) struct ApplyError {
    code: &'static str,
    key: String,
    message: String,
}

impl ApplyError {
    fn new(code: &'static str, key: &str, message: impl Into<String>) -> Self {
        Self {
            code,
            key: key.into(),
            message: message.into(),
        }
    }

    pub(super) fn into_backend(self) -> BackendError {
        BackendError::Transient(self.message)
    }

    fn line(self) -> String {
        format!(
            "err apply {}",
            json!({
                "code": self.code,
                "key": if self.key.len() <= 32 { self.key.as_str() } else { "" },
                "message": self.message.chars().take(512).collect::<String>(),
            })
        )
    }
}

impl Core {
    pub(super) fn capture_input(&mut self, id: ClientId, line: &str) -> bool {
        let mut tokens = line.split_ascii_whitespace();
        let mut result = match tokens.next() {
            Some("apply") => {
                let reply = match tokens
                    .map(|field| field.split_once('='))
                    .collect::<Option<Vec<_>>>()
                {
                    Some(fields) => self.apply_capture(&fields),
                    None => Err(ApplyError::new(
                        "syntax",
                        "",
                        "expected apply key=value ...",
                    )),
                };
                self.reply(id, reply.map_or_else(ApplyError::line, |()| "ok".into()));
                return true;
            }
            Some("capture-caps") => self.supervisor.capture_capabilities().map(|caps| {
                // Adopt a renamed-adapter identity here, on a request the UI itself made, not right after a start:
                // a failed capabilities round trip then can not take a just-started recorder host down with it.
                self.adopt_renamed_gpu(&caps);
                format!("capture-caps {}", capabilities_json(&caps))
            }),
            Some("capture-catalog") => {
                let offset = tokens.next().map_or(Ok(0), str::parse::<usize>);
                match offset {
                    Ok(offset) => self
                        .supervisor
                        .capture_capabilities()
                        .map(|caps| catalog_page(&caps, offset)),
                    Err(_) => Err(BackendError::Transient(
                        "expected a capture catalog offset".into(),
                    )),
                }
            }
            Some("capture-effective") => self
                .supervisor
                .effective_capture()
                .map(|config| format!("capture-effective {}", effective_json(config.as_deref()))),
            Some("capture-storage") => self.capture_storage(),
            Some("capture-settings") => {
                let fields = self.settings.capture_line();
                Ok(if fields.is_empty() {
                    "capture-settings".into()
                } else {
                    format!("capture-settings {fields}")
                })
            }
            _ => return false,
        };
        if tokens.next().is_some() {
            result = Err(BackendError::Transient("unexpected arguments".into()));
        }
        let frame = result.unwrap_or_else(|error| format!("err {error:?}"));
        self.reply(id, frame);
        true
    }

    /// On Windows a capture keeps the settings it started with, except audio levels and devices, so changing the
    /// others meanwhile would only look applied.
    pub(super) fn capture_lock(&self, fields: &[(&str, &str)]) -> Result<(), ApplyError> {
        if !self.native_engine || matches!(self.supervisor.state(), State::Stopped | State::Failed) {
            return Ok(());
        }
        for &(key, value) in fields {
            let fixed = LOCKED_KEYS.contains(&key)
                || crate::settings::AUDIO_KEYS.contains(&key) && !LIVE_AUDIO_KEYS.contains(&key);
            let mut next = self.settings.clone();
            if fixed && next.set(key, value).is_ok() && next != self.settings {
                return Err(ApplyError::new("capture-active", key, "Stop the capture to change Video or Audio settings"));
            }
        }
        Ok(())
    }

    pub(super) fn apply_capture(&mut self, fields: &[(&str, &str)]) -> Result<(), ApplyError> {
        if fields.is_empty() {
            return Err(ApplyError::new(
                "syntax",
                "",
                "expected apply key=value ...",
            ));
        }
        let mut next = self.settings.clone();
        let mut keys = BTreeSet::new();
        for &(key, value) in fields {
            if !CAPTURE_KEYS.contains(&key) {
                return Err(ApplyError::new(
                    "unknown-setting",
                    key,
                    "expected a capture setting",
                ));
            }
            if !keys.insert(key) {
                return Err(ApplyError::new(
                    "duplicate-setting",
                    key,
                    "setting appears twice",
                ));
            }
            next.set(key, value)
                .map_err(|error| ApplyError::new("invalid-value", key, error))?;
        }

        self.capture_lock(fields)?;
        if keys.contains("replay_secs")
            && next.replay_secs != self.settings.replay_secs
            && (self.overlay.replay || self.supervisor.state() == State::Replaying)
        {
            return Err(ApplyError::new(
                "replay-active",
                "replay_secs",
                "Stop Instant Replay before changing buffer duration",
            ));
        }

        let mut output_override_private = self.output_override_private;
        if keys.iter().any(|&key| key != "replay_on_launch") {
            let caps = self
                .supervisor
                .capture_capabilities()
                .map_err(|error| ApplyError::new("capabilities", "", error.to_string()))?;
            for &(key, _) in fields {
                validate(&next, &caps, key)?;
            }
            if keys.contains("output_root") {
                output_override_private = caps.editable_output.then_some(caps.private_output);
            }
        }

        self.persist_settings(&next)
            .map_err(|error| ApplyError::new("persist", "", error.to_string()))?;
        self.settings = next;
        if keys.contains("output_root") {
            self.output_override_private = output_override_private;
            self.refresh_clips_dir();
        }
        if keys.contains("replay_secs") || keys.contains("size_limit_mb") {
            let config = self.overlay_config();
            self.broadcast(Feed::Overlay, &config);
        }
        Ok(())
    }

    /// After a successful start: when the Windows host found the saved GPU through its renamed-hardware fallback
    /// (same vendor/device/subsystem, new name hash), remember the new identity so the setting stays exact.
    pub(super) fn adopt_renamed_gpu(&mut self, caps: &contracts::CaptureCapabilities) {
        let Some(saved) = self.settings.capture_gpu.as_deref() else { return };
        let actual = caps.windows.as_ref().and_then(|w| w.render_adapter_id.clone());
        let Some(updated) = migrated_gpu_identity(saved, actual.as_deref()) else { return };
        let mut next = self.settings.clone();
        next.capture_gpu = Some(updated);
        if self.persist_settings(&next).is_ok() {
            self.settings = next;
        }
    }

    #[cfg(any(windows, test))]
    pub(in crate::ipc) fn prepare_windows_settings(
        path: Option<&Path>,
    ) -> io::Result<Option<crate::settings::SettingsProfile>> {
        let Some(path) = path else { return Ok(None) };
        let prepare = || {
            std::fs::create_dir_all(path.parent().expect("profile path has a parent"))?;
            let profile = Settings::lock_profile(path)?;
            // An existing writable lock file does not prove we can create files in the directory.
            drop(Settings::default().stage(&profile.path)?);
            Ok(profile)
        };
        prepare().map(Some).map_err(|error: io::Error| {
            io::Error::new(
                error.kind(),
                format!("Cannot use the settings directory for {}: {error}", path.display()),
            )
        })
    }

    pub(super) fn persist_settings(&self, settings: &Settings) -> io::Result<()> {
        self.stage_settings(settings)?.map_or(Ok(()), crate::settings::StagedSettings::commit)
    }

    pub(super) fn stage_settings(&self, settings: &Settings) -> io::Result<Option<crate::settings::StagedSettings>> {
        // Keep the legacy settings reply usable even after several encoded paths are persisted.
        if "settings ".len() + settings.line().len() >= LINE_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "settings exceed the protocol line limit",
            ));
        }
        self.settings_path.as_deref().map(|path| settings.stage(path)).transpose()
    }

    pub(super) fn start_capture(&mut self, mode: CaptureMode) -> Result<(), BackendError> {
        self.refresh_clips_dir();
        #[cfg(target_os = "linux")]
        { self.audio_spool.lock().unwrap().root.clone_from(&self.clips_dir); }
        let mut config = self.settings.requested_capture();
        config.output_root.clone_from(&self.output_override);
        let mut audio = self.settings.capture_audio(&self.audio, self.advanced_app_audio);
        let caps = self.supervisor.capabilities()?;
        if self.advanced_app_audio && caps.engine_info.is_some() {
            audio.apps.selected_game = self.game_detector.as_ref().and_then(|detect| detect());
        }
        let plan = audio.plan.clone();
        config.audio = Some(audio);
        // A saved token can be stale or rejected. Check the effective source, since GSR may fall back to the portal.
        let picker = if caps.needs_permission.contains(&contracts::PermissionKind::ScreenCastPortal) {
            let capture = self.supervisor.capture_capabilities()?;
            config.source.as_deref().filter(|source| capture.supports_source(source))
                .or(capture.default_source.as_deref()) == Some("portal")
        } else {
            false
        };
        let result = if picker {
            self.start_with_dialog(mode, plan, config)
        } else {
            self.supervisor.start_configured(mode, plan, config)
        };
        if let Err(error) = &result {
            let health = crate::health::classify(error);
            if health.stage.is_some() {
                self.broadcast(Feed::Control, &format!("event capture-health {}", crate::health::event_json(&health)));
            }
        }
        #[cfg(target_os = "linux")]
        self.publish_spool_status();
        result
    }

    pub(super) fn stop_capture(&mut self) -> Result<(), BackendError> {
        #[cfg(target_os = "linux")]
        let root = {
            let mut spool = self.audio_spool.lock().unwrap();
            spool.transition(SpoolState::Stopping);
            spool.active.as_ref().map(|session| session.clips_root().to_path_buf())
        };
        let result = self.supervisor.stop_with_events();
        #[cfg(target_os = "linux")]
        let result = self.finish_audio_spool(result);
        #[cfg(target_os = "linux")]
        {
            if let Some(root) = root.or_else(|| self.clips_dir.clone()) {
                self.audio_spool.lock().unwrap().scan_roots.insert(root);
            }
            self.publish_spool_status();
        }
        for event in result? {
            self.publish_backend(event);
        }
        self.finish_marked_recordings();
        self.refresh_clips_dir();
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn spool_transition(&self, state: SpoolState) {
        self.audio_spool.lock().unwrap().transition(state);
    }

    #[cfg(target_os = "linux")]
    pub(super) fn has_simultaneous_spool(&self) -> bool {
        let spool = self.audio_spool.lock().unwrap();
        spool.active.is_some() && spool.mode == Some(CaptureMode::RecordingWithReplay)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn check_replay_recording_space(&mut self) {
        let bitrate = self.supervisor.effective_capture().ok().flatten()
            .and_then(|capture| capture.config.video_bitrate_kbps)
            .or(self.settings.video_bitrate_kbps);
        {
            let mut spool = self.audio_spool.lock().unwrap();
            if let Some(root) = spool.active.as_ref().map(|session| session.clips_root().to_path_buf()) {
                spool.check_space(&root, bitrate);
            }
        }
        self.publish_spool_status();
    }

    #[cfg(target_os = "linux")]
    pub(super) fn finish_spool_recording(&mut self) -> Result<(), BackendError> {
        let proof = {
            let mut spool = self.audio_spool.lock().unwrap();
            let directory = spool.active.as_ref().map(|session| session.env_value().to_path_buf());
            directory.zip(spool.recording_stop.take())
        };
        let result = match proof {
            Some((directory, (path, streams, inventory))) => self.verify_spool_recording(&directory, &path, streams, inventory.as_deref()),
            None => Err(spool_error("The recorder did not confirm audio finalization")),
        };
        match result {
            Ok(()) => {
                self.spool_transition(SpoolState::Capturing);
                Ok(())
            }
            Err(error) => {
                self.spool_transition(SpoolState::Failed);
                self.notify_audio_finalize_failure(&error);
                Err(error)
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn observe_active_spool(&mut self) {
        let spool = self.audio_spool.lock().unwrap();
        if let (Some(audio), Some(session)) = (&mut self.observed_audio, &spool.active) {
            audio.event(contracts::DynamicAudioEvent::SpoolOpened(session.env_value().to_path_buf()));
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn unverified_spool_recording(&self, path: &Path) -> bool {
        self.audio_spool.lock().unwrap().rejected.remove(path)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn publish_spool_status(&mut self) {
        let (warning, roots) = {
            let mut state = self.audio_spool.lock().unwrap();
            (state.warning.take(), std::mem::take(&mut state.scan_roots))
        };
        if let Some((free, needed)) = warning {
            let title = "Check free space for audio finalization";
            let action = "Free up space on the clips drive before finishing the recording.";
            let detail = free.map_or_else(|| "Available space could not be checked.".into(), |free| {
                format!("{} MiB available, {} MiB estimated for the first minute.", free / (1024 * 1024), needed.div_ceil(1024 * 1024))
            });
            let health = json!({"kind":"audio-spool-space","title":title,"action":action,"detail":detail});
            self.broadcast(Feed::Control, &format!("event capture-health {health}"));
            self.spool_toast("device", title, action);
        }
        for root in roots {
            self.scan_audio_spool(&root);
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn scan_audio_spool(&mut self, root: &Path) {
        match spool::scan(root) {
            Ok(rows) => self.recovery_events(rows.iter().any(|row| row.class != spool::Class::NothingToRecover), false),
            Err(error) => shadowless_diagnostics::notice!("Shadowless: audio spool scan: {error}"),
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn notify_audio_finalize_failure(&mut self, error: &BackendError) {
        let detail = crate::health::redact(&error.to_string());
        self.broadcast(Feed::Control, &format!("event audio-finalization-failed {}", json!({"reason": detail})));
        self.spool_toast(
            "error", "Audio finalization could not be verified", "The recording and audio sources were kept.",
        );
    }

    #[cfg(target_os = "linux")]
    fn spool_toast(&mut self, kind: &str, title: &str, detail: &str) {
        self.audio_spool.lock().unwrap().notice_until = Some(Instant::now() + super::TOAST_DURATION);
        self.overlay_toast(kind, title, detail);
    }

    pub(super) fn capture_state_toast(&mut self, kind: &str, title: &str, detail: &str) {
        #[cfg(target_os = "linux")]
        if self.audio_spool.lock().unwrap().notice_until.is_some_and(|until| until > Instant::now()) {
            return;
        }
        self.overlay_toast(kind, title, detail);
    }

    #[cfg(target_os = "linux")]
    fn verify_spool_recording(
        &mut self, directory: &Path, path: &Path, streams: Option<u32>, inventory: Option<&contracts::TerminalInventory>,
    ) -> Result<(), BackendError> {
        if let Some(audio) = &mut self.observed_audio {
            audio.snapshot_manifests();
        }
        let mut spool = self.audio_spool.lock().unwrap();
        let result = (|| {
            let session = spool.active.as_mut().filter(|session| session.env_value() == directory)
                .ok_or_else(|| spool_error("Finalization belongs to a different recording session"))?;
            let streams = streams.ok_or_else(|| spool_error("The recorder did not confirm audio finalization"))?;
            session.verify_engine_recording(path, streams, inventory, &self.media.tools).map_err(spool_error)
        })();
        if let Err(error) = result {
            spool.rejected.insert(path.to_path_buf());
            return Err(error);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn finish_audio_spool(&mut self, result: Result<Vec<contracts::Event>, BackendError>) -> Result<Vec<contracts::Event>, BackendError> {
        let was_active = self.audio_spool.lock().unwrap().active.is_some();
        let mut events = Vec::new();
        let result = result.and_then(|terminal| {
            events = terminal;
            self.spool_transition(SpoolState::Finalizing);
            let mut verification_failure = None;
            let mut verified = false;
            for event in &events {
                if let contracts::Event::AudioRecordingCommitted { spool, path, streams, inventory } = event {
                    match self.verify_spool_recording(spool, path, *streams, inventory.as_deref()) {
                        Ok(()) => verified = true,
                        Err(error) => { verification_failure.get_or_insert(error); }
                    }
                }
            }
            if let Some(error) = verification_failure {
                return Err(error);
            }
            let mut spool = self.audio_spool.lock().unwrap();
            if let Some(session) = &spool.active {
                session.finish_engine_stop(verified).map_err(spool_error)?;
                spool.active = None;
            }
            Ok(())
        });
        // The matching manifests have already been snapshotted for the layout worker.
        events.retain(|event| !matches!(event, contracts::Event::AudioRecordingCommitted { .. }));
        if let Err(error) = result {
            self.audio_spool.lock().unwrap().fail();
            for event in events {
                self.publish_backend(event);
            }
            if was_active {
                self.notify_audio_finalize_failure(&error);
            }
            return Err(error);
        }
        Ok(events)
    }

    pub(super) fn refresh_clips_dir(&mut self) {
        if matches!(self.supervisor.state(), State::Stopped | State::Failed) {
            self.output_override = self
                .output_override_private
                .zip(self.settings.output_root.as_deref())
                .and_then(|(private, path)| resolve_stored_output(path, private).ok());
            let root = self.output_override.clone()
                .or_else(|| self.default_clips_dir.clone());
            if self.clips_dir != root {
                self.clips_dir = root;
                // Remember every output folder used, so orphaned spools there are still found after switching away and restarting.
                #[cfg(target_os = "linux")]
                if let Err(error) = self.journal_spool_output_root() {
                    shadowless_diagnostics::notice!("Shadowless: spool output roots journal: {error}");
                }
                self.broadcast(Feed::Control, "event library-changed");
            }
        }
    }

    pub(super) fn load_output_policy(&mut self) {
        if self.settings.output_root.is_some() {
            if let Ok(caps) = self.supervisor.capture_capabilities() {
                self.output_override_private = caps.editable_output.then_some(caps.private_output);
            }
            self.refresh_clips_dir();
        }
    }

    fn capture_storage(&self) -> Result<String, BackendError> {
        let root = self.clips_dir.as_deref().ok_or(BackendError::Unsupported)?;
        let volume = root.ancestors().find(|dir| dir.is_dir()).unwrap_or(root);
        let (free, used, total) =
            disk_space(volume).map_err(|error| BackendError::Transient(error.to_string()))?;
        Ok(format!(
            "capture-storage {}",
            json!({
                "root": root.to_string_lossy(),
                "free_bytes": free,
                "used_bytes": used,
                "total_bytes": total,
            })
        ))
    }
}

fn validate(settings: &Settings, caps: &CaptureCapabilities, key: &str) -> Result<(), ApplyError> {
    let unsupported = || {
        ApplyError::new(
            "unsupported",
            key,
            "the backend did not advertise this choice",
        )
    };
    let range = || {
        ApplyError::new(
            "out-of-range",
            key,
            "value is outside the backend's advertised options",
        )
    };
    let within = |value: u32, limits: Option<Range>, choices: &[u32]| {
        let limits = limits.ok_or_else(unsupported)?;
        if limits.contains(value) && (choices.is_empty() || choices.contains(&value)) {
            Ok(())
        } else {
            Err(range())
        }
    };
    match key {
        "capture_source"
            if settings
                .capture_source
                .as_deref()
                .is_some_and(|v| !caps.supports_source(v)) =>
        {
            Err(unsupported())
        }
        // Windows-only choices: the backend must advertise the adapter (selectable, unambiguous) or the method.
        "capture_gpu" if settings.capture_gpu.is_some() => {
            let id = settings.capture_gpu.as_deref().unwrap_or_default();
            match &caps.windows {
                Some(w) if w.gpus.iter().any(|g| g.selectable && g.id == id) => Ok(()),
                _ => Err(unsupported()),
            }
        }
        "capture_method" if settings.capture_method.is_some() => {
            let method = settings.capture_method.as_deref().unwrap_or_default();
            match &caps.windows {
                Some(w) if w.capture_methods.iter().any(|m| m == method) => Ok(()),
                _ => Err(unsupported()),
            }
        }
        "codec"
            if settings
                .codec
                .as_ref()
                .is_some_and(|v| !caps.codecs.contains(v)) =>
        {
            Err(unsupported())
        }
        "container"
            if settings
                .container
                .as_ref()
                .is_some_and(|v| !caps.containers.contains(v)) =>
        {
            Err(unsupported())
        }
        "fps" => within(settings.fps.unwrap(), caps.fps, &caps.fps_values),
        "replay_secs" => within(
            settings.replay_secs.unwrap(),
            caps.replay_secs,
            &caps.replay_secs_values,
        ),
        "replay_storage" => {
            if !matches!(settings.replay_storage.as_deref(), Some("disk" | "ram") | None) {
                Err(range())
            } else {
                Ok(())
            }
        }
        "video_bitrate_kbps" => {
            let kbps = settings.video_bitrate_kbps.unwrap();
            within(kbps, caps.video_bitrate_kbps, &[])?;
            if kbps % caps.video_bitrate_step.max(1) != 0 {
                Err(range())
            } else {
                Ok(())
            }
        }
        "resolution"
            if settings
                .resolution
                .is_some_and(|v| !caps.supports_resolution(v)) =>
        {
            if caps.dimensions.is_none() && caps.resolutions.is_empty() {
                Err(unsupported())
            } else {
                Err(range())
            }
        }
        "output_root" if settings.output_root.is_some() => {
            if !caps.editable_output {
                return Err(unsupported());
            }
            let root = settings.output_root.as_deref().unwrap();
            validate_directory(root, caps.private_output).map_err(|error| {
                // Say WHICH folder and why, without the raw "(os error N)" suffix (users read this next to the field).
                let reason = error.to_string();
                let reason = reason.split(" (os error").next().unwrap_or(&reason);
                let message = if reason.contains(&*root.to_string_lossy()) { reason.to_owned() } else { format!("{}: {reason}", root.display()) };
                ApplyError::new("output-unavailable", key, message)
            })
        }
        "size_limit_mb" if !caps.size_limit_mb.is_empty() => {
            let mb = settings.look["size_limit_mb"].parse().unwrap();
            if caps.size_limit_mb.contains(&mb) {
                Ok(())
            } else {
                Err(range())
            }
        }
        _ => Ok(()),
    }
}

fn resolve_stored_output(path: &Path, private: bool) -> io::Result<std::path::PathBuf> {
    // A migrated symlink can be dangling at import time. Use the validated target once it returns.
    let root = if crate::library::is_link(&std::fs::symlink_metadata(path)?) {
        path.canonicalize()?
    } else {
        path.to_owned()
    };
    validate_directory(&root, private)?;
    Ok(root)
}

fn validate_directory(root: &Path, private: bool) -> io::Result<()> {
    // Reject a symlink at the leaf even when a trailing separator or "." was supplied.
    let root: std::path::PathBuf = root.components().collect();
    #[cfg(unix)]
    if private {
        // A user-chosen folder, not Core's own runtime state: see `open_user_output_directory` for what is (and is not) required.
        crate::open_user_output_directory(&root)?;
    }
    let _ = private;
    let meta = std::fs::symlink_metadata(&root)?;
    if !meta.is_dir() || crate::library::is_link(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "output_root must be an existing directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(root.as_os_str().as_bytes())?;
        if unsafe {
            libc::faccessat(
                libc::AT_FDCWD,
                path.as_ptr(),
                libc::R_OK | libc::W_OK | libc::X_OK,
                libc::AT_EACCESS,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ADD_FILE, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY,
        };
        std::fs::OpenOptions::new()
            .access_mode(FILE_ADD_FILE | FILE_LIST_DIRECTORY)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(root)?;
    }
    Ok(())
}

#[cfg(unix)]
fn disk_space(root: &Path) -> io::Result<(u64, u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(root.as_os_str().as_bytes())?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    let bytes = |blocks| u64::from(stats.f_frsize).saturating_mul(u64::from(blocks));
    Ok((
        bytes(stats.f_bavail),
        bytes(stats.f_blocks.saturating_sub(stats.f_bfree)),
        bytes(stats.f_blocks),
    ))
}

#[cfg(windows)]
fn disk_space(root: &Path) -> io::Result<(u64, u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let root: Vec<_> = root.as_os_str().encode_wide().chain([0]).collect();
    let (mut free, mut total, mut total_free) = (0, 0u64, 0u64);
    if unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut free, &mut total, &mut total_free) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((free, total.saturating_sub(total_free), total))
}

fn capabilities_json(caps: &CaptureCapabilities) -> Value {
    let range = |range: Option<Range>| range.map(|range| [range.min, range.max]);
    json!({
        "default_source": caps.default_source,
        "monitor_capture_method": caps.monitor_capture_method,
        "sources": caps.sources,
        "codecs": caps.codecs,
        "containers": caps.containers,
        "fps": range(caps.fps),
        "fps_values": caps.fps_values,
        "video_bitrate_kbps": range(caps.video_bitrate_kbps),
        "video_bitrate_step": caps.video_bitrate_step,
        "dimensions": range(caps.dimensions),
        "resolutions": caps.resolutions.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "replay_secs": range(caps.replay_secs),
        "replay_secs_values": caps.replay_secs_values,
        "size_limit_mb_values": caps.size_limit_mb,
        "editable_output": caps.editable_output,
        "private_output": caps.private_output,
        "recording": caps.recording,
        "pause": caps.pause,
        "combined": caps.combined,
        "windows": caps.windows.as_ref().map(windows_json),
    })
}

/// The identity to store when the host resolved `saved` to `actual`: only the name hash may differ. A different
/// vendor, device or subsystem is a different adapter and is never adopted.
fn migrated_gpu_identity(saved: &str, actual: Option<&str>) -> Option<String> {
    let actual = actual?;
    // A host reply is validated like user input: a malformed identity is never persisted.
    if !matches!(crate::settings::parse_gpu(actual), Ok(Some(_))) { return None; }
    let family = |id: &str| id.rfind(':').map(|cut| id[..=cut].to_owned());
    (saved != actual && family(saved).is_some() && family(saved) == family(actual)).then(|| actual.to_owned())
}

fn windows_json(w: &contracts::WindowsCaptureCapabilities) -> Value {
    json!({
        "gpus": w.gpus.iter().map(|g| json!({
            "id": g.id, "name": g.name, "vendor_id": g.vendor_id, "device_id": g.device_id,
            "subsystem_id": g.subsystem_id, "luid": g.luid, "kind": g.kind,
            "owns_displays": g.owns_displays, "selectable": g.selectable,
        })).collect::<Vec<_>>(),
        "capture_methods": w.capture_methods,
        "capture_methods_verified": w.capture_methods_verified,
        "restart_required": {"gpu": w.restart_required.gpu, "capture_method": w.restart_required.capture_method},
        "render_adapter_id": w.render_adapter_id,
        "render_adapter_luid": w.render_adapter_luid,
        "active_capture_method": w.active_capture_method,
        "border_reason": w.border_reason,
        "encoder_device": w.encoder_device,
        "active_encoder": w.active_encoder,
        "encoders": w.encoders.as_ref().map(|list| list.iter().map(|e| json!({"id": e.id, "codec": e.codec, "family": e.family})).collect::<Vec<_>>()),
    })
}

fn catalog_page(caps: &CaptureCapabilities, offset: usize) -> String {
    let monitors = caps.monitors.iter().map(|m| {
        json!({
            "kind": "monitor", "id": m.id, "name": m.name, "width": m.resolution.width,
            "height": m.resolution.height, "primary": m.primary, "selectable": m.selectable,
        })
    });
    let gpus = caps
        .gpus
        .iter()
        .map(|g| json!({"kind": "gpu", "id": g.id, "name": g.name}));
    let encoders = caps
        .encoders
        .iter()
        .map(|id| json!({"kind": "encoder", "id": id}));
    let entries = monitors.chain(gpus).chain(encoders);
    let total = caps.monitors.len() + caps.gpus.len() + caps.encoders.len();
    let mut page = Vec::new();
    let mut bytes = 0;
    for entry in entries.skip(offset) {
        let len = entry.to_string().len() + 1;
        if bytes + len > LINE_LIMIT - 128 {
            if page.is_empty() {
                return "err capture catalog entry exceeds the protocol line limit".into();
            }
            break;
        }
        bytes += len;
        page.push(entry);
    }
    let next = offset.saturating_add(page.len());
    format!(
        "capture-catalog {}",
        json!({ "total": total, "next": (next < total).then_some(next), "entries": page })
    )
}

pub(super) fn effective_json(effective: Option<&EffectiveCapture>) -> Value {
    let Some(effective) = effective else {
        return Value::Null;
    };
    let config = &effective.config;
    json!({
        "capture_source": config.source,
        "capture_gpu": config.gpu,
        "capture_method": config.capture_method,
        "codec": config.codec,
        "container": config.container,
        "fps": config.fps,
        "video_bitrate_kbps": config.video_bitrate_kbps,
        "resolution": config.resolution.map(|v| v.to_string()),
        "replay_secs": config.replay_secs,
        "replay_storage": config.replay_storage,
        "size_limit_mb": config.size_limit_mb,
        "output_root": config.output_root.as_ref().map(|p| p.to_string_lossy()),
        "adjusted": effective.adjusted,
    })
}

pub(super) fn bounded_frame(frame: String) -> String {
    if frame.len() < LINE_LIMIT {
        frame
    } else {
        "err response exceeds the protocol line limit".into()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_renamed_adapter_refreshes_the_saved_identity_but_a_different_one_never_does() {
        let old = format!("pci:10de:1f82:00001043:{}", "a".repeat(64));
        let renamed = format!("pci:10de:1f82:00001043:{}", "b".repeat(64));
        let other_subsystem = format!("pci:10de:1f82:00001044:{}", "b".repeat(64));
        let other_device = format!("pci:10de:2504:00001043:{}", "b".repeat(64));
        assert_eq!(super::migrated_gpu_identity(&old, Some(&renamed)), Some(renamed.clone()));
        assert_eq!(super::migrated_gpu_identity(&old, Some(&old)), None);
        assert_eq!(super::migrated_gpu_identity(&old, Some(&other_subsystem)), None);
        assert_eq!(super::migrated_gpu_identity(&old, Some(&other_device)), None);
        assert_eq!(super::migrated_gpu_identity(&old, None), None);
        assert_eq!(super::migrated_gpu_identity("garbage", Some(&renamed)), None);
    }

    use super::*;
    use contracts::{Monitor, Resolution};

    #[test]
    fn a_running_native_capture_keeps_its_video_and_audio_settings() {
        let (mut core, _inbox) = Core::new(
            Box::new(crate::MockBackend::new(std::env::temp_dir())), contracts::AudioPlan::Mixed,
        ).unwrap();
        let locked = |core: &Core, field| core.capture_lock(&[field]).is_err();
        core.supervisor.start(CaptureMode::Replay, contracts::AudioPlan::Mixed).unwrap();
        assert!(!locked(&core, ("fps", "30")), "only the Windows engine");
        core.native_engine = true;
        for field in [("fps", "30"), ("codec", "hevc"), ("video_bitrate_kbps", "50000"), ("replay_storage", "ram"), ("mic_noise_suppression", "on"), ("mic", "off")] {
            assert!(locked(&core, field), "{field:?}");
        }
        assert!(core.change_setting("codec", "hevc").is_err() && core.settings.codec.is_none());
        for field in [("mic_gain", "50"), ("system_mute", "on"), ("output_device", "speakers")] {
            assert!(!locked(&core, field), "{field:?}");
        }
        assert!(!locked(&core, ("replay_on_launch", "on")) && !locked(&core, ("size_limit_mb", "50")));
        core.settings.set("fps", "30").unwrap();
        assert!(!locked(&core, ("fps", "30")), "saving the same value changes nothing");
        core.supervisor.stop().unwrap();
        assert!(!locked(&core, ("fps", "60")), "free as soon as the stop was answered");
    }

    /// The game in front has to be known before the dashboard or Alt+Tab covers it.
    #[cfg(windows)]
    #[test]
    fn a_native_capture_looks_for_the_game_every_few_seconds() {
        use std::sync::{atomic::{AtomicU32, Ordering}, Arc};
        use std::time::{Duration, Instant};
        let looked = Arc::new(AtomicU32::new(0));
        let count = looked.clone();
        let (core, _inbox) = Core::new(
            Box::new(crate::MockBackend::new(std::env::temp_dir())), contracts::AudioPlan::Mixed,
        ).unwrap();
        let mut core = core.with_game_detector(move || { count.fetch_add(1, Ordering::Relaxed); None });
        core.native_engine = true;
        let now = Instant::now();
        assert_eq!(core.poll_game(now), None, "nothing is captured");
        core.supervisor.start(CaptureMode::Replay, contracts::AudioPlan::Mixed).unwrap();
        let next = core.poll_game(now).unwrap();
        assert_eq!(core.poll_game(now + Duration::from_secs(1)), Some(next));
        assert_eq!(looked.load(Ordering::Relaxed), 1);
        core.poll_game(next);
        assert_eq!(looked.load(Ordering::Relaxed), 2);
        core.supervisor.stop().unwrap();
        assert_eq!(core.poll_game(next + Duration::from_secs(60)), None);
    }

    #[test]
    fn capture_catalog_pages_fit_the_line_limit_without_dropping_rows() {
        let caps = CaptureCapabilities {
            monitors: (0..80)
                .map(|i| Monitor {
                    id: format!("DP-{i}"),
                    name: format!("Display {i} {}", "\"".repeat(100)),
                    resolution: Resolution {
                        width: 1920,
                        height: 1080,
                    },
                    primary: (i == 0).then_some(true),
                    selectable: true,
                })
                .collect(),
            encoders: vec!["h264".into()],
            ..Default::default()
        };
        let mut offset = 0;
        let mut rows = Vec::new();
        loop {
            let frame = catalog_page(&caps, offset);
            assert!(frame.len() < LINE_LIMIT);
            let page: Value =
                serde_json::from_str(frame.strip_prefix("capture-catalog ").unwrap()).unwrap();
            assert_eq!(page["total"], 81);
            rows.extend(page["entries"].as_array().unwrap().iter().cloned());
            let Some(next) = page["next"].as_u64() else {
                break;
            };
            assert_eq!(next as usize, rows.len());
            assert!(next as usize > offset);
            offset = next as usize;
        }
        assert_eq!(rows.len(), 81);
        assert_eq!(rows[0]["primary"], true);
        assert_eq!(rows[79]["id"], "DP-79");
        assert_eq!(rows[80]["kind"], "encoder");
    }
}

#[cfg(all(test, unix))]
mod output_dir_tests {
    use super::validate_directory;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_private_output_backend_accepts_a_normal_0755_folder_and_names_the_problem_of_a_rejected_one() {
        let temp = tempfile::tempdir().unwrap();
        let ok = temp.path().join("Mis Vídeos");
        let bad = temp.path().join("world writable");
        for (p, m) in [(&ok, 0o755), (&bad, 0o777)] {
            std::fs::create_dir(p).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        }
        validate_directory(&ok, true).unwrap();
        let message = validate_directory(&bad, true).unwrap_err().to_string();
        assert!(message.contains("writable by everyone") && !message.contains("Transient"), "{message}");
        assert_eq!(std::fs::metadata(&bad).unwrap().permissions().mode() & 0o777, 0o777, "the user's folder is never chmod'ed");
        assert!(validate_directory(&temp.path().join("missing"), true).is_err());
    }
}

#[cfg(test)]
mod windows_settings_tests {
    use super::Core;

    #[test]
    fn windows_settings_directory_error_is_reported_and_can_be_retried() {
        let roaming = tempfile::tempdir().unwrap();
        let directory = roaming.path().join("Shadowless");
        let settings = directory.join("core-settings");
        std::fs::write(&directory, b"blocking directory creation").unwrap();

        let error = Core::prepare_windows_settings(Some(&settings)).err().unwrap();
        assert!(error.to_string().contains(&directory.display().to_string()));
        assert_eq!(std::fs::read(&directory).unwrap(), b"blocking directory creation");

        std::fs::remove_file(&directory).unwrap();
        assert!(Core::prepare_windows_settings(Some(&settings)).unwrap().is_some());
        assert!(directory.is_dir());
        assert!(!settings.exists(), "migration still needs the original settings state");
        assert!(Core::prepare_windows_settings(None).unwrap().is_none());
    }

    #[test]
    fn windows_settings_preflight_rejects_an_unusable_settings_file() {
        let roaming = tempfile::tempdir().unwrap();
        let settings = roaming.path().join("core-settings");
        std::fs::create_dir(&settings).unwrap();
        assert!(Core::prepare_windows_settings(Some(&settings)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn windows_settings_preflight_detects_a_directory_that_allows_only_the_existing_lock() {
        use std::os::unix::fs::PermissionsExt;

        // Root can create files in the read-only fixture.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let roaming = tempfile::tempdir().unwrap();
        let settings = roaming.path().join("core-settings");
        drop(crate::Settings::lock_profile(&settings).unwrap());
        let permissions = std::fs::metadata(roaming.path()).unwrap().permissions();
        std::fs::set_permissions(roaming.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let startup = Core::prepare_windows_settings(Some(&settings));
        std::fs::set_permissions(roaming.path(), permissions).unwrap();

        assert_eq!(startup.err().unwrap().kind(), std::io::ErrorKind::PermissionDenied);
        assert!(Core::prepare_windows_settings(Some(&settings)).unwrap().is_some());
    }
}
