//! Editor backend: video info, export settings, track mixing, safe overwrite, waveform. Needs ffmpeg/ffprobe (skips without).
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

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
    let before = fs::metadata(dir.path().join("a.mp4")).unwrap().len();
    let none = ExportSettings::default();
    let out = service.export(request(Path::new("a.mp4"), &none, false, Destination::Overwrite, TrimMode::Fast), &CancellationToken::new(), |_| {}).unwrap();
    assert_eq!(out, fs::canonicalize(dir.path().join("a.mp4")).unwrap());
    let info = service.probe(Path::new("a.mp4"), &CancellationToken::new()).unwrap();
    assert!(info.duration < Duration::from_secs(3), "the original now holds the trimmed range: {:?}", info.duration);
    assert_ne!(fs::metadata(dir.path().join("a.mp4")).unwrap().len(), before);
    let names: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["a.mp4"], "no temporary or sibling files");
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
