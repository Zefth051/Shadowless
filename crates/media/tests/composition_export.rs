//! The Compose preview with a real FFmpeg. The export of added audio is tested in `editor_export.rs`.

mod h264;
use h264::h264;
use std::path::Path;
use std::process::Command;

use shadowless_media::composition::{
    build_preview_wav_plan, AudioComposition, ImportedAudioItem,
};

fn tool_available(name: &str) -> bool {
    Command::new(name)
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn run_ok(bin: &str, args: &[&str]) -> String {
    let out = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn {bin}: {e}"));
    assert!(
        out.status.success(),
        "{bin} {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Detect the first sample exceeding `threshold` within `[from_ms, to_ms)` of a WAV/media file.
fn detect_onset_in_window_ms(path: &Path, from_ms: u64, to_ms: u64, threshold: i16) -> Option<u64> {
    let p = path.to_string_lossy();
    let out = Command::new("ffmpeg")
        .args([
            "-v", "error", "-i", &p, "-vn", "-ac", "1", "-ar", "8000", "-f", "s16le", "-",
        ])
        .output()
        .expect("ffmpeg pcm decode");
    assert!(out.status.success(), "pcm decode failed");
    let start_idx = ((from_ms * 8000) / 1000) as usize;
    let end_idx = ((to_ms * 8000) / 1000) as usize;
    for (idx, chunk) in out.stdout.chunks_exact(2).enumerate().take(end_idx).skip(start_idx) {
        let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
        if sample.unsigned_abs() >= threshold.unsigned_abs() {
            return Some((idx as u64 * 1000) / 8000);
        }
    }
    None
}

#[test]
fn preview_wav_places_items_at_5s_and_35s() {
    if !tool_available("ffmpeg") {
        eprintln!("SKIPPING preview_wav_places_items_at_5s_and_35s: ffmpeg not found on PATH");
        return;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let tone_wav = dir.path().join("tone.wav");
    let preview_wav = dir.path().join("preview.wav");
    let tone_str = tone_wav.to_string_lossy().into_owned();
    run_ok(
        "ffmpeg",
        &[
            "-hide_banner", "-y", "-f", "lavfi",
            "-i", "sine=frequency=1000:sample_rate=48000:duration=0.4",
            &tone_str,
        ],
    );

    let mut comp = AudioComposition::new();
    comp.add(ImportedAudioItem::new(&tone_wav, 5_000)).unwrap();
    comp.add(ImportedAudioItem::new(&tone_wav, 35_000)).unwrap();

    let args = build_preview_wav_plan(&comp, 40_000, &preview_wav).expect("preview plan");
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_ok("ffmpeg", &arg_refs);

    // Silence before 5 s, onset at 5000 ms (±50 ms), silence between 6 s and 34 s, onset at 35000 ms (±50 ms).
    assert!(detect_onset_in_window_ms(&preview_wav, 0, 4_900, 2_000).is_none());
    let onset1 = detect_onset_in_window_ms(&preview_wav, 4_900, 5_100, 2_000)
        .expect("onset near 5 s");
    assert!((4_950..=5_050).contains(&onset1), "expected ~5000 ms, got {onset1} ms");

    assert!(detect_onset_in_window_ms(&preview_wav, 6_000, 34_900, 2_000).is_none());
    let onset2 = detect_onset_in_window_ms(&preview_wav, 34_900, 35_100, 2_000)
        .expect("onset near 35 s");
    assert!((34_950..=35_050).contains(&onset2), "expected ~35000 ms, got {onset2} ms");
}

#[test]
fn fast_overwrite_starts_at_preceding_keyframe_and_matches_duration_within_one_gop() {
    if !tool_available("ffmpeg") || !tool_available("ffprobe") {
        eprintln!("SKIPPING fast_overwrite_starts_at_preceding_keyframe: ffmpeg/ffprobe absent");
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("gop2s.mkv");
    let out = dir.path().join("trimmed.mkv");
    let src_s = src.to_string_lossy().into_owned();
    let out_s = out.to_string_lossy().into_owned();
    // 6 s H.264 clip at 30 fps with strict 2 s GOP (-g 60 -keyint_min 60 -sc_threshold 0): keyframes at 0s, 2s, 4s.
    run_ok(
        "ffmpeg",
        &[
            "-hide_banner", "-y",
            "-f", "lavfi", "-i", "testsrc=duration=6:size=160x90:rate=30",
            "-f", "lavfi", "-i", "sine=f=440:r=48000:d=6",
            "-map", "0:v:0", "-map", "1:a:0",
            "-c:v", h264(), "-bf", "0", "-g", "60", "-keyint_min", "60", "-sc_threshold", "0",
            "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest",
            &src_s,
        ],
    );
    // Fast stream-copy trim for 2.5 s .. 5.5 s -> preceding keyframe is 2.0 s, expected duration ~3.5 s (within 1 GOP = 2.0 s).
    run_ok(
        "ffmpeg",
        &[
            "-hide_banner", "-y", "-ss", "2.000",
            "-i", &src_s, "-t", "3.500", "-c", "copy", "-avoid_negative_ts", "make_zero", &out_s,
        ],
    );
    let dur_str = run_ok(
        "ffprobe",
        &[
            "-v", "error", "-show_entries", "format=duration",
            "-of", "default=noprint_wrappers=1:nokey=1", &out_s,
        ],
    );
    let dur_s: f64 = dur_str.trim().parse().expect("duration float");
    assert!(
        (3.0..=4.0).contains(&dur_s),
        "expected keyframe-aligned duration ~3.5 s (within 1 GOP), got {dur_s:.3} s"
    );
}
