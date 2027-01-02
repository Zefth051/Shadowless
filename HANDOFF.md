# Handoff: v0.1.1, block 3 (noise suppression, settings, one track)

- **Goal:** noise suppression as one switch that also works on Windows, no settings that do nothing on Windows, and one track by default.
- **Done when:** the owner hears their own voice with noise suppression on, in the package below.
- **Files:** branch `release/v0.1.1`, `git log ab61bd9..`. Not pushed.
  - Noise suppression: `crates/engine-win/src/{denoise,audio}.rs`, mapped in `crates/core/src/native_win.rs`
  - Settings: `apps/shadowless-app/ui/pages/settings/{audio,video}.slint`
  - Default mode: `crates/core/src/legacy_migration_audio.rs`
- **Constraints:** tests must not take focus, touch the installed copy or use the main audio device. `guard` before real tests.
- **Decisions:**
  - Windows uses RNNoise (`nnnoiseless`, BSD-3-Clause) on the microphone, before gain and mixing. It is fixed when a capture starts. Linux keeps DeepFilterNet3.
  - The Linux choice "Gate-only" is off in the new switch, and keeps its sensitivity.
  - HEVC on Windows works in Instant Replay, but recordings are always H.264. The codec is hidden there, except for who already saved HEVC, so they can go back.
  - Only installs without saved settings start with one track.
- **Verified (2027-01-02, GTX 1650, Windows 26300):**
  - Real captures of the virtual monitor with a synthetic voice and room noise through VB-Cable (`real_noise_suppression_keeps_the_voice_whole`): voice at 100 % of its level, weakest 20 ms block 95 %, noise in the pauses down to 20-29 %, no clicks, no gaps. `ffprobe`: 60 fps, 2 AAC, 0 errors.
  - RNNoise needs about 0.8 % of one core for stereo, measured apart from the app.
  - `tests`: workspace 440, app 139 and overlay 7 passed, 0 failed.
  - Code review done, its confirmed finding fixed. Package: `artifacts/release/0.1.1-block3/windows`, not installed or opened.
- **Open:**
  - Not tested with a real person's voice or a physical microphone. Very quiet white noise is hardly reduced.
  - `zbus` (Linux only) was updated to 5.19.3 for RUSTSEC-2026-0752 after the package was built. The advisory check passes; the Linux build with it is not tested.
  - HEVC, AV1 and MKV recording on Windows.
  - From blocks 1 and 2 (details in `HANDOFF-ARCHIVE.md`): calls with Discord or Sonar, a refused microphone, the border on Windows 10, a crash while saving, the Setup over an installed 0.1.0, Linux CI for `apps/overlay-layer`.
- **After 0.1.1:** split `crates/core/src/ipc/core.rs` and `apps/shadowless-app/src/main.rs` into smaller modules.
- **From/To:** Claude Code to the owner, 2027-01-02.

# Next: v0.1.2, sprint 1 (MKV feasibility test)

**Do not start yet.** First the owner validates block 3 above, 0.1.1 is published and `release/v0.1.1` is closed. Then work on a new branch. Scope of 0.1.2 and 0.1.3: end of `docs/ROADMAP.md`.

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
- **Constraints:** same as block 3. `guard` before any capture, virtual monitor and VB-Cable only.
- **From/To:** Claude Code to the next session, 2027-01-02.
