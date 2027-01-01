//! A dialog temporarily masks overlay visibility. The interactive flag still records shortcut intent.
use super::*;
use contracts::{BackendError, CaptureConfig};

#[derive(Default)]
pub(super) struct Dialog {
    serial: u64,
    pending: Option<Pending>,
    pub(super) recovery: Option<u64>,
}

struct Pending {
    owner: Option<ClientId>,
    awaiting: HashSet<ClientId>,
}

impl Dialog {
    pub(super) fn active(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn owned_by(&self, id: ClientId) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.owner == Some(id))
    }

    fn frame(&self) -> String {
        let serial = if self.active() { self.serial } else { 0 };
        format!(r#"{{"ev":"dialog","serial":"{serial}"}}"#)
    }
}

pub(super) fn busy() -> BackendError {
    BackendError::Transient("A system dialog is already open".into())
}

impl Core {
    pub(super) fn connect_client(&mut self, id: ClientId, client: Client) {
        if client.feed == Feed::Overlay {
            for (index, frame) in self.overlay.snapshot().into_iter().enumerate() {
                // Replay and Recording must remain first for clients of the capture feed.
                if index == 2 && self.dialog.active() {
                    let _ = client.output.try_send(self.dialog.frame());
                }
                let _ = client.output.try_send(frame);
            }
        }
        self.clients.insert(id, client);
    }

    pub(super) fn disconnect_client(&mut self, id: ClientId) {
        self.clients.remove(&id);
        self.media.disconnected(id);
        if self.dialog.owned_by(id) {
            self.end_dialog("cancelled");
        }
    }

    pub(super) fn dialog_input(&mut self, id: ClientId, line: &str) -> bool {
        if line == "dialog-listener" {
            self.clients.get_mut(&id).unwrap().dialog_listener = true;
            self.reply(id, self.dialog.frame());
        } else if let Some(serial) = line.strip_prefix("dialog-ready ") {
            if serial.parse() == Ok(self.dialog.serial) {
                if let Some(pending) = &mut self.dialog.pending {
                    pending.awaiting.remove(&id);
                }
            }
        } else {
            return false;
        }
        true
    }

    pub(super) fn begin_dialog(&mut self, owner: Option<ClientId>) -> Result<(), BackendError> {
        if self.dialog.active() {
            return Err(busy());
        }
        self.dialog.serial = self.dialog.serial.wrapping_add(1).max(1);
        self.dialog.pending = Some(Pending {
            owner,
            awaiting: self
                .clients
                .iter()
                .filter_map(|(&id, client)| client.dialog_listener.then_some(id))
                .collect(),
        });
        self.engine_log.record("system-dialog", "hiding");
        self.broadcast(Feed::Overlay, &self.dialog.frame());
        self.broadcast(Feed::Control, "event portal-select on");
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let Some(pending) = &self.dialog.pending else {
                return Err(BackendError::Transient(
                    "The dialog requester disconnected".into(),
                ));
            };
            if pending.awaiting.is_empty() {
                self.engine_log.record("system-dialog", "hidden");
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let Ok(message) = self.inbox.recv_timeout(deadline - now) else {
                break;
            };
            self.during_dialog(message);
        }
        self.end_dialog("failed");
        Err(BackendError::Transient(
            "Could not hide the overlay for the system dialog".into(),
        ))
    }

    pub(super) fn end_dialog(&mut self, outcome: &str) {
        self.dialog.pending = None;
        self.engine_log.record("system-dialog", outcome);
        self.broadcast(Feed::Overlay, &self.dialog.frame());
        self.broadcast(Feed::Control, &format!("event portal-select off {outcome}"));
    }

    pub(super) fn start_with_dialog(
        &mut self,
        mode: CaptureMode,
        plan: AudioPlan,
        config: CaptureConfig,
    ) -> Result<(), BackendError> {
        self.begin_dialog(None)?;
        let result = self.supervisor.start_with_dialog(mode, plan, config);
        self.finish_capture_dialog(result)
    }

    pub(super) fn recover_with_dialog(&mut self, generation: u64) {
        if self.supervisor.state() != State::Recovering {
            return;
        }
        if self.begin_dialog(None).is_err() {
            let _ = self.supervisor.finish_dialog_recovery(generation, false);
            return;
        }
        let result = self.supervisor.finish_dialog_recovery(generation, true);
        let _ = self.finish_capture_dialog(result);
    }

    fn finish_capture_dialog(
        &mut self,
        result: Result<Receiver<Result<(), BackendError>>, BackendError>,
    ) -> Result<(), BackendError> {
        let result = result.and_then(|started| loop {
            match started.try_recv() {
                Ok(result) => break result,
                Err(mpsc::TryRecvError::Disconnected) => {
                    break Err(BackendError::Transient("capture supervisor stopped".into()));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            if let Ok(message) = self.inbox.recv_timeout(Duration::from_millis(20)) {
                self.during_dialog(message);
            }
        });
        // Reject duplicate operations already queued when the recorder returned.
        for _ in 0..INBOX_QUEUE {
            let Ok(message) = self.inbox.try_recv() else {
                break;
            };
            self.during_dialog(message);
        }
        let outcome = match result {
            Ok(()) => "started",
            Err(BackendError::PermissionRequired(_)) => "cancelled",
            Err(_) => "failed",
        };
        self.end_dialog(outcome);
        result
    }

    /// Only visibility and transport messages may run while the supervisor is busy starting.
    fn during_dialog(&mut self, message: Message) {
        match message {
            Message::Connected(id, client) => self.connect_client(id, client),
            Message::Disconnected(id) => self.disconnect_client(id),
            Message::Shortcut(action) if action == "toggle-overlay" => {
                self.shortcut_action(&action)
            }
            Message::Shortcut(_) => {}
            #[cfg(target_os = "linux")]
            Message::InputEdge {
                generation,
                id,
                down,
            } => self.input_edge(generation, &id, down),
            Message::Line(id, line) => match self.clients.get(&id).map(|client| client.feed) {
                Some(Feed::Overlay) => {
                    self.overlay_input(id, &line);
                }
                Some(Feed::Control)
                    if matches!(
                        line.as_str(),
                        "interactive on" | "interactive off" | "shortcut toggle-overlay"
                    ) =>
                {
                    self.control_input(id, &line);
                }
                Some(Feed::Control)
                    if matches!(
                        line.as_str(),
                        "start"
                            | "start recording"
                            | "start both"
                            | "shortcut toggle-capture"
                            | "dialog begin"
                            | "record on"
                            | "quit"
                            | "quit-if-idle"
                            | "input revoke"
                    ) || line.starts_with("input grant ") =>
                {
                    self.reply(id, format!("err {:?}", busy()));
                }
                Some(Feed::Control) => self.deferred.push_back(Message::Line(id, line)),
                None => {}
            },
            other => self.deferred.push_back(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Picker {
        entered: mpsc::Sender<CaptureMode>,
        finished: Receiver<Result<(), BackendError>>,
    }

    impl CaptureBackend for Picker {
        fn capabilities(&self) -> contracts::Capabilities {
            contracts::Capabilities {
                needs_permission: vec![contracts::PermissionKind::ScreenCastPortal],
                simultaneous_record_and_replay: true,
                ..Default::default()
            }
        }
        fn capture_capabilities(&self) -> contracts::CaptureCapabilities {
            contracts::CaptureCapabilities {
                default_source: Some("portal".into()),
                ..Default::default()
            }
        }
        fn start(&mut self, mode: CaptureMode, _: &AudioPlan) -> Result<(), BackendError> {
            self.entered.send(mode).unwrap();
            self.finished.recv_timeout(Duration::from_secs(3)).unwrap()
        }
        fn save_clip(&mut self) -> Result<(), BackendError> {
            Ok(())
        }
        fn stop(&mut self) {}
        fn events(&mut self, _: contracts::EventSink) {}
    }

    fn client(feed: Feed, dialog_listener: bool) -> (Client, Receiver<String>) {
        let (output, frames) = mpsc::sync_channel(OUTPUT_QUEUE);
        (
            Client { shows_tray: false,
                feed,
                dialog_listener,
                subscribed: false,
                capture_subscribed: false,
                audio_subscribed: false,
                shortcut_capture: 0,
                audio_catalog: None,
                output,
                pending_lines: VecDeque::new(),
                written: mpsc::channel().1,
            },
            frames,
        )
    }

    #[test]
    fn capture_waits_for_all_surfaces_and_services_alt_z_while_the_picker_runs() {
        for (mode, toggle, result) in [
            (CaptureMode::Replay, false, Ok(())),
            (
                CaptureMode::Recording,
                false,
                Err(BackendError::PermissionRequired(
                    contracts::PermissionKind::ScreenCastPortal,
                )),
            ),
            (CaptureMode::RecordingWithReplay, true, Ok(())),
        ] {
            let (entered, launches) = mpsc::channel();
            let (finish, finished) = mpsc::channel();
            let (mut core, inbox) =
                Core::new(Box::new(Picker { entered, finished }), AudioPlan::Mixed).unwrap();
            let (dashboard, first) = client(Feed::Overlay, true);
            let (sidecar, second) = client(Feed::Overlay, true);
            let (requester, replies) = client(Feed::Control, false);
            core.overlay.interactive = true;
            core.clients
                .extend([(1, dashboard), (2, sidecar), (3, requester)]);

            thread::scope(|scope| {
                let start = scope.spawn(|| {
                    if mode == CaptureMode::Recording {
                        core.overlay_action("record-toggle");
                        assert_eq!(core.supervisor.state(), State::Stopped);
                        return;
                    }
                    assert_eq!(core.start_capture_with_layout(mode), result);
                });
                for feed in [&first, &second] {
                    assert_eq!(
                        feed.recv_timeout(Duration::from_secs(2)).unwrap(),
                        r#"{"ev":"dialog","serial":"1"}"#
                    );
                }
                inbox
                    .send(Message::Line(1, "dialog-ready 1".into()))
                    .unwrap();
                inbox
                    .send(Message::Line(2, "dialog-ready 0".into()))
                    .unwrap();
                assert!(launches.recv_timeout(Duration::from_millis(50)).is_err());
                inbox
                    .send(Message::Line(2, "dialog-ready 1".into()))
                    .unwrap();
                assert_eq!(launches.recv_timeout(Duration::from_secs(2)).unwrap(), mode);
                for duplicate in ["start", "dialog begin"] {
                    inbox.send(Message::Line(3, duplicate.into())).unwrap();
                    assert!(replies
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap()
                        .contains("dialog is already open"));
                }
                if toggle {
                    inbox
                        .send(Message::Shortcut("toggle-overlay".into()))
                        .unwrap();
                    assert_eq!(
                        first.recv_timeout(Duration::from_secs(2)).unwrap(),
                        overlay::flag("interactive", false)
                    );
                }
                finish.send(result.clone()).unwrap();
                start.join().unwrap();
            });
            assert_eq!(core.overlay.interactive, !toggle);
            assert!(!core.dialog.active());
            assert!(first
                .try_iter()
                .any(|line| line == r#"{"ev":"dialog","serial":"0"}"#));
        }
    }

    #[test]
    fn a_disconnected_folder_picker_releases_its_lease() {
        let dir = tempfile::tempdir().unwrap();
        let (mut core, _) = Core::new(
            Box::new(crate::MockBackend::new(dir.path().into())),
            AudioPlan::Mixed,
        )
        .unwrap();
        let (owner, _frames) = client(Feed::Control, false);
        core.clients.insert(1, owner);
        core.begin_dialog(Some(1)).unwrap();
        core.disconnect_client(1);
        assert!(!core.dialog.active());
        assert!(core.begin_dialog(Some(2)).is_ok());
    }
}
