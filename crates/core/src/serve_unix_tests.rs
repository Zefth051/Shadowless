use super::*;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};
use std::sync::atomic::{AtomicUsize, Ordering};

fn parse(args: &[&str]) -> io::Result<Options> {
    Options::parse(args.iter().map(OsString::from))
}

#[test]
fn defaults_to_mock_and_mixed_audio() {
    let options = parse(&[]).unwrap();
    assert!(matches!(options.backend, Backend::Mock { clips } if clips == std::env::temp_dir()));
    assert_eq!(options.audio, AudioPlan::Mixed);
}

#[test]
fn rejects_invalid_options_and_missing_values() {
    for (args, message) in [
        (&["--bad"][..], "Unknown serve option"),
        (&["unexpected"], "Unknown serve option"),
        (&["--backend", "other"], "must be mock or gsr"),
        (
            &["--backend", "mock", "--backend", "gsr"],
            "Duplicate option",
        ),
        (&["--audio", ""], "requires a value"),
        (&["--audio", "--backend", "mock"], "requires a value"),
        (&["--backend", "gsr"], "requires --gsr-bin"),
        (
            &["--backend", "gsr", "--gsr-bin", "/abs/gsr"],
            "requires --clips-dir",
        ),
        (
            &[
                "--backend",
                "gsr",
                "--gsr-bin",
                "/abs/gsr",
                "--clips-dir",
                "/abs/clips",
            ],
            "requires --token-dir",
        ),
        (&["--gsr-bin", "/abs/gsr"], "requires --backend gsr"),
        (&["--token-dir", "/abs/store"], "requires --backend gsr"),
        (&["--replay-seconds", "10"], "requires --backend gsr"),
    ] {
        let error = parse(args).unwrap_err();
        assert!(error.to_string().contains(message), "{args:?}: {error}");
    }
    for flag in [
        "--backend",
        "--gsr-bin",
        "--clips-dir",
        "--token-dir",
        "--audio",
        "--replay-seconds",
    ] {
        assert!(parse(&[flag])
            .unwrap_err()
            .to_string()
            .contains(&format!("{flag} requires a value")));
    }
    assert!(Options::parse([OsString::from_vec(vec![255])].into_iter())
        .unwrap_err()
        .to_string()
        .contains("Unknown serve option"));
}

#[test]
fn rejects_invalid_replay_seconds_and_audio_specs() {
    for seconds in ["0", "-1", "1", "86401", "4294967296", "1.5", "bad"] {
        assert!(parse(&["--replay-seconds", seconds])
            .unwrap_err()
            .to_string()
            .contains("integer from 2 to 86400"));
    }
    for audio in [
        "unmixed",
        "tracks:",
        "tracks:system",
        "tracks:0=system",
        "tracks:256=mic",
        "tracks:1=unknown",
        "tracks:1=app:",
        "tracks:1=app: ",
        "tracks:1=app:a\nb",
        "tracks:1=mic,",
    ] {
        assert!(
            parse(&["--audio", audio])
                .unwrap_err()
                .to_string()
                .contains("--audio"),
            "{audio:?}"
        );
    }
    assert!(parse_audio(&OsString::from_vec(vec![255])).is_err());
}

#[test]
fn parses_track_roles_and_preserves_sparse_track_numbers_in_gsr() {
    let options = parse(&[
        "--audio",
        "tracks:3=mic,1=system,3=system,4=app:Firefox Beta",
    ])
    .unwrap();
    let AudioPlan::Tracks(tracks) = options.audio else {
        panic!("expected tracks");
    };
    assert_eq!(tracks[0].role, TrackRole::Microphone);
    assert_eq!(tracks[1].role, TrackRole::System);
    assert_eq!(
        tracks[3].role,
        TrackRole::Application(AppIdentity("Firefox Beta".into()))
    );
    let command = gsr_command(
        Path::new("/gsr"),
        Path::new("/clips"),
        &CaptureConfig {
            replay_secs: Some(86400),
            codec: Some("hevc".into()),
            fps: Some(60),
            ..Default::default()
        },
        &AudioDevices::default(),
        CaptureMode::Replay,
        &AudioPlan::Tracks(tracks[..3].to_vec()),
    );
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .collect();
    assert!(args.windows(2).any(|args| args == ["-r", "86400"]));
    assert!(args.windows(2).any(|args| args == ["-k", "hevc"]));
    assert!(args.windows(2).any(|args| args == ["-f", "60"]));
    assert!(args.ends_with(&[
        "-a",
        "name:Track 1|default_output",
        "-a",
        "name:Track 2",
        "-a",
        "name:Track 3|default_input|default_output",
    ]));
}

#[test]
fn validates_gsr_paths_before_creating_store_or_socket_directory() {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "sl-serve-options-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let scratch = Scratch(root);
    let root = &scratch.0;
    let executable = root.join("recorder");
    let non_executable = root.join("non-executable");
    let private = root.join("clips");
    let public = root.join("public");
    let linked = root.join("linked");
    let missing = root.join("missing");
    let tokens = root.join("tokens");
    let socket = root.join("runtime/core.sock");
    fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
    fs::write(&non_executable, b"unimportant").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&non_executable, fs::Permissions::from_mode(0o600)).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&private).unwrap();
    fs::create_dir(&public).unwrap();
    fs::set_permissions(&public, fs::Permissions::from_mode(0o750)).unwrap();
    symlink(&private, &linked).unwrap();
    let args = |binary: &Path, clips: &Path| {
        [
            OsString::from("--backend"),
            "gsr".into(),
            "--gsr-bin".into(),
            binary.as_os_str().into(),
            "--clips-dir".into(),
            clips.as_os_str().into(),
            "--token-dir".into(),
            tokens.as_os_str().into(),
        ]
        .into_iter()
    };
    let linked_with_slash = linked.join(".");
    let nul = root.join(OsString::from_vec(vec![0]));
    for (binary, clips, message) in [
        (Path::new("gsr"), private.as_path(), "absolute executable"),
        (&missing, &private, "--gsr-bin"),
        (&non_executable, &private, "executable file"),
        (&private, &private, "executable file"),
        (&nul, &private, "NUL byte"),
        (&executable, Path::new("clips"), "absolute directory"),
        (&executable, &missing, "--clips-dir"),
        (&executable, &public, "0700"),
        (&executable, &linked, "0700"),
        (&executable, &linked_with_slash, "0700"),
        (&executable, &non_executable, "0700"),
    ] {
        let error = run(&socket, args(binary, clips)).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
        assert!(!tokens.exists());
        assert!(!socket.parent().unwrap().exists());
        assert!(!missing.exists());
    }

    let options = Options::parse(args(&executable, &private)).unwrap();
    assert!(matches!(
        options.backend,
        Backend::Gsr {
            replay_seconds: DEFAULT_REPLAY_SECONDS,
            ..
        }
    ));
    let options =
        Options::parse(args(&executable, &private).chain(["--replay-seconds".into(), "2".into()]))
            .unwrap();
    assert!(matches!(
        options.backend,
        Backend::Gsr {
            replay_seconds: 2,
            ..
        }
    ));

    fs::create_dir(&tokens).unwrap();
    fs::set_permissions(&tokens, fs::Permissions::from_mode(0o750)).unwrap();
    let error = run(&socket, args(&executable, &private)).unwrap_err();
    assert!(error.to_string().contains("--token-dir") && error.to_string().contains("0700"));
    assert!(!socket.parent().unwrap().exists());

    fs::set_permissions(&tokens, fs::Permissions::from_mode(0o700)).unwrap();
    let shared_socket = tokens.join("core.sock");
    let error = run(&shared_socket, args(&executable, &private)).unwrap_err();
    assert!(error
        .to_string()
        .contains("separate from the socket directory"));
    assert!(!shared_socket.exists());
}

#[test]
fn audio_none_requests_no_audio_source() {
    let options = parse(&["--audio", "none"]).unwrap();
    assert_eq!(options.audio, AudioPlan::Tracks(Vec::new()));
}

#[test]
fn gsr_command_per_capture_mode() {
    let video = CaptureConfig { replay_secs: Some(20), ..Default::default() };
    let args = |mode| {
        gsr_command(Path::new("/gsr"), Path::new("/clips"), &video, &AudioDevices::default(), mode, &AudioPlan::Mixed)
            .get_args()
            .map(|a| a.to_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let replay = args(CaptureMode::Replay);
    assert!(replay.windows(2).any(|a| a == ["-r", "20"]) && !replay.contains(&"-ro".to_string()));
    let both = args(CaptureMode::RecordingWithReplay);
    assert!(both.windows(2).any(|a| a == ["-r", "20"]) && both.windows(2).any(|a| a == ["-ro", "/clips"]));
    let rec = args(CaptureMode::Recording);
    assert!(!rec.contains(&"-r".to_string()), "record-only has no replay buffer");
    let out = rec.windows(2).find(|a| a[0] == "-o").unwrap()[1].clone();
    assert!(out.starts_with("/clips/Recording_") && out.ends_with(".mp4"), "{out}");
}

#[test]
fn selected_devices_and_apps_reach_the_recorder_arguments() {
    let devices = AudioDevices { output: Some("sink.hdmi.monitor".into()), input: Some("alsa_input.usb-X".into()), isolate: false };
    let plan = AudioPlan::Tracks(vec![
        AudioTrack { number: 1.try_into().unwrap(), role: TrackRole::System },
        AudioTrack { number: 2.try_into().unwrap(), role: TrackRole::Microphone },
        AudioTrack { number: 3.try_into().unwrap(), role: TrackRole::Application(AppIdentity("Zen".into())) },
    ]);
    let args: Vec<_> = gsr_command(
        Path::new("/gsr"),
        Path::new("/clips"),
        &CaptureConfig::default(),
        &devices,
        CaptureMode::Replay,
        &plan,
    )
    .get_args()
    .map(|a| a.to_str().unwrap().to_owned())
    .collect();
    for expected in ["name:Track 1 (all audio)|device:sink.hdmi.monitor", "name:Track 2|device:alsa_input.usb-X", "name:Track 3 (app)|app:Zen"] {
        assert!(args.windows(2).any(|a| a[0] == "-a" && a[1] == expected), "{expected} in {args:?}");
    }
    let mixed: Vec<_> = gsr_command(
        Path::new("/gsr"), Path::new("/clips"), &CaptureConfig::default(), &devices, CaptureMode::Replay, &AudioPlan::Mixed,
    )
    .get_args()
    .map(|a| a.to_str().unwrap().to_owned())
    .collect();
    assert!(mixed.windows(2).any(|a| a == ["-a", "device:sink.hdmi.monitor"]));
}

#[test]
fn apps_share_a_track_and_the_single_app_is_isolated_from_the_system_track() {
    let app = |n: u8, name: &str| AudioTrack { number: n.try_into().unwrap(), role: TrackRole::Application(AppIdentity(name.into())) };
    let system = AudioTrack { number: 1.try_into().unwrap(), role: TrackRole::System };
    let args = |devices: &AudioDevices, tracks: Vec<AudioTrack>| -> Vec<String> {
        gsr_command(Path::new("/gsr"), Path::new("/clips"), &CaptureConfig::default(), devices, CaptureMode::Replay, &AudioPlan::Tracks(tracks))
            .get_args()
            .map(|a| a.to_str().unwrap().to_owned())
            .collect()
    };
    let isolate = AudioDevices { isolate: true, ..AudioDevices::default() };
    let one = args(&isolate, vec![system.clone(), app(2, "Zen")]);
    assert!(one.contains(&"name:Track 1|app-inverse:Zen".to_string()) && one.contains(&"name:Track 2|app:Zen".to_string()), "{one:?}");
    // Two app tracks cannot be subtracted from one mix: the system track stays complete.
    let two = args(&isolate, vec![system.clone(), app(2, "Zen"), app(3, "Game")]);
    assert!(two.contains(&"name:Track 1 (all audio)|default_output".to_string()), "{two:?}");
    // Several apps on one track.
    let shared = args(&AudioDevices::default(), vec![system, app(2, "Zen"), app(2, "Discord")]);
    assert!(shared.contains(&"name:Track 2 (app)|app:Zen|app:Discord".to_string()), "{shared:?}");
}

#[test]
fn capture_preferences_reach_the_gsr_command_without_shell_expansion() {
    let config = CaptureConfig {
        source: Some("monitor:DP-2".into()),
        container: Some("mkv".into()),
        fps: Some(120),
        video_bitrate_kbps: Some(20_000),
        resolution: contracts::Resolution::parse("2560x1440"),
        ..Default::default()
    };
    let clips = Path::new("/clips with spaces");
    let command = gsr_command(
        Path::new("/gsr"),
        clips,
        &config,
        &AudioDevices::default(),
        CaptureMode::Recording,
        &AudioPlan::Mixed,
    );
    let args: Vec<_> = command.get_args().map(|arg| arg.to_str().unwrap()).collect();
    for pair in [["-w", "DP-2"], ["-c", "mkv"], ["-f", "120"], ["-s", "2560x1440"], ["-bm", "cbr"], ["-q", "20000"]] {
        assert!(args.windows(2).any(|args| args == pair), "missing {pair:?}");
    }
    let path = Path::new(args[args.iter().position(|&arg| arg == "-o").unwrap() + 1]);
    assert_eq!(path.parent(), Some(clips));
    assert_eq!(path.extension(), Some(OsStr::new("mkv")));
}

#[test]
fn group_names_become_track_titles_and_pc_excludes_grouped_apps() {
    use contracts::{AudioConfig, GroupSet, SourceId};
    let mut groups = GroupSet::defaults();
    groups.groups[0].members = vec![SourceId::App("Game.exe".into())];
    groups.groups[1].members = vec![SourceId::App("Discord".into()), SourceId::App("Teams".into())];
    let compiled = groups.compile(6).unwrap();
    let audio = AudioConfig {
        plan: AudioPlan::Tracks(compiled.tracks.clone()),
        explicit_routes: true,
        isolate_apps: compiled.isolate_apps,
        track_names: compiled.names.clone(),
        ..AudioConfig::default()
    };
    let config = CaptureConfig { audio: Some(audio), ..CaptureConfig::default() };
    let devices = AudioDevices { output: None, input: None, isolate: true };
    let args: Vec<_> = gsr_command(Path::new("/gsr"), Path::new("/clips"), &config, &devices, CaptureMode::Replay,
        &AudioPlan::Tracks(compiled.tracks)).get_args().map(|a| a.to_str().unwrap().to_owned()).collect();
    let tracks: Vec<&String> = args.windows(2).filter(|a| a[0] == "-a").map(|a| &a[1]).collect();
    assert_eq!(tracks, [
        "name:Game|app:Game.exe",
        "name:Chat|app:Discord|app:Teams",
        "name:Microphone|default_input",
        "name:PC|app-inverse:Game.exe|app-inverse:Discord|app-inverse:Teams",
    ]);
}
