# Slint prototype — Windows preparation and library scale test (2026-12-07)
Validation level: **Linux-built and Linux-measured only. Nothing here was compiled or run for Windows** (no Windows target installed, no Windows host). Windows rows below are *what to check*, not results.

## What changed for portability (verified: `cargo build --release --offline` on Linux still passes)
| Area | Before | Now |
|---|---|---|
| Slint features | one dep with `backend-winit-wayland` | per-target deps: Linux keeps `backend-winit-wayland`; other targets use `backend-winit` + `renderer-femtovg` only |
| `malloc_trim(0)` after freeing the mpv GL context | unconditional (libc) | `#[cfg(target_os = "linux")]` (glibc arena; no Windows equivalent needed) |
| RSS/CPU/PSS in `BENCH` output | `/proc` + `times()` | `proc_stats()`: Linux `/proc`; non-Linux returns zeros → TODO `GetProcessMemoryInfo`/`GetProcessTimes` (windows-sys) in the Windows kit |
| mpv audio output default | `pipewire,null` | `wasapi,null` on Windows |
| workspace | accidentally picked up by root workspace | prototype has its own `[workspace]` (standalone lockfile) |
Unchanged and shared: GL-state isolation around `mpv_render_context_render`, resolver refresh per rendering notification, context freed when leaving the player, `setlocale(LC_NUMERIC,"C")` (libc crate exposes it on MSVC).

## Windows differences to verify first (hypotheses, untested)
1. **Link/runtime:** `libmpv2-sys` uses pregenerated bindings and links `mpv`; Windows needs an import library (`mpv.lib`, from the libmpv dev package or `lib /def:mpv.def`) on the linker path and `libmpv-2.dll`/`mpv-2.dll` next to the exe. The repo already pins an mpv DLL in `tools/AcquireMpvRuntime.ps1`; check it exports the render API (`mpv_render_context_*`).
2. **GL symbol resolution:** `Gl::load()` asserts every entry point is non-null. On Windows `wglGetProcAddress` returns NULL for GL 1.1 functions (`glGetIntegerv`, `glDisable`, `glViewport`, …) — they live in `opengl32.dll`. Slint's resolver (glutin) is expected to cover both, but if the assert fires, fall back to `GetProcAddress(opengl32, name)`.
3. **GL path:** Slint femtovg on Windows goes through glutin (WGL). mpv `hwdec=auto-safe` with a WGL context may pick `d3d11va-copy` rather than zero-copy `d3d11va` (needs `WGL_NV_DX_interop`); measure `hwdec-current`, CPU and first-frame time with the same `--bench` scenario.
4. **DPI/scale:** the Linux code multiplies window sizes by the scale factor implicitly (`window().size()` is physical). Re-check the `video-margin-ratio-*` maths at 125/150 % scaling.
5. **Overlay:** the Linux slice uses a layer-shell overlay process; on Windows the overlay is a separate Win32 layered window (see apps/overlay-win/README.md), not this Slint `OverlayWindow`.
6. **Thumbnails:** the app must decode thumbnails lazily and at card size (see below); do not load full-size images for every clip.

## Library at scale (Linux, GPU via agent-gui private desktop, 1280x720 virtual output at 60 Hz)
`SHADOWLESS_SYNTH=N SHADOWLESS_SCROLL=8 ui-slint . --bench 1` (N synthetic clips, 8 shared in-memory thumbnails; scripted triangle scroll over the whole library, 4 s per sweep, 8 s total; frame interval = gap between rendering-notifier `AfterRendering` calls). `SHADOWLESS_FLAT_LIST=1` selects the old non-virtualised `ScrollView`; default is the virtualised `ListView` over rows.
| clips | list | p50 ms | p95 | p99 | max | frames >25 ms (of ≈485) | CPU ms | RSS MB |
|---|---|---|---|---|---|---|---|---|
| 100 | virtual | 16.35 | 18.55 | 19.58 | 20.32 | 0 | 680 | 197 |
| 1000 | virtual | 16.61 | 18.74 | 21.07 | 26.18 | 2 | 2010 | 198 |
| 1000 | flat | 16.40 | 17.24 | 17.85 | 18.62 | 0 | 920 | 200 |
| 3000 | virtual | 16.49 | 20.14 | 22.63 | 32.74 | 1 | 4190 | 209 |
| 3000 | flat | 16.46 | 17.43 | 18.06 | 19.33 | 0 | 1820 | 208 |
| 10000 | virtual | 16.48 | 19.19 | 21.88 | 34.36 | 3 | 6060 | 227 |
| 10000 | flat | 16.59 | 19.61 | 22.61 | 28.85 | 2 | 5590 | 238 |
**Reading:** at 1000 clips both list strategies hold the 60 Hz cadence (p99 ≤ 21 ms, ≤ 2 hitches > 25 ms in 8 s). Flat is *cheaper in CPU* up to 3000 clips (femtovg culls off-screen quads); virtualised only starts saving RSS (−10 MB) at 10 000. Recommendation: keep the virtualised `ListView` (bounded element count and memory growth), but the real cost to manage is **thumbnail decode/upload**, which this test deliberately excludes (shared 8 images). Caveats: virtual 60 Hz output caps frame time (this measures stalls, not headroom); no real thumbnails; one run per cell; CPU includes the scripted driver timer (4 ms).
Fixed along the way: a binding on `viewport-y` is not honoured by Slint's Flickable (scripted scroll must write it imperatively via `changed`); the first measurement attempt was invalid (the `--bench` scenario navigates away from the library at 2 s) and is excluded.
