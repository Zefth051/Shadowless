#![cfg(unix)]

use shadowless_core_proto::{overlay_socket_path, request, serve, MockBackend};
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

struct RuntimeDir(PathBuf);

impl RuntimeDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "sl-core-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    fn supports_named_sockets(&self) -> bool {
        let probe = self.0.join("probe.sock");
        match UnixListener::bind(&probe) {
            Ok(_) => {
                fs::remove_file(probe).unwrap();
                true
            }
            Err(err) if err.raw_os_error() == Some(1) => {
                eprintln!("Unix socket bind denied by sandbox ({err}); see IPC socket-pair tests");
                false
            }
            Err(err) => panic!("Unix socket probe failed: {err}"),
        }
    }
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn connect(path: &Path) -> BufReader<UnixStream> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match UnixStream::connect(path) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                return BufReader::new(stream);
            }
            Err(err)
                if Instant::now() < deadline
                    && matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!(
                "Core did not accept a connection at {}: {err}",
                path.display()
            ),
        }
    }
}

fn read(peer: &mut BufReader<UnixStream>) -> String {
    let mut line = String::new();
    assert!(peer.read_line(&mut line).unwrap() > 0, "unexpected EOF");
    line.trim_end().into()
}

#[test]
fn core_survives_ui_close_and_emits_clip_event() {
    let runtime = RuntimeDir::new();
    if !runtime.supports_named_sockets() {
        return;
    }
    let directory = runtime.0.join("private");
    let control = directory.join("core.sock");
    let overlay = overlay_socket_path(&control);
    let server = thread::spawn({
        let control = control.clone();
        move || serve(&control, Box::new(MockBackend::new(std::env::temp_dir()))).unwrap()
    });

    let mut view = connect(&overlay);
    assert_eq!(read(&mut view), r#"{"ev":"replay","on":false}"#);
    assert_eq!(read(&mut view), r#"{"ev":"recording","on":false}"#);
    assert_eq!(read(&mut view), r#"{"ev":"interactive","on":false}"#);
    assert_eq!(read(&mut view), r#"{"ev":"toast-off"}"#);
    for (path, mode) in [(&directory, 0o700), (&control, 0o600), (&overlay, 0o600)] {
        assert_eq!(
            fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777,
            mode
        );
    }
    assert_eq!(request(&control, "save").unwrap(), "err NotRunning");
    assert_eq!(request(&control, "start").unwrap(), "ok");
    assert_eq!(read(&mut view), r#"{"ev":"replay","on":true}"#);
    drop(view);

    // No UI is connected. Replay continues and still accepts saves.
    assert_eq!(request(&control, "save").unwrap(), "ok");
    let mut view = connect(&overlay);
    assert_eq!(read(&mut view), r#"{"ev":"replay","on":true}"#);

    let mut ui = connect(&control);
    ui.get_mut().write_all(b"subscribe\n").unwrap();
    assert_eq!(read(&mut ui), "ok");
    assert_eq!(request(&control, "save").unwrap(), "ok");
    assert!(read(&mut ui).starts_with("event clip "));
    assert!(request(&control, "caps")
        .unwrap()
        .contains("tracks=Some(6)"));
    drop(ui);
    assert_eq!(request(&control, "quit").unwrap(), "bye");
    assert!(server.join().unwrap() >= 3);
    assert!(!control.exists());
    assert!(!overlay.exists());
}

#[test]
fn core_preserves_existing_files_at_socket_paths() {
    let runtime = RuntimeDir::new();
    let socket = runtime.0.join("core.sock");
    fs::write(&socket, b"keep me").unwrap();

    let error = serve(&socket, Box::new(MockBackend::new(runtime.0.clone()))).unwrap_err();

    assert_eq!(fs::read(&socket).unwrap(), b"keep me");
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
}

#[test]
fn core_rejects_a_nonprivate_socket_directory() {
    let runtime = RuntimeDir::new();
    fs::set_permissions(&runtime.0, Permissions::from_mode(0o755)).unwrap();
    let socket = runtime.0.join("core.sock");

    let error = serve(&socket, Box::new(MockBackend::new(runtime.0.clone()))).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("0700"));
    assert!(!socket.exists());
}
