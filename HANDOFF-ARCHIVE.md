# Handoff archive

Finished sprints, newest first.

## v0.1.1, block 2 (audio, border, safe replay)

- **Goal:** fix what two users reported (call audio missing, microphone, yellow border) and make the next support report enough to find the rest.
- **Done when:** the checks under Open pass on a real PC.
- **Files:** branch `release/v0.1.1`, `git log 80673c1..`. Not pushed.
  - Support report: `crates/core/src/engine_log.rs`
  - Audio: `crates/engine-win/src/{audio,mix}.rs`; settings in `crates/core/src/settings/audio.rs`
  - Border: `border_reason` in `crates/engine-win/src/capture.rs`, `apps/shadowless-app/src/win_capture.rs`
  - Replay file: `write_then_rename` in `crates/engine-win/src/mux.rs`, startup sweep in `crates/core/src/ipc/recovery.rs`
- **Constraints:** tests must not take focus, touch the installed copy or use the main audio device. `guard` before real tests.
- **Decisions:**
  - The output for calls joins the PC track, on by default. It opens only while another program plays on it, never when it is the same endpoint, and a failure is only logged.
  - A PC without any microphone gets a log line, not a warning.
  - The WASAPI format stays as it is until the reports of real users show a problem.
  - Out of this block: MKV, GPU use, replay during a recording.
- **Verified (2027-01-02, GTX 1650, Windows 26300):**
  - Real capture of the virtual monitor with VB-Cable (`real_clip_has_both_devices_in_one_or_two_tracks`): expected levels in one and two tracks, `ffprobe` 60 fps, no gap over 16.7 ms, 0 errors.
  - `tests`: workspace 437, app 139 and overlay 7 passed, 0 failed. Code review done and its confirmed findings fixed.
  - `build release` at `6860f8a`: Setup, portable ZIP and `SHA256SUMS.txt` in `artifacts/release/0.1.1-block2/windows`. Not installed or opened. `artifacts/release/0.1.1` is the older build.
- **Open:**
  - Not tested for real: the output for calls with Discord or Sonar, a microphone that Windows refuses, the border text on Windows 10, a crash while a replay is saved.
  - No cause is confirmed for the two reports. Needed: a new support report with 0.1.1, the output Discord uses, `winver`, and what the microphone does.
  - Translations of the new texts: only Spanish.
  - Merging an old clip with two tracks and a new one with a single track is refused.
  - From block 1 (details in `HANDOFF-ARCHIVE.md`): PvZ GW2 clip, overlay over borderless and exclusive fullscreen, open folder with RustyFiles, the Setup over an installed 0.1.0, and Linux CI for `apps/overlay-layer`.
- **After 0.1.1:** split `crates/core/src/ipc/core.rs` and `apps/shadowless-app/src/main.rs` (about 180 KB each) into smaller modules.
- **From/To:** Claude Code to the owner, 2027-01-02.

## v0.1.1, block 1 (critical Windows bugs)

- **Goal:** fix five Windows bugs of 0.1.0: installer, `0x887A0004`, choppy clips, open folder, overlay in fullscreen.
- **Done when:** the checks under Open pass on a real PC with real games.
- **Files:** branch `release/v0.1.1`, `git diff origin/main`. Not pushed.
  - Installer: `installer/Shadowless.iss`, `tools/release/windows/Test-SetupClose.ps1`
  - Capture and pacing: `crates/engine-win/src/{capture,session,encode,pacing,priority}.rs`, `examples/pacing_under_load.rs`
  - Open folder: `crates/core/src/file_manager.rs`
  - Overlay: `apps/overlay-win/src/{composition,window,win}.rs`, `apps/overlay-common/state.rs`
- **Constraints:** tests must not take focus or touch the installed copy. Never skip a check that stops because a game is open.
- **Decisions:**
  - The clips were choppy because the encoder was served once per frame slot. Converted frames now wait in a queue of up to 24. MMCSS and GPU priority are on too, but made no clear difference in the measurements.
  - The overlay keeps `WS_EX_LAYERED`: `WS_EX_TRANSPARENT` alone does not pass clicks to other programs.
  - The overlay draws with WARP: 6 MB instead of 54 MB with the GPU driver, and no wait behind the game.
  - The sounds share the existing switch. It is on by default and now covers capture changes and errors, on Linux too.
- **Verified (2027-01-02, GTX 1650, Windows 26300):**
  - `cargo test --workspace`: 426 passed. App: 136. Overlay: 7. The 6 ignored real-device tests of `engine-win`: passed.
  - `Test-SetupClose.ps1`: PASS. `test_check_package.py`: 25 OK, 1 skipped.
  - `pacing_under_load --load 4000 / 8000`, real capture: 48.7 / 40.4 fps before, 59.7 / 59.9 after, 0 dropped.
  - Those clips in `ffprobe`: 60 fps, 8 s, 2 AAC tracks, no gap over 16.7 ms.
  - Overlay with a fake Core: clicks pass through, focus kept, back on top in 15 ms after a foreground event.
  - `Build-Release.ps1`: Setup and portable 0.1.1 built in `artifacts/release/0.1.1/windows`; app and overlay `--selftest` run on them.
- **Open:**
  - Real games: PvZ GW2 clip, overlay over borderless and exclusive fullscreen, whether independent flip is kept.
  - Open folder with RustyFiles: only the detection and the choice were tested, no window was opened.
  - The elevated Setup over an installed 0.1.0. Removing 0.1.0 directly still uses its old uninstaller.
  - Cancelling the uninstall prompt leaves Shadowless closed: it is closed before the question.
  - `apps/overlay-layer` (Linux) was changed for the sounds but not compiled here: CI must check it.
- **After 0.1.1:** split `crates/core/src/ipc/core.rs` and `apps/shadowless-app/src/main.rs` (about 180 KB each) into smaller modules.
- **From/To:** Claude Code to the owner, 2027-01-02, based on `8855e4b`.
