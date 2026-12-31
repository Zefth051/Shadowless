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

#[path = "../../gsr-adapter/tests/support/fake_gsr.rs"]
mod fake_gsr;

const FAKE_GSR_SCRIPT: &str = r#"#!/bin/sh
set -eu
# Core now asks the recorder whether it can capture per-application audio (`--info`) instead of assuming it.
if [ "${1:-}" = "--info" ]; then printf 'section=system_info\nsupports_app_audio|yes\n'; exit 0; fi
while [ "$#" -gt 0 ]; do
    case "$1" in
        -ipc) export SHADOWLESS_FAKE_GSR_SOCKET="$2" ;;
        -o) export SHADOWLESS_FAKE_GSR_OUTPUT="$2" ;;
        -portal-session-token-filepath) export SHADOWLESS_FAKE_GSR_HANDOFF="$2" ;;
        -w) [ "$2" = portal ]; source="$2" ;;
        -restore-portal-session) [ "$2" = yes ]; restore="$2" ;;
        -r) [ "$2" = 17 ]; replay="$2" ;;
        # 0.4.0 device Dual (PC + Microphone) or the gated per-app plan.
        -a) case "$2" in "name:Track 1|app:Firefox"|"name:PC|default_output"|"name:Microphone|default_input") ;; *) exit 1 ;; esac; audio="$2" ;;
        -f|-k|-c|-ac|-ab|-replay-storage|-keyint|-bm|-q|-restart-replay-on-save|-fallback-cpu-encoding) ;;
        *) exit 1 ;;
    esac
    shift 2
done
: "${source:?}" "${restore:?}" "${replay:?}" "${audio:?}"
exec "$SHADOWLESS_FAKE_GSR_TEST" --exact fake_recorder_process --nocapture
"#;

#[test]
fn fake_recorder_process() {
    let Some(socket) = std::env::var_os("SHADOWLESS_FAKE_GSR_SOCKET") else {
        return;
    };
    let output = PathBuf::from(std::env::var_os("SHADOWLESS_FAKE_GSR_OUTPUT").unwrap());
    let handoff = PathBuf::from(std::env::var_os("SHADOWLESS_FAKE_GSR_HANDOFF").unwrap());
    assert_eq!(
        fs::metadata(&handoff).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    assert_eq!(
        fs::metadata(handoff.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o700
    );
    fs::write(handoff, "fake-portal-token").unwrap();
    fake_gsr::run("core-serve", &output, Path::new(&socket), true);
}

#[test]
fn core_serve_gsr_persists_tokens_and_broadcasts_saved_clips() {
    use shadowless_client::{Client, CoreEvent};
    use std::process::{Command, Stdio};

    let runtime = RuntimeDir::new();
    if !runtime.supports_named_sockets() {
        return;
    }
    let control = runtime.0.join("core.sock");
    let clips = runtime.0.join("clips");
    let tokens = runtime.0.join("tokens");
    let executable = runtime.0.join("fake-gsr");
    DirBuilder::new().mode(0o700).create(&clips).unwrap();
    fs::write(&executable, FAKE_GSR_SCRIPT).unwrap();
    fs::set_permissions(&executable, Permissions::from_mode(0o700)).unwrap();

    let launch = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_shadowless-core"));
        command
            .env_clear()
            .env("SHADOWLESS_FAKE_GSR_TEST", std::env::current_exe().unwrap())
            .arg("serve")
            .arg(&control)
            .args(["--backend", "gsr", "--gsr-bin"])
            .arg(&executable)
            .arg("--clips-dir")
            .arg(&clips)
            .arg("--token-dir")
            .arg(&tokens)
            .args(["--audio", "tracks:1=app:Firefox", "--replay-seconds", "17"]);
        command
    };
    let mut server = CoreProcess(launch().spawn().unwrap(), control.clone());
    let mut client = Client::reconnect(&control).unwrap();
    let capabilities = client.caps().unwrap();
    assert!(capabilities.per_app_audio);
    // `caps` carries the static `-a` track limit; the dynamic-stem cap comes only from the engine contract.
    assert_eq!(capabilities.dynamic_audio_tracks, Some(6));
    // The fake recorder reports no Shadowless engine contract, i.e. stock GSR: no dynamic stems.
    let audio = client.audio_capabilities().unwrap();
    assert_eq!(audio.dynamic_audio_tracks, None);
    assert_eq!(audio.max_tracks, Some(6));
    // 0.4.0 ships device Dual only: an app plan from the launch line becomes PC + Microphone.
    let expected = if contracts::ADVANCED_APP_AUDIO {
        "audio=tracks:1=app:Firefox"
    } else {
        "audio=tracks:1=system,2=mic"
    };
    let caps = client.request("caps").unwrap();
    assert!(caps.ends_with(expected), "caps: {caps}");

    let mut duplicate = CoreProcess(
        launch().stderr(Stdio::piped()).spawn().unwrap(),
        control.clone(),
    );
    let status = duplicate.wait_for_exit();
    assert!(!status.success(), "second Core accepted the same socket");
    let stderr = duplicate.0.stderr.take().unwrap();
    let error = io::read_to_string(stderr).unwrap();
    assert!(
        error.contains("Core socket directory is already in use"),
        "{error}"
    );
    assert!(
        client.caps().is_ok(),
        "second launch interrupted the running server"
    );

    let events = Client::connect(&control).unwrap().subscribe().unwrap();
    let overlay = Client::connect_overlay(&control)
        .unwrap()
        .subscribe()
        .unwrap();
    assert_eq!(
        overlay.recv_timeout(Duration::from_secs(2)).unwrap(),
        CoreEvent::Replay(false)
    );
    let started = client.start();
    assert!(started.is_ok(), "{started:?}");
    let token = tokens.join("restore_token");
    assert_eq!(fs::read_to_string(&token).unwrap(), "fake-portal-token");
    for (path, mode) in [(&tokens, 0o700), (&token, 0o600)] {
        assert_eq!(
            fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777,
            mode
        );
    }

    client.save().unwrap();
    let clip = clips.join("Desktop/clip \"🚀\".mp4");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if let CoreEvent::ClipSaved { path, .. } = event {
            assert_eq!(path.as_deref(), Some(clip.as_path()));
            break;
        }
    }
    assert_eq!(fs::read(&clip).unwrap(), b"clip bytes");
    loop {
        let event = overlay
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if let CoreEvent::ClipSaved { text, .. } = event {
            assert_eq!(text.as_deref(), Some("Clip saved"));
            break;
        }
    }

    client.stop().unwrap();
    loop {
        if events.recv_timeout(Duration::from_secs(2)).unwrap() == CoreEvent::Replay(false) {
            break;
        }
    }
    assert_eq!(
        fs::read_dir(&tokens).unwrap().count(),
        1,
        "handoff file was not removed"
    );
    assert_eq!(client.request("quit").unwrap(), "bye");
    assert!(server.wait_for_exit().success());
    assert!(!control.exists());
    assert!(!overlay_socket_path(&control).exists());
}

struct CoreProcess(std::process::Child, PathBuf);

impl CoreProcess {
    fn wait_for_exit(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "Core did not exit");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for CoreProcess {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        if let Ok(mut client) = UnixStream::connect(&self.1) {
            let _ = client.write_all(b"quit\n");
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
