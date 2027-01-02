# Windows and Linux roadmap

Requested on 2026-11-12. This is a shared backlog, not a release commitment. Work
proceeds gradually; the order below is a proposal, not an approved schedule.
Reconciled on 2026-11-17 against both branches' changelogs and logs.

## How to read statuses

- Every item lists a status for each platform: `done`, `partial`, `open` or `n/a`.
  `done` means implemented in that branch. Verification limits (real hardware, a real
  desktop, a Windows host) are written next to it and are never inherited from the
  other platform: a feature that works on Linux is not marked on Windows because of it.
- The checkbox is checked, and the text struck, only when every applicable platform is
  `done`. Open items name what is still missing per platform.
- Implementation checks do not establish full hardware coverage. The dated sections
  after the backlog are platform logs (Linux sections in the Linux branch, Windows
  sections in the Windows branch) and hold the evidence behind each status.

## Immediate distribution work

- [x] ~~Enable public updates in Release builds, accepting only published final
  releases, excluding drafts and prereleases even on `0.x`.~~
  - Windows: done. Automated policy tests and native Windows CI pass; installer
    validation is tracked in release status.
  - Linux: done. The public 0.3.3 updater's discovery, download, SHA-256 check and
    atomic install passed with isolated files. Upgrading the installed AppImage to the
    next published release is still unverified.
- [x] ~~Keep a maintained copy of the GSR engine source in the Linux branch and bundle
  its build with Shadowless, without a separate GSR installation or graphical interface.~~
  - Linux: done. GSR 6.1.7 and its matching helper are bundled; build, provenance,
    engine selection, forced-stop handling and AppImage startup checks pass. Live KMS
    authorization and capture with the bundled helper still need interactive validation.
  - Windows: n/a.

## Minor changes

- [x] ~~Two independent settings: launch Shadowless at login, and start replay
  buffering whenever Shadowless launches, including manual launches.~~
  - Linux: done. XDG and the default Hyprland Lua/legacy configuration paths; recovery
    preserves active capture. A real logout/login cycle and custom Hyprland config
    locations are unverified.
  - Windows: done. Startup/config tests pass; runtime on a Windows host is unverified.
- [x] ~~Let users choose the UI accent color using a HEX value.~~
  - Linux: done (validated HEX, persisted; shipped in 0.3.4).
  - Windows: done (validated #RRGGBB beside the presets; shipped in 0.3.2). The custom-accent
    WPF QA and a visual check of settings and the editor still need a Windows host.
- [ ] Organize clips into the correct game folders. Check detection and fallback
  behavior, not just the folder creation toggle; preserve existing files.
  - Linux: done. Conflicting game identities fall back to the output root, Plasma falls
    back safely without hyprctl, and existing files are preserved.
  - Windows: partial. Per-game folders with friendly names exist and replay folder
    routing is checked in CI; the detection and fallback review has not been done.

## Medium changes

- [ ] Refresh the UI and buttons while retaining Shadowless's visual identity. Use
  restrained animations with negligible recording overhead.
  - Linux: partial. QSS only (rounder buttons and sections, accent hover and scrollbar
    states, no animations); not visually verified on a running build.
  - Windows: partial. Shared buttons gained press/focus feedback and safe icons moved to
    vector paths; no new animations; not visually verified.
- [ ] Improve overlay performance and settings usability. Reproduce and fix laptop
  behavior issues individually; exact cases still need to be described.
  - Linux: open. The suspected Plasma Settings scroll crash (a graphics effect over the
    scrolled capture settings) was removed but is not confirmed on a real Plasma session.
  - Windows: partial. Hidden editors stop preview polling and settings writes debounce;
    no CPU/GPU overhead measurements.
- [ ] Fix black recordings on laptops. Reproduce integrated/discrete GPU and hybrid
  graphics capture; validate saved video playback before claiming laptop compatibility.
  - Linux: open. Needs real laptop hardware.
  - Windows: partial. The adapter/output selection audit adds a guarded fallback; it is
    **not verified fixed** (needs Auto/DXGI, denied borderless access, both GPU
    preferences and monitor unplug/replug on Windows 11).
- [ ] Refresh icons across both branches.
  - Linux: partial. Bundled SVGs for clip refresh and trash; film icon for clips without
    a thumbnail.
  - Windows: partial. Refresh, close and notification glyphs replaced by vector paths.
- [ ] Linux: fix the app icons shown in audio source lists.
  - Linux: partial. Icons come from PulseAudio metadata with a bundled fallback; real
    themed icons in the public AppImage remain unvalidated.
  - Windows: n/a.
- [x] ~~Add an open-containing-folder button between playback and deletion.~~
  - Linux: done (opens the clip's real directory, including game subfolders).
  - Windows: done.
- [x] ~~Add simple Discord Rich Presence that works without user configuration.~~
  - Linux: done. Shown only while capturing a recognized game, with a Settings switch.
    Real Discord verification is pending.
  - Windows: done. Same behavior and a persisted setting in all 11 languages. Real Discord
    checks and `tools/DiscordPresenceQa` still need a Windows host.

## Major changes

- [ ] Add a Medal-style overlay for pressed keys, mouse and gamepad inputs, then KPS and
  future statistics. Editable overlays need separate event data and clean video
  underneath; an overlay burned into captured frames cannot be removed afterwards.
  - Linux: partial. Phase 1 is implemented (2026-11-17): five layouts in Capture overlays,
    live preview, canvas placement, opt-in `<clip>.inputs.json` and playback over clean
    video. Real keyboard/mouse/DualSense, hotplug and video timing are unverified.
  - Windows: open. The layout JSON and sidecar schema (`docs/LINUX_INPUT_OVERLAY.md`) are
    shared; a Windows input source (`WH_KEYBOARD_LL`/`WH_MOUSE_LL` with scan codes,
    gamepad API) and WPF rendering are pending.
  - Open on both: burn the overlay into captured frames only if the cost is low; export
    with the overlay; dragging the overlay in the player.
- [ ] KPS overlay on the same input event stream. Define the counting window, display
  and privacy controls first; to be designed after the current overlay is tested on
  real hardware.
  - Linux: open. Windows: open.
- [ ] Offer background clip compression only while no game is open. Preserve originals
  until validation succeeds. Distinguish mathematically lossless from visually similar
  lossy compression; a size reduction is not guaranteed for already compressed footage.
  - Linux: done. Opt-in, near-lossless HEVC with `ffprobe` and SSIM checks before a
    replacement; long-run behavior is unverified.
  - Windows: open.
- [ ] Allow saving replay clips during continuous recording.
  - Linux: done (one GSR process).
  - Windows: open. Only the OBS engine had it. The native engine of 0.1.0 runs a replay or a
    recording, not both.
- [ ] Complete separate audio tracks and independent controls for PC, game, music and
  microphone. Define PC as the remainder when app sources are separated.
  - Linux: done. Four-track mode with independent Game and Music levels, dynamic
    application discovery, and editor playback and export of every track. Live PipeWire
    isolation and a real four-track capture are unverified.
  - Windows: partial. The native engine records PC and microphone on two tracks or mixed into
    one, and adds the output for calls to the PC track. Per-application tracks are planned for 0.1.3.
- [ ] Windows: record audio in the device's own format, if real diagnostics show that the
  conversion by Windows causes noise or silence.
- [ ] Add camera capture from local webcams (V4L2 on Linux) and compatible virtual-camera
  sources, including Camo/DroidCam-style network cameras. Assess source discovery,
  synchronization, permissions and platform support before choosing the capture path.
  - Linux: open (design). Windows: open.

## 0.4.0 unified architecture (owner-approved decisions, 2026-12-07)
Status key as above. Details: `docs/migration/` (STATUS, MIGRATION, UI_DECISION, BENCHMARKS, NEXT_MILESTONE) and ADRs 0007-0010.
- [x] One trunk branch `dev/0.4.0-unified` (local) with both histories; layout `crates/ apps/ tools/ prototypes/` (ADR 0007, partly; the ADR itself is still "proposed").
- [x] ADR 0008 accepted: GPL-3.0-or-later target, **blocked on the distribution checklist** (libmpv DLL, VC++ CRT, FFmpeg, libobs plugins, GSR source offer, notices).
- [x] ADR 0009 accepted: Rust Core + supervised engine hosts (GSR child on Linux; existing C# libobs engine extracted to a headless host on Windows).
- [x] ADR 0010 accepted: portal-first without privileges; KMS broker only after security validation.
- [x] Overlay: resident independent process approved (Slint software renderer + layer-shell on Linux; Win32 native planned).
- [ ] UI: Slint preferred, Qt Quick + MpvQt fallback; close per `UI_DECISION.md` rule (Windows build + Win32 overlay + library/timeline smoothness + upgrade test).
- [ ] Linux: no recurring password prompts incl. after restart (portal restore tokens: `research/PORTAL_RESTORE_TOKENS.md`; needs authorised tests).
- [ ] Core real integration (supervisor + IPC + gsr-adapter), Windows engine host, Windows validation kit, game benchmarks (`BENCH_GAMES_PLAN.md`, needs owner "go").
- [x] CI: public validation mirror `ci/0.4.0-unified` + `unified-ci.yml` (Linux shared, Windows 2022/2025, libobs load probe, ui-slint compile/link, overlay selftest); first all-green run 2026-12-07 (see STATUS ledger). Windows compatibility itself is NOT claimed.
- [x] Windows (CI-verified, see STATUS ledger): named-pipe/ACL Core IPC, Core supervisor with Job Object (no orphans, restart, single instance), C# EngineHost skeleton + protocol + OS capability rules (Win10 mixed-audio fallback) + real libobs init/shutdown cycles, FFmpeg 9.1 lock file.
- [ ] Windows next: extract the real graph/replay engine behind the host (needs CI as compiler; no dotnet locally), replay lifecycle, preview/overlay transport, WPF client -> Core switch, FFmpeg hardware-encoder checks and cross-user pipe test on real machines (kit).
- [x] Linux/Core: `core serve --backend gsr` (fake-GSR tested; the real run stays owner-gated), `shadowless-client` crate, `shadowless-app` (Slint) driven by the Core.
- [ ] App: libmpv playback behind a feature, settings/audio pages, overlay process wiring, migrate remaining existing features (see FEATURE_MATRIX).
- [ ] Hand-merge of `docs/platform-linux/*` into root docs; SPDX/licence commit.

## Proposed delivery order

1. Finish and validate the immediate distribution work.
2. Check existing behavior in both branches; finish game-folder organization on Windows.
3. Fix reproducible laptop/overlay issues, then refresh the UI.
4. Validate concurrent clipping/recording and audio separation on real hardware; test the
   input overlay on a real desktop before designing KPS or the Windows port.

Public visibility and release publication remain separate owner decisions.

## Platform logs

The dated sections below are implementation logs for one platform. They record the
evidence and verification limits behind the statuses above.

## Windows appearance update — 2026-11-16

- [x] ~~Support validated #RRGGBB accents alongside the existing five presets.~~ Edits remain staged; invalid values block Done, Cancel discards edits, and accent-only changes do not restart capture.
- [x] ~~Keep custom-accent text, icons and focus states readable on dark surfaces.~~ Literal colors remain on filled controls, with automatic contrasting foregrounds; preset colors and packaged icon assets are retained.
- [ ] Run the new custom-accent WPF QA and visually verify settings and the editor on Windows. The current Linux environment lacks .NET and PowerShell; static XML/localization checks do not establish a passing Windows build.
- [ ] Validate laptop capture with Auto and denied/unavailable borderless access on Windows 11. The local backend-selection fix retains explicit DXGI compatibility mode; real hybrid-GPU capture remains unverified.

Linux editor waveform readability, lighter borders and sidebar navigation are
being updated independently on the Linux branch. Its reported Plasma settings
scroll crash remains under investigation, without a speculative fix.

## Recording, audio and Discord follow-up — 2026-11-16

- [x] ~~Implement Windows replay saves during continuous recording using shared encoders.~~ In the OBS engine only; the native engine does not have it yet. Native lifecycle and WPF control QA added; actual Windows execution remains pending.
- [x] ~~Add Windows recording Pause/Resume and retain the same recording file.~~ Pause also pauses shared replay capture; clip saves are disabled until resume. Forced/failed finalization is reported as an error.
- [x] ~~Implement basic Discord Rich Presence on both platform branches.~~ Uses public Application ID `1571906955054948393` and sends capture state, a recognized game name and public artwork through local IPC, without a timer or periodic unchanged updates. Client absence does not block capture. Protocol fixtures exist; real Discord verification is pending.
- [ ] Run Windows Release build, `--recording-replay`, `--recording-controls`, and `tools/DiscordPresenceQa` on a supported host. The current environment lacks .NET and PowerShell.

Linux adds explicit PC/Game/Music/Microphone routing for new captures and
standalone recording pause. Pause during simultaneous replay/recording is not
supported by the bundled GSR engine. Old mixed/two-track clips are preserved.

## Windows presence and button refresh — 2026-11-16

- [x] ~~Limit Windows Discord presence to active capture of a recognized game.~~
  Stopped, paused and unrecognized capture clears activity and disconnects.
  There is no idle activity or elapsed timer. Updates wake on changes, coalesce
  and suppress unchanged payloads; an absent Discord client never blocks capture.
- [x] ~~Add an enabled-by-default, persisted Windows Discord presence setting.~~
  Done applies the staged preference immediately: disabling clears/disconnects
  and cancels connection retries; enabling re-evaluates capture. All 11 language
  dictionaries include the label and explanation.
- [x] ~~Make a restrained Windows shared-button refresh.~~ Accent, subtle and
  icon buttons gain press/focus feedback and consistent disabled states while
  preserving custom accents, layout and Shadowless styling. No new animations,
  effects or continuously running UI work are introduced.
- [x] ~~Refresh safe Windows dashboard icons with vector Path data.~~ Library
  refresh replaces a font glyph; close buttons share existing close geometry.
- [ ] Complete the cross-platform UI/icon refresh. This pass changes only the
  Windows shared buttons and the safe icons above; packaged branding and other
  icons are retained. The shared Medium changes remain open.
- [ ] Reproduce specific laptop/overlay runtime issues on Windows. The scoped
  implementation follow-up below does not establish hardware validation.
- [ ] Run the Windows Release build, Discord protocol fixtures, real Discord
  stop/pause/recognition/disable checks and visual/localized WPF checks. This host
  has neither .NET nor PowerShell. Static XML, localization parity and source
  review are the available validation; they do not establish runtime success.

## Windows medium follow-up — 2026-11-16

- [x] ~~Replace remaining decorative notification/help/layer-action glyphs with
  bundled vectors using one rounded stroke style.~~ Branding, accents and
  shortcut key legends are retained; the shared cross-platform item stays open.
- [x] ~~Reduce overlay background work and improve layer settings.~~ Hidden or
  minimized editors stop preview polling; normal capture status no longer
  rotates continuously. Unchanged native placement and opacity allocations are
  skipped. Settings writes debounce; position sliders stay live, percentage
  readouts stay visible, and unavailable layer-order actions disable.
- [x] ~~Audit Windows adapter/output selection and add a guarded fallback.~~
  Canvas/source share a monitor snapshot. Native DXGI enumeration matches its
  HMONITOR to the output-owning adapter. Confirmed cross-adapter DXGI requests
  fall back to preflight-ready WGC or OBS Auto without changing saved settings.
  Unknown ownership (including an older bridge) preserves selection and logs
  the limitation. Selection/fallback diagnostics add no frame polling/readback.
- [ ] Black laptop recordings are **not verified fixed**. Test native bridge
  enumeration, Auto/DXGI, denied borderless permission, internal/external displays,
  both GPU preferences, monitor unplug/replug and real Game Capture on Windows.
- Validation here: 20 XAML files parse, 50 icon resource references resolve,
  all 11 localization key sets match, and 119 extracted existing source-regex
  assertions pass using Python; `git diff --check` passes. These are static
  checks, not PowerShell script or runtime test execution.
- Pending: Release build, `tools/CaptureSelectionQa` (10 portable policy cases),
  `tools/CaptureOverlayQa -- --unit`, notification accent QA and existing Windows
  regressions. Neither .NET nor PowerShell exists here; build/context commands
  and the portable fixture attempt return command-not-found. Visual/localized
  WPF checks and recording/overlay CPU/GPU overhead measurements remain unrun.

Files: shared theme and notification/editor XAML/code; indicator and OBS overlay
code; OBS engine, GPU helper, native bridge and new capture policy; capture and
accent QA plus portable CaptureSelectionQa; UI/capture guidance and this roadmap.
All changes stay local to the Windows worktree, uncommitted and unpublished.

## 0.4.0 unified (dev line, 2026-12-08)
- [x] Core + Slint app + resident overlay on Linux, real GSR/portal capture verified on Hyprland (dev bundle)
- [x] Core-owned settings and library; libmpv player behind `mpv`
- [x] Windows Core adapter for the C# host (CI-verified with the fake engine)
- [ ] Windows: real OBS replay through Core (kit run), Slint app on Windows, WPF switch behind a flag; WPF kept as fallback until parity
- [ ] Parity migration from `docs/migration/FEATURE_MATRIX.md` (rows 2-22), one DUO batch per group; nothing removed
- [ ] Licence obligations (FFmpeg 9.1 corresponding source, Store build) before any distribution, not before local tests

## Scheduled after 0.4.0 (owner decisions, 2026-12-11)
- **0.4.1: remove `apps/shadowless-app/src/ui_state.rs`.** Do not restore the old editor layouts.
  - Checked at 23604ae: no consumer (only `mod ui_state;` in `main.rs`).
  - No migration duty: 0.3 never wrote `editor-layout`, and 0.4 dev builds wrote it only under the dev config dir.
    A stale file left behind is harmless and may be ignored.
- **0.4.1: producer-side path quoting** for every first-party log line. The 0.4.0 export is fail-closed (a7b64f7), so
  this restores detail rather than closing a leak.
- **0.4.2: idle wake-ups.** App io poll (30 ms, `worker.rs:12`), player pump (100 ms), and Core's 50 ms shutdown-flag
  wait. Baseline to beat: `docs/perf/BASELINE_IDLE_20261211.md` (unified 0.133 % idle CPU, PSS 261.6 MB vs legacy
  about 0 % and 330.1 MB). Keep that file unchanged as the reference, and re-measure with `tools/dev/bench-idle.sh`.
- **0.4.2: engine context switches during capture.** Unified engine 318/s vs legacy 71/s at equal CPU
  (`docs/perf/CAPTURE_BENCH_20261211.md`). Measure with `tools/dev/bench-lab` before changing anything.

## 0.1.2 and 0.1.3 on Windows (owner decisions, 2027-01-02)
Work starts on a new branch, only after 0.1.1 is validated and published and `release/v0.1.1` is closed.

**0.1.2: MKV recording and quick Windows parity**
- [ ] Feasibility test of MKV through `libavformat` (see `HANDOFF.md`). The items below that need MKV depend on it.
  If it fails, the fallback is a small Matroska writer of our own in Rust.
- [ ] MKV for recordings and replay saves, with the FFmpeg 9.1 LGPL shared DLLs already in the package and a minimal
  FFI of our own. MP4 stays available, and is used if the DLLs cannot be loaded.
  - Encode AAC before the replay buffer. Today the buffer holds PCM and the MP4 writer encodes it.
  - Name the current tracks, and repair duration and index at startup after an unexpected exit.
- [ ] HEVC in recordings. Today it works only in Instant Replay, because Media Foundation refuses it in fragmented MP4.
- [ ] Input sensitivity for the microphone (Linux has it; the native Windows engine has no gate).
- [ ] Pause and resume a recording. The native engine reports `pause: false`; the Pause/Resume in the 2026-11-16 log
  above belonged to the earlier Windows engine.
- [ ] Small robustness ideas from `kleo6647/Crust` (MIT: keep its notice if code is copied). Compare with what
  `engine-win` already does before adding anything:
  - Audio packets with timestamps in the future, silence and gaps after sleep.
  - Detection of an encoder that accepts frames and returns none, and of a frozen picture.

**0.1.3: one track per application and mixer**
- [ ] Capture audio by process tree (Crust's `audio.rs` is a reference), with sources that start and stop mid-recording.
- [ ] Settings and contracts for N sources.
- [ ] Editor mixer with name, volume and mute for each track.

**Later:** AV1 (the Windows engine does not encode it yet) and Opus as an option. AAC stays the default: the codec list
of DaVinci Resolve 21.1 shows Opus only for MOV and MP4.
