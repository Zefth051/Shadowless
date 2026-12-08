use crate::{wire, Adapter, BackendError, CaptureMode, Event, GsrBackend, Request};
use contracts::{AudioPlan, Capabilities, CaptureBackend};
use std::{
    env,
    fs::{self, DirBuilder, File},
    io::{self, Read},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc, Arc, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

#[path = "../tests/support/fake_gsr.rs"]
mod fake;

const FULL_SAVE: Request = Request::SaveReplay {
    seconds: None,
    restart_replay: None,
};
const TIMEOUT: Duration = Duration::from_secs(3);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = Path::new("/tmp").join(format!(
            "gsr-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        fs::create_dir(dir.join("clips")).unwrap();
        Self(dir)
    }

    fn launch(&self, scenario: &str, mode: CaptureMode, timeout: Duration) -> Adapter {
        let output = self.0.join("clips");
        let use_socket = can_use_unix_socket(&self.0);
        let fake = fake_command(scenario, &output, use_socket);
        let transport = output.join(".ipc");
        let mut adapter = Adapter::spawn(fake, mode, output, timeout).unwrap();
        if use_socket {
            adapter.wait_for_listener(TIMEOUT).unwrap();
        } else {
            wait_until(|| transport.is_dir());
            adapter.test_transport = Some(transport);
        }
        adapter
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join("clips").join(name)
    }
}

fn fake_command(scenario: &str, output: &Path, use_socket: bool) -> Command {
    let mut fake = Command::new(env::current_exe().unwrap());
    fake.args([
        "--quiet",
        "--exact",
        "tests::fake_child",
        "--nocapture",
        "--",
    ])
    .env("GSR_TEST_SCENARIO", scenario)
    .env("GSR_TEST_OUTPUT", output)
    .env(
        "GSR_TEST_TRANSPORT",
        if use_socket { "unix" } else { "file" },
    );
    fake
}

fn can_use_unix_socket(dir: &Path) -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let path = dir.join("probe.sock");
        match UnixListener::bind(&path).and_then(|_listener| UnixStream::connect(&path)) {
            Ok(_) => true,
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                assert!(
                    env::var_os("GSR_ADAPTER_REQUIRE_UNIX").is_none(),
                    "Unix socket testing was required but the probe failed: {err}"
                );
                eprintln!("Unix socket probe denied ({err}); exercising the fake over files");
                false
            }
            Err(err) => panic!("Cannot probe temporary Unix sockets: {err}"),
        }
    })
}

#[test]
fn fake_child() {
    let Ok(scenario) = env::var("GSR_TEST_SCENARIO") else {
        return;
    };
    let args: Vec<_> = env::args_os().collect();
    assert_eq!(args[args.len() - 2], "-ipc");
    let socket = Path::new(args.last().unwrap());
    let output = PathBuf::from(env::var_os("GSR_TEST_OUTPUT").unwrap());
    let use_socket = env::var("GSR_TEST_TRANSPORT").unwrap() == "unix";
    if let Some(flags) = args.windows(6).find(|args| args[0] == "-w") {
        assert_eq!(
            &flags[1..5],
            [
                "portal",
                "-restore-portal-session",
                "yes",
                "-portal-session-token-filepath"
            ]
        );
        let token_file = Path::new(&flags[5]);
        assert_eq!(
            fs::metadata(token_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_to_string(token_file).unwrap(), "previous-token");
        fs::write(token_file, "rotated-token").unwrap();
    }
    fake::run(&scenario, &output, socket, use_socket);
    std::process::exit(0);
}

pub(super) fn exchange(
    directory: &Path,
    id: i64,
    request: Request,
    timeout: Duration,
) -> Result<Option<String>, BackendError> {
    let mut connection = FileConnection {
        base: directory.join(id.to_string()),
        reply: None,
    };
    wire::exchange_with(&mut connection, id, request, timeout)
}

pub(super) fn probe(directory: &Path, timeout: Duration) -> Result<(), BackendError> {
    wire::probe_on(
        &mut FileConnection {
            base: directory.join("0"),
            reply: None,
        },
        timeout,
    )
}

struct FileConnection {
    base: PathBuf,
    reply: Option<File>,
}

impl wire::Connection for FileConnection {
    fn write_chunk(&mut self, bytes: &[u8], _: Duration) -> io::Result<usize> {
        let staging = self.base.with_extension("writing");
        fs::write(&staging, bytes)?;
        fs::rename(staging, self.base.with_extension("request"))?;
        Ok(bytes.len())
    }

    fn read_chunk(&mut self, bytes: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let started = Instant::now();
        loop {
            let done = self.base.with_extension("done").exists();
            if self.reply.is_none() {
                match File::open(self.base.with_extension("reply")) {
                    Ok(file) => self.reply = Some(file),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            if let Some(reply) = self.reply.as_mut() {
                let count = reply.read(bytes)?;
                if count > 0 || done {
                    return Ok(count);
                }
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            thread::sleep(Duration::from_millis(2).min(remaining));
        }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TIMEOUT, "condition timed out");
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_event(adapter: &mut Adapter, mut matches: impl FnMut(&Event) -> bool) {
    wait_until(|| adapter.poll_events().unwrap().iter().any(&mut matches));
}

fn has_clip(events: &[Event]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, Event::ClipSaved { .. }))
}

#[test]
fn deferred_save_waits_for_lf_reply_even_if_file_and_stdout_path_already_exist() {
    let dir = TestDir::new();
    let mut adapter = dir.launch("slow", CaptureMode::Replay, TIMEOUT);
    assert!(adapter.poll_events().unwrap().is_empty());
    let worker = thread::spawn(move || {
        adapter
            .send(Request::SaveReplay {
                seconds: Some(12),
                restart_replay: Some(false),
            })
            .unwrap();
        adapter.poll_events().unwrap()
    });
    wait_until(|| dir.file("saving").exists());
    assert!(dir.file("clip \"🚀\".mp4").is_file());
    assert!(!worker.is_finished());
    fs::write(dir.file("release"), b"").unwrap();
    let events = worker.join().unwrap();
    assert!(matches!(events.as_slice(), [Event::ClipSaved { path, .. }]
        if *path == dir.file("clip \"🚀\".mp4")));
}

#[test]
fn explicit_error_leaves_the_session_available_for_another_request() {
    let dir = TestDir::new();
    let mut adapter = dir.launch("error", CaptureMode::Replay, TIMEOUT);
    assert_eq!(
        adapter.send(FULL_SAVE),
        Err(BackendError::Transient("disk full".into()))
    );
    assert!(!has_clip(&adapter.poll_events().unwrap()));
    adapter.send(FULL_SAVE).unwrap();
    assert!(has_clip(&adapter.poll_events().unwrap()));
}

#[test]
fn missing_keyframe_is_a_save_failure_with_no_clip() {
    let dir = TestDir::new();
    let mut adapter = dir.launch("keyframe", CaptureMode::Replay, TIMEOUT);
    assert_eq!(
        adapter.send(FULL_SAVE),
        Err(BackendError::Transient("failed to save the replay".into()))
    );
    let mut events = Vec::new();
    wait_until(|| {
        events.extend(adapter.poll_events().unwrap());
        events.iter().any(|event| {
            matches!(event, Event::Diagnostic(line)
            if line.contains("failed to find a video keyframe"))
        }) && events.iter().any(|event| {
            matches!(event, Event::Diagnostic(line)
                if line == "gsr error: Failed to save replay")
        })
    });
    assert!(!has_clip(&events));
}

#[test]
fn disconnect_and_timeout_do_not_replay_or_publish_a_late_file() {
    for (scenario, timeout) in [
        ("disconnect", TIMEOUT),
        ("timeout", Duration::from_millis(60)),
    ] {
        let dir = TestDir::new();
        let mut adapter = dir.launch(scenario, CaptureMode::Replay, timeout);
        assert!(matches!(
            adapter.send(FULL_SAVE),
            Err(BackendError::UnknownResult { .. })
        ));
        assert!(matches!(
            adapter.send(FULL_SAVE),
            Err(BackendError::UnknownResult { .. })
        ));
        wait_until(|| dir.file("clip \"🚀\".mp4").exists());
        assert_eq!(fs::read_to_string(dir.file("requests")).unwrap(), "1");
        assert!(!has_clip(&adapter.poll_events().unwrap()));
    }
}

#[test]
fn crash_during_save_is_unknown_and_reports_exit_once() {
    let dir = TestDir::new();
    let mut adapter = dir.launch("crash", CaptureMode::Replay, TIMEOUT);
    assert!(matches!(
        adapter.send(FULL_SAVE),
        Err(BackendError::UnknownResult { .. })
    ));
    wait_event(&mut adapter, |event| {
        *event == Event::Failed(BackendError::EngineCrashed { code: 42 })
    });
    assert!(adapter.poll_events().unwrap().is_empty());
    assert_eq!(adapter.send(FULL_SAVE), Err(BackendError::NotRunning));
}

#[test]
fn different_reply_id_cannot_publish_a_clip() {
    let dir = TestDir::new();
    let mut adapter = dir.launch("wrong-id", CaptureMode::Replay, TIMEOUT);
    assert!(matches!(
        adapter.send(FULL_SAVE),
        Err(BackendError::UnknownResult { .. })
    ));
    assert!(!has_clip(&adapter.poll_events().unwrap()));
}

#[test]
fn clip_reply_requires_a_nonempty_file_contained_in_the_output_directory() {
    for scenario in ["outside", "symlink", "empty", "missing"] {
        let dir = TestDir::new();
        let mut adapter = dir.launch(scenario, CaptureMode::Replay, TIMEOUT);
        assert!(matches!(
            adapter.send(FULL_SAVE),
            Err(BackendError::Transient(_))
        ));
        assert!(!has_clip(&adapter.poll_events().unwrap()));
    }
}

#[test]
fn recording_position_uses_the_recorder_file_and_media_clock() {
    let dir = TestDir::new();
    let mut adapter = dir.launch("position", CaptureMode::RecordingWithReplay, TIMEOUT);
    let position = adapter.recording_position().unwrap().unwrap();
    assert_eq!(position.elapsed, Duration::from_millis(1250));
    assert!(position.path.is_file());
    assert_eq!(adapter.recording_position().unwrap(), None);
    assert!(adapter.poll_events().unwrap().is_empty());
}

#[test]
fn record_start_and_pause_acks_wait_for_log_markers_to_confirm_changes() {
    let dir = TestDir::new();
    let mut replay = dir.launch("markers", CaptureMode::RecordingWithReplay, TIMEOUT);
    replay.send(Request::StartReplayRecording).unwrap();
    assert!(replay.poll_events().unwrap().is_empty());
    fs::write(dir.file("release"), b"").unwrap();
    wait_event(&mut replay, |event| *event == Event::RecordingChanged(true));
    replay.send(Request::StopReplayRecording).unwrap();
    let mut events = Vec::new();
    wait_until(|| {
        events.extend(replay.poll_events().unwrap());
        events.contains(&Event::RecordingChanged(false))
    });
    assert!(has_clip(&events));

    let dir = TestDir::new();
    let mut recording = dir.launch("pause", CaptureMode::Recording, TIMEOUT);
    recording.send(Request::SetPaused(true)).unwrap();
    assert!(recording.poll_events().unwrap().is_empty());
    fs::write(dir.file("release"), b"").unwrap();
    wait_event(&mut recording, |event| *event == Event::PauseChanged(true));
}

#[test]
fn stop_recording_requires_clean_exit_and_successful_finalization_to_publish() {
    for scenario in ["stop", "failed-stop", "crash-stop"] {
        let dir = TestDir::new();
        let mut adapter = dir.launch(scenario, CaptureMode::Recording, TIMEOUT);
        let result = adapter.send(Request::Stop);
        assert_eq!(result.is_ok(), scenario == "stop");
        let events = adapter.poll_events().unwrap();
        assert_eq!(has_clip(&events), scenario == "stop", "{events:?}");
        if scenario == "crash-stop" {
            assert_eq!(result, Err(BackendError::EngineCrashed { code: 42 }));
            assert!(events.contains(&Event::Failed(BackendError::EngineCrashed { code: 42 })));
        }
    }
}

#[test]
fn stopping_replay_has_no_clip_path() {
    let dir = TestDir::new();
    let mut adapter = dir.launch("replay-stop", CaptureMode::Replay, TIMEOUT);
    adapter.send(Request::Stop).unwrap();
    assert_eq!(
        adapter.poll_events().unwrap(),
        [Event::StateChanged(crate::State::Stopped)]
    );
}

#[test]
fn adapter_cleans_up_its_private_socket_directory_when_dropped() {
    let dir = TestDir::new();
    let adapter = dir.launch("slow", CaptureMode::Replay, TIMEOUT);
    let socket = adapter.recorder.socket();
    let runtime = socket.parent().unwrap();
    let mode = fs::metadata(runtime).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0);
    drop(adapter);
    assert!(!runtime.exists());
}

#[test]
fn invalid_requests_leave_the_first_wire_request_available() {
    let dir = TestDir::new();
    let mut adapter = dir.launch("error", CaptureMode::Replay, TIMEOUT);
    assert_eq!(
        adapter.send(Request::SetPaused(true)),
        Err(BackendError::Unsupported)
    );
    assert!(matches!(
        adapter.send(Request::SaveReplay {
            seconds: Some(0),
            restart_replay: None
        }),
        Err(BackendError::Transient(_))
    ));
    assert!(!dir.file("requests").exists());
    assert_eq!(
        adapter.send(FULL_SAVE),
        Err(BackendError::Transient("disk full".into()))
    );
}

fn supervised_fake(dir: &TestDir, scenario: &'static str) -> GsrBackend {
    let output = dir.0.join("clips");
    let use_socket = can_use_unix_socket(&dir.0);
    let mut backend = GsrBackend::new(
        {
            let output = output.clone();
            move |mode, audio| {
                assert_eq!(mode, CaptureMode::Replay);
                assert_eq!(audio, &AudioPlan::Mixed);
                Ok(fake_command(scenario, &output, use_socket))
            }
        },
        Capabilities::default(),
        output.clone(),
        TIMEOUT,
        TIMEOUT,
    );
    backend.test_transport = (!use_socket).then(|| output.join(".ipc"));
    backend
}

#[test]
fn capture_backend_waits_for_dispatch_and_publishes_confirmed_clips() {
    let dir = TestDir::new();
    let mut backend = supervised_fake(&dir, "backend");
    let (sink, events) = mpsc::channel();
    backend.events(Arc::new(move |event| {
        sink.send(event).unwrap();
    }));
    let token = dir.file("token");
    File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&token)
        .unwrap();
    fs::write(&token, "previous-token").unwrap();
    let worker = thread::spawn({
        let token = token.clone();
        move || {
            backend
                .start_with_portal_token(CaptureMode::Replay, &AudioPlan::Mixed, &token)
                .unwrap();
            backend
        }
    });
    wait_until(|| dir.file("waiting-to-dispatch").exists());
    assert!(!worker.is_finished());
    fs::write(dir.file("dispatch"), "").unwrap();
    let mut backend = worker.join().unwrap();
    assert_eq!(fs::read_to_string(token).unwrap(), "rotated-token");
    backend.save_clip().unwrap();
    assert!(
        matches!(events.recv_timeout(TIMEOUT).unwrap(), Event::ClipSaved { path, .. }
        if path == dir.file("clip \"🚀\".mp4"))
    );
    backend.stop();
    assert_eq!(
        events.recv_timeout(TIMEOUT).unwrap(),
        Event::StateChanged(crate::State::Stopped)
    );
    assert_eq!(backend.save_clip(), Err(BackendError::NotRunning));
}

#[test]
fn capture_backend_reports_exit_without_waiting_for_a_command() {
    let dir = TestDir::new();
    let mut backend = supervised_fake(&dir, "backend-crash");
    let (sink, events) = mpsc::channel();
    backend.events(Arc::new(move |event| {
        sink.send(event).unwrap();
    }));
    backend
        .start(CaptureMode::Replay, &AudioPlan::Mixed)
        .unwrap();
    fs::write(dir.file("exit"), "").unwrap();
    assert_eq!(
        events.recv_timeout(TIMEOUT).unwrap(),
        Event::Failed(BackendError::EngineCrashed { code: 42 })
    );
    backend.stop();
}

mod app_audio_support {
    use super::*;
    use contracts::{AppAudioSupport, AppIdentity, AudioConfig, AudioTrack, TrackRole};
    use std::num::NonZeroU8;

    fn backend(per_app_audio: bool, support: AppAudioSupport) -> GsrBackend {
        GsrBackend::configured(
            |_, _, _| Ok(Command::new("true")),
            Capabilities { per_app_audio, separate_mic: true, dynamic_audio_tracks: Some(6), ..Capabilities::default() },
            PathBuf::from("/tmp"),
            Duration::from_secs(1),
            Duration::from_secs(1),
            Default::default,
            None,
        )
        .with_audio_discovery(
            |_| Ok(vec![
                contracts::AudioEntry { kind: contracts::AudioEntryKind::Output, id: "default_output".into(), label: "Default output".into(), is_default: true },
                contracts::AudioEntry { kind: contracts::AudioEntryKind::Input, id: "default_input".into(), label: "Default input".into(), is_default: true },
            ]),
            move || support,
        )
    }

    fn track(number: u8, role: TrackRole) -> AudioTrack {
        AudioTrack { number: NonZeroU8::new(number).unwrap(), role }
    }

    fn requested() -> AudioConfig {
        AudioConfig {
            plan: AudioPlan::Tracks(vec![
                track(1, TrackRole::System),
                track(2, TrackRole::Application(AppIdentity("Firefox".into()))),
                track(3, TrackRole::Microphone),
            ]),
            ..AudioConfig::default()
        }
    }

    fn apps(effective: &contracts::EffectiveAudio) -> Vec<String> {
        match &effective.config.plan {
            AudioPlan::Tracks(tracks) => tracks.iter().filter_map(|t| match &t.role {
                TrackRole::Application(app) => Some(app.0.clone()),
                _ => None,
            }).collect(),
            AudioPlan::Mixed => Vec::new(),
        }
    }

    #[test]
    fn confirmed_support_keeps_application_tracks_without_notes() {
        let b = backend(true, AppAudioSupport::Supported);
        let effective = b.resolve_audio(&requested(), &b.capabilities());
        assert_eq!(apps(&effective), ["Firefox"]);
        assert!(effective.skipped_apps.is_empty());
        assert!(!effective.fallback.iter().any(|r| r.starts_with("ApplicationAudio")), "{:?}", effective.fallback);
        assert_eq!(b.audio_capabilities().unwrap().app_support, AppAudioSupport::Supported);
    }

    #[test]
    fn old_recorder_without_an_answer_still_attempts_application_tracks_and_says_so() {
        let b = backend(true, AppAudioSupport::Unconfirmed);
        let effective = b.resolve_audio(&requested(), &b.capabilities());
        assert_eq!(apps(&effective), ["Firefox"], "unconfirmed must not drop the user's tracks");
        assert!(effective.skipped_apps.is_empty());
        assert_eq!(effective.fallback, ["ApplicationAudioUnconfirmed"]);
        let caps = b.audio_capabilities().unwrap();
        assert!(caps.per_app, "applications stay selectable");
        assert_eq!(caps.app_support, AppAudioSupport::Unconfirmed);
    }

    #[test]
    fn explicit_no_skips_only_the_application_tracks_and_never_substitutes_system_audio() {
        let b = backend(true, AppAudioSupport::Unsupported);
        let requested = requested();
        let effective = b.resolve_audio(&requested, &b.capabilities());
        assert!(apps(&effective).is_empty());
        assert_eq!(effective.skipped_apps, ["Firefox"]);
        assert!(effective.fallback.contains(&"ApplicationAudioUnavailable".to_string()), "{:?}", effective.fallback);
        // Not downgraded to a mixed plan: system and microphone keep their own tracks.
        match &effective.config.plan {
            AudioPlan::Tracks(tracks) => {
                assert!(tracks.iter().any(|t| t.role == TrackRole::System && t.number.get() == 1));
                assert!(tracks.iter().any(|t| t.role == TrackRole::Microphone && t.number.get() == 3));
            }
            AudioPlan::Mixed => panic!("an application track must not turn the plan into mixed system audio"),
        }
        // The request itself (the user's stored configuration) is untouched.
        assert_eq!(apps(&contracts::EffectiveAudio { config: requested, fallback: vec![], skipped_apps: vec![] }), ["Firefox"]);
        let caps = b.audio_capabilities().unwrap();
        assert!(!caps.per_app);
        assert_eq!(caps.app_support, AppAudioSupport::Unsupported);
    }

    #[test]
    fn backend_without_the_capability_reports_unsupported_not_unconfirmed() {
        let b = backend(false, AppAudioSupport::Supported);
        assert_eq!(b.audio_capabilities().unwrap().app_support, AppAudioSupport::Unsupported);
    }

    #[test]
    fn tracks_without_applications_are_never_noted() {
        let b = backend(true, AppAudioSupport::Unsupported);
        let mut plain = requested();
        plain.plan = AudioPlan::Tracks(vec![track(1, TrackRole::System), track(2, TrackRole::Microphone)]);
        let effective = b.resolve_audio(&plain, &b.capabilities());
        assert!(effective.skipped_apps.is_empty());
        assert!(!effective.fallback.iter().any(|r| r.starts_with("ApplicationAudio")));
    }
}
