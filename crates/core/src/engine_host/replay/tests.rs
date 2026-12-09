use super::*;
use contracts::{RecoveryPolicy, State, Supervisor};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

const WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Pipe {
    launches: u32,
    requests: Vec<(u32, Value)>,
    dropped: Vec<u32>,
    broken: bool,
    lose_save_reply: bool,
    wrong_generation: bool,
    save_result: Option<Value>,
    fail_stop: bool,
    active_codec: Option<String>,
    audio_extensions: bool,
    old_windows: bool,
}

struct FakeSpawner(Arc<Mutex<Pipe>>);

struct FakeChild {
    pipe: Arc<Mutex<Pipe>>,
    pid: u32,
    generation: i64,
    last_mutation: i64,
    active: bool,
    save: Option<i64>,
}

impl ProcessSpawner for FakeSpawner {
    type Process = FakeChild;

    fn spawn(&mut self) -> io::Result<FakeChild> {
        let mut pipe = self.0.lock().unwrap();
        pipe.launches += 1;
        pipe.broken = false;
        pipe.save_result = None;
        Ok(FakeChild {
            pipe: self.0.clone(),
            pid: pipe.launches,
            generation: 0,
            last_mutation: 0,
            active: false,
            save: None,
        })
    }
}

impl HostProcess for FakeChild {
    fn identity(&self) -> (u32, &str) {
        (self.pid, "fake")
    }

    fn check(&mut self) -> io::Result<()> {
        if self.pipe.lock().unwrap().broken {
            Err(io::ErrorKind::BrokenPipe.into())
        } else {
            Ok(())
        }
    }

    fn exchange(&mut self, request: &Value) -> io::Result<Value> {
        self.check()?;
        let mut pipe = self.pipe.lock().unwrap();
        pipe.requests.push((self.pid, request.clone()));
        let cmd = request["cmd"].as_str().unwrap();
        if cmd == "caps" {
            let process_audio = !pipe.old_windows;
            return Ok(json!({"ev": "caps", "caps": {
                "processAudio": process_audio, "tracks": 6, "gameCapture": true,
                "processAudioAvailability": if process_audio {"Available"} else {"UnsupportedWindowsVersion"},
                "separateMic": process_audio, "replay": true, "recording": true,
                "monitorCaptureMethod": "wgc",
                "audioRouting": if pipe.audio_extensions {
                    json!({"endpoints": true, "applications": true, "catalogChanges": true,
                        "meters": true, "liveLevels": true, "liveDevices": true})
                } else { Value::Null },
            }}));
        }

        let id = request["id"].as_i64().unwrap();
        if cmd == "audio-catalog" {
            assert!(pipe.audio_extensions);
            return Ok(json!({
                "ev": cmd, "id": id, "generation": self.generation, "entries": [
                    {"kind": "output", "id": "speaker", "label": "Speaker", "default": true},
                    {"kind": "application", "id": "first.exe", "label": "First", "default": false}
                ]
            }));
        }
        if cmd == "status" {
            let save = self.save.map(|id| {
                let mut save = pipe
                    .save_result
                    .clone()
                    .unwrap_or_else(|| json!({"state": "pending"}));
                save["id"] = json!(id);
                save
            });
            return Ok(json!({
                "ev": cmd, "id": id, "pid": self.pid, "generation": self.generation,
                "lastRequestId": self.last_mutation, "audioCatalogRevision": 1, "replay": {
                    "state": if self.active { "active" } else { "stopped" },
                    "save": save, "audioFallback": "NoFreeSystemTrack", "codec": pipe.active_codec,
                    "audio": {"mode": "tracks", "tracks": [
                        {"number": 1, "role": "application", "executable": "first.exe"},
                        {"number": 6, "role": "microphone"}
                    ]},
                    "audioMeters": [{"kind": "application", "id": "first.exe", "peak": 617}]
                }
            }));
        }

        assert_eq!(request["generation"], self.generation);
        assert!(id > self.last_mutation);
        self.last_mutation = id;
        match cmd {
            "replay-start" => {
                assert!(!self.active);
                self.generation += 1;
                self.active = true;
            }
            "replay-save" => {
                assert!(self.active);
                self.save = Some(id);
                pipe.save_result = None;
                if pipe.lose_save_reply {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
            }
            "replay-audio-update" => {
                assert!(self.active && pipe.audio_extensions);
            }
            "replay-stop" => {
                self.active = false;
                if pipe.save_result.is_none() {
                    pipe.save_result =
                        Some(json!({"state": "failed", "error": {"code": "replay-stopped"}}));
                }
                if pipe.fail_stop {
                    return Ok(
                        json!({"ev": "error", "id": id, "generation": self.generation, "code": "replay-stop-failed"}),
                    );
                }
            }
            _ => panic!("Unexpected command {cmd}"),
        }
        Ok(
            json!({"ev": cmd, "id": id, "generation": self.generation + i64::from(pipe.wrong_generation)}),
        )
    }

    fn shutdown(&mut self) {}
}

#[test]
fn engine_host_audio_extensions_are_capability_gated() {
    let mut fixture = Fixture::new(false);
    let caps = fixture.backend.audio_capabilities().unwrap();
    assert_eq!(caps.bitrate_kbps, Some(contracts::Range { min: 64, max: 512 }));
    assert!(!caps.endpoints && !caps.live_levels && !caps.meters);
    assert_eq!(fixture.backend.audio_catalog(), Err(BackendError::Unsupported));

    fixture.wire.lock().unwrap().old_windows = true;
    let requested = AudioConfig {
        explicit_routes: true,
        plan: AudioPlan::Tracks(vec![
            AudioTrack { number: 1.try_into().unwrap(), role: TrackRole::System },
            AudioTrack { number: 2.try_into().unwrap(), role: TrackRole::Application(AppIdentity("game.exe".into())) },
            AudioTrack { number: 3.try_into().unwrap(), role: TrackRole::Microphone },
        ]),
        codec: Some("opus".into()),
        bitrate_kbps: Some(128),
        ..AudioConfig::default()
    };
    let base = fixture.backend.capabilities();
    let fallback = fixture.backend.resolve_audio(&requested, &base);
    assert_eq!(fallback.config.plan, AudioPlan::Mixed);
    assert_eq!(fallback.config.system_enabled, Some(true));
    assert_eq!(fallback.config.mic_enabled, Some(true));
    assert_eq!(fallback.fallback, ["UnsupportedWindowsVersion"]);

    let (sink, events) = mpsc::channel();
    fixture.backend.events(Arc::new(move |event| { let _ = sink.send(event); }));
    {
        let mut pipe = fixture.wire.lock().unwrap();
        pipe.old_windows = false;
        pipe.audio_extensions = true;
    }
    let caps = fixture.backend.audio_capabilities().unwrap();
    assert!(caps.endpoints && caps.applications && caps.live_levels && caps.live_devices && caps.meters);
    let rows = fixture.backend.audio_catalog().unwrap();
    assert_eq!((&*rows[0].id, rows[0].is_default, &*rows[1].id), ("speaker", true, "first.exe"));
    let effective = fixture.backend.resolve_audio(&requested, &fixture.backend.capabilities()).config;
    let capture = CaptureConfig { audio: Some(effective.clone()), ..Default::default() };
    let video = fixture.backend.start_configured(CaptureMode::Replay, &effective.plan, &capture)
        .unwrap().unwrap();
    assert_eq!(video.config.container.as_deref(), Some("mkv"));
    let mut after = effective.clone();
    after.output_device = Some("speaker".into());
    after.levels.mic_mute = Some(true);
    fixture.backend.update_audio(&effective, &after).unwrap();
    {
        let pipe = fixture.wire.lock().unwrap();
        let request = |cmd: &str| &pipe.requests.iter().find(|(_, row)| row["cmd"] == cmd).unwrap().1;
        let settings = &request("replay-start")["settings"];
        assert_eq!(settings["audioCodec"], "opus");
        assert_eq!(settings["audioBitrateKbps"], 128);
        assert_eq!(settings["advancedMicrophoneTrack"], 3);
        let update = request("replay-audio-update");
        assert_eq!(update["generation"], 1);
        assert_eq!(update["settings"], json!({"systemAudioDeviceId": "speaker", "microphoneMuted": true}));
    }
    event_matching(&events, |event| *event == Event::AudioCatalogChanged);
    event_matching(&events, |event| matches!(event, Event::AudioMeters(rows) if rows.len() == 1 && rows[0].peak == 617));
}

impl Drop for FakeChild {
    fn drop(&mut self) {
        self.pipe.lock().unwrap().dropped.push(self.pid);
    }
}

struct Fixture {
    dir: PathBuf,
    wire: Arc<Mutex<Pipe>>,
    backend: ReplayBackend,
    events: Receiver<Event>,
}

impl Fixture {
    fn new(organize: bool) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "shadowless-replay-{}-{id}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let wire = Arc::new(Mutex::new(Pipe::default()));
        let (outcomes, events) = mpsc::channel();
        let backend = ReplayBackend::new(
            FakeSpawner(wire.clone()),
            json!({"outputDirectory": dir}),
            organize,
            Arc::new(move |event| {
                let _ = outcomes.send(event);
            }),
        )
        .unwrap();
        Self {
            dir,
            wire,
            backend,
            events,
        }
    }

    fn complete(&self) -> PathBuf {
        std::fs::create_dir_all(&self.dir).unwrap();
        let path = self.dir.join("capture.mp4");
        std::fs::write(&path, b"fixture").unwrap();
        self.wire.lock().unwrap().save_result = Some(json!({
            "state": "completed", "gameExecutable": "C:\\Games\\Game.exe", "path": path
        }));
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.backend.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn event_matching(events: &Receiver<Event>, matches: impl Fn(&Event) -> bool) -> Event {
    let deadline = Instant::now() + WAIT;
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if matches(&event) {
            return event;
        }
    }
}

#[test]
fn acceptance_and_completion_are_distinct_and_route_once() {
    let mut fixture = Fixture::new(true);
    let caps = fixture.backend.capabilities();
    assert!(caps.game_capture && caps.per_app_audio && caps.separate_mic && caps.replay_in_ram);
    assert_eq!(caps.dynamic_audio_tracks, Some(6));
    assert!(!caps.simultaneous_record_and_replay);

    fixture
        .backend
        .start(CaptureMode::Replay, &AudioPlan::Mixed)
        .unwrap();
    fixture.backend.save_clip().unwrap();
    assert_eq!(
        fixture.backend.save_clip(),
        Err(BackendError::Transient("save-pending".into()))
    );
    event_matching(&fixture.events, |event| {
        matches!(
            event,
            Event::AudioDegraded {
                reason: AudioDegradation::TrackLimit { max: 6 }
            }
        )
    });
    // Keep the existing capture intact and publish the collision-free path once.
    let game = fixture.dir.join("Game");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join("capture.mp4"), b"existing").unwrap();
    let source = fixture.complete();
    let final_path = game.join("capture_2.mp4");
    let finished = event_matching(&fixture.events, |event| {
        matches!(event, Event::ClipSaved { .. })
    });
    assert!(matches!(finished, Event::ClipSaved { path, .. } if path == final_path));
    assert!(!source.exists());
    assert_eq!(std::fs::read(&final_path).unwrap(), b"fixture");
    assert_eq!(
        std::fs::read(game.join("capture.mp4")).unwrap(),
        b"existing"
    );
    fixture.backend.stop();
    assert!(!fixture
        .events
        .try_iter()
        .any(|event| matches!(event, Event::ClipSaved { .. })));
    let wire = fixture.wire.lock().unwrap();
    let mutations: Vec<_> = wire
        .requests
        .iter()
        .filter(|(_, request)| request["cmd"].as_str().unwrap().starts_with("replay-"))
        .map(|(_, request)| request["cmd"].as_str().unwrap())
        .collect();
    assert_eq!(mutations, ["replay-start", "replay-save", "replay-stop"]);
    assert_eq!(wire.dropped, [1]);
}

#[test]
fn stop_reports_finalization_errors_and_preserves_a_completed_clip() {
    let mut fixture = Fixture::new(true);
    fixture
        .backend
        .start(CaptureMode::Replay, &AudioPlan::Mixed)
        .unwrap();
    fixture.backend.save_clip().unwrap();
    // Routing is best effort. A file occupying the destination directory
    // must leave us with the original usable path.
    std::fs::create_dir_all(&fixture.dir).unwrap();
    std::fs::write(fixture.dir.join("Game"), b"obstruction").unwrap();
    fixture.wire.lock().unwrap().fail_stop = true;
    let source = fixture.complete();
    fixture.backend.stop();
    let mut clips = Vec::new();
    let mut failed = false;
    for event in fixture.events.try_iter() {
        match event {
            Event::ClipSaved { path, .. } => clips.push(path),
            Event::Failed(BackendError::Transient(reason)) => {
                failed |= reason == "replay-stop-failed"
            }
            _ => {}
        }
    }
    assert!(failed);
    assert_eq!(clips, [source]);
}

#[test]
fn malformed_mutation_reply_and_save_timeout_are_fenced() {
    let mut fixture = Fixture::new(false);
    fixture
        .backend
        .start(CaptureMode::Replay, &AudioPlan::Mixed)
        .unwrap();
    fixture.backend.save_clip().unwrap();
    fixture.wire.lock().unwrap().save_result =
        Some(json!({"state": "unknown-result", "error": {"code": "save-timeout"}}));
    event_matching(&fixture.events, |event| {
        matches!(event, Event::Failed(BackendError::UnknownResult { .. }))
    });
    assert!(fixture.backend.save_clip().is_err());
    fixture.backend.stop();
    fixture.wire.lock().unwrap().wrong_generation = true;
    assert!(matches!(
        fixture
            .backend
            .start(CaptureMode::Replay, &AudioPlan::Mixed),
        Err(BackendError::UnknownResult { .. })
    ));
    assert_eq!(fixture.wire.lock().unwrap().dropped, [1, 2]);
}

#[test]
fn effective_audio_keeps_app_and_microphone_when_only_system_is_dropped() {
    let replay = json!({
        "audioFallback": "NoFreeSystemTrack",
        "audio": {"mode": "tracks", "tracks": [
            {"number": 2, "role": "application", "executable": "game.exe"},
            {"number": 6, "role": "microphone"}
        ]}
    });
    let (plan, reason) = effective_audio(&replay).unwrap();
    let AudioPlan::Tracks(tracks) = plan else {
        panic!("expected tracks")
    };
    assert_eq!(tracks.len(), 2);
    assert_eq!(
        tracks[0].role,
        TrackRole::Application(AppIdentity("game.exe".into()))
    );
    assert_eq!(tracks[0].number.get(), 2);
    assert_eq!(tracks[1].role, TrackRole::Microphone);
    assert_eq!(tracks[1].number.get(), 6);
    assert_eq!(reason, Some(AudioDegradation::TrackLimit { max: 6 }));
    assert_eq!(
        effective_audio(
            &json!({"audio": {"mode": "mixed"}, "audioFallback": "UnsupportedWindowsVersion"})
        )
        .unwrap(),
        (AudioPlan::Mixed, Some(AudioDegradation::PerAppUnavailable))
    );
}

#[test]
fn loss_before_reply_or_after_acceptance_recovers_without_resubmitting() {
    for lost_reply in [true, false] {
        let wire = Arc::new(Mutex::new(Pipe {
            lose_save_reply: lost_reply,
            ..Pipe::default()
        }));
        let (outcomes, raw_events) = mpsc::channel();
        let settings = json!({
            "outputDirectory": std::env::temp_dir(),
            "captureSystemAudio": true, "audioRoutingMode": "advanced"
        });
        let backend = ReplayBackend::new(
            FakeSpawner(wire.clone()),
            settings.clone(),
            false,
            Arc::new(move |event| {
                let _ = outcomes.send(event);
            }),
        )
        .unwrap();
        let supervisor = Supervisor::new(
            backend,
            RecoveryPolicy {
                max_attempts: 1,
                initial_delay: Duration::from_millis(10),
                max_delay: Duration::from_millis(10),
            },
        );
        let events = supervisor.subscribe();
        supervisor
            .start(CaptureMode::Replay, AudioPlan::Mixed)
            .unwrap();
        event_matching(&events, |event| {
            *event == Event::StateChanged(State::Replaying)
        });
        if lost_reply {
            assert!(matches!(
                supervisor.save_clip(),
                Err(BackendError::UnknownResult { .. })
            ));
        } else {
            supervisor.save_clip().unwrap();
            wire.lock().unwrap().broken = true;
            event_matching(&raw_events, |event| {
                matches!(event, Event::Failed(BackendError::UnknownResult { .. }))
            });
        }

        event_matching(&events, |event| {
            *event == Event::StateChanged(State::Recovering)
        });
        event_matching(&events, |event| {
            *event == Event::StateChanged(State::Replaying)
        });
        {
            let mut wire = wire.lock().unwrap();
            assert_eq!(wire.dropped, [1]);
            assert_eq!(wire.launches, 2);
            let starts: Vec<_> = wire
                .requests
                .iter()
                .filter(|(_, request)| request["cmd"] == "replay-start")
                .collect();
            assert_eq!(starts.len(), 2);
            assert!(starts
                .iter()
                .all(|(_, request)| request["settings"] == settings));
            let saves: Vec<_> = wire
                .requests
                .iter()
                .filter(|(_, request)| request["cmd"] == "replay-save")
                .collect();
            assert_eq!(saves.len(), 1);
            assert_eq!(saves[0].0, 1);
            wire.broken = true;
        }
        event_matching(&events, |event| {
            *event == Event::StateChanged(State::Failed)
        });
        drop(supervisor);
        assert_eq!(wire.lock().unwrap().dropped, [1, 2]);
        assert!(!raw_events
            .try_iter()
            .any(|event| matches!(event, Event::ClipSaved { .. })));
    }
}

#[test]
fn configured_replay_passes_explicit_gpu_and_capture_method_to_the_host_untouched() {
    let id = format!("pci:8086:1234:abcd8086:{}", "ab".repeat(32));
    for (gpu, method) in [(Some(id.clone()), Some("dxgi")), (None, None)] {
        let mut fixture = Fixture::new(false);
        let requested = CaptureConfig { gpu: gpu.clone(), capture_method: method.map(str::to_owned), ..Default::default() };
        let effective = fixture.backend.start_configured(CaptureMode::Replay, &AudioPlan::Mixed, &requested)
            .unwrap().unwrap();
        assert_eq!((effective.config.gpu.clone(), effective.config.capture_method.as_deref()), (gpu.clone(), method));
        assert!(!effective.adjusted.contains(&"capture_gpu"), "an explicit choice is never adjusted away");
        let wire = fixture.wire.lock().unwrap();
        let request = wire.requests.iter().find(|(_, value)| value["cmd"] == "replay-start").unwrap();
        let settings = &request.1["settings"];
        // Absent choices leave the host keys alone so Automatic (or the launch options) stays in force.
        assert_eq!(settings.get("gpu").and_then(|v| v.as_str()).map(str::to_owned), gpu);
        assert_eq!(settings.get("desktopCaptureMethod").and_then(|v| v.as_str()), method);
    }
}

#[test]
fn configured_replay_maps_host_settings_and_reports_status_codec() {
    let mut fixture = Fixture::new(false);
    let caps = fixture.backend.capture_capabilities();
    assert_eq!(caps.sources, ["desktop", "game"]);
    assert_eq!(caps.fps_values, [30, 60, 120, 144, 240]);
    assert!(caps.monitors.is_empty() && caps.gpus.is_empty() && caps.encoders.is_empty());
    fixture.wire.lock().unwrap().active_codec = Some("h264".into());
    let (sink, events) = mpsc::channel();
    fixture.backend.events(Arc::new(move |event| { let _ = sink.send(event); }));
    let output_root = fixture.dir.join("overridden path");
    let requested = CaptureConfig {
        source: Some("game".into()),
        codec: Some("av1".into()),
        container: Some("mkv".into()),
        fps: Some(48),
        resolution: contracts::Resolution::parse("2560x1440"),
        video_bitrate_kbps: Some(12_600),
        replay_secs: Some(70),
        size_limit_mb: Some(500),
        output_root: Some(output_root.clone()),
        ..Default::default()
    };
    let effective = fixture.backend.start_configured(CaptureMode::Replay, &AudioPlan::Mixed, &requested)
        .unwrap().unwrap();
    assert_eq!(effective.config.fps, Some(60));
    assert_eq!(effective.config.replay_secs, Some(60));
    assert_eq!(effective.config.container.as_deref(), Some("mp4"));
    assert_eq!(effective.config.codec, None);
    {
        let wire = fixture.wire.lock().unwrap();
        let request = wire.requests.iter().find(|(_, value)| value["cmd"] == "replay-start").unwrap();
        let settings = &request.1["settings"];
        assert_eq!(settings["captureSource"], "game");
        assert_eq!(settings["codec"], "av1");
        assert_eq!(settings["frameRate"], 60);
        assert_eq!(settings["bitrateMbps"], 13);
        assert_eq!(settings["recordingResolution"], "1440p");
        assert_eq!(settings["maxReplaySizeMb"], 500);
        assert_eq!(settings["outputDirectory"], json!(output_root));
        assert!(settings.get("container").is_none());
    }
    let Event::CaptureEffective(Some(effective)) = event_matching(&events, |event| {
        matches!(event, Event::CaptureEffective(Some(_)))
    }) else { panic!("expected effective capture update") };
    assert_eq!(effective.config.codec.as_deref(), Some("h264"));
    assert!(effective.adjusted.contains(&"codec"));
}
