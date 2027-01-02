# Linux cross-build of the Windows release

Scripts in this directory build the Windows x64 Portable ZIP and Setup EXE of the version in `version.env` on a Linux host without MSVC or `pwsh`. On Windows use `tools/release/windows/Build-Release.ps1`.

## Prerequisites

- Rust toolchain with `x86_64-pc-windows-msvc` target installed (`rustup target add x86_64-pc-windows-msvc`)
- LLVM tools: `clang-cl`, `lld-link`, `llvm-lib`, `llvm-readobj`
- `xwin` **0.10.0** (`cargo install --locked xwin --version 0.10.0`) with MSVC CRT + Windows SDK splatted into `XWIN_DIR`:
  ```bash
  xwin --accept-license splat --output "$XWIN_DIR"
  ```
- Python 3.11 or newer
- `wine` + `winepath` and a display (`DISPLAY`/`WAYLAND_DISPLAY`, or `xvfb-run`) for the Inno Setup step

## Pinned Inputs & Hashes

| Artifact | Version / Pin | SHA-256 |
|---|---|---|
| `xwin` | `0.10.0` | crates.io lockfile (`cargo install --locked xwin --version 0.10.0`) |
| `innosetup-7.1.0-x64.exe` | Inno Setup `7.1.0` | `0362a383ed217d4c4239b5933866dd96d3eb2102737da92f80f6057a4b40df2f` |
| Reusable Portable ZIP (`PKG_REUSE_DIR`) | The same version, with the FFmpeg of `tools/deps/ffmpeg.lock.json` and the mpv of `tools/AcquireMpvRuntime.ps1` | Verified per-file against `SHA256SUMS.txt` |

## Command Order

Set the environment variables for your checkout and workspace (all paths are caller-supplied):

```bash
export SRC=/path/to/clean-shadowless-checkout
export XWIN_DIR=/path/to/xwin-splat
export PKG_REUSE_DIR=/path/to/dir-with-the-Portable-zip
export WORK_DIR=/path/to/work
export OUT_DIR=/path/to/out
export INNO_SETUP_EXE=/path/to/innosetup-7.1.0-x64.exe             # for build_setup.sh
export WINEPREFIX="$WORK_DIR/wine-iscc"                            # isolated Wine prefix for build_setup.sh
```

Run the steps in order:

```bash
# 1. Extract & SHA-256 verify reusable third-party runtime and generate mpv.lib
python3 -I tools/release/windows/linux-cross/prepare_inputs.py

# 2. Build the 4 Rust Windows x64 binaries (set CARGO_OFFLINE=1 for offline builds)
bash tools/release/windows/linux-cross/build_rust.sh

# 3. Stage first-party outputs, notices, BUILD.txt, SHA256SUMS.txt, and deterministic Portable ZIP
python3 -I tools/release/windows/stage_package.py

# 4. Validate staged directory and Portable ZIP against release gates
python3 -I "$SRC/tools/release/windows/check_package.py" "$WORK_DIR/stage"
python3 -I "$SRC/tools/release/windows/check_package.py" "$OUT_DIR"/Shadowless-*-Portable-win-x64.zip

# 5. Build the Setup EXE via Inno Setup 7.1.0 under an isolated Wine prefix (requires a display)
bash tools/release/windows/linux-cross/build_setup.sh
```

## Known Differences vs MSVC CI

- **Toolchain & codegen**: Rust binaries are linked with `lld-link` and `clang-cl` against `xwin` CRT/WinSDK rather than MSVC `link.exe`/`cl.exe`. PE headers, timestamps, and machine code differ; `lld-link` emits PE VC linker version `14.0` (passes `check_package.py`'s `<= 14.44` gate).
- **Metadata**: pass `--toolchain "toolchain=lld-link/xwin (Linux cross-build)"` to `stage_package.py` so `BUILD.txt` records it.

## What Cannot Be Verified on Linux

- **Windows runtime smoke tests**: `tools/release/windows/Test-InstalledRelease.ps1` and `Test-QuickEditor.ps1` require a real Windows 10/11 host.
- **VC++ Redistributable Authenticode check**: Live signature verification of Microsoft's `vc_redist.x64.exe` (run in Windows CI) cannot run natively on Linux.
