//! Editor backend: video info, export settings, track mixing, safe overwrite, waveform. Needs ffmpeg/ffprobe (skips without).
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use shadowless_media::recovery::{RecoveryStore, Retention};
use shadowless_media::{
    AudioCodec, AudioSelection, CancellationToken, Destination, ExportRequest, ExportSettings, MediaError,
    MediaService, StreamKind, ToolPaths, TrimMode, TrimRequest, VideoCodec,
};

fn tools() -> Option<ToolPaths> {
    let t = ToolPaths::default();
    [&t.ffmpeg, &t.ffprobe].iter().all(|p| Command::new(p).arg("-version").output().is_ok_and(|o| o.status.success())).then_some(t)
}

/// 3 s, h264 96x64, two named audio tracks (Game 440 Hz, Mic 880 Hz).
fn clip(tools: &ToolPaths, path: &Path) {
    let status = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=96x64:rate=12:duration=3",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=3",
            "-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000:duration=3",
            "-map", "0:v", "-map", "1:a", "-map", "2:a", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac",
            "-metadata:s:a:0", "title=Game", "-metadata:s:a:1", "title=Mic", "-y"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

fn request<'a>(source: &'a Path, settings: &'a ExportSettings, merge: bool, destination: Destination, mode: TrimMode) -> ExportRequest<'a> {
    ExportRequest {
        trim: TrimRequest { mode, source, start: Duration::from_secs(1), end: Duration::from_millis(2500), audio: AudioSelection::All },
        merge_audio: merge,
        settings,
        destination,
    }
}

fn setup() -> Option<(tempfile::TempDir, MediaService, ToolPaths)> {
    let tools = tools()?;
    let dir = tempfile::tempdir().unwrap();
    clip(&tools, &dir.path().join("a.mp4"));
    let service = MediaService::new(dir.path(), tools.clone()).unwrap();
    Some((dir, service, tools))
}

#[test]
fn probe_reports_video_info() {
    let Some((_d, service, _)) = setup() else { return };
    let info = service.probe(Path::new("a.mp4"), &CancellationToken::new()).unwrap();
    let v = info.video().expect("video stream");
    assert_eq!((v.codec.as_str(), v.width, v.height, v.fps), ("h264", 96, 64, Some(12)));
}

#[test]
fn export_settings_change_codec_and_height_and_keep_the_original() {
    let Some((dir, service, _)) = setup() else { return };
    let settings = ExportSettings { video_codec: Some(VideoCodec::Hevc), audio_codec: Some(AudioCodec::Opus), max_height: Some(48), video_kbps: Some(200) };
    let out = service.export(request(Path::new("a.mp4"), &settings, false, Destination::NewFile, TrimMode::Fast), &CancellationToken::new(), |_| {}).unwrap();
    assert_ne!(out, dir.path().join("a.mp4"));
    let info = service.probe(out.strip_prefix(dir.path()).unwrap(), &CancellationToken::new()).unwrap();
    let v = info.video().unwrap();
    assert_eq!((v.codec.as_str(), v.height), ("hevc", 48));
    let codecs: Vec<_> = info.streams.iter().filter(|s| s.kind == StreamKind::Audio).map(|s| s.codec.clone().unwrap()).collect();
    assert_eq!(codecs, ["opus", "opus"]);
    // Never upscales.
    let big = ExportSettings { max_height: Some(4000), video_codec: Some(VideoCodec::H264), ..ExportSettings::default() };
    let out = service.export(request(Path::new("a.mp4"), &big, false, Destination::NewFile, TrimMode::Fast), &CancellationToken::new(), |_| {}).unwrap();
    assert_eq!(service.probe(out.strip_prefix(dir.path()).unwrap(), &CancellationToken::new()).unwrap().video().unwrap().height, 64);
}

#[test]
fn merge_audio_mixes_the_selected_tracks_into_one() {
    let Some((dir, service, _)) = setup() else { return };
    let none = ExportSettings::default();
    let out = service.export(request(Path::new("a.mp4"), &none, true, Destination::NewFile, TrimMode::Fast), &CancellationToken::new(), |_| {}).unwrap();
    let info = service.probe(out.strip_prefix(dir.path()).unwrap(), &CancellationToken::new()).unwrap();
    assert_eq!(info.streams.iter().filter(|s| s.kind == StreamKind::Audio).count(), 1);
    // One selected track cannot be "merged".
    let mut one = request(Path::new("a.mp4"), &none, true, Destination::NewFile, TrimMode::Fast);
    let keep = [1u32];
    one.trim.audio = AudioSelection::Keep(&keep);
    assert!(matches!(service.export(one, &CancellationToken::new(), |_| {}), Err(MediaError::InvalidSource(_))));
}

#[test]
fn overwrite_replaces_the_original_atomically_and_leaves_no_work_files() {
    let Some((dir, service, _)) = setup() else { return };
    let original = fs::read(dir.path().join("a.mp4")).unwrap();
    let none = ExportSettings::default();
    let out = service.export(request(Path::new("a.mp4"), &none, false, Destination::Overwrite, TrimMode::Fast), &CancellationToken::new(), |_| {}).unwrap();
    assert_eq!(out, fs::canonicalize(dir.path().join("a.mp4")).unwrap());
    let info = service.probe(Path::new("a.mp4"), &CancellationToken::new()).unwrap();
    assert!(info.duration < Duration::from_secs(3), "the original now holds the trimmed range: {:?}", info.duration);
    assert_ne!(fs::read(dir.path().join("a.mp4")).unwrap(), original);
    assert_clean_root(dir.path());
    let store = RecoveryStore::new(dir.path(), None, Retention::Day).unwrap();
    let entries = store.list().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].original_path, out);
    let data = dir.path().join(".shadowless-recovery").join(format!("{}.clip", entries[0].version_id));
    assert_eq!(fs::read(data).unwrap(), original);
    assert_eq!(entries[0].expires_at, Some(entries[0].replaced_at + 86_400));
}

#[test]
fn failed_overwrite_preserves_the_original_byte_for_byte() {
    let Some((dir, service, _)) = setup() else { return };
    let original = fs::read(dir.path().join("a.mp4")).unwrap();
    // Unsupported for WebM-less mp4? Use an impossible request: end beyond the clip.
    let none = ExportSettings::default();
    let mut bad = request(Path::new("a.mp4"), &none, false, Destination::Overwrite, TrimMode::Fast);
    bad.trim.end = Duration::from_secs(60);
    assert!(service.export(bad, &CancellationToken::new(), |_| {}).is_err());
    // Cancelled before it starts.
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(service.export(request(Path::new("a.mp4"), &none, false, Destination::Overwrite, TrimMode::Fast), &cancel, |_| {}), Err(MediaError::Cancelled)));
    assert_eq!(fs::read(dir.path().join("a.mp4")).unwrap(), original);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "no leftovers");
}

fn assert_clean_root(root: &Path) {
    let mut names: Vec<_> = fs::read_dir(root).unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, [".shadowless-recovery", "a.mp4"]);
}

#[test]
fn ffmpeg_failure_after_staging_preserves_original() {
    let Some((dir, service, _)) = setup() else { return };
    let original = fs::read(dir.path().join("a.mp4")).unwrap();
    // libx264 rejects odd yuv420p output heights after the export has started.
    let settings = ExportSettings { max_height: Some(17), ..ExportSettings::default() };
    let export = request(Path::new("a.mp4"), &settings, false, Destination::Overwrite, TrimMode::Fast);
    assert!(matches!(
        service.export(export, &CancellationToken::new(), |_| {}),
        Err(MediaError::ToolFailed { .. })
    ));
    assert_eq!(fs::read(dir.path().join("a.mp4")).unwrap(), original);
    assert_clean_root(dir.path());
    let store = RecoveryStore::new(dir.path(), None, Retention::Day).unwrap();
    assert!(store.list().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn successful_tool_exit_with_wrong_stream_count_is_rejected() {
    use std::os::unix::fs::PermissionsExt;
    let Some((dir, _, mut tools)) = setup() else { return };
    let fixture = tempfile::tempdir().unwrap();
    let original = fs::read(dir.path().join("a.mp4")).unwrap();
    fs::write(fixture.path().join("wrong.mp4"), &original).unwrap();
    tools.ffmpeg = fixture.path().join("wrong-export");
    fs::write(&tools.ffmpeg, "#!/bin/sh\nfor output do :; done\ncp -- \"${0%/*}/wrong.mp4\" \"$output\"\n").unwrap();
    fs::set_permissions(&tools.ffmpeg, fs::Permissions::from_mode(0o700)).unwrap();
    let service = MediaService::new(dir.path(), tools).unwrap();
    let settings = ExportSettings::default();
    let mut export = request(Path::new("a.mp4"), &settings, false, Destination::Overwrite, TrimMode::Fast);
    export.trim.audio = AudioSelection::Keep(&[]);
    assert!(matches!(
        service.export(export, &CancellationToken::new(), |_| {}),
        Err(MediaError::InvalidExport)
    ));
    assert_eq!(fs::read(dir.path().join("a.mp4")).unwrap(), original);
    assert_clean_root(dir.path());
}

#[test]
fn overwrite_accepts_the_mp4_muxers_chapter_stream() {
    let Some((dir, service, tools)) = setup() else { return };
    let chapters = dir.path().join("chapters.txt");
    fs::write(&chapters, ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1800\ntitle=First chapter\n").unwrap();
    let source = dir.path().join("with-chapters.mp4");
    let result = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"]).arg(dir.path().join("a.mp4"))
        .arg("-i").arg(chapters)
        .args(["-map", "0", "-map_chapters", "1", "-c", "copy"]).arg(&source)
        .status().unwrap();
    assert!(result.success());
    let original = fs::read(&source).unwrap();
    let settings = ExportSettings::default();
    let mut export = request(Path::new("with-chapters.mp4"), &settings, false, Destination::Overwrite, TrimMode::Fast);
    export.trim.start = Duration::ZERO;
    service.export(export, &CancellationToken::new(), |_| {}).unwrap();
    let chapters = Command::new(&tools.ffprobe)
        .args(["-v", "error", "-show_chapters", "-of", "json"]).arg(&source)
        .output().unwrap();
    assert!(chapters.status.success());
    assert!(String::from_utf8(chapters.stdout).unwrap().contains("First chapter"));
    let store = RecoveryStore::new(dir.path(), None, Retention::Day).unwrap();
    let entry = store.list().unwrap().remove(0);
    let backup = dir.path().join(".shadowless-recovery").join(format!("{}.clip", entry.version_id));
    assert_eq!(fs::read(backup).unwrap(), original);
}

#[test]
fn insufficient_space_is_reported_through_export_before_staging() {
    let Some((dir, service, _)) = setup() else { return };
    let original = fs::read(dir.path().join("a.mp4")).unwrap();
    let store = RecoveryStore::new(dir.path(), None, Retention::Day).unwrap().with_free_space(|_| Ok(0));
    let options = ExportSettings::default();
    let export = request(Path::new("a.mp4"), &options, false, Destination::Overwrite, TrimMode::Fast);
    let error = service.with_recovery(store).export(export, &CancellationToken::new(), |_| {
        panic!("low-space preflight must finish before export starts")
    }).unwrap_err();
    assert!(matches!(error, MediaError::InsufficientSpace { needed, available: 0 } if needed > 0));
    assert_eq!(fs::read(dir.path().join("a.mp4")).unwrap(), original);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn waveform_is_generated_once_cached_and_validates_the_track() {
    let Some((dir, service, _)) = setup() else { return };
    let cache = dir.path().join(".cache-test");
    let cancel = CancellationToken::new();
    let info = service.probe(Path::new("a.mp4"), &cancel).unwrap();
    let audio = info.streams.iter().find(|s| s.kind == StreamKind::Audio).unwrap().index;
    let first = service.waveform(Path::new("a.mp4"), audio, 400, 48, &cache, &cancel).unwrap();
    assert!(fs::metadata(&first).unwrap().len() > 0 && first.extension().unwrap() == "png");
    let stamp = fs::metadata(&first).unwrap().modified().unwrap();
    let again = service.waveform(Path::new("a.mp4"), audio, 400, 48, &cache, &cancel).unwrap();
    assert_eq!((&first, fs::metadata(&again).unwrap().modified().unwrap()), (&again, stamp), "second call reuses the cache");
    // A video stream index is not an audio track.
    assert!(matches!(service.waveform(Path::new("a.mp4"), 0, 400, 48, &cache, &cancel), Err(MediaError::InvalidAudioStream(0))));
}
