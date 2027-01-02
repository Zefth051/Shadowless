# Handoff: v0.1.1, block 7 (anti-cheat safety) and review of block 1

- **Goal:** no risk of a sanction for players, no fight with the EA Javelin splash, and block 1 checked against the owner's list.
- **Done when:** the owner passes the list under Open on a real PC.
- **Files:** branch `release/v0.1.1`, not pushed. Block 7 is `5d67d3c`. Block 1 is `eb78186` to `8855e4b`.
- **Cause of the blinking (most likely, not reproduced):** the overlay did not go above elevated windows unless they filled the monitor. The Javelin splash fills it, so it got three raises.
- **Decisions:**
  - One raise per foreground change, 200 ms after it. No window-order events, no retries. None with an anti-cheat in front, and never above one (`ANTI_CHEATS` in `order.rs`).
  - "Hide the overlay from recordings" is gone. A stored `hide_overlay` is ignored.
  - `AttachThreadInput` is gone. Core passes on the foreground right with `AllowSetForegroundWindow` at the hotkey and logs a failure; the app calls `SetForegroundWindow` once and logs when it gets no focus.
  - The anti-cheat policy is in `CLAUDE.md`, which git excludes here: it is local only.
- **Block 1, already in the branch, no code changed now:**
  1. Installer: `StopShadowless` serves Setup and the uninstaller. The uninstaller calls it after its question (`usAppMutexCheck`), not in `InitializeUninstall`, which runs before: cancelling used to close Shadowless.
  2. `0x887A0004`: device on the adapter that owns the monitor, then WGC, then WGC on the other GPUs. All in the log.
  3. Choppy clips: queue of converted frames, MMCSS `Capture`, `THREAD_PRIORITY_HIGHEST`, and a `pacing` line in the log.
  4. Open folder: `crates/core/src/file_manager.rs`.
  5. Overlay: its own click-through DirectComposition windows, notifications drawn in them, sounds with a switch.
- **Verified (2027-01-02):** `tests`: workspace 441, app 139, overlay 10 passed, 0 failed. `Test-SetupClose.ps1` PASS. `test_check_package.py` 25 run, 1 skipped. Real capture was not repeated: `engine-win` did not change since block 6.
- **Open, for the owner** (package: `artifacts/release/0.1.1-block7/windows`, built from `5d67d3c`, not installed or opened):
  - PvZ GW2: no blinking with the Javelin splash, and the clip in `ffprobe` (stable FPS, 2 AAC tracks if separate tracks are chosen). If it is choppy, the `pacing` line says where frames were lost.
  - Hotkey over a game: the window opens with the keyboard focus. If not, look for `without the keyboard focus` and `foreground right` in the logs.
  - The overlay over borderless and fullscreen-optimized games. A game that makes itself topmost more than 200 ms after it comes to the front covers it until the next foreground change.
  - Setup over an installed version, uninstall, cancelled uninstall. Open folder with RustyFiles. A laptop with two GPUs.
  - Older open points: `HANDOFF-ARCHIVE.md`.
- **From/To:** Claude Code to the owner, 2027-01-02.

# Next: v0.1.2, sprint 1 (MKV feasibility test)

**Do not start yet.** First the owner validates block 6 above, 0.1.1 is published and `release/v0.1.1` is closed. Then work on a new branch. Scope of 0.1.2 and 0.1.3: end of `docs/ROADMAP.md`.

- **Goal:** prove that `libavformat` 9.1, through a minimal FFI, can write our MKV files. Test code only: no change to recording, settings or UI.
- **Done when:** every check below has a written result, and the owner has a go or no-go. No-go means a small Matroska writer of our own in Rust.
- **Files:** `crates/engine-win/src/{mux,recorder,ring}.rs`, `crates/media/src/audio_layout.rs`, `tools/deps/ffmpeg.lock.json`, `tools/release/windows/package-manifest.json`.
- **Checks:**
  1. **Shared build.** The lock file and the package manifest already name the `lgpl-shared` archive (`avformat-*.dll` and others in `runtime/`). Confirm in the built package that `ffmpeg.exe` uses those DLLs, that `engine-win` can load the same ones by full path, and that the installer does not grow. If any step still uses the static archive, move it to shared.
  2. **Licence.** The lock file says LGPL-3.0-or-later (`--enable-version3`), not 2.1. Confirm it with `avformat_license()`. `engine-win` is GPL-2.0-or-later, so the combined binary would be under GPLv3: record this in ADR 0008 before publishing. That ADR is no longer in the public tree (see `git log --all -- '*0008*'`): ask the owner where the update goes.
  3. **Track 1, the full mix.** Fix one convention for Windows and Linux, so Quick Editor leaves the mix out when separate tracks exist and audio is never doubled. Starting proposal:
     - The role lives in the existing `shadowless_audio_layout` tag, as a group with the id `mix`. TrackName is `Full mix`, only for people to read: never decide by title.
     - Only track 1 has the default flag. If the mix is the only track, the editor uses it.
     - Layout version 2 rejects unknown groups, so this probably needs a version 3. Check what 0.1.1 does with such a file, and every reader: player, mixer, export, Linux capture.
  4. **Files.** H.264 and HEVC, each with 3 named AAC tracks (full mix, PC, microphone), from `engine-win` packets. Check with `ffprobe`: codecs, names, default flag, stable FPS, duration, A/V sync.
  5. **Abrupt exit.** Clusters of about 1 s and `flush_packets=1`. Kill the writer mid-file, measure how much is lost, then remux to restore duration and index. A process kill does not prove safety in a power cut: that also needs `FlushFileBuffers`.
  6. **Players.** Open the normal, killed and remuxed files in `libmpv`, VLC and DaVinci Resolve: playback, seeking, all tracks and their names. Note the Resolve version and edition. If Resolve is not installed, ask the owner.
- **Constraints:** tests must not take focus, touch the installed copy or use the main audio device. `guard` before any capture, virtual monitor and VB-Cable only.
- **From/To:** Claude Code to the next session, 2027-01-02.
