use crate::token_store::{PortalSession, RestoreTokenStore};
use contracts::{
    AudioPlan, BackendError, Capabilities, CaptureBackend, CaptureMode, Event, EventSink,
    PermissionKind,
};
use gsr_adapter::GsrBackend;
use std::path::Path;
use std::time::Duration;

type PortalStart<B> = fn(&mut B, CaptureMode, &AudioPlan, &Path) -> Result<(), BackendError>;

/// Gives a recorder a private handoff file while holding the per-user store
/// lease for the entire lifetime of the recorder session.
pub struct PortalBackend<B: CaptureBackend> {
    backend: B,
    session: Option<PortalSession>,
    store: RestoreTokenStore,
    start: PortalStart<B>,
    lock_timeout: Duration,
    sink: Option<EventSink>,
}

impl PortalBackend<GsrBackend> {
    pub fn gsr(backend: GsrBackend, store: RestoreTokenStore, lock_timeout: Duration) -> Self {
        Self::new(
            backend,
            store,
            lock_timeout,
            GsrBackend::start_with_portal_token,
        )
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
            lock_timeout,
            sink: None,
        }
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
        let result = (self.start)(&mut self.backend, mode, audio, session.token_file());
        if result.is_ok() {
            self.adopt(session);
        } else {
            self.stop();
        }
        result
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        self.backend.save_clip()
    }

    fn set_recording(&mut self, on: bool) -> Result<(), BackendError> {
        self.backend.set_recording(on)
    }

    fn set_paused(&mut self, paused: bool) -> Result<(), BackendError> {
        self.backend.set_paused(paused)
    }

    fn stop(&mut self) {
        if self.session.is_some() {
            self.backend.stop();
            let session = self.session.take().unwrap();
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
