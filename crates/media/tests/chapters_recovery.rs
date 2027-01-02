//! Integration of embedded chapters with Replace Original and the recovery store (synthetic ffmpeg files, temp dirs only).
mod h264;
use h264::h264;
use shadowless_media::recovery::{RecoveryStore, Retention};
use shadowless_media::{
    embed_chapters, AudioSelection, CancellationToken, Destination, ExportRequest, ExportSettings, Marker, MediaError,
    MediaService, ToolPaths, TrimMode, TrimRequest,
};
use std::{fs, path::Path, process::Command, time::Duration};

fn have_ffmpeg() -> bool {
    ["ffmpeg", "ffprobe"].iter().all(|t| Command::new(t).arg("-version").output().is_ok_and(|o| o.status.success()))
}

/// 6 s, 29.97 fps, keyframe every 30 frames, three AAC tracks with language tags.
fn recording(path: &Path) {
    assert!(Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=96x64:r=30000/1001", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
            "-t", "6", "-map", "0:v", "-map", "1:a", "-map", "1:a", "-map", "1:a", "-c:v", h264(), "-threads", "1", "-g", "30", "-c:a", "aac",
            "-metadata", "title=Recording", "-metadata:s:a:1", "language=spa", "-y"])
        .arg(path).status().unwrap().success());
}

fn probe(path: &Path) -> serde_json::Value {
    let out = Command::new("ffprobe").args(["-v", "error", "-show_chapters", "-show_streams", "-show_format", "-of", "json"]).arg(path).output().unwrap();
    assert!(out.status.success(), "ffprobe failed on {path:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn titles(p: &serde_json::Value) -> Vec<String> {
    // MP4/MOV carry one internal padding chapter that readers (Core `markers`) hide.
    p["chapters"].as_array().unwrap().iter().map(|c| c["tags"]["title"].as_str().unwrap().to_owned()).filter(|t| t != "Shadowless chapter padding").collect()
}

fn audio(p: &serde_json::Value) -> usize {
    p["streams"].as_array().unwrap().iter().filter(|s| s["codec_type"] == "audio").count()
}

fn marker(t: f64, label: &str) -> Marker {
    Marker { t, label: label.into() }
}

fn replace(service: &MediaService, name: &str, start_ms: u64, end_ms: u64) -> Result<std::path::PathBuf, MediaError> {
    let settings = ExportSettings::default();
    service.export(
        ExportRequest {
            trim: TrimRequest { mode: TrimMode::Fast, source: Path::new(name), start: Duration::from_millis(start_ms), end: Duration::from_millis(end_ms), audio: AudioSelection::All },
            merge_audio: false,
            settings: &settings,
            destination: Destination::Overwrite,
        },
        &CancellationToken::new(),
        |_| {},
    )
}

#[test]
fn replacing_a_recording_keeps_original_chapters_in_the_store_and_rebases_the_new_ones() {
    if !have_ffmpeg() { return; }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Recording_a.mp4");
    recording(&file);
    embed_chapters(&file, &[marker(0.5, "early"), marker(2.5, "middle"), marker(4.5, "late")]).unwrap();
    let before = fs::read(&file).unwrap();
    let before_probe = probe(&file);
    let service = MediaService::new(dir.path(), ToolPaths::default()).unwrap();

    replace(&service, "Recording_a.mp4", 2_000, 5_000).unwrap();

    // The edited file: only the chapters inside the interval, re-based near zero; all audio tracks kept.
    let now = probe(&file);
    assert_eq!(titles(&now), ["middle", "late"]);
    assert_eq!(audio(&now), 3);
    let starts: Vec<f64> = now["chapters"].as_array().unwrap().iter().filter(|c| c["tags"]["title"] != "Shadowless chapter padding").map(|c| c["start_time"].as_str().unwrap().parse().unwrap()).collect();
    assert!(starts[0] >= 0.0 && starts[0] < 1.6, "middle was at 2.5 s, interval starts near 2 s: {starts:?}");
    assert!(starts[1] > starts[0] && starts[1] < 3.6, "{starts:?}");

    // The recoverable original: byte-identical, with its three chapters, three audio tracks and metadata.
    let store = RecoveryStore::new(dir.path(), None, Retention::Day).unwrap();
    let entries = store.list().unwrap();
    assert_eq!(entries.len(), 1);
    let kept = dir.path().join(".shadowless-recovery").join(format!("{}.clip", entries[0].version_id));
    assert_eq!(fs::read(&kept).unwrap(), before);
    let kept_probe = probe(&kept);
    assert_eq!(titles(&kept_probe), ["early", "middle", "late"]);
    assert_eq!(audio(&kept_probe), 3);
    assert_eq!(kept_probe["format"]["tags"]["title"], before_probe["format"]["tags"]["title"]);

    // Restoring brings back chapters, tracks and metadata; the edited version is kept as a new recoverable version.
    store.restore(&entries[0].version_id, None, &CancellationToken::new()).unwrap();
    assert_eq!(fs::read(&file).unwrap(), before);
    let restored = probe(&file);
    assert_eq!(titles(&restored), ["early", "middle", "late"]);
    assert_eq!(audio(&restored), 3);
    let after = store.list().unwrap();
    assert_eq!(after.len(), 1, "the edited version replaced the consumed entry");
    assert_eq!(after[0].reason, "restore");
}

#[test]
fn two_replacements_keep_two_versions_each_with_its_own_chapters() {
    if !have_ffmpeg() { return; }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Recording_b.mp4");
    recording(&file);
    embed_chapters(&file, &[marker(1.0, "one"), marker(3.0, "two"), marker(5.0, "three")]).unwrap();
    let service = MediaService::new(dir.path(), ToolPaths::default()).unwrap();
    replace(&service, "Recording_b.mp4", 0, 4_500).unwrap();   // keeps one, two
    let first_result = fs::read(&file).unwrap();
    let mid = probe(&file);
    replace(&service, "Recording_b.mp4", 0, 2_000).unwrap();   // keeps at most one
    let store = RecoveryStore::new(dir.path(), None, Retention::Day).unwrap();
    let entries = store.list().unwrap();
    assert_eq!(entries.len(), 2);
    let datas: Vec<_> = entries.iter().map(|e| fs::read(dir.path().join(".shadowless-recovery").join(format!("{}.clip", e.version_id))).unwrap()).collect();
    assert!(datas.iter().any(|d| *d == first_result), "the first result is a recoverable version");
    assert_eq!(titles(&mid), ["one", "two"]);
}

#[test]
fn a_failed_replacement_loses_nothing_and_adds_no_chapters() {
    if !have_ffmpeg() { return; }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Recording_c.mp4");
    recording(&file);
    embed_chapters(&file, &[marker(1.0, "keep me")]).unwrap();
    let before = fs::read(&file).unwrap();
    let service = MediaService::new(dir.path(), ToolPaths::default()).unwrap();
    // After the export started, libx264 rejects the odd height and OpenH264 the bitrate: the failure happens with chapters in play.
    let settings = ExportSettings { max_height: Some(17), video_kbps: Some(300_000), ..ExportSettings::default() };
    let result = service.export(
        ExportRequest {
            trim: TrimRequest { mode: TrimMode::Fast, source: Path::new("Recording_c.mp4"), start: Duration::from_secs(0), end: Duration::from_secs(4), audio: AudioSelection::All },
            merge_audio: false, settings: &settings, destination: Destination::Overwrite,
        },
        &CancellationToken::new(), |_| {},
    );
    assert!(result.is_err());
    assert_eq!(fs::read(&file).unwrap(), before, "the original is byte-identical");
    assert_eq!(titles(&probe(&file)), ["keep me"]);
    let store = RecoveryStore::new(dir.path(), None, Retention::Day).unwrap();
    assert!(store.list().unwrap().is_empty());
    let mut names: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, [".shadowless-recovery", "Recording_c.mp4"], "no temp or metadata files left behind");
}

#[test]
fn an_instant_replay_clip_never_gains_chapters() {
    if !have_ffmpeg() { return; }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Replay_d.mp4");
    recording(&file);
    let service = MediaService::new(dir.path(), ToolPaths::default()).unwrap();
    replace(&service, "Replay_d.mp4", 1_000, 4_000).unwrap();
    assert!(titles(&probe(&file)).is_empty());
}

fn keyframes(path: &Path) -> Vec<f64> {
    let out = Command::new("ffprobe").args(["-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts_time,flags", "-of", "csv=p=0"]).arg(path).output().unwrap();
    String::from_utf8_lossy(&out.stdout).lines().filter(|l| l.contains(",K")).filter_map(|l| l.split(',').next()?.parse().ok()).collect()
}

/// Fast (stream-copy) trims from a non-keyframe start keep preroll at NEGATIVE timestamps, so the output timeline starts at
/// the requested start and chapters rebased against it still sit on the same content (checked, not assumed).
#[test]
fn fast_trim_from_a_non_keyframe_keeps_chapters_on_the_content() {
    if !have_ffmpeg() { return; }
    let dir = tempfile::tempdir().unwrap();
    for ext in ["mp4", "mkv"] {
        let name = format!("Recording_p.{ext}");
        let file = dir.path().join(&name);
        recording(&file); // keyframe every 30 frames (~1 s): 0, 1.001, 2.002, 3.003 ...
        embed_chapters(&file, &[marker(3.003, "at keyframe")]).unwrap();
        let service = MediaService::new(dir.path(), ToolPaths::default()).unwrap();
        let settings = ExportSettings::default();
        let out = service.export(
            ExportRequest {
                trim: TrimRequest { mode: TrimMode::Fast, source: Path::new(&name), start: Duration::from_millis(2_500), end: Duration::from_millis(5_500), audio: AudioSelection::All },
                merge_audio: false, settings: &settings, destination: Destination::NewFile,
            },
            &CancellationToken::new(), |_| {},
        ).unwrap();
        let p = probe(&out);
        let chapter = p["chapters"].as_array().unwrap().iter().find(|c| c["tags"]["title"] == "at keyframe").unwrap()["start_time"].as_str().unwrap().parse::<f64>().unwrap();
        // Source keyframe 3.003 s must be the output keyframe at chapter time (3.003 - 2.5 = 0.503 s).
        assert!(keyframes(&out).iter().any(|k| (k - chapter).abs() < 0.02), "{ext}: chapter {chapter} vs keyframes {:?}", keyframes(&out));
    }
}
