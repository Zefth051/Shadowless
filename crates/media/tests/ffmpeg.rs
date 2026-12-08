use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::time::Duration;

use shadowless_media::{
    AudioSelection, CancellationToken, ClipInfo, MediaError, MediaService, StreamInfo, StreamKind,
    ToolPaths, TrimRequest,
};

fn tools() -> Option<ToolPaths> {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    let tools = ToolPaths::default();
    let available = AVAILABLE.get_or_init(|| {
        for tool in [&tools.ffmpeg, &tools.ffprobe] {
            match Command::new(tool).arg("-version").output() {
                Ok(output) => assert_success(&output),
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    eprintln!("Skipping media fixtures: {} is unavailable", tool.display());
                    return false;
                }
                Err(error) => panic!("Could not run {}: {error}", tool.display()),
            }
        }
        true
    });
    available.then_some(tools)
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn generate(tools: &ToolPaths, path: &Path, video: &str, audio: &str) {
    let mut command = Command::new(&tools.ffmpeg);
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=96x64:rate=12:duration=3",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=3",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=880:sample_rate=48000:duration=3",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:a",
        "-metadata:s:a:0",
        "title=Game",
        "-metadata:s:a:0",
        "handler_name=Game",
        "-metadata:s:a:1",
        "title=Mic",
        "-metadata:s:a:1",
        "handler_name=Mic",
        "-g",
        "12",
        "-bf",
        "0",
        "-threads:v",
        "2",
        "-c:v",
        video,
        "-c:a",
        audio,
        "-ac:a:1",
        "2",
    ]);
    match video {
        "libx264" => command.args(["-preset", "ultrafast"]),
        "libx265" => command.args([
            "-preset",
            "ultrafast",
            "-x265-params",
            "pools=none:log-level=error",
        ]),
        "libaom-av1" => command.args(["-cpu-used", "8"]),
        "libvpx-vp9" => command.args(["-deadline", "realtime", "-cpu-used", "8"]),
        _ => &mut command,
    };
    let output = command.arg(path).output().unwrap();
    assert_success(&output);
}

fn audio(info: &ClipInfo) -> Vec<&StreamInfo> {
    info.streams
        .iter()
        .filter(|stream| stream.kind == StreamKind::Audio)
        .collect()
}

fn normal_request(source: &Path) -> TrimRequest<'_> {
    TrimRequest {
        mode: Default::default(),
        source,
        start: Duration::from_secs(1),
        end: Duration::from_millis(2500),
        audio: AudioSelection::All,
    }
}

fn video_hashes(tools: &ToolPaths, path: &Path) -> Vec<String> {
    let output = Command::new(&tools.ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_entries",
            "packet=data_hash",
            "-show_data_hash",
            "sha256",
            "-of",
            "csv=p=0",
            "-i",
        ])
        .arg(path)
        .output()
        .unwrap();
    assert_success(&output);
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn assert_no_work_files(dir: &Path) {
    assert!(fs::read_dir(dir).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".shadowless-trim-")
    }));
}

#[test]
fn probes_and_trims_original_packets_with_selected_audio() {
    let Some(tools) = tools() else { return };
    let directory = tempfile::tempdir().unwrap();
    let parent = directory.path().join("Game clips");
    fs::create_dir(&parent).unwrap();
    let relative = Path::new("Game clips/-clip é & [1] %.MP4");
    let source = directory.path().join(relative);
    generate(&tools, &source, "mpeg4", "aac");
    let service = MediaService::new(directory.path(), tools.clone()).unwrap();
    let cancel = CancellationToken::new();
    let info = service.probe(relative, &cancel).unwrap();
    assert_eq!(info.duration, Duration::from_secs(3));
    let tracks = audio(&info);
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].title(), Some("Game"));
    assert_eq!(tracks[1].title(), Some("Mic"));
    assert_eq!(tracks[1].channels, Some(2));
    assert_eq!(info.streams[0].width, Some(96));
    assert_eq!(info.streams[0].height, Some(64));

    let selected = [tracks[1].index];
    let mut progress = Vec::new();
    let saved = service
        .trim(
            TrimRequest {
                mode: Default::default(),
                audio: AudioSelection::Keep(&selected),
                ..normal_request(relative)
            },
            &cancel,
            |fraction| progress.push(fraction),
        )
        .unwrap();
    assert_eq!(saved.parent().unwrap(), fs::canonicalize(&parent).unwrap());
    assert_eq!(saved.extension(), source.extension());
    assert_eq!(progress.first(), Some(&0.0));
    assert_eq!(progress.last(), Some(&1.0));
    assert!(progress
        .iter()
        .any(|fraction| (0.0..1.0).contains(fraction) && *fraction > 0.0));
    assert!(progress.windows(2).all(|pair| pair[0] < pair[1]));
    let result = service.probe(&saved, &cancel).unwrap();
    assert!(
        (1.40..=1.65).contains(&result.duration.as_secs_f64()),
        "{}",
        result.duration.as_secs_f64()
    );
    let tracks = audio(&result);
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].title(), Some("Mic"));
    assert_eq!(tracks[0].channels, Some(2));
    assert_eq!(tracks[0].codec.as_deref(), Some("aac"));
    let original_packets = video_hashes(&tools, &source);
    let copied_packets = video_hashes(&tools, &saved);
    assert!(copied_packets.len() >= 17);
    assert_eq!(
        copied_packets,
        original_packets[12..12 + copied_packets.len()]
    );

    let muted = service
        .trim(
            TrimRequest {
                mode: Default::default(),
                audio: AudioSelection::Keep(&[]),
                start: Duration::from_millis(1250),
                ..normal_request(&source)
            },
            &cancel,
            |_| {},
        )
        .unwrap();
    assert!(audio(&service.probe(&muted, &cancel).unwrap()).is_empty());
    assert_eq!(video_hashes(&tools, &muted)[0], original_packets[12]);
    assert_no_work_files(&parent);
}

#[test]
fn copy_compatible_export_matrix() {
    let Some(tools) = tools() else { return };
    let encoders = Command::new(&tools.ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .output()
        .unwrap();
    assert_success(&encoders);
    let encoders = String::from_utf8_lossy(&encoders.stdout);
    let has_encoder = |name: &str| {
        encoders
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some(name))
    };
    let directory = tempfile::tempdir().unwrap();
    let service = MediaService::new(directory.path(), tools.clone()).unwrap();
    let cancel = CancellationToken::new();
    let h264 = ("h264", "libx264");
    let hevc = ("hevc", "libx265");
    let av1 = ("av1", "libaom-av1");
    let vp9 = ("vp9", "libvpx-vp9");
    let aac = ("aac", "aac");
    let opus = ("opus", "libopus");
    // ExportMatrixQa cases with audio preserved and codecs valid for stream copy.
    // The matching codecs and container are encoded into each source fixture.
    for (container, videos, audios) in [
        ("mp4", &[h264, hevc, av1][..], &[aac][..]),
        ("mkv", &[h264, hevc, av1, vp9][..], &[aac, opus][..]),
        ("mov", &[h264, hevc][..], &[aac][..]),
        ("webm", &[vp9, av1][..], &[opus][..]),
    ] {
        for &(video, video_encoder) in videos {
            for &(audio_codec, audio_encoder) in audios {
                if !has_encoder(video_encoder) || !has_encoder(audio_encoder) {
                    eprintln!(
                        "Skipping {video}/{audio_codec} {container} fixture: encoder unavailable"
                    );
                    continue;
                }
                let name = PathBuf::from(format!("{video}-{audio_codec}.{container}"));
                generate(
                    &tools,
                    &directory.path().join(&name),
                    video_encoder,
                    audio_encoder,
                );
                let saved = service
                    .trim(
                        TrimRequest {
                            mode: Default::default(),
                            source: &name,
                            start: Duration::ZERO,
                            end: Duration::from_millis(500),
                            audio: AudioSelection::All,
                        },
                        &cancel,
                        |_| {},
                    )
                    .unwrap_or_else(|error| panic!("{}: {error}", name.display()));
                assert_eq!(saved.extension().unwrap(), container);
                let info = service.probe(&saved, &cancel).unwrap();
                assert_eq!(info.streams[0].codec.as_deref(), Some(video));
                let tracks = audio(&info);
                assert_eq!(tracks.len(), 2);
                assert_eq!(
                    tracks.iter().map(|t| t.channels).collect::<Vec<_>>(),
                    [Some(1), Some(2)]
                );
                assert!(tracks
                    .iter()
                    .all(|track| track.codec.as_deref() == Some(audio_codec)));
                assert!(
                    (0.4..=0.85).contains(&info.duration.as_secs_f64()),
                    "{}: {:?}",
                    name.display(),
                    info.duration
                );
            }
        }
    }
    assert_no_work_files(directory.path());
}

#[test]
fn concurrent_exports_skip_existing_names_and_preserve_source() {
    let Some(tools) = tools() else { return };
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("existing.mp4");
    let occupied = directory.path().join("existing_trimmed.mp4");
    generate(&tools, &source, "mpeg4", "aac");
    fs::write(&occupied, b"existing clip").unwrap();
    fs::create_dir(directory.path().join("existing_trimmed_2.mp4")).unwrap();
    let original = fs::read(&source).unwrap();
    let service = MediaService::new(directory.path(), tools).unwrap();
    let cancel = CancellationToken::new();
    let mut outputs = std::thread::scope(|scope| {
        let trim = || {
            service
                .trim(normal_request(&source), &cancel, |_| {})
                .unwrap()
        };
        let first = scope.spawn(trim);
        let second = scope.spawn(trim);
        [first.join().unwrap(), second.join().unwrap()]
    });
    outputs.sort();
    assert_eq!(outputs[0].file_name().unwrap(), "existing_trimmed_3.mp4");
    assert_eq!(outputs[1].file_name().unwrap(), "existing_trimmed_4.mp4");
    assert_eq!(fs::read(&occupied).unwrap(), b"existing clip");
    assert_eq!(fs::read(&source).unwrap(), original);
    assert_no_work_files(directory.path());
}

#[test]
fn rejects_invalid_ranges_and_audio_indices() {
    let Some(tools) = tools() else { return };
    let directory = tempfile::tempdir().unwrap();
    let source = Path::new("invalid.mp4");
    generate(&tools, &directory.path().join(source), "mpeg4", "aac");
    let service = MediaService::new(directory.path(), tools).unwrap();
    let cancel = CancellationToken::new();
    for (start, end) in [(1200, 1200), (1200, 1000), (2900, 3100)] {
        let request = TrimRequest {
            mode: Default::default(),
            start: Duration::from_millis(start),
            end: Duration::from_millis(end),
            ..normal_request(source)
        };
        assert!(matches!(
            service.trim(request, &cancel, |_| {}),
            Err(MediaError::InvalidRange)
        ));
    }
    for (indices, index) in [(&[0][..], 0), (&[99], 99), (&[1, 1], 1)] {
        let request = TrimRequest {
            mode: Default::default(),
            audio: AudioSelection::Keep(indices),
            ..normal_request(source)
        };
        assert!(
            matches!(service.trim(request, &cancel, |_| {}), Err(MediaError::InvalidAudioStream(stream)) if stream == index)
        );
    }
    cancel.cancel();
    assert!(matches!(
        service.probe(source, &cancel),
        Err(MediaError::Cancelled)
    ));
    assert!(matches!(
        service.trim(normal_request(source), &cancel, |_| {}),
        Err(MediaError::Cancelled)
    ));
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn rejects_non_clips_and_paths_outside_root_before_invoking_tools() {
    let directory = tempfile::tempdir().unwrap();
    let clips = directory.path().join("clips");
    let outside = directory.path().join("clips-other");
    fs::create_dir(&clips).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::create_dir(clips.join("directory.mp4")).unwrap();
    fs::write(clips.join("other.txt"), b"text").unwrap();
    fs::write(outside.join("outside.mp4"), b"outside").unwrap();
    let missing = directory.path().join("missing.exe");
    let service = MediaService::new(
        &clips,
        ToolPaths {
            ffprobe: missing.clone(),
            ffmpeg: missing,
        },
    )
    .unwrap();
    let cancel = CancellationToken::new();
    for path in [
        Path::new("directory.mp4"),
        Path::new("other.txt"),
        Path::new("../clips-other/outside.mp4"),
        &outside.join("outside.mp4"),
    ] {
        assert!(
            matches!(
                service.probe(path, &cancel),
                Err(MediaError::InvalidSource(_))
            ),
            "{path:?}"
        );
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("outside.mp4"), clips.join("link.mp4")).unwrap();
        std::os::unix::fs::symlink(outside, clips.join("linked-dir")).unwrap();
        for path in [Path::new("link.mp4"), Path::new("linked-dir/outside.mp4")] {
            assert!(matches!(
                service.probe(path, &cancel),
                Err(MediaError::InvalidSource(_))
            ));
        }
    }
    #[cfg(windows)]
    assert!(matches!(
        service.probe(Path::new("other.txt:clip.mp4"), &cancel),
        Err(MediaError::InvalidSource(_))
    ));
    fs::write(clips.join("valid.mp4"), b"clip").unwrap();
    assert!(
        matches!(service.probe(Path::new("valid.mp4"), &cancel), Err(MediaError::StartTool { source, .. }) if source.kind() == ErrorKind::NotFound)
    );
}

#[test]
fn rejects_a_manifest_disguised_as_a_clip() {
    let Some(tools) = tools() else { return };
    let directory = tempfile::tempdir().unwrap();
    generate(&tools, &directory.path().join("clip.mp4"), "mpeg4", "aac");
    fs::write(
        directory.path().join("playlist.mp4"),
        "ffconcat version 1.0\nfile 'clip.mp4'\nduration 3\n",
    )
    .unwrap();
    let service = MediaService::new(directory.path(), tools).unwrap();
    let result = service.probe(Path::new("playlist.mp4"), &CancellationToken::new());
    assert!(matches!(result, Err(MediaError::ToolFailed { .. })));
}

#[cfg(unix)]
fn fake_tool(dir: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let tool = dir.join("test ffmpeg");
    fs::write(&tool, format!("#!/bin/sh\n{body}")).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    tool
}

#[cfg(unix)]
#[test]
fn cancellation_kills_running_export_and_removes_partial_output() {
    let Some(mut tools) = tools() else { return };
    let directory = tempfile::tempdir().unwrap();
    let clips = directory.path().join("clips");
    fs::create_dir(&clips).unwrap();
    let source = Path::new("clip.mp4");
    generate(&tools, &clips.join(source), "mpeg4", "aac");
    tools.ffmpeg = fake_tool(
        directory.path(),
        r#"
for destination do :; done
printf 'partial' > "$destination"
printf 'out_time_us=500000\n'
exec sleep 30
"#,
    );
    let service = MediaService::new(&clips, tools).unwrap();
    let cancel = CancellationToken::new();
    let start = std::time::Instant::now();
    let result = service.trim(normal_request(source), &cancel, |fraction| {
        if fraction > 0.0 {
            cancel.cancel();
        }
    });
    assert!(matches!(result, Err(MediaError::Cancelled)), "{result:?}");
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(fs::read_dir(&clips).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn failed_export_cleans_up_and_returns_diagnostics() {
    let Some(mut tools) = tools() else { return };
    let directory = tempfile::tempdir().unwrap();
    let clips = directory.path().join("clips");
    fs::create_dir(&clips).unwrap();
    let source = Path::new("clip.mp4");
    generate(&tools, &clips.join(source), "mpeg4", "aac");
    tools.ffmpeg = fake_tool(
        directory.path(),
        r#"
for destination do :; done
printf 'partial' > "$destination"
printf 'synthetic muxer failure\n' >&2
exit 42
"#,
    );
    let service = MediaService::new(&clips, tools).unwrap();
    let mut progress = Vec::new();
    let result = service.trim(
        normal_request(source),
        &CancellationToken::new(),
        |fraction| progress.push(fraction),
    );
    assert!(
        matches!(result, Err(MediaError::ToolFailed { status, stderr, .. }) if status.code() == Some(42) && stderr == "synthetic muxer failure")
    );
    assert_eq!(progress, [0.0]);
    assert_eq!(fs::read_dir(&clips).unwrap().count(), 1);
}

#[test]
fn precise_trim_is_frame_accurate_and_merge_joins_without_reencode() {
    let Some(tools) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("a.mp4");
    generate(&tools, &source, "libx264", "aac");
    let other = dir.path().join("b.mp4");
    fs::copy(&source, &other).unwrap();
    let service = MediaService::new(dir.path(), tools.clone()).unwrap();
    let cancel = CancellationToken::new();
    let saved = service
        .trim(
            TrimRequest { mode: shadowless_media::TrimMode::Precise, source: Path::new("a.mp4"), start: Duration::from_millis(1100), end: Duration::from_millis(2300), audio: AudioSelection::All },
            &cancel,
            |_| {},
        )
        .unwrap();
    let d = service.probe(&saved, &cancel).unwrap().duration.as_secs_f64();
    assert!((1.15..=1.30).contains(&d), "precise duration {d}");
    assert!(source.exists() && fs::metadata(&source).unwrap().len() > 0, "original untouched");
    let merged = service.merge(&[Path::new("a.mp4"), Path::new("b.mp4")], &cancel, |_| {}).unwrap();
    assert!(merged.file_name().unwrap().to_str().unwrap().ends_with("_merged.mp4"));
    let d = service.probe(&merged, &cancel).unwrap().duration.as_secs_f64();
    assert!((5.8..=6.3).contains(&d), "merged duration {d}");
    assert!(service.merge(&[Path::new("a.mp4")], &cancel, |_| {}).is_err());
}
