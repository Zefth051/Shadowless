use super::*;
use crate::{BackendError, Capabilities, MockBackend};
use contracts::{AppIdentity, AudioTrack, EventSink, TrackRole};
use std::fs::File;
use std::io::ErrorKind;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

struct RecordingBackend {
    mock: MockBackend,
    sink: Option<EventSink>,
}

impl CaptureBackend for RecordingBackend {
    fn capabilities(&self) -> Capabilities {
        self.mock.capabilities()
    }

    fn start(&mut self, mode: CaptureMode, audio: &AudioPlan) -> Result<(), BackendError> {
        self.mock.start(mode, audio)?;
        self.sink.as_ref().unwrap()(Event::RecordingChanged(true));
        Ok(())
    }

    fn save_clip(&mut self) -> Result<(), BackendError> {
        self.mock.save_clip()
    }

    fn stop(&mut self) {
        self.mock.stop();
    }

    fn events(&mut self, sink: EventSink) {
        self.mock.events(sink.clone());
        self.sink = Some(sink);
    }
}

fn peer(feed: Feed, inbox: &Inbox) -> (BufReader<File>, Receiver<()>) {
    let (client, server) = UnixStream::pair().unwrap();
    client.set_nonblocking(true).unwrap();
    // File uses read/write, which are available when Unix socket options and send/recv are denied.
    let reader = File::from(OwnedFd::from(server.try_clone().unwrap()));
    let writer = File::from(OwnedFd::from(server));
    let (closed, disconnected) = mpsc::channel();
    attach_io(reader, writer, feed, inbox.clone(), move |writer| {
        drop(writer);
        let _ = closed.send(());
    })
    .unwrap();
    (
        BufReader::new(File::from(OwnedFd::from(client))),
        disconnected,
    )
}

/// Overlay frames minus the additive passive notifications (`{"ev":"toast",…}`).
fn receive_overlay(client: &mut BufReader<File>) -> String {
    loop {
        let line = receive(client);
        if !line.starts_with(r#"{"ev":"toast""#) && line != r#"{"ev":"saving"}"# {
            return line;
        }
    }
}

fn receive(client: &mut BufReader<File>) -> String {
    let mut line = String::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match client.read_line(&mut line) {
            Ok(n) if n > 0 => break,
            Err(err) if err.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            outcome => panic!("expected an IPC frame, got {outcome:?} after {line:?}"),
        }
    }
    assert!(line.len() <= LINE_LIMIT, "oversized IPC frame");
    line.trim_end().into()
}

fn send(client: &mut BufReader<File>, line: &str) {
    writeln!(client.get_mut(), "{line}").unwrap();
}

#[test]
fn caps_reports_the_resolved_audio_plan() {
    for (number, expected) in [
        (2u8, r"audio=tracks:2=app:Firefox\x20Beta"),
        (7, "audio=mixed audio_degraded=TrackLimit(6)"),
    ] {
        let audio = AudioPlan::Tracks(vec![AudioTrack {
            number: number.try_into().unwrap(),
            role: TrackRole::Application(AppIdentity("Firefox Beta".into())),
        }]);
        let (core, inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), audio).unwrap();
        let server = thread::spawn(move || core.run().unwrap());
        let (mut control, _) = peer(Feed::Control, &inbox);
        send(&mut control, "caps");
        assert_eq!(
            receive(&mut control),
            format!("caps per_app_audio=true tracks=Some(6) game=false {expected}")
        );
        send(&mut control, "quit");
        assert_eq!(receive(&mut control), "bye");
        server.join().unwrap();
    }
}

#[test]
fn replay_and_overlay_protocol_survive_closing_every_client() {
    // The same stream handlers as the pathname listener, also runnable when bind is sandboxed.
    let backend = RecordingBackend {
        mock: MockBackend::new("/mock".into()),
        sink: None,
    };
    let (core, inbox) = Core::new(Box::new(backend), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut overlay, overlay_closed) = peer(Feed::Overlay, &inbox);
    for expected in [
        r#"{"ev":"replay","on":false}"#,
        r#"{"ev":"recording","on":false}"#,
        r#"{"ev":"interactive","on":false}"#,
        r#"{"ev":"toast-off"}"#,
    ] {
        assert_eq!(receive_overlay(&mut overlay), expected);
    }

    let (mut control, control_closed) = peer(Feed::Control, &inbox);
    send(&mut control, "start");
    assert_eq!(receive(&mut control), "ok");
    assert_eq!(receive_overlay(&mut overlay), r#"{"ev":"replay","on":true}"#);
    assert_eq!(receive_overlay(&mut overlay), r#"{"ev":"recording","on":true}"#);
    send(&mut control, "interactive on");
    assert_eq!(receive(&mut control), "ok");
    assert_eq!(receive_overlay(&mut overlay), r#"{"ev":"interactive","on":true}"#);
    drop(control);
    drop(overlay);
    // The writers close only after Core handles both disconnects.
    control_closed.recv_timeout(Duration::from_secs(2)).unwrap();
    overlay_closed.recv_timeout(Duration::from_secs(2)).unwrap();

    let (mut overlay, _) = peer(Feed::Overlay, &inbox);
    for expected in [
        r#"{"ev":"replay","on":true}"#,
        r#"{"ev":"recording","on":true}"#,
        r#"{"ev":"interactive","on":true}"#,
        r#"{"ev":"toast-off"}"#,
    ] {
        assert_eq!(receive_overlay(&mut overlay), expected);
    }

    let (mut control, _) = peer(Feed::Control, &inbox);
    send(&mut control, "subscribe");
    assert_eq!(receive(&mut control), "ok");
    send(
        &mut overlay,
        r#"{"ev":"overlay-action","action":"open-editor"}"#,
    );
    assert_eq!(receive(&mut control), "event overlay-action open-editor");
    send(
        &mut overlay,
        r#"{"ev":"overlay-action","action":"save-30"}"#,
    );
    assert_eq!(
        receive_overlay(&mut overlay),
        r#"{"ev":"clip-saved","text":"Clip saved"}"#
    );
    assert_eq!(receive(&mut control), "event clip /mock/clip-1.mp4");
    send(&mut overlay, r#"{"ev":"overlay-closed"}"#);
    assert_eq!(receive_overlay(&mut overlay), r#"{"ev":"interactive","on":false}"#);
    assert_eq!(receive(&mut control), "event overlay-closed");
    assert_eq!(receive_overlay(&mut overlay), r#"{"ev":"toast-off"}"#);

    send(&mut control, "stop");
    assert_eq!(receive(&mut control), "ok");
    assert_eq!(receive_overlay(&mut overlay), r#"{"ev":"replay","on":false}"#);
    assert_eq!(receive_overlay(&mut overlay), r#"{"ev":"recording","on":false}"#);
    assert_eq!(receive(&mut control), "event state stopped");
    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
    assert_eq!(server.join().unwrap(), 4);
}

#[test]
fn settings_are_validated_applied_and_reported() {
    let (core, inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    send(&mut control, "settings");
    assert_eq!(receive(&mut control), "settings mic=off replay_secs=30 codec=h264 fps=30 autostart=off presence=off");
    send(&mut control, "set mic on");
    assert_eq!(receive(&mut control), "ok");
    send(&mut control, "caps");
    assert!(receive(&mut control).ends_with("audio=tracks:1=system,2=mic"));
    send(&mut control, "set replay_secs 2");
    assert!(receive(&mut control).starts_with("err Transient"));
    send(&mut control, "set bogus 1");
    assert!(receive(&mut control).starts_with("err Transient"));
    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
    server.join().unwrap();
}

#[test]
fn library_lists_the_clips_directory_in_pages() {
    let dir = std::env::temp_dir().join(format!("sl-ipc-lib-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("one clip.mp4"), b"123").unwrap();
    let (core, inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), AudioPlan::Mixed).unwrap();
    let core = core.with_clips_dir(dir.clone());
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    send(&mut control, "library");
    let reply = receive(&mut control);
    assert!(reply.starts_with("library total=1 next=end 3:"), "{reply}");
    assert!(reply.ends_with(":one%20clip.mp4"), "{reply}");
    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
    server.join().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn media_commands_trim_cancel_and_keep_other_clients_responsive() {
    use shadowless_media::{ClipInfo, StreamKind, ToolPaths};
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::Command;

    let mut tools = ToolPaths::default();
    for tool in [&tools.ffmpeg, &tools.ffprobe] {
        match Command::new(tool).arg("-version").output() {
            Ok(output) => assert!(output.status.success(), "{} failed", tool.display()),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                eprintln!("Skipping Core media fixture: {} is missing", tool.display());
                return;
            }
            Err(error) => panic!("Could not run {}: {error}", tool.display()),
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let clips = directory.path().join("clips");
    fs::create_dir(&clips).unwrap();
    let source = clips.join("a clip % é.mp4");
    let mut generate = Command::new(&tools.ffmpeg);
    generate.args([
        "-nostdin",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=64x64:rate=10:duration=2",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=2",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=880:duration=2",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:a",
        "-c:v",
        "mpeg4",
        "-c:a",
        "aac",
        "-metadata:s:a:1",
        "handler_name=Mic",
    ]);
    let output = generate.arg(&source).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(&source)
        .args(["-map", "0", "-c", "copy", "-metadata:s:a:1"])
        .arg(format!("handler_name={}", "é".repeat(LINE_LIMIT)))
        .arg(clips.join("large.mp4"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let outside = directory.path().join("outside.mp4");
    fs::copy(&source, &outside).unwrap();
    symlink(&outside, clips.join("escape.mp4")).unwrap();

    // Hold the export until another client has used Core and requested cancellation.
    // Opening the gate delegates to real FFmpeg with the worker's original arguments.
    tools.ffmpeg = directory.path().join("gated-ffmpeg");
    fs::write(
        &tools.ffmpeg,
        r#"#!/bin/sh
: > "$0.started"
while [ ! -f "$0.go" ]; do sleep 0.02; done
exec ffmpeg "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&tools.ffmpeg, Permissions::from_mode(0o700)).unwrap();

    let (mut core, inbox) =
        Core::new(Box::new(MockBackend::new(clips.clone())), AudioPlan::Mixed).unwrap();
    core.media.tools = tools;
    let server_clips = clips.clone();
    let server = thread::spawn(move || core.with_clips_dir(server_clips).run().unwrap());
    let (mut trim, _) = peer(Feed::Control, &inbox);
    let (mut other, _) = peer(Feed::Control, &inbox);
    let (mut events, _) = peer(Feed::Control, &inbox);
    send(&mut events, "subscribe");
    assert_eq!(receive(&mut events), "ok");

    for (command, expected) in [
        ("probe ..%2Foutside.mp4", "err Invalid clip name"),
        ("probe escape.mp4", "err Source must be a clip file"),
        ("probe a%ZZ.mp4", "err Invalid clip name"),
        ("probe large.mp4", "err Clip metadata exceeds the protocol line limit"),
    ] {
        send(&mut other, command);
        assert_eq!(receive(&mut other), expected, "{command}");
    }
    let name = "a%20clip%20%25%20%C3%A9.mp4";
    let command = format!("trim {name} 0 1000 2");
    send(&mut trim, &command);
    send(&mut trim, "caps");
    assert_eq!(receive(&mut events), "event trim-progress 0");
    let started = directory.path().join("gated-ffmpeg.started");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.exists() {
        assert!(Instant::now() < deadline, "FFmpeg was not started");
        thread::sleep(Duration::from_millis(5));
    }
    send(&mut other, "library");
    assert!(receive(&mut other).contains(name));
    send(&mut other, &format!("probe {name}"));
    let reply = receive(&mut other);
    let info: ClipInfo = serde_json::from_str(reply.strip_prefix("probe ").unwrap()).unwrap();
    assert_eq!(info.duration, Duration::from_secs(2));
    assert_eq!(info.streams[2].kind, StreamKind::Audio);
    assert_eq!(info.streams[2].title(), Some("Mic"));
    send(&mut other, &command);
    assert_eq!(receive(&mut other), "err A trim is already running");
    send(&mut other, "cancel-trim");
    assert_eq!(receive(&mut other), "ok");
    assert_eq!(receive(&mut trim), "err Media operation cancelled");
    assert!(receive(&mut trim).starts_with("caps "));
    assert_eq!(
        receive(&mut events),
        "event trim-failed Media operation cancelled"
    );
    assert!(!clips.join("a clip % é_trimmed.mp4").exists());
    assert!(fs::read_dir(&clips).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".shadowless-trim-")));

    fs::write(directory.path().join("gated-ffmpeg.go"), b"").unwrap();
    send(&mut trim, &command);
    let saved = "a%20clip%20%25%20%C3%A9_trimmed.mp4";
    assert_eq!(receive(&mut trim), format!("ok {saved}"));
    let mut previous = None;
    loop {
        let frame = receive(&mut events);
        let Some(progress) = frame.strip_prefix("event trim-progress ") else {
            assert_eq!(frame, format!("event trim-done {saved}"));
            break;
        };
        let progress: u8 = progress.parse().unwrap();
        assert!(previous.map_or(progress == 0, |last| progress > last));
        previous = Some(progress);
    }
    assert_eq!(previous, Some(100));
    assert_eq!(receive(&mut events), "event library-changed");
    send(&mut other, &format!("probe {saved}"));
    let reply = receive(&mut other);
    let info: ClipInfo = serde_json::from_str(reply.strip_prefix("probe ").unwrap()).unwrap();
    let audio: Vec<_> = info
        .streams
        .iter()
        .filter(|stream| stream.kind == StreamKind::Audio)
        .collect();
    assert_eq!(audio.len(), 1);
    assert_eq!(audio[0].title(), Some("Mic"));
    send(&mut other, "quit");
    assert_eq!(receive(&mut other), "bye");
    server.join().unwrap();
}

#[test]
fn saved_clip_is_filed_under_the_focused_game_only_when_enabled() {
    let dir = std::env::temp_dir().join(format!("shadowless-gamefold-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let clip = dir.join("clip-1.mp4");
    std::fs::write(&clip, b"x").unwrap();
    let (core, _inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), AudioPlan::Mixed).unwrap();
    let mut core = core.with_clips_dir(dir.clone()).with_game_detector(|| Some("Test: Game".to_owned()));
    // off by default: untouched
    assert_eq!(core.file_clip(clip.clone()), clip);
    core.settings.set("game_folders", "on").unwrap();
    let moved = core.file_clip(clip.clone());
    assert_eq!(moved, dir.join("Test Game").join("clip-1.mp4"));
    assert!(moved.exists() && !clip.exists());
    // no focused game: untouched
    let other = dir.join("clip-2.mp4");
    std::fs::write(&other, b"y").unwrap();
    let mut core = core.with_game_detector(|| None);
    assert_eq!(core.file_clip(other.clone()), other);
    // a path outside the clips dir is never moved
    let outside = std::env::temp_dir().join(format!("shadowless-outside-{}.mp4", std::process::id()));
    std::fs::write(&outside, b"z").unwrap();
    let core = core.with_game_detector(|| Some("Game".to_owned()));
    assert_eq!(core.file_clip(outside.clone()), outside);
    assert!(outside.exists());
    let _ = std::fs::remove_file(&outside);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn capture_apply_is_atomic_and_stages_changes_until_restart() {
    use serde_json::Value;
    let temp = tempfile::tempdir().unwrap();
    let default_root = temp.path().join("default clips");
    let root = temp.path().join("chosen clips % β");
    std::fs::create_dir(&default_root).unwrap();
    std::fs::create_dir(&root).unwrap();
    let settings = temp.path().join("settings");
    std::fs::write(&settings, "fps=144\n").unwrap(); // a legacy preference above the current backend range
    let (core, inbox) = Core::new(Box::new(MockBackend::new(default_root.clone())), AudioPlan::Mixed).unwrap();
    let core = core.with_clips_dir(default_root.clone()).with_settings_path(settings.clone());
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    let (mut events, _) = peer(Feed::Control, &inbox);
    let req = |control: &mut BufReader<File>, command: &str| {
        send(control, command);
        receive(control)
    };
    let parse = |frame: String, prefix: &str| {
        serde_json::from_str::<Value>(frame.strip_prefix(prefix).unwrap()).unwrap()
    };
    assert_eq!(req(&mut events, "subscribe capture"), "ok");
    let caps = parse(req(&mut control, "capture-caps"), "capture-caps ");
    assert_eq!(caps["fps"], serde_json::json!([24, 120]));
    assert_eq!(req(&mut control, "capture-effective"), "capture-effective null");
    assert_eq!(req(&mut control, "capture-settings"), "capture-settings fps=144");

    let error = parse(req(&mut control, "apply container=mkv fps=121"), "err apply ");
    assert_eq!(error["key"], "fps");
    assert_eq!(error["code"], "out-of-range");
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), "fps=144\n");
    assert!(!req(&mut control, "settings").contains("container="));
    for (command, code) in [
        ("apply container=mkv container=mp4", "duplicate-setting"),
        ("apply container=mkv presence=on", "unknown-setting"),
        ("apply replay_on_launch=on resolution=1279x720", "invalid-value"),
        ("apply output_root=relative", "invalid-value"),
        ("apply capture_source=monitor:gone", "unsupported"),
        ("apply output_root=/not-a-shadowless-test-directory", "output-unavailable"),
    ] {
        assert_eq!(parse(req(&mut control, command), "err apply ")["code"], code);
    }
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), "fps=144\n");

    assert_eq!(req(&mut control, "start"), "ok");
    let capture = parse(receive(&mut events), "event capture-effective ");
    assert_eq!(capture["fps"], 120);
    assert_eq!(capture["adjusted"], serde_json::json!(["fps"]));
    assert!(req(&mut control, "settings").contains("fps=144"));

    let escaped = crate::settings::escape(root.to_str().unwrap());
    let apply = format!("apply output_root={escaped} capture_source=window:0x1a container=mkv fps=60 resolution=1920x1080 video_bitrate_kbps=15000 size_limit_mb=250");
    assert_eq!(req(&mut control, &apply), "ok");
    assert_eq!(parse(req(&mut control, "capture-storage"), "capture-storage ")["root"], default_root.to_str().unwrap());
    assert_eq!(parse(req(&mut control, "capture-effective"), "capture-effective "), capture);
    let saved = crate::Settings::load(&settings);
    assert_eq!(saved.output_root.as_ref(), Some(&root));
    assert_eq!(saved.fps, Some(60));

    assert_eq!(req(&mut control, "stop"), "ok");
    assert_eq!(receive(&mut events), "event capture-effective null");
    let storage = parse(req(&mut control, "capture-storage"), "capture-storage ");
    assert_eq!(storage["root"], root.to_str().unwrap());
    assert!(storage["total_bytes"].as_u64().unwrap() >= storage["free_bytes"].as_u64().unwrap());

    assert_eq!(req(&mut control, "start"), "ok");
    let capture = parse(receive(&mut events), "event capture-effective ");
    assert_eq!(capture["capture_source"], "window:0x1a");
    assert_eq!(capture["fps"], 60);
    assert_eq!(capture["resolution"], "1920x1080");
    assert_eq!(capture["video_bitrate_kbps"], 15000);
    assert_eq!(capture["container"], "mkv");
    assert_eq!(capture["output_root"], root.to_str().unwrap());
    assert_eq!(capture["adjusted"], serde_json::json!(["size_limit_mb"]));

    assert_eq!(req(&mut control, "quit"), "bye");
    server.join().unwrap();
}

#[test]
fn capture_apply_persistence_failure_keeps_configuration_and_root() {
    let temp = tempfile::tempdir().unwrap();
    let original = temp.path().join("original");
    let requested = temp.path().join("requested");
    let blocked = temp.path().join("settings");
    for path in [&original, &requested, &blocked] {
        std::fs::create_dir(path).unwrap();
    }
    let (core, inbox) = Core::new(Box::new(MockBackend::new(original.clone())), AudioPlan::Mixed).unwrap();
    let core = core.with_clips_dir(original.clone()).with_settings_path(blocked.clone());
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);

    send(&mut control, &format!("apply fps=60 output_root={}", crate::settings::escape(requested.to_str().unwrap())));
    assert!(receive(&mut control).contains(r#""code":"persist""#));
    send(&mut control, "settings");
    let settings = receive(&mut control);
    assert!(settings.contains("fps=30") && !settings.contains("output_root="));
    send(&mut control, "capture-storage");
    assert!(receive(&mut control).contains(original.to_str().unwrap()));
    assert!(blocked.is_dir());
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 3);
    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
    server.join().unwrap();
}

#[test]
fn replay_on_launch_uses_only_the_persisted_opt_in() {
    let temp = tempfile::tempdir().unwrap();
    for (stored, expected) in [("", false), ("replay_on_launch=on", true)] {
        let settings = temp.path().join("settings");
        std::fs::write(&settings, stored).unwrap();
        let backend = Box::new(MockBackend::new(temp.path().into()));
        let (core, inbox) = Core::new(backend, AudioPlan::Mixed).unwrap();
        let core = core.with_settings_path(settings);
        let server = thread::spawn(move || core.run().unwrap());
        let (mut control, _) = peer(Feed::Control, &inbox);
        send(&mut control, "capture-effective");
        assert_eq!(receive(&mut control) != "capture-effective null", expected);
        send(&mut control, "quit");
        assert_eq!(receive(&mut control), "bye");
        server.join().unwrap();
    }
}

#[test]
fn audio_routes_are_validated_as_one_batch() {
    fn req(client: &mut BufReader<File>, command: &str) -> String {
        send(client, command);
        receive(client)
    }
    let (core, inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);

    assert!(req(&mut control, "audio-apply audio_routes=1=system,1=mic").starts_with("err audio-apply "));
    assert!(req(&mut control, "audio-apply audio_routes=1=app:Zen,2=app:zen").starts_with("err audio-apply "));
    assert!(req(&mut control, "audio-apply audio_routes=7=mic").starts_with("err audio-apply "));
    assert_eq!(req(&mut control, "audio-settings"), "audio-settings");
    assert_eq!(req(&mut control, "audio-apply audio_routes=1=system,3=mic,2=app:My%20Game,2=app:Other system_audio=off app_audio_disabled=other"), "ok");
    let stored = req(&mut control, "audio-settings");
    assert!(stored.contains("audio_routes=1=system,2=app:My%20Game,2=app:Other,3=mic"));
    assert!(stored.contains("app_audio_disabled=other"));
    assert_eq!(req(&mut control, "start"), "ok");
    let line = req(&mut control, "audio-effective");
    let state: serde_json::Value = serde_json::from_str(line.strip_prefix("audio-effective ").unwrap()).unwrap();
    assert_eq!(state["effective"]["tracks"], serde_json::json!([
        {"number": 2, "role": "application", "id": "My Game"},
        {"number": 3, "role": "microphone"}
    ]));

    assert_eq!(req(&mut control, "quit"), "bye");
    server.join().unwrap();
}

#[test]
fn live_audio_is_atomic_and_reports_restart_only_edits() {
    use contracts::{AudioCapabilities, AudioConfig, AudioEntry, AudioEntryKind, AudioMeter};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct AudioFixture {
        config: AudioConfig,
        updates: Vec<AudioConfig>,
        sink: Option<EventSink>,
        reject: bool,
        block_commit: Option<std::path::PathBuf>,
    }

    struct Backend(Arc<Mutex<AudioFixture>>);
    impl CaptureBackend for Backend {
        fn capabilities(&self) -> Capabilities {
            Capabilities { separate_mic: true, dynamic_audio_tracks: Some(6), ..Default::default() }
        }
        fn audio_capabilities(&self) -> Result<AudioCapabilities, BackendError> {
            Ok(AudioCapabilities { live_levels: true, endpoints: true, meters: true,
                catalog_changes: true, ..self.capabilities().into() })
        }
        fn audio_catalog(&self) -> Result<Vec<AudioEntry>, BackendError> {
            Ok((0..50).map(|n| AudioEntry {
                kind: AudioEntryKind::Output,
                id: format!("output-{n:02}"),
                label: "USB device ".repeat(20),
                is_default: n == 0,
            }).collect())
        }
        fn events(&mut self, sink: EventSink) {
            self.0.lock().unwrap().sink = Some(sink);
        }
        fn start_configured(
            &mut self, _: CaptureMode, _: &AudioPlan, config: &contracts::CaptureConfig,
        ) -> Result<Option<contracts::EffectiveCapture>, BackendError> {
            self.0.lock().unwrap().config = config.audio.clone().unwrap();
            Ok(None)
        }
        fn update_audio(&mut self, previous: &AudioConfig, candidate: &AudioConfig) -> Result<(), BackendError> {
            let mut state = self.0.lock().unwrap();
            assert_eq!(&state.config, previous);
            if state.reject {
                return Err(BackendError::Transient("fixture rejection".into()));
            }
            if let Some(path) = state.block_commit.take() {
                std::fs::create_dir(path).unwrap();
            }
            state.config = candidate.clone();
            state.updates.push(candidate.clone());
            Ok(())
        }
        fn start(&mut self, _: CaptureMode, _: &AudioPlan) -> Result<(), BackendError> {
            unreachable!("expected configured start")
        }
        fn save_clip(&mut self) -> Result<(), BackendError> { Err(BackendError::Unsupported) }
        fn stop(&mut self) {}
    }

    fn req(client: &mut BufReader<File>, command: &str) -> String {
        send(client, command);
        receive(client)
    }
    fn json_frame(line: &str, prefix: &str) -> serde_json::Value {
        serde_json::from_str(line.strip_prefix(prefix).unwrap()).unwrap()
    }
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings");
    let fixture = Arc::new(Mutex::new(AudioFixture::default()));
    let (core, inbox) = Core::new(Box::new(Backend(fixture.clone())), AudioPlan::Mixed).unwrap();
    let core = core.with_settings_path(settings.clone());
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    let (mut audio, _) = peer(Feed::Control, &inbox);
    assert_eq!(req(&mut audio, "subscribe audio"), "ok");
    assert_eq!(req(&mut control, "start"), "ok");
    assert_eq!(json_frame(&receive(&mut audio), "event audio-effective ")["effective"]["mode"], "mixed");

    fixture.lock().unwrap().block_commit = Some(settings.clone());
    let failure = req(&mut control, "audio-apply system_gain=25 mic_mute=on");
    assert_eq!(json_frame(&failure, "err audio-apply ")["code"], "persist");
    assert_eq!(req(&mut control, "audio-settings"), "audio-settings");
    {
        let state = fixture.lock().unwrap();
        assert_eq!(state.updates.len(), 2);
        assert_eq!(state.updates[0].levels.system_gain, Some(25));
        assert_eq!(state.updates[0].levels.mic_mute, Some(true));
        assert_eq!(state.config, AudioConfig::default());
    }
    std::fs::remove_dir(&settings).unwrap();

    assert_eq!(req(&mut control, "audio-apply system_gain=75 mic_mute=on input_device=mic.usb"), "ok");
    let active = json_frame(&receive(&mut audio), "event audio-effective ");
    assert_eq!(active["effective"]["system_gain"], 75);
    assert_eq!(active["effective"]["mic_mute"], true);
    assert!(active["effective"]["input_device"].is_null());
    assert_eq!(active["restart_required"], serde_json::json!(["input_device"]));
    let saved = std::fs::read_to_string(&settings).unwrap();
    assert!(saved.contains("system_gain=75"));
    assert!(saved.contains("input_device=mic.usb"));

    fixture.lock().unwrap().reject = true;
    let failure = req(&mut control, "audio-apply system_gain=60 mic_mute=off");
    assert_eq!(json_frame(&failure, "err audio-apply ")["code"], "backend");
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), saved);
    assert_eq!(json_frame(&req(&mut control, "audio-effective"), "audio-effective "), active);

    let first = json_frame(&req(&mut control, "audio-catalog"), "audio-catalog ");
    assert_eq!(first["total"], 50);
    let next = first["next"].as_u64().unwrap();
    let second = json_frame(&req(&mut control, &format!("audio-catalog {next}")), "audio-catalog ");
    assert_eq!(second["entries"][0]["id"], format!("output-{next:02}"));
    let sink = fixture.lock().unwrap().sink.clone().unwrap();
    sink(Event::AudioMeters(vec![AudioMeter { kind: AudioEntryKind::Output, id: "output-00".into(), peak: 342 }]));
    assert_eq!(json_frame(&receive(&mut audio), "event audio-meters ")[0]["peak"], 342);
    sink(Event::AudioCatalogChanged);
    assert_eq!(receive(&mut audio), "event audio-catalog-changed");
    assert!(req(&mut control, &format!("audio-catalog {next}")).starts_with("err "));

    assert_eq!(req(&mut control, "stop"), "ok");
    assert!(json_frame(&receive(&mut audio), "event audio-effective ")["effective"].is_null());
    assert_eq!(receive(&mut audio), "event audio-meters []");
    assert_eq!(req(&mut control, "start"), "ok");
    let restarted = json_frame(&receive(&mut audio), "event audio-effective ");
    assert_eq!(restarted["effective"]["input_device"], "mic.usb");
    assert_eq!(restarted["restart_required"], serde_json::json!([]));
    assert_eq!(req(&mut control, "quit"), "bye");
    server.join().unwrap();
}

#[test]
fn audio_degradation_is_announced_once_per_distinct_condition() {
    use contracts::{AppIdentity, AudioConfig, EffectiveAudio};
    let (mut core, _inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), AudioPlan::Mixed).unwrap();
    let degraded = |apps: &[&str], reasons: &[&str]| EffectiveAudio {
        config: AudioConfig::default(),
        fallback: reasons.iter().map(|r| r.to_string()).collect(),
        skipped_apps: apps.iter().map(|a| AppIdentity(a.to_string()).0).collect(),
    };
    let one = degraded(&["Firefox"], &["ApplicationAudioUnavailable"]);
    assert!(core.announce_audio_degradation(Some(&one)), "first occurrence is announced");
    // Capture restart with the same condition, and the stopped state in between: silent.
    assert!(!core.announce_audio_degradation(None));
    assert!(!core.announce_audio_degradation(Some(&one)));
    // Unconfirmed support is informational only.
    let info = degraded(&[], &["ApplicationAudioUnconfirmed"]);
    assert!(!core.announce_audio_degradation(Some(&info)), "unconfirmed is not announced and clears the memory");
    // The same condition after it had cleared is news again; a different app set is news too.
    assert!(core.announce_audio_degradation(Some(&one)));
    assert!(core.announce_audio_degradation(Some(&degraded(&["Firefox", "Zen"], &["ApplicationAudioUnavailable"]))));
}
