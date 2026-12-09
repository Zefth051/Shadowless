#![cfg(target_os = "linux")]

use contracts::{CaptureMode, EventSink};
use shadowless_client::{Capabilities, Client, CoreEvent, Receiver};
use shadowless_core_proto::{AudioPlan, BackendError, CaptureBackend, Event, MockBackend};
use std::fs::{self, DirBuilder};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(3);

struct Runtime(PathBuf);

impl Runtime {
    fn new() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "shadowless-client-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let runtime = Self(dir);
        let probe = runtime.0.join("probe");
        match UnixListener::bind(&probe) {
            Ok(_) => fs::remove_file(probe).unwrap(),
            Err(err) if err.raw_os_error() == Some(1) => {
                eprintln!("Skipping pathname IPC test: bind(AF_UNIX) is blocked (EPERM)");
                return None;
            }
            Err(err) => panic!("Unix socket probe failed: {err}"),
        }
        Some(runtime)
    }

    fn endpoint(&self) -> PathBuf {
        self.0.join("core.sock")
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn serve(
    endpoint: &Path,
    backend: impl CaptureBackend + 'static,
    startup_delay: Duration,
) -> mpsc::Receiver<io::Result<u64>> {
    let endpoint = endpoint.to_owned();
    let (send, done) = mpsc::channel();
    thread::spawn(move || {
        thread::sleep(startup_delay);
        let _ = send.send(shadowless_core_proto::serve(&endpoint, Box::new(backend)));
    });
    done
}

fn event(receiver: &Receiver<CoreEvent>) -> CoreEvent {
    loop {
        // Passive notification frames (`{"ev":"toast",…}`) are additive on the overlay feed.
        match receiver.recv_timeout(WAIT).unwrap() {
            CoreEvent::Other(line) if line.starts_with(r#"{"ev":"toast""#) || line == r#"{"ev":"saving"}"# => continue,
            other => return other,
        }
    }
}

struct RecordingMock {
    mock: MockBackend,
    sink: Option<EventSink>,
}

impl CaptureBackend for RecordingMock {
    fn capabilities(&self) -> shadowless_core_proto::Capabilities {
        self.mock.capabilities()
    }

    fn start(&mut self, mode: CaptureMode, audio: &AudioPlan) -> Result<(), BackendError> {
        self.mock.start(mode, audio)?;
        self.sink.as_ref().unwrap()(Event::RecordingChanged(true));
        Ok(())
    }

    fn stop(&mut self) {
        self.mock.stop();
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        self.mock.save_clip()
    }

    fn events(&mut self, sink: EventSink) {
        self.mock.events(sink.clone());
        self.sink = Some(sink);
    }
}

#[test]
fn requests_and_both_event_feeds() {
    use CoreEvent::*;

    let Some(runtime) = Runtime::new() else {
        return;
    };
    let endpoint = runtime.endpoint();
    let backend = RecordingMock {
        mock: MockBackend::new(runtime.0.clone()),
        sink: None,
    };
    let done = serve(&endpoint, backend, Duration::ZERO);
    let mut client = Client::reconnect(&endpoint).unwrap();
    assert_eq!(
        client.caps().unwrap(),
        Capabilities {
            per_app_audio: true,
            dynamic_audio_tracks: Some(6),
            game_capture: false
        }
    );
    assert_eq!(
        client.request("unknown").unwrap(),
        r#"err Unsupported("unknown command unknown")"#
    );
    assert_eq!(client.save().unwrap_err().to_string(), "NotRunning");
    assert_eq!(
        client.request("quit\nstart").unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    let mut subscription = Client::connect(&endpoint).unwrap();
    assert_eq!(subscription.request("subscribe").unwrap(), "ok");
    let control = subscription.subscribe().unwrap();
    let overlay = Client::connect_overlay(&endpoint)
        .unwrap()
        .subscribe()
        .unwrap();
    for expected in [
        Replay(false),
        Recording(false),
        Interactive(false),
        ToastOff,
    ] {
        assert_eq!(event(&overlay), expected);
    }

    // Overlay save before capture publishes an asynchronous error to control subscribers.
    let mut input =
        UnixStream::connect(shadowless_core_proto::overlay_socket_path(&endpoint)).unwrap();
    writeln!(input, r#"{{"ev":"overlay-action","action":"save-30"}}"#).unwrap();
    assert_eq!(event(&control), Error("Could not save the clip: capture is not running".into()));

    client.start().unwrap();
    for feed in [&control, &overlay] {
        assert_eq!(event(feed), Replay(true));
        assert_eq!(event(feed), Recording(true));
    }
    client.set_interactive(true).unwrap();
    assert_eq!(event(&overlay), Interactive(true));
    // The control feed carries the same flag (the layer-shell dashboard follows it).
    assert_eq!(event(&control), Interactive(true));
    client.save().unwrap();
    assert_eq!(
        event(&control),
        ClipSaved {
            path: Some(runtime.0.join("clip-1.mp4")),
            text: None
        }
    );
    assert_eq!(
        event(&overlay),
        ClipSaved {
            path: None,
            text: Some("Clip saved".into())
        }
    );
    client.stop().unwrap();
    for feed in [&control, &overlay] {
        assert_eq!(event(feed), Replay(false));
        assert_eq!(event(feed), Recording(false));
    }
    client.set_interactive(false).unwrap();
    assert_eq!(event(&overlay), Interactive(false));

    assert_eq!(client.request("quit").unwrap(), "bye");
    assert_eq!(done.recv_timeout(WAIT).unwrap().unwrap(), 4);
}

#[test]
fn reconnects_after_core_restarts() {
    let Some(runtime) = Runtime::new() else {
        return;
    };
    let endpoint = runtime.endpoint();
    let backend = || MockBackend::new(runtime.0.clone());
    let old = serve(&endpoint, backend(), Duration::ZERO);
    let mut client = Client::reconnect(&endpoint).unwrap();
    let events = Client::connect(&endpoint).unwrap().subscribe().unwrap();
    assert_eq!(client.request("quit").unwrap(), "bye");
    old.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(
        events.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert_eq!(
        Client::connect(&endpoint).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );

    let new = serve(&endpoint, backend(), Duration::from_millis(75));
    let mut client = Client::reconnect(&endpoint).unwrap();
    client.start().unwrap();
    assert_eq!(client.request("quit").unwrap(), "bye");
    new.recv_timeout(WAIT).unwrap().unwrap();
}

fn scripted_peer(
    endpoint: &Path,
    script: impl FnOnce(BufReader<UnixStream>) + Send + 'static,
) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(endpoint).unwrap();
    thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        socket.set_write_timeout(Some(WAIT)).unwrap();
        let mut socket = BufReader::new(socket);
        let mut command = String::new();
        socket.read_line(&mut command).unwrap();
        assert_eq!(command, "subscribe\n");
        script(socket);
    })
}

#[test]
fn media_api_round_trips_names_and_selected_tracks() {
    let Some(runtime) = Runtime::new() else {
        return;
    };
    let endpoint = runtime.endpoint();
    let listener = UnixListener::bind(&endpoint).unwrap();
    let peer = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let mut socket = BufReader::new(socket);
        for (expected, reply) in [
            (
                "probe %C3%A9%20%25.mp4",
                r#"probe {"duration":{"secs":2,"nanos":500000000},"streams":[{"index":3,"codec_type":"audio","codec_name":"aac","channels":2,"tags":{"title":"Mic"}}]}"#,
            ),
            (
                "trim %C3%A9%20%25.mp4 400 1200 3,1",
                "ok %C3%A9%20%25_trimmed.mp4",
            ),
            (
                "trim %C3%A9%20%25.mp4 0 100 none",
                "err Media operation cancelled",
            ),
            (
                "trim %C3%A9%20%25.mp4 0 100",
                "ok %C3%A9%20%25_trimmed_2.mp4",
            ),
            ("cancel-trim", "ok"),
        ] {
            let mut command = String::new();
            socket.read_line(&mut command).unwrap();
            assert_eq!(command, format!("{expected}\n"));
            writeln!(socket.get_mut(), "{reply}").unwrap();
        }
    });
    let mut client = Client::connect(&endpoint).unwrap();
    let name = "é %.mp4";
    let info = client.probe(name).unwrap();
    assert_eq!(info.duration, Duration::from_millis(2500));
    assert_eq!(info.streams[0].kind, shadowless_client::StreamKind::Audio);
    assert_eq!(info.streams[0].title(), Some("Mic"));
    assert_eq!(
        client.trim(name, 400, 1200, Some(&[3, 1])).unwrap(),
        "é %_trimmed.mp4"
    );
    assert_eq!(
        client
            .trim(name, 0, 100, Some(&[]))
            .unwrap_err()
            .to_string(),
        "Media operation cancelled"
    );
    assert_eq!(
        client.trim(name, 0, 100, None).unwrap(),
        "é %_trimmed_2.mp4"
    );
    client.cancel_trim().unwrap();
    peer.join().unwrap();
}

#[test]
fn preserves_unknown_lines_and_closes_on_oversized_frames() {
    let Some(runtime) = Runtime::new() else {
        return;
    };
    let endpoint = runtime.endpoint();
    let peer = scripted_peer(&endpoint, |mut socket| {
        let mut frames =
            b"ok\n{malformed\n\xff\n{\"ev\":\"future\"}\nevent state replaying\n".to_vec();
        frames.extend_from_slice(&[b'x'; 4097]);
        socket.get_mut().write_all(&frames).unwrap();
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
    });
    let events = Client::connect(&endpoint).unwrap().subscribe().unwrap();
    for expected in [
        CoreEvent::Other("{malformed".into()),
        CoreEvent::Other("\u{fffd}".into()),
        CoreEvent::Other(r#"{"ev":"future"}"#.into()),
        CoreEvent::Replay(true),
    ] {
        assert_eq!(event(&events), expected);
    }
    assert_eq!(
        events.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    peer.join().unwrap();
}

#[test]
fn dropping_an_idle_subscription_closes_the_peer() {
    let Some(runtime) = Runtime::new() else {
        return;
    };
    let endpoint = runtime.endpoint();
    let peer = scripted_peer(&endpoint, |mut socket| {
        socket.get_mut().write_all(b"ok\n").unwrap();
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
    });
    let events = Client::connect(&endpoint).unwrap().subscribe().unwrap();
    assert_eq!(
        events.recv_timeout(Duration::from_millis(25)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    drop(events);
    peer.join().unwrap();
}

#[test]
fn capture_client_applies_raw_values_and_receives_effective_updates() {
    let Some(runtime) = Runtime::new() else {
        return;
    };
    let endpoint = runtime.endpoint();
    let done = serve(&endpoint, MockBackend::new(runtime.0.clone()), Duration::ZERO);
    let mut client = Client::reconnect(&endpoint).unwrap();
    let capture_events = Client::connect(&endpoint).unwrap().subscribe_capture().unwrap();
    let root = runtime.0.join("saved clips %");
    fs::create_dir(&root).unwrap();

    let caps = client.capture_capabilities().unwrap();
    assert_eq!(caps.fps, Some([24, 120]));
    let empty = client.capture_catalog(0).unwrap();
    assert_eq!((empty.total, empty.next, empty.entries.len()), (0, None, 0));
    assert_eq!(client.effective_capture().unwrap(), None);
    assert!(client.capture_settings().unwrap().is_empty());

    let error = client.apply_capture(&[("container", "mkv"), ("fps", "121")]).unwrap_err();
    let error = error.get_ref().unwrap().downcast_ref::<shadowless_client::ApplyError>().unwrap();
    assert_eq!((&*error.code, &*error.key), ("out-of-range", "fps"));
    assert!(!client.settings().unwrap().iter().any(|(key, _)| key == "container"));

    client.apply_capture(&[
        ("capture_source", "window:0x123"),
        ("output_root", root.to_str().unwrap()),
        ("fps", "60"),
        ("container", "mkv"),
    ]).unwrap();
    assert_eq!(client.capture_storage().unwrap().root, root);
    assert!(client.capture_settings().unwrap().contains(&("output_root".into(), root.to_str().unwrap().into())));
    client.start().unwrap();
    let snapshot = capture_events.recv_timeout(WAIT).unwrap().unwrap();
    assert_eq!(snapshot.capture_source.as_deref(), Some("window:0x123"));
    assert_eq!(snapshot.container.as_deref(), Some("mkv"));
    assert_eq!(client.effective_capture().unwrap(), Some(snapshot));
    client.stop().unwrap();
    assert_eq!(capture_events.recv_timeout(WAIT).unwrap(), None);
    assert_eq!(client.request("quit").unwrap(), "bye");
    done.recv_timeout(WAIT).unwrap().unwrap();
}

#[test]
fn markers_and_export_round_trip_with_escaped_paths() {
    let Some(runtime) = Runtime::new() else { return; };
    let endpoint = runtime.endpoint();
    let listener = UnixListener::bind(&endpoint).unwrap();
    let peer = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let mut socket = BufReader::new(socket);
        for (expected, reply) in [
            ("marker", "err NotRecording"),
            ("markers game%20folder%2Ffile.mp4 0", r#"markers {"markers":[{"t":0.417,"label":"Hit"}],"next":1}"#),
            ("markers game%20folder%2Ffile.mp4 1", r#"markers {"markers":[{"t":1.25,"label":"End"}],"next":null}"#),
            ("export-markers game%20folder%2Ffile.mp4 csv", "ok game%20folder%2Ffile.mp4.markers-export.csv"),
        ] {
            let mut command = String::new();
            socket.read_line(&mut command).unwrap();
            assert_eq!(command.trim_end(), expected);
            writeln!(socket.get_mut(), "{reply}").unwrap();
        }
    });
    let mut client = Client::connect(&endpoint).unwrap();
    assert_eq!(client.marker(None).unwrap_err().to_string(), "NotRecording");
    let rows = client.markers("game folder/file.mp4").unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].t, 0.417);
    assert_eq!(rows[1].label, "End");
    assert_eq!(
        client.export_markers("game folder/file.mp4", shadowless_client::MarkerFormat::Csv).unwrap(),
        "game folder/file.mp4.markers-export.csv"
    );
    peer.join().unwrap();
}

fn windows_mock_caps() -> contracts::WindowsCaptureCapabilities {
    let gpu = |id: &str, name: &str, selectable| contracts::WindowsGpu {
        id: id.into(), name: name.into(), vendor_id: 0x8086, device_id: 0x1234, subsystem_id: 1, luid: "1".into(),
        kind: "integrated".into(), owns_displays: vec!["\\\\.\\DISPLAY1".into()], selectable,
    };
    contracts::WindowsCaptureCapabilities {
        gpus: vec![gpu(GPU_A, "Intel Graphics", true), gpu(GPU_TWIN, "Twin Board", false)],
        capture_methods: vec!["auto".into(), "dxgi".into()],
        restart_required: contracts::CaptureRestartRequired { gpu: true, capture_method: true },
        ..Default::default()
    }
}

const GPU_A: &str = "pci:8086:1234:00000001:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const GPU_TWIN: &str = "pci:8086:1234:00000001:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[test]
fn windows_gpu_and_method_round_trip_validate_persist_and_reach_the_effective_config() {
    let Some(runtime) = Runtime::new() else { return; };
    let endpoint = runtime.endpoint();
    let backend = MockBackend::new(runtime.0.clone()).with_windows_capabilities(windows_mock_caps());
    let done = serve(&endpoint, backend, Duration::ZERO);
    let mut client = Client::reconnect(&endpoint).unwrap();

    let windows = client.capture_capabilities().unwrap().windows.expect("windows capabilities are exposed");
    assert_eq!(windows.gpus.len(), 2);
    assert_eq!(windows.capture_methods, ["auto", "dxgi"]);
    assert!(windows.gpu_restart_required && windows.capture_method_restart_required);

    let code = |error: std::io::Error| error.get_ref().unwrap().downcast_ref::<shadowless_client::ApplyError>().unwrap().code.clone();
    // Not advertised, ambiguous (twin boards are not selectable), advertised-elsewhere method, malformed identity.
    let unknown = format!("pci:8086:9999:00000001:{}", "c".repeat(64));
    assert_eq!(code(client.apply_capture(&[("capture_gpu", &unknown)]).unwrap_err()), "unsupported");
    assert_eq!(code(client.apply_capture(&[("capture_gpu", GPU_TWIN)]).unwrap_err()), "unsupported");
    assert_eq!(code(client.apply_capture(&[("capture_method", "wgc")]).unwrap_err()), "unsupported");
    assert!(client.apply_capture(&[("capture_gpu", "0")]).is_err());
    assert!(client.apply_capture(&[("capture_method", "gdi")]).is_err());
    assert!(client.capture_settings().unwrap().is_empty(), "rejected values are never stored");

    client.apply_capture(&[("capture_gpu", GPU_A), ("capture_method", "dxgi")]).unwrap();
    let saved = client.capture_settings().unwrap();
    assert!(saved.contains(&("capture_gpu".into(), GPU_A.into())) && saved.contains(&("capture_method".into(), "dxgi".into())));

    client.start().unwrap();
    let effective = client.effective_capture().unwrap().unwrap();
    assert_eq!((effective.capture_gpu.as_deref(), effective.capture_method.as_deref()), (Some(GPU_A), Some("dxgi")));
    client.stop().unwrap();

    // Back to Automatic: the keys disappear from the saved preferences.
    client.apply_capture(&[("capture_gpu", "auto"), ("capture_method", "auto")]).unwrap();
    assert!(!client.capture_settings().unwrap().iter().any(|(k, _)| k == "capture_gpu" || k == "capture_method"));
    assert_eq!(client.request("quit").unwrap(), "bye");
    done.recv_timeout(WAIT).unwrap().unwrap();
}

#[test]
fn a_backend_without_windows_capabilities_rejects_gpu_selection() {
    let Some(runtime) = Runtime::new() else { return; };
    let endpoint = runtime.endpoint();
    let done = serve(&endpoint, MockBackend::new(runtime.0.clone()), Duration::ZERO);
    let mut client = Client::reconnect(&endpoint).unwrap();
    assert!(client.capture_capabilities().unwrap().windows.is_none());
    let error = client.apply_capture(&[("capture_gpu", GPU_A)]).unwrap_err();
    assert_eq!(error.get_ref().unwrap().downcast_ref::<shadowless_client::ApplyError>().unwrap().code, "unsupported");
    assert_eq!(client.request("quit").unwrap(), "bye");
    done.recv_timeout(WAIT).unwrap().unwrap();
}
