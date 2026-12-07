use super::*;
use crate::PortalBackend;
use contracts::{
    AudioPlan, BackendError, Capabilities, CaptureBackend, CaptureMode, EventSink, RecoveryPolicy,
    Supervisor,
};
use std::os::unix::fs::{symlink, DirBuilderExt};
use std::sync::mpsc;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "shadowless-token-tests-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    fn store(&self) -> RestoreTokenStore {
        RestoreTokenStore::open(self.0.join("tokens")).unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn a_crash_before_rename_leaves_the_previous_token() {
    let dir = TempDir::new();
    let store = dir.store();
    store.save("old-token").unwrap();
    let staged = StagedFile::write(&store.directory, b"new-token").unwrap();
    assert_eq!(fs::read(&staged.0).unwrap(), b"new-token");
    // A killed writer drops its file descriptors but leaves its staging name behind.
    std::mem::forget(staged);
    assert_eq!(dir.store().load().unwrap().as_deref(), Some("old-token"));
    store.save("next-token").unwrap();
    assert_eq!(store.load().unwrap().as_deref(), Some("next-token"));
}

#[test]
fn truncated_primary_falls_back_and_preserves_the_backup_on_save() {
    let dir = TempDir::new();
    let store = dir.store();
    store.save("old-token").unwrap();
    store.save("new-token").unwrap();
    for truncated in [b"".as_slice(), b"new-tok"] {
        fs::write(store.directory.join(PRIMARY), truncated).unwrap();
        assert_eq!(store.load().unwrap().as_deref(), Some("old-token"));
    }
    store.save("next-token").unwrap();
    assert_eq!(
        fs::read_to_string(store.directory.join(BACKUP)).unwrap(),
        "old-token"
    );
    assert_eq!(store.load().unwrap().as_deref(), Some("next-token"));
}

#[test]
fn rejects_malformed_tokens_and_adopts_only_valid_gsr_tokens() {
    let dir = TempDir::new();
    let store = dir.store();
    let gsr_file = dir.0.join("gsr-token");
    assert!(!store.adopt_from_gsr(&gsr_file).unwrap());
    store.save("old-token").unwrap();
    for malformed in [
        "abcdefg",
        "bad token",
        "bad/token",
        "valid-token\nsecond-token",
        "töken123",
        &"x".repeat(257),
    ] {
        assert_eq!(
            store.save(malformed).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        fs::write(&gsr_file, malformed).unwrap();
        assert!(!store.adopt_from_gsr(&gsr_file).unwrap());
        assert_eq!(store.load().unwrap().as_deref(), Some("old-token"));
    }
    fs::write(&gsr_file, b"ABC_def-012\n").unwrap();
    assert!(store.adopt_from_gsr(&gsr_file).unwrap());
    assert!(store.adopt_from_gsr(&gsr_file).unwrap());
    assert_eq!(store.load().unwrap().as_deref(), Some("ABC_def-012"));
    assert_eq!(
        fs::read_to_string(store.directory.join(BACKUP)).unwrap(),
        "old-token"
    );
    fs::write(store.directory.join(PRIMARY), b"bad/token").unwrap();
    assert_eq!(store.load().unwrap().as_deref(), Some("old-token"));
}

#[test]
fn directory_and_token_files_are_private() {
    let dir = TempDir::new();
    let store = dir.store();
    store.save("old-token").unwrap();
    store.save("new-token").unwrap();
    let handoff = store.begin(Duration::ZERO).unwrap();
    for (path, mode) in [
        (store.directory.as_path(), 0o700),
        (&store.directory.join(PRIMARY), 0o600),
        (&store.directory.join(BACKUP), 0o600),
        (handoff.token_file(), 0o600),
    ] {
        assert_eq!(fs::symlink_metadata(path).unwrap().mode() & 0o7777, mode);
    }
    drop(handoff);
    let primary = store.directory.join(PRIMARY);
    fs::set_permissions(&primary, Permissions::from_mode(0o644)).unwrap();
    assert_eq!(store.load().unwrap().as_deref(), Some("old-token"));
    fs::remove_file(&primary).unwrap();
    symlink(store.directory.join(BACKUP), &primary).unwrap();
    assert_eq!(store.load().unwrap().as_deref(), Some("old-token"));
    fs::set_permissions(&store.directory, Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        store.load().unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
}

struct FakePortal {
    seen: mpsc::Sender<String>,
    resolving: mpsc::Sender<()>,
    token_file: Option<PathBuf>,
    next_token: &'static str,
}

impl FakePortal {
    fn start_portal(
        &mut self,
        mode: CaptureMode,
        audio: &AudioPlan,
        token_file: &Path,
    ) -> Result<(), BackendError> {
        self.start(mode, audio)?;
        self.seen
            .send(fs::read_to_string(token_file).unwrap())
            .unwrap();
        self.token_file = Some(token_file.to_owned());
        fs::write(token_file, self.next_token).unwrap();
        Ok(())
    }
}

impl CaptureBackend for FakePortal {
    fn capabilities(&self) -> Capabilities {
        self.resolving.send(()).unwrap();
        Capabilities::default()
    }

    fn start(&mut self, _: CaptureMode, _: &AudioPlan) -> Result<(), BackendError> {
        Ok(())
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(token_file) = self.token_file.take() {
            fs::write(token_file, format!("{}-stop", self.next_token)).unwrap();
        }
    }

    fn events(&mut self, _: EventSink) {}
}

#[test]
fn concurrent_portal_starts_wait_for_the_session_and_reload_the_rotated_token() {
    const WAIT: Duration = Duration::from_secs(3);
    let dir = TempDir::new();
    let store = dir.store();
    store.save("first-token").unwrap();
    let (seen, started) = mpsc::channel();
    let (resolving, attempted) = mpsc::channel();
    let supervisor = |next_token| {
        let backend = FakePortal {
            seen: seen.clone(),
            resolving: resolving.clone(),
            token_file: None,
            next_token,
        };
        Supervisor::new(
            PortalBackend::new(backend, dir.store(), WAIT, FakePortal::start_portal),
            RecoveryPolicy {
                max_attempts: 0,
                initial_delay: Duration::ZERO,
                max_delay: Duration::ZERO,
            },
        )
    };
    let first = supervisor("second-token");
    let second = supervisor("third-token");
    first.start(CaptureMode::Replay, AudioPlan::Mixed).unwrap();
    attempted.recv_timeout(WAIT).unwrap();
    assert_eq!(started.recv_timeout(WAIT).unwrap(), "first-token");
    assert_eq!(store.load().unwrap().as_deref(), Some("second-token"));
    assert_eq!(
        store.begin(Duration::ZERO).err().unwrap().kind(),
        ErrorKind::WouldBlock
    );

    let second = thread::spawn(move || {
        second.start(CaptureMode::Replay, AudioPlan::Mixed).unwrap();
        second
    });
    attempted.recv_timeout(WAIT).unwrap();
    assert_eq!(
        started.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    first.stop().unwrap();

    assert_eq!(started.recv_timeout(WAIT).unwrap(), "second-token-stop");
    let second = second.join().unwrap();
    assert_eq!(store.load().unwrap().as_deref(), Some("third-token"));
    second.stop().unwrap();
    assert_eq!(store.load().unwrap().as_deref(), Some("third-token-stop"));
}
