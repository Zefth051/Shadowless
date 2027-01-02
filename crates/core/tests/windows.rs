use shadowless_core_proto::Settings;
#[cfg(windows)]
use shadowless_core_proto::{request, serve, MockBackend, RestoreTokenStore};
#[cfg(windows)]
use std::io;
#[cfg(windows)]
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(windows)]
use std::sync::mpsc;
#[cfg(windows)]
use std::thread;
#[cfg(windows)]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
const WAIT: Duration = Duration::from_secs(5);

#[cfg(windows)]
fn unique_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "shadowless-core-test-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(windows)]
fn command(path: &Path, line: &str) -> String {
    let (path, line) = (path.to_owned(), line.to_owned());
    let (result, done) = mpsc::channel();
    thread::spawn(move || {
        let deadline = Instant::now() + WAIT;
        let reply = loop {
            match request(&path, &line) {
                Err(err) if err.kind() == io::ErrorKind::NotFound && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                reply => break reply,
            }
        };
        let _ = result.send(reply);
    });
    done.recv_timeout(WAIT * 2).unwrap().unwrap()
}

#[cfg(windows)]
#[test]
fn commands_roundtrip_and_a_second_core_cannot_bind() {
    // Never the real profile: a running Shadowless holds its lock.
    let profile = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("SHADOWLESS_SETTINGS", profile.path().join("core-settings")) };
    let endpoint = PathBuf::from(format!(r"\\.\pipe\{}", unique_name()));
    let run = |endpoint: PathBuf| {
        let (result, done) = mpsc::channel();
        thread::spawn(move || {
            let _ = result.send(serve(
                &endpoint,
                Box::new(MockBackend::new(std::env::temp_dir())),
            ));
        });
        done
    };
    let server = run(endpoint.clone());
    assert!(command(&endpoint, "caps").contains("tracks=Some(6)"));
    // An export with many added audio files is longer than other commands, and still gets an answer.
    let long = format!("trim a.mp4 0 1000{}", " add=C:%5Cmusic%5Csound.wav:0:0:-:1:0:0".repeat(200));
    assert!(command(&endpoint, &long).starts_with("err "));
    let second = run(endpoint.clone());
    assert_eq!(
        second.recv_timeout(WAIT).unwrap().unwrap_err().kind(),
        io::ErrorKind::AddrInUse
    );
    assert_eq!(command(&endpoint, "quit"), "bye");
    server.recv_timeout(WAIT).unwrap().unwrap();

    // After shutdown a new Core can claim the same endpoint.
    let restarted = run(endpoint.clone());
    assert_eq!(command(&endpoint, "quit"), "bye");
    restarted.recv_timeout(WAIT).unwrap().unwrap();
}

#[cfg(windows)]
#[test]
fn rotates_tokens_and_recovers_the_backup() {
    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let root = TempDir(std::env::temp_dir().join(unique_name()));
    let directory = root.0.join("tokens");
    let store = RestoreTokenStore::open(&directory).unwrap();
    assert_eq!(store.load().unwrap(), None);
    store.save("previous-token").unwrap();
    store.save("current-token").unwrap();
    assert_eq!(
        RestoreTokenStore::open(&directory)
            .unwrap()
            .load()
            .unwrap()
            .as_deref(),
        Some("current-token")
    );
    std::fs::write(directory.join("restore_token"), b"").unwrap();
    assert_eq!(store.load().unwrap().as_deref(), Some("previous-token"));
}

#[test]
fn shortcuts_survive_replacing_the_settings_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings");

    let mut settings = Settings::load(&path);
    settings.set("shortcut_overlay", "Win%2BSpace").unwrap();
    settings.set("shortcut_save", "Ctrl%2B9").unwrap();
    settings.save(&path).unwrap();

    let mut settings = Settings::load(&path);
    assert_eq!(settings.shortcuts[0].as_deref(), Some("Super+Space"));
    assert_eq!(settings.shortcuts[1].as_deref(), Some("Ctrl+9"));
    settings.set("shortcut_overlay", "default").unwrap();
    settings.set("shortcut_save", "Ctrl%2BF24").unwrap();
    settings.save(&path).unwrap();

    let settings = Settings::load(&path);
    assert_eq!(settings.shortcuts[0], None);
    assert_eq!(settings.shortcuts[1].as_deref(), Some("Ctrl+F24"));
}
