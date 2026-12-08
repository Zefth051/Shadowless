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
        assert_eq!(receive(&mut overlay), expected);
    }

    let (mut control, control_closed) = peer(Feed::Control, &inbox);
    send(&mut control, "start");
    assert_eq!(receive(&mut control), "ok");
    assert_eq!(receive(&mut overlay), r#"{"ev":"replay","on":true}"#);
    assert_eq!(receive(&mut overlay), r#"{"ev":"recording","on":true}"#);
    send(&mut control, "interactive on");
    assert_eq!(receive(&mut control), "ok");
    assert_eq!(receive(&mut overlay), r#"{"ev":"interactive","on":true}"#);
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
        assert_eq!(receive(&mut overlay), expected);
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
        receive(&mut overlay),
        r#"{"ev":"clip-saved","text":"Clip saved"}"#
    );
    assert_eq!(receive(&mut control), "event clip /mock/clip-1.mp4");
    send(&mut overlay, r#"{"ev":"overlay-closed"}"#);
    assert_eq!(receive(&mut overlay), r#"{"ev":"interactive","on":false}"#);
    assert_eq!(receive(&mut control), "event overlay-closed");
    assert_eq!(receive(&mut overlay), r#"{"ev":"toast-off"}"#);

    send(&mut control, "stop");
    assert_eq!(receive(&mut control), "ok");
    assert_eq!(receive(&mut overlay), r#"{"ev":"replay","on":false}"#);
    assert_eq!(receive(&mut overlay), r#"{"ev":"recording","on":false}"#);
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
    assert_eq!(receive(&mut control), "settings mic=off replay_secs=30");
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
