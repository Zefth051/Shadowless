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

#[track_caller]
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

pub(crate) fn assert_recording_capability_replies(
    backend: Box<dyn CaptureBackend>,
    expected: [bool; 3],
) {
    let (core, inbox) = Core::new(backend, AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    send(&mut control, "caps");
    let caps = receive(&mut control);
    send(&mut control, "capture-caps");
    let capture = receive(&mut control);
    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
    server.join().unwrap();

    let capture: serde_json::Value =
        serde_json::from_str(capture.strip_prefix("capture-caps ").unwrap()).unwrap();
    for (key, value) in ["recording", "pause", "combined"].into_iter().zip(expected) {
        let field = format!("{key}={value}");
        assert!(caps.split_ascii_whitespace().any(|entry| entry == field), "{caps}");
        assert_eq!(capture[key], value, "{key}");
    }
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
        let (mut core, inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), audio).unwrap();
        core.advanced_app_audio = true;
        let server = thread::spawn(move || core.run().unwrap());
        let (mut control, _) = peer(Feed::Control, &inbox);
        send(&mut control, "caps");
        assert_eq!(
            receive(&mut control),
            format!("caps per_app_audio=true tracks=Some(6) game=false recording=true pause=true combined=true {expected}")
        );
        send(&mut control, "quit");
        assert_eq!(receive(&mut control), "bye");
        server.join().unwrap();
    }
}

#[test]
fn diagnostics_export_writes_a_sanitized_bundle_and_rejects_bad_destinations() {
    let dir = tempfile::tempdir().unwrap();
    let (core, inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    shadowless_diagnostics::notice!("Shadowless: probe from {} token={}", "/home/someone/Videos/secret.mp4", "abc");
    for bad in ["diagnostics export relative.zip", "diagnostics export /tmp/x.txt"] {
        send(&mut control, bad);
        assert!(receive(&mut control).starts_with("err"), "{bad}");
    }
    let zip = dir.path().join("diag.zip");
    send(&mut control, &format!("diagnostics export {}", zip.display()));
    assert_eq!(receive(&mut control), "ok");
    let bytes = std::fs::read(&zip).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("\naudio ") && text.contains("\nsettings ") && text.contains(&format!("Shadowless {} (Core", shadowless_update::build_label())), "{text}");
    assert!(text.contains("Shadowless") && text.contains("probe from <…> token="));
    assert!(!text.contains("secret.mp4") && !text.contains("abc"));
    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
    server.join().unwrap();
}

#[cfg(all(target_os = "linux", not(feature = "public-updates")))]
#[test]
fn update_verbs_are_inert_in_development_builds() {
    let (core, inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    send(&mut control, "update status");
    let status: serde_json::Value = serde_json::from_str(receive(&mut control).strip_prefix("update ").unwrap()).unwrap();
    assert_eq!((status["enabled"].as_bool(), status["state"].as_str()), (Some(false), Some("idle")));
    for verb in ["update check", "update install 9.9.9"] {
        send(&mut control, verb);
        let reply = receive(&mut control);
        assert!(reply.starts_with("err") && reply.contains("disabled in this build"), "{verb}: {reply}");
    }
    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
    server.join().unwrap();
}

#[test]
fn diagnostics_audio_summary_shows_shape_never_identifiers() {
    let state = serde_json::json!({
        "mode": "tracks", "output_device": "alsa_output.usb-Personal_Headset", "input_device": null,
        "tracks": [{"number": 2, "role": "application", "id": "discord"}],
        "skipped_apps": ["Spotify", "Firefox"], "fallback": ["ApplicationAudioUnconfirmed"], "ready": true,
    });
    let text = audio_summary(&state);
    assert!(!text.contains("Headset") && !text.contains("discord") && !text.contains("Spotify"), "{text}");
    assert!(text.contains("skipped_apps=[2]") && text.contains("input_device=null") && text.contains("ready=true"), "{text}");
}

#[test]
fn overlay_config_carries_the_input_hud_only_when_a_layout_is_chosen() {
    let (mut core, _inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), AudioPlan::Mixed).unwrap();
    let off: serde_json::Value = serde_json::from_str(&core.overlay_config()).unwrap();
    assert_eq!((off["hud"].as_str(), off.get("hkeys")), (Some("none"), None));
    core.settings.look.insert("input_layout".into(), "arrows".into());
    core.settings.look.insert("input_scale".into(), "150".into());
    let on: serde_json::Value = serde_json::from_str(&core.overlay_config()).unwrap();
    if !contracts::INPUT_OVERLAY {
        assert_eq!((on["hud"].as_str(), on.get("hkeys")), (Some("none"), None));
        return;
    }
    assert_eq!((on["hud"].as_str(), on["hscale"].as_i64(), on["hcorner"].as_str()), (Some("arrows"), Some(150), Some("bottom-left")));
    assert_eq!((on["hw"].as_i64(), on["hh"].as_i64()), (Some(720), Some(440)));
    assert!(on["hkeys"].as_str().unwrap().contains("|↑|round|"), "{on}");
}

#[test]
fn replay_and_overlay_protocol_survive_closing_every_client() {
    // The same stream handlers as the pathname listener, also runnable when bind is sandboxed.
    let dir = tempfile::tempdir().unwrap();
    let backend = RecordingBackend {
        mock: MockBackend::new(dir.path().into()),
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
    // The portal and Windows hotkey services deliver this message without an InputService.
    inbox.send(Message::Shortcut("toggle-overlay".into())).unwrap();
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
    // Like the overlay feed's snapshot above, a reconnecting dashboard learns that it is shown.
    assert_eq!(receive(&mut control), "event interactive on");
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
    assert_eq!(receive(&mut control), format!("event clip {}", dir.path().join("clip-1.mp4").display()));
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
    assert_eq!(receive(&mut control), "settings mic=on replay_secs=30 codec=h264 fps=30 autostart=off presence=off clip_while_recording=clip recovery_retention=24h");
    send(&mut control, "set mic on");
    assert_eq!(receive(&mut control), "ok");
    send(&mut control, "caps");
    assert!(receive(&mut control).split_ascii_whitespace().any(|field| field == "audio=tracks:1=system,2=mic"));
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
    // off explicitly: untouched
    core.settings.set("game_folders", "off").unwrap();
    assert_eq!(core.file_clip(clip.clone()), clip);
    // on: files into detected game folder
    core.settings.set("game_folders", "on").unwrap();
    let moved = core.file_clip(clip.clone());
    assert_eq!(moved, dir.join("Test Game").join("clip-1.mp4"));
    assert!(moved.exists() && !clip.exists());
    // no focused game: files into Desktop subfolder
    let other = dir.join("clip-2.mp4");
    std::fs::write(&other, b"y").unwrap();
    let mut core = core.with_game_detector(|| None);
    let moved_desktop = core.file_clip(other.clone());
    assert_eq!(moved_desktop, dir.join("Desktop").join("clip-2.mp4"));
    assert!(moved_desktop.exists() && !other.exists());
    assert_eq!(core.saved_title(&moved_desktop), "Clip saved", "filing into Desktop is not a failure");
    // a path outside the clips dir is never moved
    let outside = std::env::temp_dir().join(format!("shadowless-outside-{}.mp4", std::process::id()));
    std::fs::write(&outside, b"z").unwrap();
    let mut core = core.with_game_detector(|| Some("Game".to_owned()));
    assert_eq!(core.file_clip(outside.clone()), outside);
    assert!(outside.exists());
    let _ = std::fs::remove_file(&outside);
    // Filing fails (a file blocks the game folder): the clip stays in the main folder and the toast says so, once.
    std::fs::write(dir.join("Blocked"), b"not a folder").unwrap();
    let mut core = core.with_game_detector(|| Some("Blocked".to_owned()));
    let kept = dir.join("clip-3.mp4");
    std::fs::write(&kept, b"w").unwrap();
    assert_eq!(core.file_clip(kept.clone()), kept);
    assert_eq!(core.saved_title(&kept), "Clip saved in main folder");
    assert_eq!(core.saved_title(&kept), "Clip saved");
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
    let before = std::fs::read_to_string(&settings).unwrap();
    assert_eq!(before, "fps=144\naudio_mode=dual\naudio_separate=game,chat,music,mic\n");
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
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), before);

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
        // RC9 session: the start may wait on the portal picker, so Core answers first (the launcher's 10 s deadline).
        send(&mut control, "capture-effective");
        assert_eq!(receive(&mut control), "capture-effective null", "answers before the launch replay starts");
        // A readiness probe alone does not release it (a timed-out probe's queued `caps` must not block the next one)...
        send(&mut control, "caps");
        assert!(receive(&mut control).starts_with("caps "));
        thread::sleep(std::time::Duration::from_millis(300));
        send(&mut control, "capture-effective");
        assert_eq!(receive(&mut control), "capture-effective null");
        // ...nor a (resident) overlay attaching; the launcher's explicit signal does.
        let _overlay = peer(Feed::Overlay, &inbox);
        thread::sleep(std::time::Duration::from_millis(300));
        send(&mut control, "capture-effective");
        assert_eq!(receive(&mut control), "capture-effective null");
        send(&mut control, "launch-ready");
        assert_eq!(receive(&mut control), "ok");
        // Armed, but it waits for the dashboard's subscription (it must see the portal-select event).
        thread::sleep(std::time::Duration::from_millis(300));
        send(&mut control, "capture-effective");
        assert_eq!(receive(&mut control), "capture-effective null");
        let (mut dashboard, _) = peer(Feed::Control, &inbox);
        send(&mut dashboard, "subscribe");
        assert_eq!(receive(&mut dashboard), "ok");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let started = loop {
            send(&mut control, "capture-effective");
            let on = receive(&mut control) != "capture-effective null";
            if on || std::time::Instant::now() >= deadline { break on; }
            thread::sleep(std::time::Duration::from_millis(100));
        };
        assert_eq!(started, expected);
        send(&mut control, "quit");
        assert_eq!(receive(&mut control), "bye");
        server.join().unwrap();
    }
    // Review: a Stop before the launch replay fired cancels it.
    let settings = temp.path().join("settings-stop");
    std::fs::write(&settings, "replay_on_launch=on").unwrap();
    let (core, inbox) = Core::new(Box::new(MockBackend::new(temp.path().into())), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.with_settings_path(settings).run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    send(&mut control, "stop");
    let _ = receive(&mut control);
    send(&mut control, "launch-ready");
    assert_eq!(receive(&mut control), "ok");
    let (mut dashboard, _) = peer(Feed::Control, &inbox);
    send(&mut dashboard, "subscribe");
    assert_eq!(receive(&mut dashboard), "ok");
    thread::sleep(std::time::Duration::from_millis(500));
    send(&mut control, "capture-effective");
    assert_eq!(receive(&mut control), "capture-effective null");
    {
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
    let (mut core, inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), AudioPlan::Mixed).unwrap();
    core.advanced_app_audio = true;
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
                std::fs::remove_file(&path).unwrap();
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
    let initial = std::fs::read_to_string(&settings).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    let (mut audio, _) = peer(Feed::Control, &inbox);
    assert_eq!(req(&mut audio, "subscribe audio"), "ok");
    assert_eq!(req(&mut control, "start"), "ok");
    assert_eq!(json_frame(&receive(&mut audio), "event audio-effective ")["effective"]["mode"], "tracks");
    let expected = fixture.lock().unwrap().config.clone();

    fixture.lock().unwrap().block_commit = Some(settings.clone());
    let failure = req(&mut control, "audio-apply audio_mode=groups system_gain=25 mic_mute=on");
    assert_eq!(json_frame(&failure, "err audio-apply ")["code"], "persist");
    assert_eq!(req(&mut control, "audio-settings"), "audio-settings audio_mode=dual audio_separate=game,chat,music,mic");
    {
        let state = fixture.lock().unwrap();
        assert_eq!(state.updates.len(), 2);
        assert_eq!(state.updates[0].levels.system_gain, Some(25));
        assert_eq!(state.updates[0].levels.mic_mute, Some(true));
        assert_eq!(state.config, expected);
    }
    std::fs::remove_dir(&settings).unwrap();
    std::fs::write(&settings, initial).unwrap();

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
    // Per-app capture covering every output (0.3 behaviour with a selected output) is informational, not a toast.
    assert!(!core.announce_audio_degradation(Some(&degraded(&[], &["DynamicAudioUsesAllOutputs"]))));
    // Losing per-app capture is never silent and is said in words, not codes.
    let reduced = degraded(&[], &["ReducedCapabilityStaticAudio", "DynamicAudioContractMissing"]);
    assert!(core.announce_audio_degradation(Some(&reduced)));
    let (title, detail) = super::audio::degradation_message(&reduced);
    assert_eq!(title, "Per-app audio unavailable");
    assert!(detail.contains("one mixed PC track") && detail.contains("DynamicAudioContractMissing"), "{detail}");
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
fn replay_shortcut_reports_the_recorder_failure_to_the_dashboard() {
    const REASON: &str = "Replay audio is incomplete: PipeWire routes (router-disconnected)";
    struct FailedReplay;
    impl CaptureBackend for FailedReplay {
        fn capabilities(&self) -> Capabilities { Capabilities::default() }
        fn start(&mut self, _: CaptureMode, _: &AudioPlan) -> Result<(), BackendError> { Ok(()) }
        fn save_clip(&mut self) -> Result<(), BackendError> { Err(BackendError::Transient(REASON.into())) }
        fn stop(&mut self) {}
        fn events(&mut self, _: EventSink) {}
    }

    let (core, inbox) = Core::new(Box::new(FailedReplay), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    send(&mut control, "start");
    assert_eq!(receive(&mut control), "ok");
    send(&mut control, "subscribe");
    assert_eq!(receive(&mut control), "ok");
    inbox.send(Message::Shortcut("save-replay".into())).unwrap();
    assert_eq!(receive(&mut control), format!("event failed Could not save the clip: {REASON}"));
    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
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
    let state = |client: &mut BufReader<File>, replay: bool, recording: bool, attachable: bool| {
        let reply = req(client, "capture-state");
        let status: serde_json::Value = serde_json::from_str(reply.strip_prefix("capture-state ").unwrap()).unwrap();
        assert_eq!(status, serde_json::json!({
            "replay_active": replay, "recording_active": recording, "paused": false,
            "replay_attachable": attachable,
        }));
    };
    assert_eq!(req(&mut control, "start"), "ok");
    state(&mut control, true, false, false);
    assert_eq!(req(&mut control, "stop"), "ok");
    assert_eq!(req(&mut events, "subscribe"), "ok");
    assert_eq!(req(&mut control, "set game_folders off"), "ok");
    assert_eq!(req(&mut control, "start both"), "ok");
    assert_eq!(receive(&mut events), "event state replaying");
    state(&mut control, true, false, true);
    assert_eq!(req(&mut control, "marker"), "err NotRecording");
    assert_eq!(req(&mut control, "record on"), "ok");
    assert_eq!(receive(&mut events), "event recording true");
    state(&mut control, true, true, true);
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
    state(&mut control, true, false, true);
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
            "-t", "2", "-c:v", "mpeg4", "-threads", "1"])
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
    // Much longer than the limit below, which leaves room for a busy machine.
    thread::sleep(Duration::from_millis(1500));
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
    assert!(chapters[1].t - chapters[0].t < 1.0);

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

    assert_eq!(req(&mut control, "set game_folders off"), "ok");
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
    // Static routing (0.3 "per-application audio off", migrated) would ignore app groups and the app has no routing
    // control: editing groups is the user asking for per-app audio again, so it returns routing to automatic.
    assert_eq!(req(&mut control, "audio-apply audio_routing=static"), "ok");
    assert!(req(&mut control, "audio-settings").contains("audio_routing=static"));
    assert_eq!(req(&mut control, "audio-apply audio_groups=c,Chat,c,ec,app:Discord;m,Mic,mic,ec,mic"), "ok");
    assert!(req(&mut control, "audio-settings").contains("audio_routing=static"), "legacy groups keep the saved routing");
    // Only static is lifted: an explicit dynamic choice survives a group edit.
    assert_eq!(req(&mut control, "audio-apply audio_routing=dynamic"), "ok");
    assert_eq!(req(&mut control, "audio-apply audio_groups=c,Chat,c,ec,app:Discord;m,Mic,mic,ec,mic"), "ok");
    assert!(req(&mut control, "audio-settings").contains("audio_routing=dynamic"));
    // Explicit routing in the same request wins.
    assert_eq!(req(&mut control, "audio-apply audio_groups=c,Chat,c,ec,app:Discord audio_routing=static"), "ok");
    assert!(req(&mut control, "audio-settings").contains("audio_routing=static"));
    send(&mut control, "quit");
    server.join().unwrap();
}

#[test]
fn audio_mode_and_separation_commit_independently_and_preview_the_fixed_tracks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings");
    let original = "audio_mode=groups\taudio_separate=chat,game  audio_routes=auto audio_groups=auto\r\n\
                    system_audio=on mic=on audio_routing=legacy input_device=usb-mic system_gain=87\r\n";
    std::fs::write(&path, original).unwrap();
    let (core, inbox) = Core::new(Box::new(MockBackend::new(dir.path().into())), AudioPlan::Mixed).unwrap();
    let mut core = core.with_settings_path(path.clone());
    core.advanced_app_audio = true;
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    let mut request = |line: &str| {
        send(&mut control, line);
        receive(&mut control)
    };
    let json = |reply: String, prefix: &str| -> serde_json::Value {
        serde_json::from_str(reply.strip_prefix(prefix).unwrap()).unwrap()
    };

    for (args, code, key) in [
        ("audio_mode=auto", "invalid-value", "audio_mode"),
        ("audio_separate=game,game", "invalid-value", "audio_separate"),
        ("audio_mode=single audio_separate=pc", "invalid-value", "audio_separate"),
        ("audio_mode=single audio_mode=groups", "duplicate-setting", "audio_mode"),
    ] {
        let error = json(request(&format!("audio-apply {args}")), "err audio-apply ");
        assert_eq!(error["code"], code);
        assert_eq!(error["key"], key);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
    assert_eq!(request("audio-apply audio_mode=single"), "ok");
    let switched = original.replace("audio_mode=groups", "audio_mode=single");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), switched);
    let single = json(request("audio-effective"), "audio-effective ");
    assert_eq!(single["audio_mode"], "single");
    assert_eq!(single["audio_separate"], "game,chat");
    assert_eq!(single["planned_tracks"], serde_json::json!(["Mixed audio"]));
    assert_eq!(request("audio-apply audio_mode=groups"), "ok");
    let groups = json(request("audio-effective"), "audio-effective ");
    assert_eq!(groups["planned_tracks"], serde_json::json!(["PC", "Game", "Chat"]));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

    assert_eq!(request("audio-apply audio_separate=mic"), "ok");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original.replace("audio_separate=chat,game", "audio_separate=mic"));
    assert_eq!(json(request("audio-effective"), "audio-effective ")["planned_tracks"],
        serde_json::json!(["PC", "Microphone"]));
    assert_eq!(request("quit"), "bye");
    server.join().unwrap();
}


#[cfg(target_os = "linux")]
#[path = "../../tests/support/media_lifecycle.rs"]
mod media_lifecycle;

// ---- Shutdown vs. real export lifecycle (real Core run loop, real FFmpeg behind a gate; no production delays) ----

/// A running Core with real FFmpeg held at a gate: `.started` appears when the export spawned FFmpeg, `.go` releases it.
struct Gated {
    directory: tempfile::TempDir,
    clips: std::path::PathBuf,
    source: std::path::PathBuf,
    inbox: Inbox,
    server: Option<thread::JoinHandle<()>>,
}

fn gated_core() -> Option<Gated> {
    use shadowless_media::ToolPaths;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    let mut tools = ToolPaths::default();
    for tool in [&tools.ffmpeg, &tools.ffprobe] {
        if !Command::new(tool).arg("-version").output().is_ok_and(|o| o.status.success()) {
            eprintln!("Skipping gated export fixture: {} is missing", tool.display());
            return None;
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let clips = directory.path().join("clips");
    std::fs::create_dir(&clips).unwrap();
    let source = clips.join("fixture.mp4");
    let status = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=10:duration=2",
            "-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-c:v", "mpeg4", "-c:a", "aac"])
        .arg(&source).status().unwrap();
    assert!(status.success());
    tools.ffmpeg = directory.path().join("gated-ffmpeg");
    std::fs::write(&tools.ffmpeg, "#!/bin/sh\n: > \"$0.started\"\nwhile [ ! -f \"$0.go\" ]; do sleep 0.02; done\nexec ffmpeg \"$@\"\n").unwrap();
    std::fs::set_permissions(&tools.ffmpeg, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (mut core, inbox) = Core::new(Box::new(MockBackend::new(clips.clone())), AudioPlan::Mixed).unwrap();
    core.media.tools = tools;
    let server_clips = clips.clone();
    let server = thread::spawn(move || { core.with_clips_dir(server_clips).run().unwrap(); });
    Some(Gated { directory, clips, source, inbox, server: Some(server) })
}

impl Gated {
    fn wait_started(&self) {
        let started = self.directory.path().join("gated-ffmpeg.started");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started.exists() {
            assert!(Instant::now() < deadline, "FFmpeg was not started");
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn join(&mut self) { self.server.take().unwrap().join().unwrap(); }
    fn open_gate(&self) { std::fs::write(self.directory.path().join("gated-ffmpeg.go"), b"").unwrap(); }
    /// Everything a cancelled or crashed operation could leave behind next to the clips.
    fn residue(&self) -> Vec<String> {
        std::fs::read_dir(&self.clips).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != "fixture.mp4").collect()
    }
}

#[test]
fn quit_during_an_active_export_cancels_it_without_residue_and_never_touches_the_original() {
    let Some(mut core) = gated_core() else { return };
    let original = std::fs::read(&core.source).unwrap();
    let (mut trim, _) = peer(Feed::Control, &core.inbox);
    let (mut other, _) = peer(Feed::Control, &core.inbox);
    let (mut events, _) = peer(Feed::Control, &core.inbox);
    send(&mut events, "subscribe");
    assert_eq!(receive(&mut events), "ok");
    send(&mut trim, "trim fixture.mp4 0 1000 all");
    assert_eq!(receive(&mut events), "event trim-progress 0");
    core.wait_started();
    // New incompatible work is refused while the export runs (this is what a pending quit relies on).
    send(&mut other, "trim fixture.mp4 0 500 all");
    assert_eq!(receive(&mut other), "err busy A trim is already running");
    send(&mut other, "trim fixture.mp4 0 500 all replace");
    assert_eq!(receive(&mut other), "err busy A trim is already running");
    // Quit while the export is genuinely active: Core cancels it, joins it and exits.
    send(&mut other, "quit");
    assert_eq!(receive(&mut other), "bye");
    core.join();
    assert_eq!(std::fs::read(&core.source).unwrap(), original);
    assert!(core.residue().is_empty(), "left behind: {:?}", core.residue());
}

#[test]
fn quit_after_the_export_completed_finds_the_output_published_and_valid() {
    let Some(mut core) = gated_core() else { return };
    let (mut trim, _) = peer(Feed::Control, &core.inbox);
    let (mut events, _) = peer(Feed::Control, &core.inbox);
    send(&mut events, "subscribe");
    assert_eq!(receive(&mut events), "ok");
    send(&mut trim, "trim fixture.mp4 0 1000 all");
    assert_eq!(receive(&mut events), "event trim-progress 0");
    core.wait_started();
    core.open_gate();
    assert_eq!(receive(&mut trim), "ok fixture_trimmed.mp4");
    // "trim-done" is the publication event: only after it may a pending quit proceed.
    loop {
        let frame = receive(&mut events);
        if frame == "event trim-done fixture_trimmed.mp4" { break; }
        assert!(frame.starts_with("event trim-progress "), "unexpected {frame}");
    }
    assert!(core.clips.join("fixture_trimmed.mp4").exists());
    send(&mut trim, "quit");
    assert_eq!(receive(&mut trim), "bye");
    core.join();
    let probe = std::process::Command::new("ffprobe").args(["-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0"])
        .arg(core.clips.join("fixture_trimmed.mp4")).output().unwrap();
    assert!(probe.status.success(), "{}", String::from_utf8_lossy(&probe.stderr));
    let seconds: f64 = String::from_utf8_lossy(&probe.stdout).trim().parse().unwrap();
    assert!((0.8..1.3).contains(&seconds), "duration {seconds}");
    assert_eq!(core.residue(), vec!["fixture_trimmed.mp4".to_string()]);
}

#[test]
fn quit_during_replace_keeps_the_original_byte_identical_and_the_recovery_store_clean() {
    let Some(mut core) = gated_core() else { return };
    let original = std::fs::read(&core.source).unwrap();
    let (mut trim, _) = peer(Feed::Control, &core.inbox);
    let (mut other, _) = peer(Feed::Control, &core.inbox);
    let (mut events, _) = peer(Feed::Control, &core.inbox);
    send(&mut events, "subscribe");
    assert_eq!(receive(&mut events), "ok");
    send(&mut trim, "trim fixture.mp4 0 1000 all replace");
    assert_eq!(receive(&mut events), "event trim-progress 0");
    core.wait_started();
    send(&mut other, "quit");
    assert_eq!(receive(&mut other), "bye");
    core.join();
    assert_eq!(std::fs::read(&core.source).unwrap(), original, "a cancelled Replace must leave the original untouched");
    // The store directory itself may exist, but must hold no version, stage or transaction record of the cancelled Replace.
    let mut left = core.residue();
    left.retain(|n| n != ".shadowless-recovery");
    assert!(left.is_empty(), "left behind: {left:?}");
    let mut files = Vec::new();
    fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() { walk(&p, out) } else { out.push(p.display().to_string()) }
        }
    }
    walk(&core.clips.join(".shadowless-recovery"), &mut files);
    eprintln!("recovery store files after cancelled replace: {files:?}");
    assert!(files.iter().all(|f| !f.contains("version") && !f.ends_with(".mp4")), "{files:?}");
}

#[test]
fn quit_if_idle_is_refused_atomically_while_a_job_runs_and_succeeds_once_it_published() {
    let Some(mut core) = gated_core() else { return };
    let (mut trim, _) = peer(Feed::Control, &core.inbox);
    let (mut other, _) = peer(Feed::Control, &core.inbox);
    let (mut events, _) = peer(Feed::Control, &core.inbox);
    send(&mut events, "subscribe");
    assert_eq!(receive(&mut events), "ok");
    send(&mut trim, "trim fixture.mp4 0 1000 all replace");
    assert_eq!(receive(&mut events), "event trim-progress 0");
    core.wait_started();
    // Replace in flight: a graceful quit must not cancel it, whoever started it.
    send(&mut other, "quit-if-idle");
    assert!(receive(&mut other).starts_with("err busy "));
    core.open_gate();
    assert_eq!(receive(&mut trim), "ok fixture.mp4");
    loop {
        if receive(&mut events) == "event library-changed" { break; }
    }
    send(&mut other, "quit-if-idle");
    assert_eq!(receive(&mut other), "bye");
    core.join();
    assert_ne!(std::fs::read(&core.source).unwrap().len(), 0);
}

// ---- Shutdown vs. backend finalization / replay publication (deterministic scripted backend) ----

/// A backend whose save is accepted without a clip (the clip event is injected by the test, like a Windows backend that
/// reports `ClipSaved` later) and whose stop can fail to finalize the recording.
struct Scripted {
    mock: MockBackend,
    stop_error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl CaptureBackend for Scripted {
    fn capabilities(&self) -> Capabilities { self.mock.capabilities() }
    fn start(&mut self, mode: CaptureMode, audio: &AudioPlan) -> Result<(), BackendError> { self.mock.start(mode, audio) }
    fn save_clip(&mut self) -> Result<(), BackendError> { Ok(()) }
    fn stop(&mut self) { self.mock.stop(); }
    fn stop_finalized(&mut self) -> Result<(), BackendError> {
        self.mock.stop();
        match self.stop_error.lock().unwrap().take() {
            Some(error) => Err(BackendError::Transient(error)),
            None => Ok(()),
        }
    }
    fn events(&mut self, sink: EventSink) { self.mock.events(sink); }
}

type StopError = std::sync::Arc<std::sync::Mutex<Option<String>>>;

fn scripted_core() -> (tempfile::TempDir, std::path::PathBuf, Inbox, thread::JoinHandle<()>, StopError) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let stop_error: StopError = Default::default();
    let backend = Scripted { mock: MockBackend::new(root.clone()), stop_error: stop_error.clone() };
    let (core, inbox) = Core::new(Box::new(backend), AudioPlan::Mixed).unwrap();
    let core = core.with_clips_dir(root.clone());
    let server = thread::spawn(move || { core.run().unwrap(); });
    (dir, root, inbox, server, stop_error)
}

#[test]
fn a_recording_that_cannot_be_finalized_does_not_become_a_successful_quit() {
    let (_dir, _root, inbox, server, stop_error) = scripted_core();
    let (mut control, _) = peer(Feed::Control, &inbox);
    send(&mut control, "start");
    assert_eq!(receive(&mut control), "ok");
    *stop_error.lock().unwrap() = Some("GSR failed to finalize the recording".into());
    send(&mut control, "quit");
    let reply = receive(&mut control);
    assert!(reply.starts_with("err Recording could not be finalized: "), "{reply}");
    // Core is still up and answers; a second quit (nothing left to finalize) succeeds and acknowledges after cleanup.
    send(&mut control, "caps");
    assert!(receive(&mut control).starts_with("caps "));
    send(&mut control, "quit-if-idle");
    assert_eq!(receive(&mut control), "bye");
    server.join().unwrap();
}

#[test]
fn quit_waits_for_an_accepted_replay_save_to_publish_its_clip_before_acknowledging() {
    let (_dir, root, inbox, server, _) = scripted_core();
    let (mut control, _) = peer(Feed::Control, &inbox);
    let (mut events, _) = peer(Feed::Control, &inbox);
    send(&mut events, "subscribe");
    assert_eq!(receive(&mut events), "ok");
    send(&mut control, "start");
    assert_eq!(receive(&mut control), "ok");
    send(&mut control, "save");
    assert_eq!(receive(&mut control), "ok");           // accepted, NOT published
    let (mut quitter, _) = peer(Feed::Control, &inbox);
    send(&mut quitter, "quit-if-idle");
    // No reply while the save is outstanding: the quit is parked, Core keeps serving others.
    send(&mut control, "caps");
    assert!(receive(&mut control).starts_with("caps "));
    let clip = root.join("Replay_late.mp4");
    std::fs::write(&clip, b"clip").unwrap();
    inbox.send(Message::Backend(Event::ClipSaved { path: clip.clone(), ts: std::time::SystemTime::now() })).unwrap();
    assert_eq!(receive(&mut quitter), "bye");
    server.join().unwrap();
    assert!(clip.exists() || root.join("Desktop/Replay_late.mp4").exists(), "the late clip must still be on disk");
}

#[test]
fn clips_dir_is_percent_encoded_so_awkward_folder_names_cannot_split_the_reply() {
    for name in ["plain", "with space", "uni é ñ 日本", "line\nbreak", "100% real", "cr\rlf"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join(name);
        std::fs::create_dir(&root).unwrap();
        let (core, inbox) = Core::new(Box::new(MockBackend::new(root.clone())), AudioPlan::Mixed).unwrap();
        let core = core.with_clips_dir(root.clone());
        let server = thread::spawn(move || { core.run().unwrap(); });
        let (mut control, _) = peer(Feed::Control, &inbox);
        send(&mut control, "clips-dir");
        let reply = receive(&mut control);
        let encoded = reply.strip_prefix("clips-dir ").unwrap();
        assert!(!encoded.contains(['\n', '\r', ' ']), "{reply:?}");
        let mut bytes = Vec::new();
        let raw = encoded.as_bytes();
        let mut i = 0;
        while i < raw.len() {
            if raw[i] == b'%' { bytes.push(u8::from_str_radix(&encoded[i + 1..i + 3], 16).unwrap()); i += 3; } else { bytes.push(raw[i]); i += 1; }
        }
        assert_eq!(std::path::Path::new(std::str::from_utf8(&bytes).unwrap()), root, "{name:?}");
        // The very next request on the same connection gets its own, uncontaminated reply.
        send(&mut control, "caps");
        assert!(receive(&mut control).starts_with("caps "), "{name:?}");
        send(&mut control, "quit");
        assert_eq!(receive(&mut control), "bye");
        server.join().unwrap();
    }
}

#[test]
fn quit_right_after_a_published_replace_keeps_the_store_consistent_and_a_restarted_core_restores_the_original_bytes() {
    let Some(mut core) = gated_core() else { return };
    core.open_gate();   // no gating needed here: the point is the moment right AFTER publication
    let original = std::fs::read(&core.source).unwrap();
    let (mut trim, _) = peer(Feed::Control, &core.inbox);
    let (mut events, _) = peer(Feed::Control, &core.inbox);
    send(&mut events, "subscribe");
    assert_eq!(receive(&mut events), "ok");
    send(&mut trim, "trim fixture.mp4 0 1000 all replace");
    assert_eq!(receive(&mut trim), "ok fixture.mp4");   // reply = published
    // Quit immediately: housekeeping after the atomic publication must finish or stay journaled, never lose the version.
    send(&mut trim, "quit-if-idle");
    assert_eq!(receive(&mut trim), "bye");
    core.join();
    let replaced = std::fs::read(&core.source).unwrap();
    assert_ne!(replaced, original, "the replacement is in place");
    let residue: Vec<_> = core.residue().into_iter().filter(|n| n != ".shadowless-recovery").collect();
    assert!(residue.is_empty(), "temporary files left behind: {residue:?}");

    // A fresh Core on the same folder sees exactly one recovery version holding the original bytes, and restoring it
    // brings the original back byte for byte.
    let (restarted, inbox) = Core::new(Box::new(MockBackend::new(core.clips.clone())), AudioPlan::Mixed).unwrap();
    let restarted = restarted.with_clips_dir(core.clips.clone());
    let server = thread::spawn(move || { restarted.run().unwrap(); });
    let (mut control, _) = peer(Feed::Control, &inbox);
    send(&mut control, "recovery list");
    let list: serde_json::Value = serde_json::from_str(receive(&mut control).strip_prefix("recovery ").unwrap()).unwrap();
    let entries = list["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{list}");
    send(&mut control, "recovery usage");
    let usage: serde_json::Value = serde_json::from_str(receive(&mut control).strip_prefix("recovery ").unwrap()).unwrap();
    assert_eq!(usage["bytes"], original.len());
    let id = entries[0]["version_id"].as_str().unwrap().to_owned();
    send(&mut control, &format!("recovery restore {id}"));
    let reply = receive(&mut control);
    assert!(reply.starts_with("ok") || reply.starts_with("recovery "), "{reply}");
    assert_eq!(std::fs::read(&core.source).unwrap(), original, "restored bytes must be identical to the original");
    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
    server.join().unwrap();
}

#[test]
fn an_exports_outcome_is_the_requesters_reply_and_another_clients_job_is_only_a_broadcast() {
    let Some(mut core) = gated_core() else { return };
    let (mut first, _) = peer(Feed::Control, &core.inbox);
    let (mut second, _) = peer(Feed::Control, &core.inbox);
    send(&mut second, "subscribe");
    assert_eq!(receive(&mut second), "ok");
    send(&mut first, "trim fixture.mp4 0 1000 all");
    assert_eq!(receive(&mut second), "event trim-progress 0");
    core.wait_started();
    // The second client's own submission is refused immediately, whatever the first one's job does afterwards.
    send(&mut second, "trim fixture.mp4 0 500 all");
    assert_eq!(receive(&mut second), "err busy A trim is already running");
    core.open_gate();
    // The first client's reply is its terminal outcome and arrives only once the output is published...
    assert_eq!(receive(&mut first), "ok fixture_trimmed.mp4");
    assert!(core.clips.join("fixture_trimmed.mp4").exists());
    // ...while the second client merely observes broadcasts for a job that is not its own.
    let mut seen_done = false;
    loop {
        let frame = receive(&mut second);
        if frame == "event trim-done fixture_trimmed.mp4" { seen_done = true; }
        if frame == "event library-changed" { break; }
    }
    assert!(seen_done);
    send(&mut second, "quit");
    assert_eq!(receive(&mut second), "bye");
    core.join();
}

/// The process exits as soon as `run` returns, so "bye" must already be on the wire by then, even when the client's
/// writer thread is slow (a loaded machine). Otherwise a clean quit looks like a crash to the app.
#[test]
fn bye_is_written_before_run_returns_even_with_a_slow_writer() {
    struct Slow(File);
    impl Write for Slow {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.starts_with(b"bye") {
                thread::sleep(Duration::from_millis(300));
            }
            self.0.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }
    let (core, inbox) = Core::new(Box::new(MockBackend::new("/mock".into())), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (client, end) = UnixStream::pair().unwrap();
    client.set_nonblocking(true).unwrap();
    let reader = File::from(OwnedFd::from(end.try_clone().unwrap()));
    attach_io(reader, Slow(File::from(OwnedFd::from(end))), Feed::Control, inbox.clone(), drop).unwrap();
    let mut control = BufReader::new(File::from(OwnedFd::from(client)));
    send(&mut control, "quit");
    server.join().unwrap();
    let mut line = String::new();
    control.read_line(&mut line).expect("bye must already be written when run returns");
    assert_eq!(line.trim_end(), "bye");
}

/// Paths under the clips root never reach the bundle, even with spaces, no extension and no separator in the tail
/// (the token heuristic alone cannot see where such a path ends): Core passes its private roots to the sanitizer.
#[test]
fn diagnostics_export_removes_everything_below_the_clips_root() {
    let dir = tempfile::tempdir().unwrap();
    let clips = dir.path().join("My Clips");
    std::fs::create_dir(&clips).unwrap();
    let (core, inbox) = Core::new(Box::new(MockBackend::new(clips.clone())), AudioPlan::Mixed).unwrap();
    let core = core.with_clips_dir(clips.clone());
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    let kept = clips.join("Game Night/Alpha Bravo Charlie Delta Echo Foxtrot Golf Hotel India Juliet");
    shadowless_diagnostics::notice!("Shadowless: kept {}, {} MB", kept.display(), 12);
    let zip = dir.path().join("diag.zip");
    send(&mut control, &format!("diagnostics export {}", zip.display()));
    assert_eq!(receive(&mut control), "ok");
    let text = String::from_utf8_lossy(&std::fs::read(&zip).unwrap()).into_owned();
    for private in ["My Clips", "Game Night", "Juliet", "Hotel"] {
        assert!(!text.contains(private), "{private:?} leaked");
    }
    assert!(text.contains("kept <…>, 12 MB"), "context kept");
    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
    server.join().unwrap();
}

#[test]
fn diagnostics_report_lines_keep_only_allowlisted_settings_and_audio_shape() {
    let line = "mic=off replay_secs=30 codec=h264 fps=60 app_audio=FixtureApp capture_source=monitor:FixtureMonitor \
        capture_gpu=pci:FixtureGpu audio_rules=FixtureRule output_root=%2Fhome%2FFixture container=mp4 \
        audio_routing=dynamic custom_look_key=FixtureLook audio_mode=single mic_gain=80 output_device=default input_device=FixtureMic";
    let out = report_settings(line);
    assert!(!out.contains("Fixture"), "{out}");
    assert!(out.contains("mic=off replay_secs=30 codec=h264 fps=60") && out.contains("container=mp4 audio_routing=dynamic"), "{out}");
    assert!(out.contains("capture_source=<set>") && out.contains("other_fields=1"), "{out}");
    assert!(out.contains("audio_mode=single mic_gain=80 output_device=default input_device=<set>"), "{out}");

    let state = serde_json::json!({
        "dynamic_audio_ready": true, "overflow_omitted": 2,
        "microphone": {"source": "FixtureMicrophone", "available": true},
        "degradation": [{"AppFailed": {"reason": "FixtureRouteReason"}}],
        "effective": {"fallback": "FixtureHostFallback"}, "audio_mode": "dual",
    });
    assert_eq!(audio_summary(&serde_json::json!({"audio_mode": "FixtureMode"})), "audio_mode=<…>");
    let out = audio_summary(&state);
    assert!(!out.contains("Fixture") && out.contains("audio_mode=dual"), "{out}");
    assert!(out.contains("dynamic_audio_ready=true") && out.contains("overflow_omitted=2"), "{out}");
    assert!(out.contains("degradation=[1]") && out.contains("microphone={2}"), "{out}");
}

/// The release launcher sends "interactive on" right after spawning the resident app, often before the app subscribes:
/// a late (or restarted) dashboard must still learn that it should be shown.
#[test]
fn a_late_subscriber_learns_that_the_dashboard_is_already_shown() {
    let dir = tempfile::tempdir().unwrap();
    let (core, inbox) = Core::new(Box::new(MockBackend::new(dir.path().into())), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut launcher, _) = peer(Feed::Control, &inbox);
    send(&mut launcher, "interactive on");
    assert_eq!(receive(&mut launcher), "ok");
    let (mut app, _) = peer(Feed::Control, &inbox);
    send(&mut app, "subscribe");
    assert_eq!(receive(&mut app), "ok");
    assert_eq!(receive(&mut app), "event interactive on");
    // Hidden state needs no event: a fresh subscriber starts hidden.
    send(&mut launcher, "interactive off");
    assert_eq!(receive(&mut launcher), "ok");
    assert_eq!(receive(&mut app), "event interactive off");
    let (mut other, _) = peer(Feed::Control, &inbox);
    send(&mut other, "subscribe");
    assert_eq!(receive(&mut other), "ok");
    send(&mut other, "capture-state");
    assert!(receive(&mut other).starts_with("capture-state "), "no stale interactive event before the next reply");
    send(&mut launcher, "quit");
    drop(app);
    let _ = server.join();
}

#[test]
fn save_replay_when_inactive_surfaces_error_toast_and_control_event() {
    let dir = tempfile::tempdir().unwrap();
    let (core, inbox) = Core::new(Box::new(MockBackend::new(dir.path().into())), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut overlay, _) = peer(Feed::Overlay, &inbox);
    for _ in 0..4 { let _ = receive_overlay(&mut overlay); }
    let (mut control, _) = peer(Feed::Control, &inbox);
    send(&mut control, "subscribe");
    assert_eq!(receive(&mut control), "ok");

    inbox.send(Message::Shortcut("save-replay".into())).unwrap();
    assert_eq!(receive(&mut control), "event failed Could not save the clip: capture is not running");
    let toast = receive(&mut overlay);
    assert!(toast.contains(r#""ev":"toast""#) && toast.contains(r#""kind":"error""#) && toast.contains("capture is not running"), "got {toast}");

    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
    server.join().unwrap();
}

#[test]
fn save_replay_rejects_missing_or_empty_clip_file() {
    struct GhostSave { sink: Option<EventSink>, path: std::path::PathBuf }
    impl CaptureBackend for GhostSave {
        fn capabilities(&self) -> Capabilities { Capabilities::default() }
        fn start(&mut self, _: CaptureMode, _: &AudioPlan) -> Result<(), BackendError> { Ok(()) }
        fn save_clip(&mut self) -> Result<(), BackendError> {
            if let Some(sink) = &self.sink {
                sink(Event::ClipSaved { path: self.path.clone(), ts: std::time::SystemTime::now() });
            }
            Ok(())
        }
        fn stop(&mut self) {}
        fn events(&mut self, sink: EventSink) { self.sink = Some(sink); }
    }

    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("does-not-exist.mp4");
    let (core, inbox) = Core::new(Box::new(GhostSave { sink: None, path: missing }), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut overlay, _) = peer(Feed::Overlay, &inbox);
    for _ in 0..4 { let _ = receive_overlay(&mut overlay); }
    let (mut control, _) = peer(Feed::Control, &inbox);
    send(&mut control, "start");
    assert_eq!(receive(&mut control), "ok");
    let _ = receive_overlay(&mut overlay); // replay on
    send(&mut control, "subscribe");
    assert_eq!(receive(&mut control), "ok");

    inbox.send(Message::Shortcut("save-replay".into())).unwrap();
    while receive(&mut overlay) != r#"{"ev":"saving"}"# {}
    let toast = receive(&mut overlay);
    assert!(toast.contains(r#""ev":"toast""#) && toast.contains(r#""kind":"error""#) && toast.contains("No clip file was written"), "got {toast}");
    assert_eq!(receive(&mut control), "event failed Could not save the clip: no clip file was written");

    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
    server.join().unwrap();
}

#[test]
fn save_replay_surfaces_dead_engine_and_transitions_out_of_capturing() {
    struct DeadEngine;
    impl CaptureBackend for DeadEngine {
        fn capabilities(&self) -> Capabilities { Capabilities::default() }
        fn start(&mut self, _: CaptureMode, _: &AudioPlan) -> Result<(), BackendError> { Ok(()) }
        fn save_clip(&mut self) -> Result<(), BackendError> { Err(BackendError::NotRunning) }
        fn stop(&mut self) {}
        fn events(&mut self, _: EventSink) {}
    }

    let (core, inbox) = Core::new(Box::new(DeadEngine), AudioPlan::Mixed).unwrap();
    let server = thread::spawn(move || core.run().unwrap());
    let (mut control, _) = peer(Feed::Control, &inbox);
    send(&mut control, "start");
    assert_eq!(receive(&mut control), "ok");
    send(&mut control, "subscribe");
    assert_eq!(receive(&mut control), "ok");

    inbox.send(Message::Shortcut("save-replay".into())).unwrap();
    let mut saw_failed = false;
    for _ in 0..4 {
        let ev = receive(&mut control);
        if ev.contains("event failed") { saw_failed = true; break; }
    }
    assert!(saw_failed, "dead engine must surface a failure event");
    send(&mut control, "capture-state");
    let reply = receive(&mut control);
    // Drain any interleaved event frames until we get capture-state
    let reply = if reply.starts_with("capture-state ") { reply } else {
        (0..4).map(|_| receive(&mut control)).find(|l| l.starts_with("capture-state ")).unwrap()
    };
    let status: serde_json::Value = serde_json::from_str(reply.strip_prefix("capture-state ").unwrap()).unwrap();
    assert_eq!(status["replay_active"], false, "supervisor must transition out of capturing when engine is dead");

    send(&mut control, "quit");
    assert_eq!(receive(&mut control), "bye");
    server.join().unwrap();
}
