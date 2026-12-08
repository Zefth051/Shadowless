use crate::token_store::{PortalSession, RestoreTokenStore};
use contracts::{
    AudioPlan, BackendError, Capabilities, CaptureBackend, CaptureMode, Event, EventSink,
    CaptureCapabilities, CaptureConfig, EffectiveCapture, PermissionKind,
};
use gsr_adapter::GsrBackend;
use std::path::Path;
use std::time::Duration;

type ConfiguredStart<B> = fn(
    &mut PortalBackend<B>, CaptureMode, &AudioPlan, &CaptureConfig,
) -> Result<Option<EffectiveCapture>, BackendError>;

type PortalStart<B> = fn(&mut B, CaptureMode, &AudioPlan, &Path) -> Result<(), BackendError>;

/// Gives a recorder a private handoff file while holding the per-user store
/// lease for the entire lifetime of the recorder session.
pub struct PortalBackend<B: CaptureBackend> {
    backend: B,
    session: Option<PortalSession>,
    store: RestoreTokenStore,
    start: PortalStart<B>,
    configured_start: Option<ConfiguredStart<B>>,
    lock_timeout: Duration,
    sink: Option<EventSink>,
}

impl PortalBackend<GsrBackend> {
    pub fn gsr(backend: GsrBackend, store: RestoreTokenStore, lock_timeout: Duration) -> Self {
        let mut portal = Self::new(
            backend,
            store,
            lock_timeout,
            GsrBackend::start_with_portal_token,
        );
        portal.configured_start = Some(Self::start_gsr);
        portal
    }

    fn start_gsr(
        &mut self, mode: CaptureMode, audio: &AudioPlan, config: &CaptureConfig,
    ) -> Result<Option<EffectiveCapture>, BackendError> {
        let Some(effective) = self.backend.resolve_capture(config) else {
            self.start(mode, audio)?;
            return Ok(None);
        };
        if effective.config.source.as_deref() == Some("portal") {
            self.start_portal(|backend, token| {
                backend.start_resolved(mode, audio, effective, Some(token))
            }).map(Some)
        } else {
            self.backend.start_resolved(mode, audio, effective, None).map(Some)
        }
    }
}

impl<B: CaptureBackend> PortalBackend<B> {
    pub fn new(
        backend: B,
        store: RestoreTokenStore,
        lock_timeout: Duration,
        start: PortalStart<B>,
    ) -> Self {
        Self {
            backend,
            session: None,
            store,
            start,
            configured_start: None,
            lock_timeout,
            sink: None,
        }
    }

    fn start_portal<T>(
        &mut self,
        start: impl FnOnce(&mut B, &Path) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        if self.session.is_some() {
            return Err(BackendError::Transient(
                "Portal session already active".into(),
            ));
        }
        let session = self.store.begin(self.lock_timeout).map_err(|error| {
            BackendError::Transient(format!("Could not open the portal token store: {error}"))
        })?;
        self.session = Some(session);
        let session = self.session.as_ref().unwrap();
        let result = start(&mut self.backend, session.token_file());
        if result.is_ok() {
            self.adopt(session);
        } else {
            self.stop();
        }
        result
    }

    fn adopt(&self, session: &PortalSession) {
        if let Err(error) = session.adopt(&self.store) {
            if let Some(sink) = &self.sink {
                sink(Event::Diagnostic(format!(
                    "Could not persist the portal restore token: {error}"
                )));
            }
        }
    }
}

impl<B: CaptureBackend> CaptureBackend for PortalBackend<B> {
    fn capabilities(&self) -> Capabilities {
        let mut capabilities = self.backend.capabilities();
        if !capabilities
            .needs_permission
            .contains(&PermissionKind::ScreenCastPortal)
        {
            capabilities
                .needs_permission
                .push(PermissionKind::ScreenCastPortal);
        }
        capabilities
    }

    fn start(&mut self, mode: CaptureMode, audio: &AudioPlan) -> Result<(), BackendError> {
        let start = self.start;
        self.start_portal(|backend, token| start(backend, mode, audio, token))
    }

    fn audio_capabilities(&self) -> Result<contracts::AudioCapabilities, BackendError> {
        self.backend.audio_capabilities()
    }

    fn audio_catalog(&self) -> Result<Vec<contracts::AudioEntry>, BackendError> {
        self.backend.audio_catalog()
    }

    fn resolve_audio(&self, requested: &contracts::AudioConfig, caps: &Capabilities) -> contracts::EffectiveAudio {
        self.backend.resolve_audio(requested, caps)
    }

    fn update_audio(&mut self, previous: &contracts::AudioConfig, candidate: &contracts::AudioConfig) -> Result<(), BackendError> {
        self.backend.update_audio(previous, candidate)
    }

    fn capture_capabilities(&self) -> CaptureCapabilities {
        self.backend.capture_capabilities()
    }

    fn start_configured(
        &mut self, mode: CaptureMode, audio: &AudioPlan, config: &CaptureConfig,
    ) -> Result<Option<EffectiveCapture>, BackendError> {
        if let Some(start) = self.configured_start {
            start(self, mode, audio, config)
        } else {
            self.start(mode, audio)?;
            Ok(None)
        }
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        self.backend.save_clip()
    }

    fn recording_position(&mut self) -> Result<Option<contracts::RecordingPosition>, BackendError> {
        self.backend.recording_position()
    }

    fn set_recording(&mut self, on: bool) -> Result<(), BackendError> {
        self.backend.set_recording(on)
    }

    fn set_paused(&mut self, paused: bool) -> Result<(), BackendError> {
        self.backend.set_paused(paused)
    }

    fn stop(&mut self) {
        self.backend.stop();
        if let Some(session) = self.session.take() {
            self.adopt(&session);
        }
    }

    fn events(&mut self, sink: EventSink) {
        self.backend.events(sink.clone());
        self.sink = Some(sink);
    }
}

impl<B: CaptureBackend> Drop for PortalBackend<B> {
    fn drop(&mut self) {
        self.stop();
    }
}
