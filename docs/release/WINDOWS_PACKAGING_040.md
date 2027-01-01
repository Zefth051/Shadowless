# Windows 0.4.0 packaging

The Windows job builds an unsigned portable ZIP and per-user Setup for owner
validation. The files use the production profile. Release approval depends on
integrating the launcher from `duo/winlaunch-codex`, passing the desktop tests
and completing redistribution review.

## Build and verify

From the repository root on Windows x64, use PowerShell 7, Python 3.11 or newer,
the stable Rust MSVC x64 toolchain, Visual Studio C++ x64 tools, CMake,
.NET SDK 10, 7-Zip and Inno Setup 7.1 or newer.
Pass `-InnoSetupCompiler` or put `ISCC.exe` on PATH if installed outside the
default Inno Setup 7 location. CI uses the same pinned 7.1.0 compiler as 0.3.3
to keep the uninstaller compatible with the replacement log and script.

```powershell
pwsh -NoProfile -File .\tools\release\windows\Build-Release04.ps1
python -I tools/release/windows/check_package.py artifacts/release/0.4.0/windows/stage
python -I tools/release/windows/check_package.py artifacts/release/0.4.0/windows/Shadowless-0.4.0-Portable-win-x64.zip
```

Use a fresh directory under the checkout with `-OutputDirectory` for another
build. The script uses Cargo lockfiles, the pinned OBS 32.2.2 binary and SDK
archives, the pinned shared FFmpeg build in `tools/deps/ffmpeg.lock.json`, and
the pinned libmpv archive. EngineHost uses self-contained .NET 10.0.15 for
`win-x64`. Only `Shadowless.exe` uses the static CRT. Its Cargo build uses
`target/launch-static` with `-C target-feature=+crt-static`.
`BUILD.txt` records the Git commit, working-tree status, toolchain versions,
runtime versions, dependency hashes and installer mode. The script uses
fixed ZIP member timestamps and sorted paths for repeatable archives of the
same payload. Compiler and runner image changes can change binary bytes.

The FFmpeg builder prunes old tags. If the source disappears, pre-seed
`SHADOWLESS_DEP_CACHE` with the exact shared ZIP named in the lock or supply
`SHADOWLESS_FFMPEG_URL` for an approved copy. The legacy acquisition script
verifies the archive against the lock in either case.

In Unified CI, select **release_package** in **Run workflow**. The Windows
Server 2022 job builds independently of change detection, validates the stage
before Inno compiles it, checks the finished ZIP and runs
`dumpbin /dependents` on the staged launcher. CI
also downloads the redistributable to the runner's temporary directory and
checks its Authenticode signature, Microsoft Corporation signer and product
version. In a private repository the
job retains the ZIP, Setup and asset checksums for three days. The public CI mirror
only builds and checks them. An optional repository variable
`SHADOWLESS_FFMPEG_URL` is passed to the build. Public distribution requires
review of the exact Rust, .NET, OBS, mpv and FFmpeg closure, including
corresponding source and notices where required. The included notices are the
existing Windows license collection. See [the third-party notices](../../THIRD_PARTY_NOTICES.md)
and [the FFmpeg lock](../../tools/deps/ffmpeg.lock.json).

## Release assets and layout

The 0.3 updater expects a stable release with tag `v0.4.0` (or `0.4.0`) and both assets
`Shadowless-0.4.0-Setup-win-x64.exe` and `Shadowless-0.4.0-Portable-win-x64.zip`.
The output directory also contains `SHA256SUMS.txt` with hashes of those two
assets for clients that require the checksum fallback. The payload has its own
checksum file for staged files. See `v0.3.3:src/Shadowless/Distribution/UpdateService.cs`
lines 58–62, 155–195, 309–335 and 406–450.

| In ZIP folder `Shadowless-0.4.0/` and the installed program directory | Contents |
|---|---|
| `Shadowless.exe` | Windows desktop launcher, built from `shadowless-launch` with `production` |
| `shadowless-app.exe`, `libmpv-2.dll` | Slint UI built with `mpv,shadowless-core-proto/production` and the pinned playback DLL |
| `shadowless-core-proto.exe`, `game-catalog.json`, `overlay-win.exe` | Core built with `production`, game catalog and Windows overlay |
| `ffmpeg.exe`, `ffprobe.exe`, shared FFmpeg DLLs | Media tools beside the Rust binaries, as expected by Windows media lookup |
| `engine/` | EngineHost, .NET runtime, native OBS bridge and OBS 32.2.2 DLLs |
| `engine/obs-plugins/64bit/`, `engine/data/` | OBS plugins and resources, including the first-party process-audio plugin |
| `obs.dll` | Byte-identical copy of `engine/obs.dll` for the 0.3 portable updater's file check |
| `LICENSE`, `LICENSE.FFmpeg.txt`, `licenses/`, `THIRD_PARTY_NOTICES.md` | License and copyright texts |
| `BUILD.txt`, `SHA256SUMS.txt` | Provenance and SHA-256 for every payload file |

EngineHost finds `obs.dll` beside itself under `engine/`, which also keeps the
OBS-linked FFmpeg DLLs next to their consumers. The 0.3 updater accepts a root
`obs.dll` or the legacy `runtime/Shadowless.exe` + `runtime/obs.dll` pair. This
package uses the root copy for that check.
[EngineHost runtime discovery](../../src/Shadowless.EngineHost/Program.cs#L111),
[OBS loading](../../src/Shadowless.EngineHost/ObsRuntimeEngine.cs#L203),
`v0.3.3:src/Shadowless/Distribution/UpdateService.cs` lines 205–214.

## Microsoft Visual C++ prerequisite

Setup and Portable require the **Microsoft Visual C++ Redistributable (x64)
14.44.0 or later**. Both packages omit the redistributable installer and its
DLLs.

The package gate reads the PE linker major and minor version of each EXE and
DLL with a normal or delay-loaded VC++ import. The floor was 14.51 while the
package shipped OBS, which the native engine replaced. In run 13's Portable ZIP
(`654670f`, SHA-256 prefix `3beb21ec`), these VC++ runtime consumers reported
the maximum linker version:

```text
engine/libobs-d3d11.dll                       -> 14.51
engine/libobs-winrt.dll                       -> 14.51
engine/obs-amf-test.exe                       -> 14.51
engine/obs-ffmpeg-mux.exe                     -> 14.51
engine/obs-nvenc-test.exe                     -> 14.51
engine/obs-plugins/64bit/image-source.dll     -> 14.51
engine/obs-plugins/64bit/obs-ffmpeg.dll       -> 14.51
engine/obs-plugins/64bit/obs-filters.dll      -> 14.51
engine/obs-plugins/64bit/obs-nvenc.dll        -> 14.51
engine/obs-plugins/64bit/obs-qsv11.dll        -> 14.51
engine/obs-plugins/64bit/obs-x264.dll         -> 14.51
engine/obs-plugins/64bit/win-capture.dll      -> 14.51
engine/obs-plugins/64bit/win-wasapi.dll       -> 14.51
engine/obs-qsv-test.exe                       -> 14.51
engine/obs.dll                                -> 14.51
engine/w32-pthreads.dll                       -> 14.51
obs.dll                                      -> 14.51
```

Six capture helpers also reported 14.51. They use the static CRT and therefore
do not contribute to the redistributable floor:

```text
engine/data/obs-plugins/win-capture/get-graphics-offsets32.exe -> 14.51
engine/data/obs-plugins/win-capture/get-graphics-offsets64.exe -> 14.51
engine/data/obs-plugins/win-capture/graphics-hook32.dll       -> 14.51
engine/data/obs-plugins/win-capture/graphics-hook64.dll       -> 14.51
engine/data/obs-plugins/win-capture/inject-helper32.exe       -> 14.51
engine/data/obs-plugins/win-capture/inject-helper64.exe       -> 14.51
```

The engine FFmpeg 62 DLLs, `srt.dll` and the Rust applications reported 14.44.
The comparison floor is now **14.44.0** (major, minor, build). The PE optional
header stores only linker major and minor, so build 0 is the lower bound for
the measured toolset series. Released 14.44 redistributables have a positive
build number, for example 14.44.35211. Setup compares the installed registry
version, the launcher compares the system DLL file versions, and Setup and
CI check the downloaded product version against 14.44.0.0 alongside signature
and publisher checks. The package gate rejects a package that raises the
minimum above the declared floor, contains a VC++ runtime DLL, or has a
launcher that imports one.

- **Portable.** Extract the whole ZIP and open `Shadowless.exe` inside
  `Shadowless-0.4.0/`. If it asks for the prerequisite, open the
  [Microsoft x64 download](https://aka.ms/vc14/vc_redist.x64.exe), run it and
  approve the Windows prompt if shown. Restart Windows if requested, then
  open `Shadowless.exe` again.
- **Interactive Setup.** With a compatible runtime installed, Setup skips the
  prerequisite page. Otherwise it asks before downloading and verifies the
  Microsoft signature and product version before running the redistributable.
  The redistributable handles its own elevation. If a download fails, Setup
  gives the manual link and offers to cancel or install Shadowless and add
  the runtime later. Verification failure or a cancelled runtime install
  stops Setup before the Shadowless payload is installed.
- **Silent Setup.** `/SILENT` and `/VERYSILENT` log a missing prerequisite
  and proceed without a download or an elevation prompt. On the next launch,
  `Shadowless.exe` checks the three system DLLs and offers the Microsoft link
  if the prerequisite is missing or too old.

The Visual Studio 2022 (`/vs/17/`) download serves the 14.44 series, which
meets the minimum. Microsoft's current x64 permalink above also does.

The launcher selects the production pipe, starts the production Core with
`--engine-host` and passes the same pipe to the resident UI. The shortcut and
the Core-managed Run value both target the launcher with `--background`
added for Run. See `duo/winlaunch-codex:crates/core/src/bin/shadowless-launch.rs`
lines 3–8, `crates/core/src/launcher.rs` lines 115–149,
`crates/core/src/launcher_windows.rs` lines 208–235, `crates/core/src/main.rs`
lines 77–110 and `apps/shadowless-app/src/launch.rs` lines 53–61.
[Run command and launcher lookup](../../crates/core/src/autostart.rs#L195)

The pinned archive calls its playback DLL `libmpv-2.dll`, and the MSVC import
library names that DLL. The stage includes its GPL/LGPL license texts and
copyright notice. The `mpv` feature selects femtovg for playback and dashboard
fit. GL/WGL remains unverified on Windows.
[Import library](../../tools/ci/Get-MpvImportLib.ps1),
[renderer selection](../../apps/shadowless-app/src/main.rs#L88),
[dashboard scaling](../../apps/shadowless-app/ui/pages/dashboard.slint#L62)

## Install, upgrade and uninstall

- **In-place upgrade (the only mode).** Setup uses the 0.3 AppId in per-user,
  64-bit install mode and the 0.3 install directory: the registered one
  (`UsePreviousAppDir=yes`, so a custom 0.3 directory such as `D:\Apps\Shadowless`
  works) or `%LOCALAPPDATA%\Programs\Shadowless` for a new install. Setup
  aborts if the directory does not match the registered one, because the old
  uninstall log would be left behind. It asks the 0.3 app to shut down
  gracefully and aborts if that fails. The matching log is overwritten. Inno records
  `[UninstallDelete]` in the log and `overwrite` replaces that log, so the old
  app-data deletions and unconditional Run deletion are dropped. Only the
  0.4 uninstall script is recorded. Confirm this in the owner upgrade test.
  [Inno uninstall log modes](https://jrsoftware.org/inno-setup/documentation/topic_setup_uninstalllogmode.htm),
  [log matching](https://jrsoftware.org/inno-setup/documentation/topic_appendnotes.htm),
  [installation order](https://jrsoftware.org/inno-setup/documentation/topic_installorder.htm)
- **No side-by-side build.** A separate AppId would share the production
  app-data directories with 0.3, and uninstalling 0.3 would then delete 0.4
  data (review finding 3, 2026-12-12). Test side-by-side only in a disposable VM.
- **Launch at login.** The kept 0.3 `Shadowless` Run value migrates as
  launch at login on, so the setting matches what Windows does.
- **Uninstall.** Inno removes the 0.4 program files and Start menu shortcut
  it recorded. Its script has no `[UninstallDelete]` entries for user data.
  Legacy program files outside the 0.4 payload, including the old `runtime/`
  tree and any legacy desktop shortcut, may remain after uninstall because
  their original uninstall records were replaced.
- **Running processes.** Setup uses `CloseApplications=yes` and
  `RestartApplications=no`. The 0.4 app has no named mutex for Inno's
  `AppMutex`. Windows Core uses profile locking and private named pipes.
  Quit Core and wait for saves to finish before uninstalling.
- **Launch at login.** Setup preserves the `Shadowless` HKCU Run value during
  installation. An existing default-path 0.3 Run value already names the right
  path for the 0.4 launcher. On uninstall the script removes that value only
  when it matches this install's `"{app}\Shadowless.exe" --background` command.
- **Microsoft Store.** Per D4 the Store stays on 0.3.x. Setup and the portable
  ZIP have desktop identity. Store LocalState and the `ShadowlessStartup`
  task are managed by the Store version. Desktop Core migrates from desktop
  config paths. A configuration moved into Store LocalState by 0.3 requires
  separate handling.

**Portable update.** 0.3 waits for the app to exit, copies the new payload over
the existing portable folder with `Copy-Item -Recurse -Force` and restarts
`Shadowless.exe`. It overwrites same-path files and leaves old-only files,
including `runtime/Shadowless.exe` and old DLLs, behind. App-data and recordings
outside the target are untouched. Extra files inside the target survive unless
they collide with the new payload. A failed copy can leave a mixed install
because there is no rollback. Confirm both the restart and an existing clip
in the owner test. See `v0.3.3:src/Shadowless/Distribution/UpdateService.cs`
lines 248–267, 643–678 and 681–688.

**Rollback.** Exit 0.4 and uninstall it from **Settings → Apps**. Reinstall the
0.3.3 desktop installer to restore its program files, shortcuts and startup
options. 0.3.3 reads the preserved legacy `config.json`.

## Known Windows release blockers

- The package build requires the Windows launcher commit from
  `duo/winlaunch-codex` in its checkout.
- The overlay binary implements a window self-test and placeholder pill. The
  launcher passes the overlay pipe and `--exit-with-core`, but the Windows
  overlay only reads `--selftest`. It needs production IPC and lifecycle
  handling before the overlay can follow Core state or exit with it.
  [Windows overlay arguments](../../apps/overlay-win/src/main.rs#L75-L76)

PowerShell, ISCC compilation, artifact creation and all Windows runtime
behavior are unverified locally. Linux package tests use synthetic files.
They check names, paths, checksums and sensitive text patterns. Native DLL
loading, GPU capture, playback, migration and Inno Setup behavior
require the owner tests.

## Owner tests on Windows

Run on Windows 10 22H2 (19045) and Windows 11 x64 in disposable standard-user
accounts. Include a machine without a separately installed .NET 10 runtime or
VC++ Redistributable. Use a real GPU for capture and playback.

1. Download the private CI artifact. Validate the ZIP with the checker and
   confirm `BUILD.txt` identifies the expected commit. Extract under a path
   with spaces, such as `%LOCALAPPDATA%\Shadowless QA\Portable`. Verify the
   ZIP and Setup file hashes against the accompanying `SHA256SUMS.txt`.
2. Run these checks in PowerShell from the extracted `Shadowless-0.4.0`
   folder. Expect FFmpeg and FFprobe version output matching `BUILD.txt`
   and a passing overlay self-test.

   ```powershell
   .\ffmpeg.exe -version
   .\ffprobe.exe -version
   .\overlay-win.exe --selftest
   .\shadowless-app.exe --selftest
   ```

3. Cold-launch `Shadowless.exe` from Explorer and confirm the UI connects.
   Start replay buffer, save a clip, start/pause/resume
   a recording and inspect both files for picture and audible system and mic
   tracks. Test desktop and game capture, per-app audio, mic hotplug, supported
   GPU encoders, fullscreen HUD and hotkeys. Resize the window and verify the
   dashboard fits. Open a clip in the player, seek, trim and export in Quick
   Editor, then trash and restore a test recording. Close the UI during idle
   replay, reopen it and verify a single Core and EngineHost. Run
   `Shadowless.exe --quit` and confirm EngineHost exits too.
4. Install Setup as the same standard user. Check the directory, Start menu
   shortcut and Programs entry. With the runtime already installed, expect
   no prerequisite page or UAC prompt. Repeat the diagnostic
   checks from the install directory. Rerun Setup with the UI open and capture
   idle to check Restart Manager behavior. Quit the Core and UI before
   uninstall. Confirm the 0.4 program files and shortcut are removed.
5. On a fresh test profile, install 0.3.3 desktop in its default directory.
   Change a setting, record a test clip and enable legacy startup. Back up
   `%APPDATA%\Shadowless\config.json` and record its hash, the clip hash and
   the HKCU Run value. Create a sentinel in `%LOCALAPPDATA%\Shadowless`.
   Run default 0.4 Setup over 0.3.3, check that **Apps & features** shows one
   Shadowless entry, and start 0.4 to trigger migration. Verify the migrated
   setting and the existing clip. Confirm the Run value still names the same
   path with `--background`. Quit 0.4 and uninstall via **Apps & features**.
   Verify `%APPDATA%\Shadowless\config.json` and `core-settings` both still
   exist, the config and clip hashes are unchanged, the sentinel survives, and
   the Run value for the uninstalled launcher is gone. Repeat with a Run
   value pointing to a portable launcher and verify that value survives.
6. In a disposable profile, exercise the unchanged 0.3.3 portable updater
   with the candidate ZIP. Use a mocked release response as in
   `tools/PublicUpdateQa` to test before publishing. Confirm the apply step
   starts the 0.4 launcher at the original portable path, keeps the old
   config and clip, and uses `engine/` for OBS with the old `runtime/` present.
7. Enable startup in installed 0.4 and sign out and back in. Verify one
   background Core and no foreground window, then disable startup and verify
   that Core removes the Run value. On a separate Store test account, confirm
   Setup and uninstall preserve Store LocalState and its startup task.
