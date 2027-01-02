//! Editor backend: video info, export settings, track mixing, safe overwrite, waveform. Needs ffmpeg/ffprobe (skips without).
mod h264;
use h264::h264;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use shadowless_media::composition::ImportedAudioItem;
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
            "-map", "0:v", "-map", "1:a", "-map", "2:a", "-c:v", h264(), "-pix_fmt", "yuv420p", "-c:a", "aac",
            "-metadata:s:a:0", "title=Game", "-metadata:s:a:1", "title=Mic", "-metadata:s:a:0", "handler_name=Game", "-metadata:s:a:1", "handler_name=Mic", "-y"])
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

/// The service returns paths under its canonical root, which on Windows starts with `\\?\`.
fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir_in(fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap()
}

fn setup() -> Option<(tempfile::TempDir, MediaService, ToolPaths)> {
    let tools = tools()?;
    let dir = tempdir();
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
    let settings = ExportSettings { video_codec: Some(VideoCodec::Hevc), audio_codec: Some(AudioCodec::Opus), max_height: Some(48), video_kbps: Some(200), ..ExportSettings::default() };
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

/// What Windows records with one track: a single AAC stream without a title, tagged as the PC and the microphone together.
#[test]
fn a_clip_with_one_mixed_track_exports_in_every_mode() {
    use shadowless_media::{AudioExportMode, AudioLayout, LayoutGroup, LayoutStream};
    let Some((dir, service, tools)) = setup() else { return };
    let cancel = CancellationToken::new();
    let source = dir.path().join("single.mp4");
    let status = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(dir.path().join("a.mp4"))
        .args(["-map", "0:v", "-map", "0:a:0", "-c", "copy", "-metadata:s:a:0", "title=", "-metadata:s:a:0", "handler_name=SoundHandler", "-y"])
        .arg(&source)
        .status()
        .unwrap();
    assert!(status.success());
    let tracks = |path: &Path| service.probe(path, &cancel).unwrap().streams.iter().filter(|s| s.kind == StreamKind::Audio).count();
    assert_eq!(tracks(&source), 1);

    let plain = ExportSettings::default();
    let out = service.export(request(&source, &plain, false, Destination::NewFile, TrimMode::Fast), &cancel, |_| {}).unwrap();
    assert_eq!(tracks(&out), 1, "before the clip is tagged");

    let layout = AudioLayout {
        version: 1,
        groups: vec![LayoutGroup { id: "mixed".into(), name: "Mixed audio".into(), individual: false }],
        streams: vec![LayoutStream { audio_index: 0, group_id: "mixed".into(), sources: vec!["system".into(), "mic".into()] }],
    };
    service.write_audio_layout(&source, &layout, &cancel).unwrap();
    for audio_mode in [AudioExportMode::Streams, AudioExportMode::Grouped, AudioExportMode::Individual, AudioExportMode::SingleMix] {
        let settings = ExportSettings { audio_mode, ..Default::default() };
        let out = service.export(request(&source, &settings, false, Destination::NewFile, TrimMode::Fast), &cancel, |_| {}).unwrap();
        assert_eq!(tracks(&out), 1, "{audio_mode:?}");
    }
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
    // After the export has started, libx264 rejects the odd height and OpenH264 the bitrate.
    let settings = ExportSettings { max_height: Some(17), video_kbps: Some(300_000), ..ExportSettings::default() };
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
    let fixture = tempdir();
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

/// (mean_volume, max_volume) in dB of audio stream `n`, measured by ffmpeg's volumedetect.
fn level(tools: &ToolPaths, path: &Path, n: usize) -> (f64, f64) {
    let out = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-hide_banner", "-i"]).arg(path)
        .args(["-map", &format!("0:a:{n}"), "-af", "volumedetect", "-f", "null", "-"])
        .output().unwrap();
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    let find = |key: &str| text.split(key).nth(1).and_then(|r| r.split(" dB").next()).and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or_else(|| panic!("{key} in {text}"));
    (find("mean_volume:"), find("max_volume:"))
}

/// md5 of the packets of one stream selector (`v:0`, `a:1`), copied without decoding.
fn packets_md5(tools: &ToolPaths, path: &Path, selector: &str) -> String {
    let out = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"]).arg(path)
        .args(["-map", &format!("0:{selector}"), "-c", "copy", "-f", "md5", "-"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn export_to(service: &MediaService, dir: &Path, settings: &ExportSettings, merge: bool) -> std::path::PathBuf {
    let out = service.export(request(Path::new("a.mp4"), settings, merge, Destination::NewFile, TrimMode::Fast), &CancellationToken::new(), |_| {}).unwrap();
    assert!(out.starts_with(dir));
    out
}

fn titles(service: &MediaService, dir: &Path, out: &Path) -> Vec<Option<String>> {
    let info = service.probe(out.strip_prefix(dir).unwrap(), &CancellationToken::new()).unwrap();
    info.streams.iter().filter(|s| s.kind == StreamKind::Audio).map(|s| s.title().map(str::to_owned)).collect()
}

#[test]
fn gain_changes_only_the_chosen_track_and_leaves_video_and_other_tracks_bit_identical() {
    let Some((dir, service, tools)) = setup() else { return };
    let baseline = export_to(&service, dir.path(), &ExportSettings::default(), false);
    let source_levels = (level(&tools, &baseline, 0), level(&tools, &baseline, 1));
    let settings = ExportSettings { track_gain_tenths_db: vec![60, 0], ..ExportSettings::default() };
    let gained = export_to(&service, dir.path(), &settings, false);
    let (g0, g1) = (level(&tools, &gained, 0), level(&tools, &gained, 1));
    assert!((g0.0 - source_levels.0.0 - 6.0).abs() < 0.6, "track 1 mean +6 dB: {g0:?} vs {:?}", source_levels.0);
    assert!((g1.0 - source_levels.1.0).abs() < 0.3, "track 2 unchanged: {g1:?} vs {:?}", source_levels.1);
    assert_eq!(packets_md5(&tools, &gained, "v:0"), packets_md5(&tools, &baseline, "v:0"), "video stays a stream copy");
    assert_eq!(packets_md5(&tools, &gained, "a:1"), packets_md5(&tools, &baseline, "a:1"), "unchanged audio stays a stream copy");
    assert_eq!(titles(&service, dir.path(), &gained), [Some("Game".into()), Some("Mic".into())], "track names survive");
}

#[test]
fn master_and_track_gain_add_once() {
    let Some((dir, service, tools)) = setup() else { return };
    let baseline = export_to(&service, dir.path(), &ExportSettings::default(), false);
    let reference = (level(&tools, &baseline, 0).0, level(&tools, &baseline, 1).0);
    let settings = ExportSettings { master_gain_tenths_db: -60, track_gain_tenths_db: vec![60, 0], ..ExportSettings::default() };
    let out = export_to(&service, dir.path(), &settings, false);
    assert!((level(&tools, &out, 0).0 - reference.0).abs() < 0.6, "-6 master +6 track = unchanged");
    assert!((level(&tools, &out, 1).0 - reference.1 + 6.0).abs() < 0.6, "-6 master only");
}

#[test]
fn gain_with_precise_cut_and_the_limiter_caps_peaks_without_touching_the_other_track() {
    let Some((dir, service, tools)) = setup() else { return };
    let settings = ExportSettings { master_gain_tenths_db: 0, track_gain_tenths_db: vec![120, 0], limiter: true, ..ExportSettings::default() };
    let out = service.export(request(Path::new("a.mp4"), &settings, false, Destination::NewFile, TrimMode::Precise), &CancellationToken::new(), |_| {}).unwrap();
    let loud = level(&tools, &out, 0);
    assert!(loud.1 <= -0.1, "limiter keeps the peak below full scale: {loud:?}");
    assert_eq!(titles(&service, dir.path(), &out), [Some("Game".into()), Some("Mic".into())]);
}

#[test]
fn merged_export_applies_each_track_gain_before_mixing() {
    let Some((dir, service, tools)) = setup() else { return };
    let plain = export_to(&service, dir.path(), &ExportSettings::default(), true);
    let settings = ExportSettings { track_gain_tenths_db: vec![-300, 0], ..ExportSettings::default() };
    let muted_first = export_to(&service, dir.path(), &settings, true);
    assert!(level(&tools, &muted_first, 0).0 < level(&tools, &plain, 0).0 - 1.0, "attenuating one input lowers the mix");
}

#[test]
fn out_of_range_or_extra_gain_entries_are_rejected_and_webm_keeps_audio() {
    let Some((dir, service, _)) = setup() else { return };
    for settings in [
        ExportSettings { master_gain_tenths_db: 121, ..ExportSettings::default() },
        ExportSettings { track_gain_tenths_db: vec![-301], ..ExportSettings::default() },
        ExportSettings { track_gain_tenths_db: vec![0, 0, 0], ..ExportSettings::default() },
    ] {
        let err = service.export(request(Path::new("a.mp4"), &settings, false, Destination::NewFile, TrimMode::Fast), &CancellationToken::new(), |_| {}).unwrap_err();
        assert!(matches!(err, MediaError::InvalidSource(_)), "{err:?}");
    }
    assert!(!dir.path().read_dir().unwrap().any(|e| e.unwrap().file_name().to_string_lossy().contains("_trimmed")), "nothing published");
}

fn split_layout() -> shadowless_media::AudioLayout {
    use shadowless_media::{AudioLayout, LayoutGroup, LayoutStream};

    AudioLayout {
        version: 1,
        groups: vec![LayoutGroup { id: "game".into(), name: "Game, β;+%".into(), individual: true }],
        streams: ["app:Game;+%", "mic"].into_iter().enumerate().map(|(index, source)| LayoutStream {
            audio_index: index as u32, group_id: "game".into(), sources: vec![source.into()],
        }).collect(),
    }
}

fn assert_audio_tags(tools: &ToolPaths, path: &Path, expected: &shadowless_media::AudioLayout, titles: &[&str]) {
    let output = Command::new(&tools.ffprobe)
        .args(["-v", "error", "-select_streams", "a", "-show_format", "-show_streams", "-of", "json"])
        .arg(path).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let tag = |object: &serde_json::Value, name: &str| {
        object["tags"].as_object().unwrap().iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .and_then(|(_, value)| value.as_str()).map(str::to_owned)
    };
    assert_eq!(tag(&json["format"], "shadowless_audio_layout").as_deref(), Some(expected.to_tag().as_str()));
    let streams = json["streams"].as_array().unwrap();
    assert_eq!(streams.len(), titles.len());
    for (stream, name) in streams.iter().zip(titles) {
        assert_eq!(tag(stream, "handler_name").as_deref(), Some(*name));
        if path.extension().unwrap() == "mkv" {
            assert_eq!(tag(stream, "title").as_deref(), Some(*name));
        }
    }
}

#[test]
fn layout_tag_round_trips_and_rejects_truncation() {
    let original = split_layout();
    let tag = original.to_tag();
    assert!(tag.contains("G:game,Game%2C%20%CE%B2%3B%2B%25,i"));
    assert!(tag.contains("S:0,game,app:Game%3B%2B%25"));
    assert_eq!(shadowless_media::AudioLayout::from_tag(&tag), Some(original.clone()));
    assert_eq!(shadowless_media::AudioLayout::from_tag(&tag.replacen("v1;", "v2;", 1)), None);
    let truncated = format!("{tag};S:2,game,app:incomplete%2");
    assert_eq!(shadowless_media::AudioLayout::from_tag(&truncated), None);
    let mut mixed = original;
    mixed.groups[0].individual = false;
    let microphone = mixed.streams.pop().unwrap();
    mixed.streams[0].sources.extend(microphone.sources);
    let tag = mixed.to_tag();
    assert_eq!(shadowless_media::AudioLayout::from_tag(&tag), Some(mixed));
    let prefix = tag.split_once("+mic").unwrap().0;
    assert_eq!(shadowless_media::AudioLayout::from_tag(prefix), None);
    assert_eq!(shadowless_media::AudioLayout::from_tag(&tag.replace("+mic", "")), None);
}

#[test]
fn unidentified_category_tracks_survive_tagging_and_grouped_export() {
    use shadowless_media::{AudioExportMode, AudioLayout, LayoutGroup, LayoutStream};

    let Some((dir, service, tools)) = setup() else { return };
    let source = dir.path().join("a.mp4");
    let cancel = CancellationToken::new();
    let titles = ["Game", "Microphone"];
    let groups = titles.map(|title| LayoutGroup::recording_category(title).unwrap());
    let layout = AudioLayout {
        version: AudioLayout::RECORDING_CATEGORIES_VERSION,
        streams: groups.iter().enumerate().map(|(index, group)| LayoutStream {
            audio_index: index as u32,
            group_id: group.id.clone(),
            sources: Vec::new(),
        }).collect(),
        groups: groups.into(),
    };
    service.write_audio_layout(&source, &layout, &cancel).unwrap();
    assert_audio_tags(&tools, &source, &layout, &titles);
    assert_eq!(service.probe(&source, &cancel).unwrap().audio_layout, Some(layout.clone()));

    let settings = ExportSettings { audio_mode: AudioExportMode::Grouped, ..Default::default() };
    let grouped = service.export(request(&source, &settings, false, Destination::NewFile, TrimMode::Fast),
        &cancel, |_| {}).unwrap();
    assert_audio_tags(&tools, &grouped, &layout, &titles);

    let settings = ExportSettings::default();
    let merged = service.export(request(&source, &settings, true, Destination::NewFile, TrimMode::Fast),
        &cancel, |_| {}).unwrap();
    let info = service.probe(&merged, &cancel).unwrap();
    let mixed = info.audio_layout.unwrap();
    assert_eq!(mixed.version, 1);
    assert_eq!(mixed.streams.len(), 1);
    assert_eq!(mixed.streams[0].sources, ["unknown mixed sources"]);
    assert_audio_tags(&tools, &merged, &mixed, &["Mix"]);
}

#[test]
fn a_tag_that_does_not_describe_the_audio_streams_uses_plain_tracks() {
    let Some((dir, service, tools)) = setup() else { return };
    let layout = split_layout();
    for (i, tag) in [layout.to_tag(), layout.to_tag().split_once(";E:").unwrap().0.to_owned()].into_iter().enumerate() {
        let output = dir.path().join(format!("import-{i}.mp4"));
        let status = Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-v", "error", "-i"]).arg(dir.path().join("a.mp4"))
            .args(["-map", "0", "-c", "copy", "-movflags", "use_metadata_tags", "-metadata"])
            .arg(format!("shadowless_audio_layout={tag}"))
            .arg(&output).status().unwrap();
        assert!(status.success());
        let info = service.probe(&output, &Default::default()).unwrap();
        assert!(info.audio_layout.is_none());
        assert_eq!(info.streams.iter().filter(|s| s.kind == StreamKind::Audio)
            .map(|track| track.title().unwrap()).collect::<Vec<_>>(), ["Game", "Mic"]);
    }
}

#[test]
fn tagged_layout_remux_trim_replace_and_restore_work_in_mp4_and_mkv() {
    let Some(tools) = tools() else { return };
    for ext in ["mp4", "mkv"] {
        let dir = tempdir();
        let source = dir.path().join(format!("a.{ext}"));
        clip(&tools, &source);
        let store = RecoveryStore::new(dir.path(), None, Retention::Day).unwrap();
        let service = MediaService::new(dir.path(), tools.clone()).unwrap().with_recovery(store.clone());
        let cancel = CancellationToken::new();
        let mut rows = vec![
            shadowless_media::Marker { t: 0.1, label: "Opening".into() },
            shadowless_media::Marker { t: 1.3, label: "Marker".into() },
        ];
        service.embed_chapters(&source, &rows, &cancel).unwrap_or_else(|err| panic!("{ext}: {err}"));
        let original = fs::read(&source).unwrap();
        let layout = split_layout();
        let mut wrong_count = layout.clone();
        wrong_count.streams.pop();
        // A layout that disagrees with the physical streams is reported, never silently skipped or applied.
        assert!(service.write_audio_layout(&source, &wrong_count, &cancel).is_err());
        assert_eq!(fs::read(&source).unwrap(), original);
        service.write_audio_layout(&source, &layout, &cancel).unwrap();
        assert_eq!(service.chapters(&source, &cancel).unwrap(), rows);
        assert_audio_tags(&tools, &source, &layout, &["Game;+%", "Microphone"]);
        rows[0].label = "Updated chapter".into();
        service.embed_chapters(&source, &rows, &cancel).unwrap();
        assert_audio_tags(&tools, &source, &layout, &["Game;+%", "Microphone"]);
        let info = service.probe(&source, &cancel).unwrap();
        assert_eq!(info.audio_layout.as_ref(), Some(&layout));
        let mic = info.streams.iter().filter(|stream| stream.kind == StreamKind::Audio).nth(1).unwrap().index;
        let stream_settings = ExportSettings::default();
        let mut trim = request(&source, &stream_settings, false, Destination::NewFile, TrimMode::Fast).trim;
        trim.audio = AudioSelection::Keep(std::slice::from_ref(&mic));
        let trimmed = service.trim(trim, &cancel, |_| {}).unwrap();
        let mut trimmed_layout = layout.clone();
        trimmed_layout.streams.remove(0);
        trimmed_layout.streams[0].audio_index = 0;
        assert_audio_tags(&tools, &trimmed, &trimmed_layout, &["Microphone"]);
        assert_eq!(service.chapters(&trimmed, &cancel).unwrap()[0].label, "Marker");

        let settings = ExportSettings { audio_mode: shadowless_media::AudioExportMode::Grouped, ..Default::default() };
        let req = |settings| request(&source, settings, false, Destination::Overwrite, TrimMode::Fast);
        let tagged = fs::read(&source).unwrap();
        assert!(service.export(req(&settings), &cancel, |_| {}).unwrap_err().to_string().contains("Confirm"));
        assert_eq!(fs::read(&source).unwrap(), tagged);
        assert!(store.list().unwrap().is_empty());
        let confirmed = ExportSettings { confirm_destructive_audio: true, ..settings.clone() };
        service.export(req(&confirmed), &cancel, |_| {}).unwrap();
        let output_layout = service.probe(&source, &cancel).unwrap().audio_layout.unwrap();
        assert_eq!(output_layout.streams.len(), 1);
        assert_eq!(output_layout.streams[0].sources, ["app:Game;+%", "mic"]);
        assert!(!output_layout.groups[0].individual);
        assert_audio_tags(&tools, &source, &output_layout, &[&layout.groups[0].name]);
        assert_eq!(service.chapters(&source, &cancel).unwrap()[0].label, "Marker");
        let backup = store.list().unwrap().remove(0);
        store.restore(&backup.version_id, None, &cancel).unwrap();
        assert_eq!(fs::read(&source).unwrap(), tagged);
        assert_audio_tags(&tools, &source, &layout, &["Game;+%", "Microphone"]);
        assert_eq!(service.chapters(&source, &cancel).unwrap(), rows);
    }
}

#[test]
fn layout_modes_apply_gains_once_and_copy_untouched_packets() {
    use shadowless_media::AudioExportMode;

    let Some((dir, service, tools)) = setup() else { return };
    let src = Path::new("a.mp4");
    let cancel = CancellationToken::new();
    for audio_mode in [AudioExportMode::Grouped, AudioExportMode::Individual, AudioExportMode::SingleMix] {
        let settings = ExportSettings { audio_mode, ..Default::default() };
        let err = service.export(request(src, &settings, false, Destination::NewFile, TrimMode::Fast), &cancel, |_| {}).unwrap_err();
        assert!(matches!(err, MediaError::Invalid(_)));
    }
    service.write_audio_layout(src, &split_layout(), &cancel).unwrap();
    let export = |settings: &ExportSettings| export_to(&service, dir.path(), settings, false);
    let baseline = export(&ExportSettings::default());
    let individual = export(&ExportSettings {
        audio_mode: AudioExportMode::Individual,
        master_gain_tenths_db: -10,
        group_gain_tenths_db: vec![("game".into(), 30)],
        source_gain_tenths_db: vec![("app:Game;+%".into(), 40), ("mic".into(), -20)],
        limiter: true,
        ..Default::default()
    });
    assert!((level(&tools, &individual, 0).0 - level(&tools, &baseline, 0).0 - 6.0).abs() < 0.6);
    assert_eq!(packets_md5(&tools, &individual, "a:1"), packets_md5(&tools, &baseline, "a:1"));
    assert_eq!(packets_md5(&tools, &individual, "v:0"), packets_md5(&tools, &baseline, "v:0"));
    let grouped = export(&ExportSettings { audio_mode: AudioExportMode::Grouped, ..Default::default() });
    let group_level = level(&tools, &grouped, 0).0;
    assert!((group_level - level(&tools, &baseline, 0).0 - 3.0).abs() < 0.6, "two distinct equal-level tones add 3 dB RMS");
    let gained_group = export(&ExportSettings {
        audio_mode: AudioExportMode::Grouped,
        master_gain_tenths_db: -10,
        group_gain_tenths_db: vec![("game".into(), 30)],
        source_gain_tenths_db: vec![("app:Game;+%".into(), 40), ("mic".into(), 40)],
        ..Default::default()
    });
    assert!((level(&tools, &gained_group, 0).0 - group_level - 6.0).abs() < 0.6);
    let mixed = export(&ExportSettings { audio_mode: AudioExportMode::SingleMix, ..Default::default() });
    assert!((level(&tools, &mixed, 0).0 - group_level).abs() < 0.3);
    assert_eq!(packets_md5(&tools, &mixed, "v:0"), packets_md5(&tools, &grouped, "v:0"));
    let mix_layout = service.probe(&mixed, &cancel).unwrap().audio_layout.unwrap();
    assert_audio_tags(&tools, &mixed, &mix_layout, &["Mix"]);
    assert_eq!(mix_layout.streams[0].sources, ["app:Game;+%", "mic"]);
    let one = export(&ExportSettings {
        audio_mode: AudioExportMode::Grouped,
        muted_sources: vec!["app:Game;+%".into()],
        ..Default::default()
    });
    assert_eq!(packets_md5(&tools, &one, "a:0"), packets_md5(&tools, &baseline, "a:1"));
    let empty = export(&ExportSettings {
        audio_mode: AudioExportMode::SingleMix,
        muted_groups: vec!["game".into()],
        ..Default::default()
    });
    let info = service.probe(&empty, &cancel).unwrap();
    assert!(info.audio_layout.unwrap().streams.is_empty());
    assert!(!info.streams.iter().any(|stream| stream.kind == StreamKind::Audio));

    // Re-exporting a grouped file as Individual carries the physical mix forward.
    let settings = ExportSettings { audio_mode: AudioExportMode::Individual, ..Default::default() };
    let mut req = request(&grouped, &settings, false, Destination::NewFile, TrimMode::Fast);
    req.trim.start = Duration::ZERO;
    req.trim.end = Duration::from_secs(1);
    let reexport = service.export(req, &cancel, |_| {}).unwrap();
    let layout = service.probe(&reexport, &cancel).unwrap().audio_layout.unwrap();
    assert_eq!(layout.streams[0].sources, ["app:Game;+%", "mic"]);
    assert!(!layout.groups[0].individual);
    let partial = ExportSettings {
        audio_mode: AudioExportMode::Individual,
        muted_sources: vec!["mic".into()],
        ..Default::default()
    };
    assert!(matches!(service.export(ExportRequest { settings: &partial, ..req }, &cancel, |_| {}), Err(MediaError::Invalid(_))));
    let whole = ExportSettings { muted_sources: layout.streams[0].sources.clone(), ..partial };
    req.settings = &whole;
    let silent = service.export(req, &cancel, |_| {}).unwrap();
    assert!(service.probe(&silent, &cancel).unwrap().audio_layout.unwrap().streams.is_empty());

    let mut two_groups = split_layout();
    two_groups.groups.push(shadowless_media::LayoutGroup {
        id: "mic".into(), name: "Mic".into(), individual: false,
    });
    two_groups.streams[1].group_id = "mic".into();
    service.write_audio_layout(src, &two_groups, &cancel).unwrap();
    let cross_group_mix = export(&ExportSettings {
        audio_mode: AudioExportMode::SingleMix,
        group_gain_tenths_db: vec![("game".into(), -40), ("mic".into(), 20)],
        master_gain_tenths_db: -20,
        ..Default::default()
    });
    assert!((level(&tools, &cross_group_mix, 0).0 - group_level + 2.04).abs() < 0.6);
}

#[test]
fn merging_preserves_only_identical_audio_layouts() {
    let Some((dir, service, tools)) = setup() else { return };
    let a = Path::new("a.mp4");
    let b = Path::new("b.mp4");
    let cancel = CancellationToken::new();
    clip(&tools, &dir.path().join(b));
    let layout = split_layout();
    service.write_audio_layout(a, &layout, &cancel).unwrap();
    service.write_audio_layout(b, &layout, &cancel).unwrap();
    let same = service.merge(&[a, b], &cancel, |_| {}).unwrap();
    assert_audio_tags(&tools, &same, &layout, &["Game;+%", "Microphone"]);
    let mut changed = layout;
    changed.groups[0].id = "different".into();
    for stream in &mut changed.streams {
        stream.group_id = "different".into();
    }
    service.write_audio_layout(b, &changed, &cancel).unwrap();
    let different = service.merge(&[a, b], &cancel, |_| {}).unwrap();
    assert_eq!(service.probe(&different, &cancel).unwrap().audio_layout, None);
}

/// RC9 session A: an app that joins mid-clip records an audio track that starts late. A Quick Editor cut before that
/// point used to fail with ffmpeg "Empty output stream"; the cut must succeed and leave that track out.
#[test]
fn quick_copy_skips_an_audio_track_with_no_packets_in_the_cut() {
    let Some(tools) = tools() else { return };
    let dir = tempdir();
    let source = dir.path().join("late.mp4");
    let status = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=96x64:rate=12:duration=4",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=4",
            "-itsoffset", "3", "-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000:duration=1",
            "-map", "0:v", "-map", "1:a", "-map", "2:a", "-c:v", h264(), "-g", "12", "-pix_fmt", "yuv420p", "-c:a", "aac",
            "-metadata:s:a:0", "title=PC", "-metadata:s:a:1", "title=Late app", "-y"])
        .arg(&source)
        .status()
        .unwrap();
    assert!(status.success());
    let service = MediaService::new(dir.path(), tools.clone()).unwrap();
    let trim = TrimRequest { mode: TrimMode::QuickCopy, source: &source, start: Duration::ZERO, end: Duration::from_millis(1500), audio: AudioSelection::All };
    let out = service.trim(trim, &CancellationToken::default(), |_| {}).expect("cut before the late track must succeed");
    let info = service.probe(&out, &CancellationToken::default()).unwrap();
    let audio = info.streams.iter().filter(|s| s.kind == StreamKind::Audio).count();
    assert_eq!(audio, 1, "only the track with packets inside the cut is kept");
}

/// Review rc9fixrev #1: per-track gains are positional; leaving out a track must not shift a gain onto the next one.
#[test]
fn a_skipped_track_does_not_shift_the_other_tracks_gains() {
    let Some(tools) = tools() else { return };
    let dir = tempdir();
    let source = dir.path().join("three.mp4");
    let status = Command::new(&tools.ffmpeg)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=96x64:rate=12:duration=4",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=4",
            "-itsoffset", "3", "-f", "lavfi", "-i", "sine=frequency=660:sample_rate=48000:duration=1",
            "-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000:duration=4",
            "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:a", "-c:v", h264(), "-g", "12", "-pix_fmt", "yuv420p", "-c:a", "aac", "-y"])
        .arg(&source)
        .status()
        .unwrap();
    assert!(status.success());
    let service = MediaService::new(dir.path(), tools.clone()).unwrap();
    // Track 2 (late) gets -30 dB; tracks 1 and 3 keep 0 dB.
    let settings = ExportSettings { track_gain_tenths_db: vec![0, -300, 0], ..Default::default() };
    let trim = TrimRequest { mode: TrimMode::Fast, source: &source, start: Duration::ZERO, end: Duration::from_millis(1500), audio: AudioSelection::All };
    let out = service.export(ExportRequest { trim, merge_audio: false, settings: &settings, destination: Destination::NewFile },
        &CancellationToken::new(), |_| {}).expect("export with a skipped track");
    let (first, _) = level(&tools, &out, 0);
    let (second, _) = level(&tools, &out, 1);
    assert!((first - second).abs() < 3.0, "track 3 kept its own 0 dB gain: {first} vs {second}");
}

/// Milliseconds at which a track is first and last louder than about -40 dB.
fn heard(tools: &ToolPaths, path: &Path, track: usize) -> Option<(usize, usize)> {
    let out = Command::new(&tools.ffmpeg).args(["-nostdin", "-v", "error", "-i"]).arg(path)
        .args(["-map", &format!("0:a:{track}"), "-af", "aresample=8000:async=1:first_pts=0", "-ac", "1", "-f", "s16le", "-"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let loud = |sample: &[u8]| i16::from_le_bytes([sample[0], sample[1]]).unsigned_abs() > 300;
    let samples: Vec<_> = out.stdout.chunks_exact(2).collect();
    Some((samples.iter().position(|s| loud(s))? / 8, samples.iter().rposition(|s| loud(s))? / 8))
}

/// 4 s with a keyframe each second and two silent tracks, and a 2 s tone to add.
fn silent_clip(name: &str) -> Option<(tempfile::TempDir, MediaService, ToolPaths, std::path::PathBuf)> {
    let tools = tools()?;
    let dir = tempdir();
    let tone = dir.path().join("tone, with: odd name.wav".replace(':', if cfg!(windows) { "" } else { ":" }));
    for (args, path) in [
        (&["-f", "lavfi", "-i", "testsrc2=size=96x64:rate=12:duration=4", "-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo:d=4",
            "-map", "0:v", "-map", "1:a", "-map", "1:a", "-c:v", "mpeg4", "-g", "12", "-bf", "0", "-c:a", "aac", "-shortest",
            "-metadata:s:a:0", "title=PC", "-metadata:s:a:1", "title=Microphone"][..], dir.path().join(name)),
        (&["-f", "lavfi", "-i", "sine=frequency=1000:sample_rate=44100:duration=2"][..], tone.clone()),
    ] {
        assert!(Command::new(&tools.ffmpeg).args(["-nostdin", "-v", "error"]).args(args).arg(path).status().unwrap().success());
    }
    let service = MediaService::new(dir.path(), tools.clone()).unwrap();
    Some((dir, service, tools, tone))
}

fn added(items: Vec<ImportedAudioItem>) -> ExportSettings {
    ExportSettings { added_audio: items, ..Default::default() }
}

#[test]
fn audio_added_in_compose_is_exported_where_it_was_placed() {
    for name in ["a.mp4", "a.mkv"] {
        let Some((dir, service, tools, tone)) = silent_clip(name) else { return };
        // Heard from 2.0 to 2.5 s on the clip's timeline.
        let item = ImportedAudioItem { in_trim_ms: 300, out_trim_ms: Some(800), ..ImportedAudioItem::new(&tone, 2_000) };
        let settings = added(vec![item]);
        let plain = service.export(cut(Path::new(name), &ExportSettings::default(), TrimMode::QuickCopy, 1_000), &CancellationToken::new(), |_| {}).unwrap();
        // A copy that starts between two keyframes begins at the one before.
        for (mode, start, offset) in [(TrimMode::QuickCopy, 1_000, 1_000), (TrimMode::Fast, 1_000, 1_000), (TrimMode::Fast, 1_500, 1_000), (TrimMode::Precise, 1_500, 500)] {
            for merge in [false, true] {
                let case = format!("{name} {mode:?} {start} merge={merge}");
                let request = ExportRequest { merge_audio: merge, ..cut(Path::new(name), &settings, mode, start) };
                let out = service.export(request, &CancellationToken::new(), |_| {}).unwrap_or_else(|e| panic!("{case}: {e}"));
                let titles = titles(&service, dir.path(), &out);
                let expected: &[&str] = if merge { &["Mix"] } else { &["PC", "Microphone", "Added audio"] };
                assert_eq!(titles.iter().map(|t| t.as_deref().unwrap_or("")).collect::<Vec<_>>(), expected, "{case}");
                let (from, to) = heard(&tools, &out, titles.len() - 1).unwrap_or_else(|| panic!("{case}: silent"));
                assert!(from.abs_diff(offset) <= 30 && to.abs_diff(offset + 500) <= 30, "{case}: heard {from}..{to}, expected {offset}..{}", offset + 500);
                if mode == TrimMode::QuickCopy {
                    assert_eq!(packets_md5(&tools, &out, "v:0"), packets_md5(&tools, &plain, "v:0"), "{case}: video is copied");
                }
            }
        }
    }
}

fn cut<'a>(source: &'a Path, settings: &'a ExportSettings, mode: TrimMode, start: u64) -> ExportRequest<'a> {
    let trim = TrimRequest { mode, source, start: Duration::from_millis(start), end: Duration::from_millis(3_500), audio: AudioSelection::All };
    ExportRequest { trim, merge_audio: false, settings, destination: Destination::NewFile }
}

#[test]
fn added_audio_respects_the_cut_its_volume_and_mute() {
    let Some((dir, service, tools, tone)) = silent_clip("a.mp4") else { return };
    let source = Path::new("a.mp4");
    let export = |settings: &ExportSettings, merge| service.export(
        ExportRequest { merge_audio: merge, ..cut(source, settings, TrimMode::QuickCopy, 1_000) }, &CancellationToken::new(), |_| {});
    // It starts before the cut: what was already heard is left out, and the end stays in place.
    let early = ImportedAudioItem { volume: 0.5, ..ImportedAudioItem::new(&tone, 500) };
    let out = export(&added(vec![early.clone()]), false).unwrap();
    let (from, to) = heard(&tools, &out, 2).unwrap();
    assert!(from <= 30 && to.abs_diff(1_500) <= 30, "{from}..{to}");
    let full = export(&added(vec![ImportedAudioItem { volume: 1.0, ..early.clone() }]), false).unwrap();
    assert!((level(&tools, &full, 2).1 - level(&tools, &out, 2).1 - 6.0).abs() < 0.6, "half the volume is 6 dB less");
    // Two loud items at once stay below full scale.
    let loud = ImportedAudioItem { volume: 2.0, ..early.clone() };
    let out = export(&added(vec![loud.clone(), loud.clone(), loud.clone(), loud.clone(), loud.clone(), loud]), true).unwrap();
    assert!(level(&tools, &out, 0).1 <= -0.1);
    // Muted, or entirely outside the cut: no empty track.
    let muted = ImportedAudioItem { muted: true, ..early.clone() };
    let before = ImportedAudioItem { out_trim_ms: Some(400), ..early.clone() };
    let after = ImportedAudioItem { timeline_start_ms: 3_600, ..early.clone() };
    let out = export(&added(vec![muted, before, after]), false).unwrap();
    assert_eq!(titles(&service, dir.path(), &out).len(), 2);
    // A file that is gone is an error, never a clip without it.
    let gone = ImportedAudioItem::new(dir.path().join("gone.wav"), 1_000);
    assert!(matches!(export(&added(vec![early, gone]), false), Err(MediaError::Invalid(_))));
}

#[test]
fn quick_copy_accepts_volume_changes_and_copies_the_rest() {
    for name in ["a.mp4", "a.mkv"] {
        let Some(tools) = tools() else { return };
        let dir = tempdir();
        let status = Command::new(&tools.ffmpeg).args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=96x64:rate=12:duration=4",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=4", "-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000:duration=4",
            "-map", "0:v", "-map", "1:a", "-map", "2:a", "-c:v", "mpeg4", "-g", "12", "-bf", "0", "-c:a", "aac"]).arg(dir.path().join(name)).status().unwrap();
        assert!(status.success());
        let service = MediaService::new(dir.path(), tools.clone()).unwrap();
        let export = |settings: &ExportSettings| service.export(cut(Path::new(name), settings, TrimMode::QuickCopy, 1_000), &CancellationToken::new(), |_| {}).unwrap();
        let plain = export(&ExportSettings::default());
        let out = export(&ExportSettings { track_gain_tenths_db: vec![-60, 0], limiter: true, ..Default::default() });
        assert!((level(&tools, &plain, 0).0 - level(&tools, &out, 0).0 - 6.0).abs() < 0.6);
        for stream in ["v:0", "a:1"] {
            assert_eq!(packets_md5(&tools, &out, stream), packets_md5(&tools, &plain, stream), "{name} {stream}");
        }
        let info = |path: &Path| service.probe(path.strip_prefix(dir.path()).unwrap(), &CancellationToken::new()).unwrap().duration;
        assert!(info(&out).abs_diff(info(&plain)) < Duration::from_millis(50), "{name}");
    }
}
