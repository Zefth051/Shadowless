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
    assert_eq!(receive(&mut control), "event interactive off");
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
    assert_eq!(receive(&mut control), "settings mic=off replay_secs=30 codec=h264 fps=30 autostart=off presence=off clip_while_recording=clip recovery_retention=24h");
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
    let replace = format!("trim {name} 0 1000 2 replace");
    let original = fs::read(&source).unwrap();
    send(&mut trim, &replace);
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
    assert_eq!(receive(&mut other), "err busy A trim is already running");
    send(&mut other, "cancel-trim");
    assert_eq!(receive(&mut other), "ok");
    assert_eq!(receive(&mut trim), "err Media operation cancelled");
    assert!(receive(&mut trim).starts_with("caps "));
    assert_eq!(
        receive(&mut events),
        "event trim-failed Media operation cancelled"
    );
    assert!(!clips.join("a clip % é_trimmed.mp4").exists());
    assert_eq!(fs::read(&source).unwrap(), original);
    assert!(fs::read_dir(&clips).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".shadowless-recovery-")));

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

    // Hide the overlay and disconnect the requester while another trim is
    // gated. A different subscriber must still see one successful export.
    let gate = directory.path().join("gated-ffmpeg.go");
    fs::remove_file(&gate).unwrap();
    fs::remove_file(&started).unwrap();
    let (mut overlay, overlay_closed) = peer(Feed::Overlay, &inbox);
    for _ in 0..4 {
        receive_overlay(&mut overlay);
    }
    send(&mut other, "interactive on");
    assert_eq!(receive(&mut other), "ok");
    assert_eq!(receive_overlay(&mut overlay), r#"{"ev":"interactive","on":true}"#);
    assert_eq!(receive(&mut events), "event interactive on");
    let (mut closing, closed) = peer(Feed::Control, &inbox);
    send(&mut closing, &command);
    assert_eq!(receive(&mut events), "event trim-progress 0");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.exists() {
        assert!(Instant::now() < deadline, "FFmpeg was not started");
        thread::sleep(Duration::from_millis(5));
    }
    send(&mut overlay, r#"{"ev":"overlay-closed"}"#);
    assert_eq!(receive_overlay(&mut overlay), r#"{"ev":"interactive","on":false}"#);
    assert_eq!(receive(&mut events), "event interactive off");
    assert_eq!(receive(&mut events), "event overlay-closed");
    drop(overlay);
    drop(closing);
    overlay_closed.recv_timeout(Duration::from_secs(5)).unwrap();
    closed.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!clips.join("a clip % é_trimmed_2.mp4").exists());
    fs::write(&gate, b"").unwrap();
    loop {
        let frame = receive(&mut events);
        if !frame.starts_with("event trim-progress ") {
            assert_eq!(frame, "event trim-done a%20clip%20%25%20%C3%A9_trimmed_2.mp4");
            break;
        }
    }
    assert_eq!(receive(&mut events), "event library-changed");
    send(&mut other, "library");
    assert!(receive(&mut other).contains("a%20clip%20%25%20%C3%A9_trimmed_2.mp4"));
    assert!(!clips.join("a clip % é_trimmed_3.mp4").exists());

    send(&mut other, "settings");
    assert!(receive(&mut other).contains("recovery_retention=24h"));
    send(&mut other, "set recovery_retention manual");
    assert_eq!(receive(&mut other), "ok");
    send(&mut other, "set recovery_retention immediate");
    assert!(receive(&mut other).starts_with("err "));
    send(&mut trim, &replace);
    assert_eq!(receive(&mut trim), format!("ok {name}"));
    let mut recovery_changed = false;
    loop {
        match receive(&mut events).as_str() {
            "event recovery-changed" => recovery_changed = true,
            "event library-changed" => break,
            _ => {}
        }
    }
    assert!(recovery_changed);
    let edited = fs::read(&source).unwrap();
    assert_ne!(edited, original);
    let request_json = |other: &mut BufReader<File>, command| -> serde_json::Value {
        send(other, command);
        serde_json::from_str(receive(other).strip_prefix("recovery ").unwrap()).unwrap()
    };
    assert_eq!(request_json(&mut other, "recovery usage")["bytes"], original.len());
    let list = request_json(&mut other, "recovery list");
    let id = list["entries"][0]["version_id"].as_str().unwrap();
    assert_eq!(list["entries"][0]["expires_at"], serde_json::Value::Null);
    send(&mut other, "recovery empty");
    assert!(receive(&mut other).starts_with("err "));
    send(&mut other, &format!("recovery restore {id} --as-copy saved%20copy.mp4"));
    assert_eq!(receive(&mut other), "ok");
    assert_eq!(receive(&mut events), "event library-changed");
    assert_eq!(fs::read(clips.join("saved copy.mp4")).unwrap(), original);
    send(&mut other, &format!("recovery restore {id}"));
    assert_eq!(receive(&mut other), "ok");
    assert_eq!(receive(&mut events), "event recovery-changed");
    assert_eq!(receive(&mut events), "event library-changed");
    assert_eq!(fs::read(&source).unwrap(), original);
    let list = request_json(&mut other, "recovery list");
    let displaced = &list["entries"][0];
    assert_eq!(displaced["reason"], "restore");
    assert_eq!(displaced["size"], edited.len());
    assert_eq!(request_json(&mut other, "recovery sweep"), 0);
    send(&mut other, &format!("recovery delete {}", displaced["version_id"].as_str().unwrap()));
    assert_eq!(receive(&mut other), "ok");
    assert_eq!(receive(&mut events), "event recovery-changed");
    send(&mut other, "recovery empty confirm=EMPTY");
    assert_eq!(receive(&mut other), "ok");
    assert_eq!(request_json(&mut other, "recovery usage")["count"], 0);
    send(&mut other, "quit");
    assert_eq!(receive(&mut other), "bye");
    server.join().unwrap();
}

#[test]
fn game_library_metadata_preserves_the_legacy_reply() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("星 % Game")).unwrap();
    for name in ["Replay_flat.mp4", "Instant-import.mp4", "星 % Game/rEcOrDiNg_1.MKV", "星 % Game/odd %.mp4"] {
        std::fs::write(root.join(name), b"v").unwrap();
    }
    let (core, inbox) = Core::new(Box::new(MockBackend::new(root.clone())), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.with_clips_dir(root).run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    let req = |client: &mut BufReader<File>, command: &str| {
        send(client, command);
        receive(client)
    };
    let legacy = req(&mut control, "library 0");
    let details = req(&mut control, "library-games 0");
    assert_eq!(req(&mut control, "quit"), "bye");
    server.join().unwrap();
    for reply in [&legacy, &details] {
        assert!(reply.starts_with("library total=4 next=end "), "{reply}");
    }
    let expected = [
        ("Replay_flat.mp4", ":replay"),
        ("Instant-import.mp4", ":clip"),
        ("%E6%98%9F%20%25%20Game%2FrEcOrDiNg_1.MKV", ":recording"),
        ("%E6%98%9F%20%25%20Game%2Fodd%20%25.mp4", ":clip"),
    ];
    for (name, metadata) in expected {
        assert!(legacy.split(' ').any(|token| token.ends_with(&format!(":{name}"))));
        assert!(details.split(' ').any(|token| token.ends_with(&format!(":{name}{metadata}"))));
    }
}

#[test]
fn filing_keeps_recovery_history_at_its_original_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let flat = root.join("Recording_same.mp4");
    if !marker_video(&flat) { return; }
    let original = std::fs::read(&flat).unwrap();
    let (mut core, inbox) = Core::new(Box::new(MockBackend::new(root.clone())), AudioPlan::Mixed).unwrap();
    core = core.with_clips_dir(root.clone()).with_game_detector(|| Some("A Game".into()));
    core.settings.set("game_folders", "on").unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    let (mut events, _) = peer(Feed::Control, &inbox);
    let req = |client: &mut BufReader<File>, command: &str| {
        send(client, command);
        receive(client)
    };
    assert_eq!(req(&mut events, "subscribe"), "ok");
    let replace = req(&mut control, "trim Recording_same.mp4 0 1000 replace");
    assert_eq!(replace, "ok Recording_same.mp4");
    while receive(&mut events) != "event library-changed" {}
    let reply = req(&mut control, "recovery list");
    let list: serde_json::Value = serde_json::from_str(reply.strip_prefix("recovery ").unwrap()).unwrap();
    let id = list["entries"][0]["version_id"].as_str().unwrap();

    inbox.send(Message::Backend(Event::ClipSaved { path: flat.clone(), ts: std::time::SystemTime::now() })).unwrap();
    assert_eq!(receive(&mut events), format!("event clip {}", flat.display()));
    assert!(!root.join("A Game").exists());
    assert_eq!(req(&mut control, &format!("recovery restore {id}")), "ok");
    assert_eq!(std::fs::read(&flat).unwrap(), original);
    assert_eq!(req(&mut control, "quit"), "bye");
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
    let core = core.with_game_detector(|| None);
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

#[test]
fn markers_use_the_recording_timeline_and_survive_stop() {
    let dir = tempfile::tempdir().unwrap();
    let (core, inbox) =
        Core::new(Box::new(MockBackend::new(dir.path().into())), AudioPlan::Mixed).unwrap();
    let clips = dir.path().to_owned();
    let server = thread::spawn(move || core.with_clips_dir(clips).run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    let req = |client: &mut BufReader<File>, command: &str| {
        send(client, command);
        receive(client)
    };

    assert_eq!(req(&mut control, "marker idle"), "err NotRecording");
    inbox.send(Message::Shortcut("marker".into())).unwrap();
    assert_eq!(req(&mut control, "capture-state").split_whitespace().next(), Some("capture-state"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    assert_eq!(req(&mut control, "start"), "ok");
    assert_eq!(req(&mut control, "marker replay"), "err NotRecording");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    assert_eq!(req(&mut control, "stop"), "ok");
    assert_eq!(req(&mut control, "start recording"), "ok");
    let first = req(&mut control, "marker first");
    let first: serde_json::Value = serde_json::from_str(first.strip_prefix("marker ").unwrap()).unwrap();
    assert_eq!(req(&mut control, "pause on"), "ok");
    assert_eq!(req(&mut control, "marker paused"), "err Recording paused");
    thread::sleep(Duration::from_millis(150));
    assert_eq!(req(&mut control, "set clip_while_recording marker"), "ok");
    assert!(req(&mut control, "save").contains("Recording paused"));
    assert_eq!(req(&mut control, "pause off"), "ok");
    thread::sleep(Duration::from_millis(20));
    let after = req(&mut control, "marker resumed");
    let after: serde_json::Value = serde_json::from_str(after.strip_prefix("marker ").unwrap()).unwrap();
    assert!(after["t"].as_f64().unwrap() > first["t"].as_f64().unwrap());
    assert_eq!(req(&mut control, "stop"), "ok");
    let path = std::path::Path::new(first["path"].as_str().unwrap());
    let reply = req(&mut control, &format!("markers {}", crate::library::escape(path.file_name().unwrap().to_str().unwrap())));
    let page: serde_json::Value = serde_json::from_str(reply.strip_prefix("markers ").unwrap()).unwrap();
    assert_eq!(page["markers"][0]["label"], "first");
    assert!(after["t"].as_f64().unwrap() - first["t"].as_f64().unwrap() < 0.14);
    assert_eq!(page["markers"].as_array().unwrap().len(), 2);
    assert_eq!(first["index"], 0);
    assert_eq!(page["markers"][1]["label"], "resumed");
    assert_eq!(page["markers"][1]["t"], after["t"]);

    let rows: Vec<_> = (0..30).map(|i| shadowless_media::Marker {
        t: f64::from(i),
        label: "🎬".repeat(100),
    }).collect();
    shadowless_media::write_markers(path, &rows).unwrap();
    let command = format!("markers {}", crate::library::escape(path.to_str().unwrap()));
    let mut next = 0;
    loop {
        let reply = req(&mut control, &format!("{command} {next}"));
        let page: serde_json::Value = serde_json::from_str(reply.strip_prefix("markers ").unwrap()).unwrap();
        let received: Vec<shadowless_media::Marker> = serde_json::from_value(page["markers"].clone()).unwrap();
        assert!(!received.is_empty());
        assert_eq!(received, rows[next..next + received.len()]);
        next += received.len();
        if page["next"].is_null() { break; }
        assert_eq!(page["next"], next);
    }
    assert_eq!(next, rows.len());
    assert_eq!(req(&mut control, "quit"), "bye");
    server.join().unwrap();
}

#[test]
fn capture_state_and_save_policy_follow_both_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let clips = dir.path().to_owned();
    let settings_path = clips.join("settings");
    let (core, inbox) =
        Core::new(Box::new(MockBackend::new(clips.clone())), AudioPlan::Mixed).unwrap();
    let server_settings = settings_path.clone();
    let server = thread::spawn(move || core.with_clips_dir(clips).with_settings_path(server_settings).run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    let (mut events, _) = peer(Feed::Control, &inbox);
    let req = |client: &mut BufReader<File>, command: &str| {
        send(client, command);
        receive(client)
    };
    let state = |client: &mut BufReader<File>, replay: bool, recording: bool, paused: bool| {
        let reply = req(client, "capture-state");
        let status: serde_json::Value = serde_json::from_str(reply.strip_prefix("capture-state ").unwrap()).unwrap();
        assert_eq!(status, serde_json::json!({
            "replay_active": replay, "recording_active": recording, "paused": paused,
        }));
    };
    assert_eq!(req(&mut events, "subscribe"), "ok");
    assert_eq!(req(&mut control, "start both"), "ok");
    assert_eq!(receive(&mut events), "event state replaying");
    state(&mut control, true, false, false);
    assert_eq!(req(&mut control, "marker"), "err NotRecording");
    assert_eq!(req(&mut control, "record on"), "ok");
    assert_eq!(receive(&mut events), "event recording true");
    state(&mut control, true, true, false);
    assert_eq!(req(&mut control, "save"), "ok");
    assert!(receive(&mut events).starts_with("event clip "));
    assert!(req(&mut control, "set clip_while_recording both").starts_with("err "));
    assert_eq!(req(&mut control, "set clip_while_recording clip+marker"), "ok");
    assert_eq!(crate::settings::Settings::load(&settings_path).clip_while_recording, ClipWhileRecording::ClipAndMarker);
    assert_eq!(req(&mut control, "save"), "ok");
    let event = receive(&mut events);
    let marker: serde_json::Value = serde_json::from_str(event.strip_prefix("event marker-added ").unwrap()).unwrap();
    assert_eq!(marker["label"], "clip");
    assert_eq!(marker["index"], 0);
    assert!(receive(&mut events).starts_with("event clip "));
    inbox.send(Message::Shortcut("marker".into())).unwrap();
    let event = receive(&mut events);
    let marker: serde_json::Value = serde_json::from_str(event.strip_prefix("event marker-added ").unwrap()).unwrap();
    assert_eq!(marker["label"], "");
    assert_eq!(marker["index"], 1);
    assert_eq!(req(&mut control, "record off"), "ok");
    assert_eq!(receive(&mut events), "event recording false");
    state(&mut control, true, false, false);
    assert_eq!(req(&mut control, "set clip_while_recording marker"), "ok");
    assert_eq!(req(&mut control, "save"), "ok");
    assert!(receive(&mut events).starts_with("event clip "));
    assert_eq!(req(&mut control, "stop"), "ok");
    state(&mut control, false, false, false);
    assert_eq!(req(&mut control, "quit"), "bye");
    server.join().unwrap();
}

fn marker_video(path: &std::path::Path) -> bool {
    use std::process::Command;
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return false;
    }
    assert!(Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=96x64:r=60000/1001",
            "-t", "2", "-c:v", "libx264", "-threads", "1"])
        .arg(path).status().unwrap().success());
    true
}

fn wait_for_chapters(path: &std::path::Path) {
    let journal = shadowless_media::marker_sidecar_path(path);
    let deadline = Instant::now() + Duration::from_secs(5);
    while journal.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!journal.exists(), "The journal was not finalized: {}", journal.display());
}

#[test]
fn stop_and_recovery_embed_chapters_and_core_exports_them() {
    use shadowless_media::{append_marker, Marker};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let recovery = root.join("game").join("Recovered.mp4");
    std::fs::create_dir(recovery.parent().unwrap()).unwrap();
    if !marker_video(&recovery) { return; }
    let rows = [Marker { t: 0.417, label: "Hit \"two\"".into() }];
    append_marker(&recovery, &rows[0]).unwrap();
    let journal = shadowless_media::marker_sidecar_path(&recovery);
    // Simulate a crash between appending a row and its terminating newline.
    std::fs::OpenOptions::new().append(true).open(&journal).unwrap()
        .write_all(b"{\"t\":0.9,\"la").unwrap();
    let (core, inbox) = Core::new(Box::new(MockBackend::new(root.into())), AudioPlan::Mixed).unwrap();
    let clips = root.to_owned();
    let server = thread::spawn(move || core.with_clips_dir(clips).run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    let req = |client: &mut BufReader<File>, command: &str| {
        send(client, command);
        receive(client)
    };

    wait_for_chapters(&recovery);
    assert!(req(&mut control, "probe game%2FRecovered.mp4").starts_with("probe "));
    let thumb = req(&mut control, "thumb game%2FRecovered.mp4 100 48");
    let thumb = crate::library::decode_token(thumb.strip_prefix("thumb ").unwrap()).unwrap();
    assert!(std::fs::read(&thumb).unwrap().starts_with(&[0xff, 0xd8]));
    std::fs::remove_file(thumb).unwrap();
    let reply = req(&mut control, "markers game/Recovered.mp4");
    let page: serde_json::Value = serde_json::from_str(reply.strip_prefix("markers ").unwrap()).unwrap();
    assert_eq!(page["markers"], serde_json::to_value(&rows).unwrap());
    for (format, expected) in [("json", "\"t\": 0.417"), ("csv", "0.417,\"Hit \"\"two\"\"\""), ("edl", "00:00:00:25")] {
        let reply = req(&mut control, &format!("export-markers game/Recovered.mp4 {format}"));
        let name = crate::library::unescape(reply.strip_prefix("ok ").unwrap()).unwrap();
        let contents = std::fs::read_to_string(root.join(&name)).unwrap();
        assert!(contents.contains(expected), "{format}: {contents}");
    }
    assert!(req(&mut control, "export-markers game/Recovered.mp4 invalid").starts_with("err "));
    assert!(req(&mut control, "export-markers ../outside.mp4 json").starts_with("err "));

    assert_eq!(req(&mut control, "start recording"), "ok");
    let before = req(&mut control, "marker before");
    let before: serde_json::Value = serde_json::from_str(before.strip_prefix("marker ").unwrap()).unwrap();
    let recording = std::path::PathBuf::from(before["path"].as_str().unwrap());
    assert_eq!(req(&mut control, "pause on"), "ok");
    assert_eq!(req(&mut control, "marker paused"), "err Recording paused");
    std::fs::copy(&recovery, &recording).unwrap();
    thread::sleep(Duration::from_millis(170));
    assert_eq!(req(&mut control, "pause off"), "ok");
    thread::sleep(Duration::from_millis(30));
    let after = req(&mut control, "marker resumed");
    let after: serde_json::Value = serde_json::from_str(after.strip_prefix("marker ").unwrap()).unwrap();
    assert_eq!(req(&mut control, "stop"), "ok");
    wait_for_chapters(&recording);
    let service = shadowless_media::MediaService::new(root, Default::default()).unwrap();
    let chapters = service.chapters(&recording, &Default::default()).unwrap();
    assert_eq!(chapters.len(), 2);
    assert_eq!(chapters[0].label, "before");
    assert_eq!(chapters[1].label, "resumed");
    assert!((chapters[1].t - after["t"].as_f64().unwrap()).abs() < 0.001);
    assert!(chapters[1].t - chapters[0].t < 0.15);

    assert_eq!(req(&mut control, "quit"), "bye");
    server.join().unwrap();
}

#[test]
fn replay_saved_during_recording_exports_without_markers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let fixture = root.join("fixture.mp4");
    if !marker_video(&fixture) { return; }
    let (core, inbox) = Core::new(Box::new(MockBackend::new(root.into())), AudioPlan::Mixed).unwrap();
    let clips = root.to_owned();
    let server = thread::spawn(move || core.with_clips_dir(clips).run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    let (mut events, _) = peer(Feed::Control, &inbox);
    let req = |client: &mut BufReader<File>, command: &str| {
        send(client, command);
        receive(client)
    };

    assert_eq!(req(&mut control, "start both"), "ok");
    assert_eq!(req(&mut control, "record on"), "ok");
    assert_eq!(req(&mut control, "set clip_while_recording clip+marker"), "ok");
    assert_eq!(req(&mut events, "subscribe"), "ok");
    assert_eq!(req(&mut control, "save"), "ok");
    let marker = receive(&mut events);
    let marker: serde_json::Value = serde_json::from_str(marker.strip_prefix("event marker-added ").unwrap()).unwrap();
    let recording = std::path::Path::new(marker["path"].as_str().unwrap());
    let clip = receive(&mut events);
    let clip = std::path::Path::new(clip.strip_prefix("event clip ").unwrap());
    assert_ne!(recording, clip);
    std::fs::copy(&fixture, recording).unwrap();
    std::fs::copy(&fixture, clip).unwrap();
    assert!(!shadowless_media::marker_sidecar_path(clip).exists());

    assert_eq!(req(&mut control, "record off"), "ok");
    // The mock does not generate a save event for its placeholder recording file.
    // Deliver the finalized paths in the same form as the GSR adapter.
    inbox.send(Message::Backend(Event::ClipSaved { path: recording.into(), ts: std::time::SystemTime::now() })).unwrap();
    wait_for_chapters(recording);
    let service = shadowless_media::MediaService::new(root, Default::default()).unwrap();
    assert_eq!(service.chapters(recording, &Default::default()).unwrap()[0].label, "clip");
    let name = crate::library::escape(clip.file_name().unwrap().to_str().unwrap());
    assert_eq!(req(&mut control, &format!("markers {name}")), r#"markers {"markers":[],"next":null}"#);
    let export = req(&mut control, &format!("trim {name} 0 1000"));
    let export = crate::library::unescape(export.strip_prefix("ok ").unwrap()).unwrap();
    assert!(service.chapters(std::path::Path::new(&export), &Default::default()).unwrap().is_empty());
    assert_eq!(req(&mut control, "quit"), "bye");
    server.join().unwrap();
}

#[test]
fn audio_groups_view_and_limit_are_enforced_by_core() {
    fn req(client: &mut BufReader<File>, command: &str) -> String {
        send(client, command);
        receive(client)
    }
    let (core, inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);

    // Nothing stored: the defaults are shown (read-only view).
    let defaults = req(&mut control, "audio-groups");
    assert!(defaults.starts_with("audio-groups game,Game,game,ec,"), "{defaults}");
    // 7 individual app tracks exceed the mock backend's 6-track limit: refused, nothing stored.
    let seven = (1..=7).map(|n| format!("app:A{n}")).collect::<Vec<_>>().join("+");
    assert!(req(&mut control, &format!("audio-apply audio_groups=g,G,g,ei,{seven}")).starts_with("err audio-apply "));
    assert_eq!(req(&mut control, "audio-settings"), "audio-settings");
    // A valid layout is stored and returned as the groups in force.
    assert_eq!(req(&mut control, "audio-apply audio_groups=g,Game,g,ec,app:Zen%20Game;m,Mic,mic,ec,mic"), "ok");
    assert_eq!(req(&mut control, "audio-groups"), "audio-groups g,Game,g,ec,app:Zen%20Game;m,Mic,mic,ec,mic");
    send(&mut control, "quit");
    server.join().unwrap();
}


#[cfg(target_os = "linux")]
#[path = "../../tests/support/media_lifecycle.rs"]
mod media_lifecycle;
