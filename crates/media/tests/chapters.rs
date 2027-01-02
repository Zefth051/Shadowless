mod h264;
use h264::h264;
use shadowless_media::{
    embed_chapters, AudioSelection, CancellationToken, Marker, MediaService, ToolPaths, TrimMode,
    TrimRequest,
};
use std::{path::Path, process::Command, time::Duration};

fn fixture(path: &Path) {
    assert!(Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=96x64:r=30000/1001",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "4",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "1:a",
            "-map",
            "1:a",
            "-c:v",
            h264(),
            "-threads",
            "1",
            "-g",
            "30",
            "-c:a",
            "aac",
            "-metadata",
            "title=Recording",
            "-metadata:s:a:1",
            "language=spa",
        ])
        .arg(path)
        .status()
        .unwrap()
        .success());
}

fn probe(path: &Path) -> serde_json::Value {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_chapters",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success());
    serde_json::from_slice(&output.stdout).unwrap()
}

fn marker(t: f64, label: &str) -> Marker {
    Marker {
        t,
        label: label.into(),
    }
}

#[test]
fn embedding_preserves_media_and_recovers_idempotently() {
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let service = MediaService::new(dir.path(), ToolPaths::default()).unwrap();
    let cancel = CancellationToken::new();
    for extension in ["mkv", "mp4", "mov"] {
        let file = dir.path().join(format!("recording.{extension}"));
        fixture(&file);
        let old = probe(&file);
        let rows = [
            marker(0.417, "Intro #;="),
            marker(1.337, "Hit \\ β"),
            marker(2.601, "Shadowless chapter padding"),
        ];
        embed_chapters(&file, &rows).unwrap();
        let new = probe(&file);
        assert_eq!(
            new["format"]["tags"]["title"],
            old["format"]["tags"]["title"]
        );
        for i in 0..4 {
            assert_eq!(
                new["streams"][i]["codec_name"],
                old["streams"][i]["codec_name"]
            );
            assert_eq!(
                new["streams"][i]["tags"]["language"],
                old["streams"][i]["tags"]["language"]
            );
        }
        assert_eq!(
            new["streams"].as_array().unwrap().len(),
            if extension == "mkv" { 4 } else { 5 }
        );
        assert_eq!(service.chapters(&file, &cancel).unwrap(), rows);
        assert_eq!(
            new["chapters"].as_array().unwrap().len(),
            if extension == "mkv" { 3 } else { 4 }
        );
        let duration = |probe: &serde_json::Value| {
            probe["format"]["duration"]
                .as_str()
                .unwrap()
                .parse::<f64>()
                .unwrap()
        };
        assert!((duration(&new) - duration(&old)).abs() <= 0.0011);
        assert!(new["chapters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| { c["tags"]["title"] == "Intro #;=" && c["start_time"] == "0.417000" }));
        let before = std::fs::read(&file).unwrap();
        service.recover_chapters(&file, &rows, &cancel).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), before);
        assert!(service
            .recover_chapters(&file, &[marker(1.2, "Different")], &cancel)
            .is_err());
        assert_eq!(std::fs::read(&file).unwrap(), before);
        assert!(embed_chapters(&file, &[marker(f64::NAN, "bad")]).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }
}

#[test]
fn chaptered_inputs_are_rebased_in_edits() {
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.mp4");
    let b = dir.path().join("b.mp4");
    fixture(&a);
    fixture(&b);
    embed_chapters(
        &a,
        &[
            marker(0.3, "Before"),
            marker(1.337, "Keep"),
            marker(3.1, "After"),
        ],
    )
    .unwrap();
    // Subsequent inputs may still have a journal while the background remux runs.
    shadowless_media::append_marker(&b, &marker(0.222, "Second")).unwrap();
    let service = MediaService::new(dir.path(), ToolPaths::default()).unwrap();
    let cancel = CancellationToken::new();
    let trimmed = service
        .trim(
            TrimRequest {
                source: &a,
                start: Duration::from_secs(1),
                end: Duration::from_secs(2),
                audio: AudioSelection::All,
                mode: TrimMode::Precise,
            },
            &cancel,
            |_| {},
        )
        .unwrap();
    assert_eq!(
        service.chapters(&trimmed, &cancel).unwrap(),
        [marker(0.337, "Keep")]
    );
    let merged = service.merge(&[&a, &b], &cancel, |_| {}).unwrap();
    let rows = service.chapters(&merged, &cancel).unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[3].label, "Second");
    let expected = service.probe(&a, &cancel).unwrap().duration.as_secs_f64() + 0.222;
    assert!((rows[3].t - expected).abs() < 0.002);
}

#[cfg(unix)]
#[test]
fn a_remux_tool_failure_keeps_the_original_bytes() {
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("original.mp4");
    fixture(&file);
    let bytes = std::fs::read(&file).unwrap();
    let tools = ToolPaths {
        ffmpeg: "false".into(),
        ..ToolPaths::default()
    };
    let service = MediaService::new(dir.path(), tools).unwrap();
    let error = service
        .embed_chapters(&file, &[marker(0.217, "Keep")], &Default::default())
        .unwrap_err();
    assert!(matches!(
        error,
        shadowless_media::MediaError::ToolFailed { .. }
    ));
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
