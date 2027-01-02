mod h264;
use h264::h264;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use shadowless_media::{
    append_marker, AudioExportMode, AudioLayout, AudioSelection, Destination, ExportRequest,
    ExportSettings, LayoutGroup, LayoutStream, Marker, MediaService, ToolPaths, TrimMode,
    TrimRequest,
};

fn ffmpeg(args: &[&str]) {
    let output = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn event_times(
    path: &Path,
    selector: &str,
    filter: &str,
    detect: impl Fn(&str) -> bool,
) -> Vec<f64> {
    let output = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-copyts", "-i"])
        .arg(path)
        .args(["-map", selector, "-filter", filter, "-f", "null", "-"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut pts = None;
    let mut events = Vec::new();
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        if let Some((_, value)) = line.split_once("pts_time:") {
            pts = value
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok());
        }
        if detect(line) {
            let time = line
                .split_once("silence_end: ")
                .map(|(_, value)| {
                    value
                        .split_whitespace()
                        .next()
                        .unwrap()
                        .parse::<f64>()
                        .unwrap()
                })
                .or(pts)
                .unwrap();
            if events.last().is_none_or(|previous| time - previous > 0.2) {
                events.push(time);
            }
        }
    }
    events
}

#[test]
fn fast_processed_audio_retains_the_same_preroll_and_cutoff_as_video() {
    let tools = ToolPaths::default();
    if [&tools.ffmpeg, &tools.ffprobe].iter().any(|tool| {
        !Command::new(tool)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    }) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let service = MediaService::new(root.path(), tools).unwrap();
    let cancel = Default::default();
    let modes = [
        ("gain", AudioExportMode::Streams, false),
        ("legacy mix", AudioExportMode::Streams, true),
        ("grouped", AudioExportMode::Grouped, false),
        ("single mix", AudioExportMode::SingleMix, false),
    ];
    let mut failures = Vec::new();
    for (ext, offset, gop_start) in [
        ("mp4", 0, 0),
        ("mkv", 0, 0),
        ("mp4", 7, 0),
        ("mkv", 7, 0),
        ("mp4", 0, 10),
    ] {
        let source = root
            .path()
            .join(format!("source-{offset}-{gop_start}.{ext}"));
        let t = f64::from(gop_start);
        let (a, b, c, d) = (t + 1.2, t + 1.36, t + 4.8, t + 4.96);
        let duration = gop_start + 10;
        let tone = |hz| {
            format!(
            "aevalsrc=sin(2*PI*{hz}*t)*(0.004+0.18*(between(t\\,{a}\\,{b})+between(t\\,{c}\\,{d}))):s=48000:d={duration}"
        )
        };
        // The flash is small because OpenH264 starts a new keyframe when the whole picture changes.
        ffmpeg(&[
            "-f", "lavfi", "-i", &format!("color=black:s=96x64:r=25:d={duration},drawbox=w=32:h=32:color=white:t=fill:enable='between(t,{a},{b})+between(t,{c},{d})'"),
            "-f", "lavfi", "-i", &tone(440), "-f", "lavfi", "-i", &tone(880),
            "-map", "0:v", "-map", "1:a", "-map", "2:a", "-c:v", h264(),
            "-g", "250", "-sc_threshold", "0", "-c:a", "aac", "-output_ts_offset",
            &offset.to_string(), source.to_str().unwrap(),
        ]);
        let layout = AudioLayout {
            version: 1,
            groups: vec![LayoutGroup {
                id: "game".into(),
                name: "Game".into(),
                individual: true,
            }],
            streams: ["app:Game", "mic"]
                .into_iter()
                .enumerate()
                .map(|(ordinal, key)| LayoutStream {
                    audio_index: ordinal as u32,
                    group_id: "game".into(),
                    sources: vec![key.into()],
                })
                .collect(),
        };
        service
            .write_audio_layout(&source, &layout, &cancel)
            .unwrap();
        let marker = Marker {
            t: t + 5.4,
            label: "Inside cut".into(),
        };
        if offset == 0 {
            service.embed_chapters(&source, &[marker], &cancel).unwrap();
        } else {
            append_marker(&source, &marker).unwrap();
        }
        for (name, audio_mode, merge_audio) in modes {
            let settings = ExportSettings {
                audio_mode,
                master_gain_tenths_db: 60,
                limiter: true,
                ..Default::default()
            };
            let out = service
                .export(
                    ExportRequest {
                        trim: TrimRequest {
                            mode: TrimMode::Fast,
                            source: &source,
                            start: Duration::from_secs(gop_start as u64 + 4),
                            end: Duration::from_secs(gop_start as u64 + 6),
                            audio: AudioSelection::All,
                        },
                        merge_audio,
                        settings: &settings,
                        destination: Destination::NewFile,
                    },
                    &cancel,
                    |_| {},
                )
                .unwrap();
            let flashes = event_times(
                &out,
                "0:v:0",
                "crop=16:16:0:0,signalstats,metadata=print:key=lavfi.signalstats.YAVG",
                |line| line.contains("lavfi.signalstats.YAVG=235"),
            );
            let markers = service.chapters(&out, &cancel).unwrap();
            println!("{ext} offset={offset} keyframe={gop_start} {name}: flash {flashes:?}, chapters {markers:?}");
            if !markers.iter().any(|m| {
                m.label == "Inside cut"
                    && flashes
                        .get(1)
                        .is_some_and(|t| (m.t - t - 0.6).abs() <= 0.04)
            }) {
                failures.push(format!(
                    "{ext} offset={offset} keyframe={gop_start} {name}: chapter missing or shifted"
                ));
            }
            for track in 0..if name == "gain" { 2 } else { 1 } {
                let beeps = event_times(
                    &out,
                    &format!("0:a:{track}"),
                    "silencedetect=n=-30dB:d=0.1",
                    |line| line.contains("silence_end:"),
                );
                // The detector also reports a final silence ending at EOF.
                let errors: Vec<_> = flashes
                    .iter()
                    .zip(&beeps)
                    .map(|(flash, beep)| (beep - flash).abs())
                    .collect();
                println!("  audio {track}: beep {beeps:?}, paired errors {errors:?}");
                if flashes.len() != 2
                    || errors.len() != 2
                    || errors.into_iter().any(|error| error > 0.04)
                {
                    failures.push(format!("{ext} offset={offset} keyframe={gop_start} {name}: stream {track} lost a beacon or drifted"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn mixes_keep_the_highest_rate_and_both_stereo_channels_in_mp4_and_mkv() {
    let tools = ToolPaths::default();
    if [&tools.ffmpeg, &tools.ffprobe].iter().any(|tool| {
        !Command::new(tool)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    }) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let service = MediaService::new(root.path(), tools).unwrap();
    let cancel = Default::default();
    for ext in ["mp4", "mkv"] {
        let source = root.path().join(format!("mixed.{ext}"));
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "color=black:s=96x64:r=25:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=440:r=44100:d=2",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.1*sin(2*PI*880*t)|0.1*sin(2*PI*1320*t):s=48000:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=330:r=44100:d=2",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-map",
            "3:a",
            "-c:v",
            h264(),
            "-c:a",
            "aac",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=eng",
            "-metadata:s:a:2",
            "language=spa",
            "-disposition:a:0",
            "0",
            "-disposition:a:2",
            "default",
            source.to_str().unwrap(),
        ]);
        let layout = AudioLayout {
            version: 1,
            groups: vec![
                LayoutGroup {
                    id: "game".into(),
                    name: "Game".into(),
                    individual: true,
                },
                LayoutGroup {
                    id: "pc".into(),
                    name: "PC".into(),
                    individual: false,
                },
            ],
            streams: ["app:Mono", "app:Stereo", "system"]
                .into_iter()
                .enumerate()
                .map(|(ordinal, key)| LayoutStream {
                    audio_index: ordinal as u32,
                    group_id: if ordinal < 2 { "game" } else { "pc" }.into(),
                    sources: vec![key.into()],
                })
                .collect(),
        };
        service
            .write_audio_layout(&source, &layout, &cancel)
            .unwrap();
        let info = service.probe(&source, &cancel).unwrap();
        let audio: Vec<_> = info
            .streams
            .iter()
            .filter(|s| s.kind == shadowless_media::StreamKind::Audio)
            .map(|s| s.index)
            .collect();
        let pair = &audio[..2];
        for (mode, legacy, selection, title, language) in [
            (
                AudioExportMode::Grouped,
                false,
                AudioSelection::All,
                "Game",
                "eng",
            ),
            (
                AudioExportMode::SingleMix,
                false,
                AudioSelection::All,
                "Mix",
                "und",
            ),
            (
                AudioExportMode::Streams,
                true,
                AudioSelection::Keep(pair),
                "Mix",
                "eng",
            ),
        ] {
            let settings = ExportSettings {
                audio_mode: mode,
                ..Default::default()
            };
            let output = service
                .export(
                    ExportRequest {
                        trim: TrimRequest {
                            mode: TrimMode::Fast,
                            source: &source,
                            start: Duration::ZERO,
                            end: Duration::from_millis(1500),
                            audio: selection,
                        },
                        merge_audio: legacy,
                        settings: &settings,
                        destination: Destination::NewFile,
                    },
                    &cancel,
                    |_| {},
                )
                .unwrap();
            let metadata = Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "a",
                    "-show_streams",
                    "-of",
                    "json",
                ])
                .arg(&output)
                .output()
                .unwrap();
            assert!(
                metadata.status.success(),
                "{}",
                String::from_utf8_lossy(&metadata.stderr)
            );
            let metadata: serde_json::Value = serde_json::from_slice(&metadata.stdout).unwrap();
            let tracks = metadata["streams"].as_array().unwrap();
            let first = &tracks[0];
            let tag = |track: &serde_json::Value, name: &str| {
                track["tags"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value.as_str().unwrap().to_owned())
            };
            assert_eq!(first["sample_rate"], "48000");
            assert_eq!(first["channel_layout"], "stereo");
            assert_eq!(first["disposition"]["default"], 1);
            assert_eq!(tag(first, "handler_name").as_deref(), Some(title));
            assert_eq!(tag(first, "language").as_deref().unwrap_or("und"), language);
            if ext == "mkv" {
                assert_eq!(tag(first, "title").as_deref(), Some(title));
            }
            if mode == AudioExportMode::Grouped {
                assert_eq!(tracks.len(), 2);
                assert_eq!(tracks[1]["disposition"]["default"], 0);
                assert_eq!(tag(&tracks[1], "handler_name").as_deref(), Some("PC"));
                assert_eq!(tag(&tracks[1], "language").as_deref(), Some("spa"));
            } else {
                assert_eq!(tracks.len(), 1);
            }

            let samples = Command::new("ffmpeg")
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(&output)
                .args([
                    "-ss", "0.25", "-t", "0.5", "-map", "0:a:0", "-f", "f32le", "-",
                ])
                .output()
                .unwrap();
            assert!(samples.status.success());
            assert_eq!(samples.stdout.len(), 24_000 * 2 * 4);
            let power = |channel: usize, hz: f64| {
                let (re, im) = samples.stdout.chunks_exact(8).enumerate().fold(
                    (0.0, 0.0),
                    |(re, im), (i, frame)| {
                        let sample = f32::from_le_bytes(
                            frame[channel * 4..channel * 4 + 4].try_into().unwrap(),
                        ) as f64;
                        let angle = std::f64::consts::TAU * hz * i as f64 / 48_000.0;
                        (re + sample * angle.cos(), im + sample * angle.sin())
                    },
                );
                re.hypot(im) / 12_000.0
            };
            assert!(
                power(0, 440.0) > 0.08 && power(1, 440.0) > 0.08,
                "{ext} {mode:?}: mono in both channels"
            );
            assert!(
                power(0, 880.0) > 0.08 && power(1, 880.0) < 0.01,
                "{ext} {mode:?}: left stays left"
            );
            assert!(
                power(1, 1320.0) > 0.08 && power(0, 1320.0) < 0.01,
                "{ext} {mode:?}: right stays right"
            );
        }
    }
}
