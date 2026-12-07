#![cfg(target_os = "linux")]

use contracts::{AudioPlan, Capabilities, CaptureBackend, CaptureMode, Event, State};
use gsr_adapter::GsrBackend;
use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

#[test]
#[ignore = "captures the live desktop; use run_real_gsr.sh with owner authorisation"]
fn owner_authorised_portal_replay() {
    assert_eq!(
        env::var("SHADOWLESS_GSR_OWNER_AUTHORISED").as_deref(),
        Ok("1"),
        "use run_real_gsr.sh after obtaining the desktop owner's authorisation"
    );
    let recorder = PathBuf::from(env::var_os("SHADOWLESS_GSR_FIXTURE_BIN").unwrap());
    let run_dir = PathBuf::from(env::var_os("SHADOWLESS_GSR_FIXTURE_DIR").unwrap());
    let clips = run_dir.join("clips");
    let token = run_dir.join("portal-token");
    assert_eq!(
        fs::metadata(&run_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let token_entry = fs::symlink_metadata(&token).unwrap();
    assert!(token_entry.is_file());
    assert_eq!(token_entry.permissions().mode() & 0o777, 0o600);
    assert_eq!(token_entry.len(), 0, "start with a fresh portal token file");

    let output = clips.clone();
    let mut backend = GsrBackend::new(
        move |_, _| {
            let mut command = Command::new(&recorder);
            command
                .args([
                    "-f",
                    "30",
                    "-k",
                    "h264",
                    "-c",
                    "mp4",
                    "-r",
                    "10",
                    "-restart-replay-on-save",
                    "no",
                    "-fallback-cpu-encoding",
                    "no",
                    "-o",
                ])
                .arg(&output);
            Ok(command)
        },
        Capabilities {
            replay_in_ram: true,
            ..Capabilities::default()
        },
        clips,
        Duration::from_secs(60),
        Duration::from_secs(15),
    );
    let (send, events) = mpsc::channel();
    backend.events(Arc::new(move |event| {
        let _ = send.send(event);
    }));

    eprintln!("Starting the portal replay. Select the prepared test source.");
    backend
        .start_with_portal_token(CaptureMode::Replay, &AudioPlan::Mixed, &token)
        .expect("portal replay failed to start");
    eprintln!("GSR answered its readiness probe. Warming the 10-second buffer for 13 seconds.");
    thread::sleep(Duration::from_secs(13));
    let saved = backend.save_clip();
    eprintln!("Stopping the fixture recorder.");
    backend.stop();

    let mut stopped = false;
    let mut saved_clips = Vec::new();
    for event in events.try_iter() {
        match event {
            Event::ClipSaved { path, .. } => saved_clips.push(path),
            Event::StateChanged(State::Stopped) => stopped = true,
            Event::Diagnostic(message) => eprintln!("GSR adapter: {message}"),
            Event::Failed(error) => panic!("GSR backend failed: {error}"),
            _ => {}
        }
    }
    saved.expect("single replay save failed");
    assert!(stopped, "expected confirmation of a clean GSR exit");
    assert_eq!(saved_clips.len(), 1, "expected exactly one ClipSaved event");
    let token_entry = fs::symlink_metadata(&token).unwrap();
    assert!(
        token_entry.is_file() && token_entry.len() > 0,
        "portal wrote no restore token"
    );
    assert_eq!(token_entry.permissions().mode() & 0o777, 0o600);
    check_clip(&saved_clips[0]);
}

fn check_clip(path: &Path) {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-count_frames",
            "-show_entries",
            "stream=nb_read_frames:format=duration",
            "-of",
            "default=nw=1",
        ])
        .arg(path)
        .output()
        .expect("could not run ffprobe");
    assert!(
        probe.status.success() && probe.stderr.is_empty(),
        "ffprobe reported a clip error: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let report = String::from_utf8(probe.stdout).unwrap();
    let frames = report
        .lines()
        .find_map(|line| line.strip_prefix("nb_read_frames="))
        .and_then(|value| value.parse::<u64>().ok());
    let duration = report
        .lines()
        .find_map(|line| line.strip_prefix("duration="))
        .and_then(|value| value.parse::<f64>().ok());
    assert!(
        frames.is_some_and(|frames| frames > 0),
        "no decoded video frames"
    );
    assert!(
        duration.is_some_and(|seconds| (8.0..=13.0).contains(&seconds)),
        "unexpected duration for a 10-second replay: {duration:?}"
    );
    eprintln!("Clip: {}\n{report}", path.display());
}
