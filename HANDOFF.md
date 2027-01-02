# Handoff: v0.1.1 published

- **Release:** https://github.com/Zefth051/Shadowless/releases/tag/v0.1.1, tag on `99e6335`. `updates.json` offers it (0.1.1, build 1) to 0.1.0.
- **Owner tests passed (2027-01-02):** PvZ GW2 smooth and with no blinking, RustyFiles, focus, Setup and uninstall, a laptop with two GPUs.
- **Checks:** AppImage built by CI from the tag. All six assets downloaded from their public links and compared by SHA-256.
- **Commit ids:** before publishing, the address of the 0.1.1 commits was changed to the noreply one. Ids written before that, here and in `BUILD.txt` of the Windows packages, are from the local branch `backup/release-v0.1.1-local` (not pushed). `5d67d3c` is now `c430ffe`, with the same files.
- **Open, for 0.1.2:**
  - Linux CI: `cargo test --workspace` does not build, because `ring.rs` uses `AudioPacket::end`, which is in `mux.rs` (Windows only). Move it to `ring.rs`. The AppImage does not use that crate.
  - Nobody has tried the update from 0.1.0 to 0.1.1 inside the app, or the AppImage on a real Linux PC.
- **From/To:** Claude Code to the next session, 2027-01-02.

# Next: v0.1.2, sprint 1 (MKV feasibility test)

0.1.1 is published. Work on a new branch from `main`. Scope of 0.1.2 and 0.1.3: end of `docs/ROADMAP.md`.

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
