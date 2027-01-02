# Handoff: v0.1.1, block 4 (indicator blinking over games)

- **Goal:** the status indicator stays steady over borderless and fullscreen-optimized games.
- **Done when:** the owner plays with the package below and sees no blinking.
- **Files:** `apps/overlay-win/src/{win,window}.rs`, `still` in `apps/overlay-layer/ui/overlay.slint`. Branch `release/v0.1.1`, not pushed.
- **Cause:** the overlay raised its windows every 250 ms and redrew the turning ring at 60 Hz, over a game that owns a hardware plane. Any `WM_SETTINGCHANGE` also destroyed the windows, which then faded in again.
- **Decisions:**
  - DirectComposition stays (static `IDCompositionSurface`, no swapchain). No DLL injection, no hooks inside games.
  - The Instant Replay ring does not turn on Windows. Linux still turns it.
  - The windows are raised only after a foreground or window-order event, at most every 250 ms, and only if another window covers them.
  - The overlay is left out of every screen capture (`WDA_EXCLUDEFROMCAPTURE`). It was not before.
- **Verified (2027-01-02, virtual monitor, debug build, before and after):**
  - Idle for 5 s: 162 different pictures and 20 window-order events before, 1 and 0 after.
  - `tests`: workspace 440, app 139 and overlay 7 passed, 0 failed. Code review done, its two confirmed findings fixed.
  - After `WM_SETTINGCHANGE`, the same window stays. Covered by a topmost window, it is back on top in about 0.15 s. Focus kept, clicks go through, no window left after hiding, not in captures.
- **Open:**
  - The blinking itself depends on the hardware planes of the real monitor. It was not reproduced on the virtual one: only the owner can confirm it is gone.
  - Package: `artifacts/release/0.1.1-block4/windows`, not installed or opened.
  - Recovery after a crash of the desktop compositor (`dwm.exe`) was not tested.
  - From block 3 (details in `HANDOFF-ARCHIVE.md`): a real voice and a physical microphone, the Linux build with `zbus` 5.19.3.
  - From blocks 1 and 2: calls with Discord or Sonar, a refused microphone, the border on Windows 10, a crash while saving, the Setup over an installed 0.1.0, Linux CI for `apps/overlay-layer`.
- **After 0.1.1:** split `crates/core/src/ipc/core.rs` and `apps/shadowless-app/src/main.rs` into smaller modules.
- **From/To:** Claude Code to the owner, 2027-01-02.

# Next: v0.1.2, sprint 1 (MKV feasibility test)

**Do not start yet.** First the owner validates block 4 above, 0.1.1 is published and `release/v0.1.1` is closed. Then work on a new branch. Scope of 0.1.2 and 0.1.3: end of `docs/ROADMAP.md`.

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
