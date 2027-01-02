# Handoff: v0.1.1, block 6 (end of clips, track migration, cancelled uninstall)

- **Goal:** check three review findings before closing 0.1.1, and fix the real ones.
- **Done when:** the owner validates the package below.
- **Files:** `crates/engine-win/src/{session,ring}.rs` (`complete`, `ReplayRing::extend`), `installer/Shadowless.iss` (`CurUninstallStepChanged`). Branch `release/v0.1.1`, not pushed.
- **Findings:**
  1. Sound missing at the end of a saved clip: **real**. Compared with the last frame, 23 to 36 ms on average and up to 53 ms with sources that are on, 129 ms on average and up to 180 ms with the microphone off. The last frame was another 18 to 34 ms before the save. Now 0 ms.
  2. Two tracks turned into one by an update: **false positive**. A stored `audio_mode` returns early in `migrate_audio_modes`, and 0.1.0 already stored it at its first start. No code changed.
  3. Cancelling the uninstall closed Shadowless: **real**. Inno runs `InitializeUninstall` before its question. The app now closes at `usAppMutexCheck`, after it. If it cannot be closed, nothing is removed.
- **Decisions:**
  - The save thread waits for what is missing, 400 ms at most. The capture, the mixer and the communications output did not change.
  - A recording that stops loses one frame (17 ms) in the encoder: under the limit of 20 ms, not changed. Measured with an idle GPU only.
- **Verified (2027-01-02, virtual monitor and VB-Cable):**
  - `real_end_of_a_clip_has_its_sound` (ignored by default): five layouts, 40 saves each, 0 ms missing. A real two-track clip: 60 FPS, 6.04 s, 2 AAC tracks, 0 errors.
  - `Test-SetupClose.ps1` passes. A copy of it in which the app cannot be closed: exit 1, programs and files kept. The cancel button itself was not pressed: the order comes from the Inno source.
  - `tests`: workspace 441, app 139 and overlay 10 passed, 0 failed. Code review: no bug found in the change.
- **Open:**
  - Package: `artifacts/release/0.1.1-block6/windows`, not installed or opened.
  - From block 5 (details in `HANDOFF-ARCHIVE.md`): only the owner can confirm that the indicator no longer blinks under an elevated or anti-cheat window. If it does, read `overlay.log`.
  - Recovery after a crash of the desktop compositor (`dwm.exe`) was not tested.
  - From block 3: a real voice and a physical microphone, the Linux build with `zbus` 5.19.3.
  - From blocks 1 and 2: calls with Discord or Sonar, a refused microphone, the border on Windows 10, a crash while saving, the Setup over an installed 0.1.0, Linux CI for `apps/overlay-layer`.
- **After 0.1.1:** split `crates/core/src/ipc/core.rs` and `apps/shadowless-app/src/main.rs` into smaller modules.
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
