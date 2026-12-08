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
