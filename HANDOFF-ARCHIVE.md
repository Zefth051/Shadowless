# Handoff archive

Finished sprints, newest first.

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
