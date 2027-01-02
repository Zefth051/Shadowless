# Changelog

All notable user-facing changes are documented here.

## [Unreleased]

## [0.1.1] - 2027-01-02

### Added

- **Noise suppression (Windows):** **Settings > Audio** can remove steady background noise from the microphone. It is off by default.
- **Call audio (Windows):** voice chat that plays on the communications device of Windows is recorded with the PC audio. Turn it off in **Settings > Audio** if a virtual mixer such as Sonar causes an echo.

### Improved

- **One track by default:** new installs record the PC and the microphone on one track, because Discord and most media players only play track 1. A saved choice does not change.
- **Noise suppression:** one switch instead of three choices.
- **Settings (Windows):** options that do nothing on Windows are hidden. HEVC is one of them, because recordings are H.264 there for now. It stays visible if it was already chosen, and replays keep using it.
- **Support report (Windows):** it has the Windows build, graphics adapters, capture method, error codes, and audio formats and levels, without names of devices or personal paths.
- **Yellow border (Windows):** when Windows keeps its border around the capture, **Settings > Video** says why and what to do.
- **Microphone (Windows):** a notification says when it cannot be opened, instead of recording silence without a word.
- **Sounds:** capture changes and errors have a quiet sound too, for games in exclusive fullscreen that hide every notification. The switch is in **Settings > Appearance**.
- **Diagnostics:** the log shows the graphics adapter, the capture method, the Windows build, and how many frames were captured, encoded and dropped.

### Fixed

- **Single track (Windows):** the option mixes the PC and the microphone into one track, with their levels and mutes, and without clipping. It used to record two tracks.
- **Broken clips (Windows):** a clip appears only when it is complete, so a crash while saving leaves no broken file.
- **Choppy clips in demanding games (Windows):** clips keep their frame rate when the game uses all of the GPU, and saving one no longer pauses the capture.
- **Capture error `0x887A0004` (Windows):** when Windows refuses Desktop Duplication, Shadowless captures with Windows Graphics Capture instead.
- **End of a clip (Windows):** a clip keeps its sound and picture up to the moment you save it. The last 0.03 to 0.2 seconds of sound used to be missing.
- **Open folder (Windows):** it works with file managers other than Explorer.
- **Indicator and notifications (Windows):** they return to the top as soon as a borderless game comes to the front.
- **Anti-cheat windows (Windows):** the indicator no longer blinks by going back above the start screen of an anti-cheat such as EA Javelin. It stays below.
- **Opening over a game (Windows):** Shadowless takes the keyboard focus with the normal Windows permission only, and no longer joins the input of the game.
- **Installer (Windows):** updating and uninstalling close Shadowless first, and uninstalling removes its launch at login. If you cancel the uninstall, Shadowless stays open.

## [0.1.0] - 2027-01-01

Windows gets Shadowless's own recording engine, without OBS or .NET. Linux uses far less memory during Instant Replay.

### Added

- **Native Windows engine:** Instant Replay and Recording use Windows Graphics Capture or DXGI with the encoder of your GPU.
- **Recording resolution:** record at the screen's resolution or at a smaller one.
- **Narrow displays:** 4:3, 5:4 and 16:10 screens fill a 16:9 video instead of getting black bars.
- **Live audio changes:** levels, mute and devices change while recording, without restarting it.
- **Clip names:** clips take the name of the game.

### Improved

- **Safer recordings:** a recording is written while it happens, so a crash or power cut no longer loses all of it.
- **Less memory:** the window's process closes after two minutes hidden in the tray.
- **Linux shortcut:** the overlay opens with `Alt+X`, because `Alt+Z` belongs to the NVIDIA App. A shortcut you already chose is kept.
- **Settings:** only the options the engine really applies are shown.
- **Installer:** new design.

### Fixed

- **Linux memory use:** Instant Replay keeps its buffer on disk by default instead of in RAM, so memory no longer grows with the length and bitrate of the replay. **Settings > Video** still offers RAM.
- **Quick Editor:** audio added in Compose and volume changes now reach the exported video.
- **Instant Replay:** it survives display mode changes and a lost graphics device.
- **Audio devices:** devices that are missing, busy or just unplugged no longer stop a recording.
- **Replace original:** a clip can be replaced while it is open in the editor.

## [0.3.4] - 2026-11-17

### Fixed

- **Capture failed to start on Windows 10 after updating to 0.3.3:** Saved Advanced audio routing or separate audio tracks need per-application capture, which 0.3.3 limits to Windows build 20348 or newer. Instead of failing, Shadowless now captures mixed audio, shows a non-blocking notice, and keeps your saved audio settings so they apply again on a capable system. Instant Replay and Recording are not blocked.
- **Recovery messages show the real cause:** When capture cannot start, the retry notice now reports the startup error instead of the generic "Recording module stopped."
- **Settings:** A saved Advanced audio choice no longer prevents saving other settings on Windows builds that cannot route audio per application.

### Improved

- **Better diagnostics:** the capture log line now records the Windows build, the audio routing mode and whether the mixed-audio fallback is active, so a startup problem can be understood from `log.txt`.

### Verification status

- **Checked by Windows CI** (windows-2022, build 20348): Release build, full analyzers and the process-audio QA, including simulated Windows 10 (build 19045) and Windows 11 (build 22631) audio-routing cases. CI cannot run on a real Windows 10 PC.
- **Confirmed regression:** a Windows 10 22H2 (build 19045) PC with an NVIDIA RTX 2060 worked on 0.3.2 and failed to start capture on 0.3.3 with `AdvancedProcessAudioUnavailableException` ("Application audio routing requires Windows build 20348 or later").
- **Needs testing on real Windows 10 and Windows 11 before this is published:** that PC upgrading 0.3.3 to this build with its saved audio settings; Instant Replay and Recording producing clips with mixed audio and the notice appearing once; the saved audio mode unchanged afterwards; Windows 11 per-application routing unchanged and without the notice.

## [0.3.3] - 2026-11-17

### Added

- **Pause/Resume hotkey:** A configurable shortcut (Ctrl+Shift+F8 by default) pauses and resumes a standalone recording. It is validated so it cannot duplicate another shortcut.
- **Dashboard action menus:** The Instant Clip tile opens a menu to enable or disable it and to save a clip. The recording tile opens a menu to start, pause, resume or stop. Both outputs can run together; Instant Clip can be released and recreated while a recording continues.
- **System audio track in advanced mode:** "System + selected apps" records all audio except the selected applications on the first unused track (1-6), with its own saved volume and mute. If all six tracks are taken you get a clear error instead of a silent override.

### Improved

- **Microphone fallback:** If the selected microphone is missing, Shadowless uses the current default input and returns to your preferred device when it reappears, without changing the saved preference.
- **Settings reachable beneath notifications:** Overlay notifications are now fully click-through at both the native and WPF level, so the Settings button can always be used, including right after turning Instant Clip off.
- The replay control is now named "Instant Clip" across the interface.

### Fixed

- **Replay folders for reserved Windows names:** Game folder names such as `CON.notes` or `NUL.game` are reserved by Windows even with an extension; they now fall back to `Game` instead of failing to create the folder.

### Changed

- Per-application audio routing now requires Windows build 20348 or newer (Windows 11 or Windows Server 2022). Older builds keep mixed device audio and report routing as unavailable.

### Verification status

- **Added to Windows CI (this release):** Discord presence protocol QA, process audio foundation model QA, automatic capture policy QA and the fullscreen input/overlay QA now run on windows-2022, together with the existing build, analyzers and replay folder routing checks. All of them passed on branch rc/windows-0.3.3 (run 44144175222); wiring them also exposed and fixed a compile error in the QA project.

- **Checked by Windows CI** (windows-2022, run 44115108863): Release build, full analyzers, GPU capability model, replay folder routing, localization dictionaries and dashboard layout, and the distribution and update policy checks. This shows the code builds and the static checks pass; it does not exercise the UI or audio.
- **Needs testing on Windows 11:** the pause hotkey, both dashboard menus (including keyboard navigation) and running Instant Clip with a recording at the same time; the System track (play tones from two selected apps and one unselected app, in replay clips and recordings, with AAC and Opus, plus app restarts and all six tracks occupied); microphone fallback and its live restore; and entering Settings right after turning Instant Clip off. The cause of that delay was identified by code analysis only.

## [0.3.2] - 2026-11-16

### Added

- **Clip saves while recording:** Save replay clips during continuous recording using shared encoders.
- **Pause/Resume** for standalone recording, keeping the same file; pause also pauses shared replay capture.
- **Discord Rich Presence** (basic): capture state and the detected game name.
- **Custom accents:** Validated #RRGGBB accents alongside the presets, with readable text, icons and focus states.

### Improved

- Refreshed dashboard, capture overlay editor, notifications and settings styling.

### Known limitations

- This update was prepared without a Windows host; build, recording lifecycle, Discord presence and hybrid-GPU capture still need validation on Windows 11.

## [0.3.1] - 2026-11-12

### Improved

- **Distribution notices:** Include verified upstream license and copyright texts with the packaged runtime, with provenance records for the selected dependency builds.

### Upgrade notes

- Builds with the updater disabled need one manual installation of an enabled build. Later final Windows releases can be downloaded and installed from inside Shadowless.

### Known limitations

- Public distribution depends on the exact source and notice materials recorded in the release preflight. Native GPU capture and a complete update through two published releases remain unverified.

## [0.3.0] - 2026-11-12

### Added

- **Replay on launch:** Choose whether Instant Replay starts whenever Shadowless opens, independently of the option to launch Shadowless when signing in to Windows.

### Improved

- **Public updates:** New Release builds include the updater, ready to discover future public Windows releases without reinstalling merely because the repository becomes public. Only published final releases are offered; drafts, pre-releases and Linux packages are excluded.

### Upgrade notes

- Install this version manually when upgrading from a private build with updates disabled. Existing draft binaries do not gain an updater when repository visibility changes.
- Automatic replay startup now requires enabling **Start Instant Replay when Shadowless launches** in Settings. The previous session's replay state no longer decides whether capture starts on a normal launch. Capture-recovery restarts retain their running state.

### Known limitations

- This candidate is uploaded as a private validation draft. Full in-app upgrades between published releases and capture on native Windows GPUs remain unverified; installer/update-policy tests cover a narrower scope.
- The inherited Windows screenshots do not show this build. Fresh screenshots and the hardware showcase remain pending.

## [0.2.4] - 2026-09-23

### Added

- **Player and editor together:** Open a replay once to play it, browse other clips, choose a trim range and audio tracks, and save a copy or overwrite the original. The timeline, waveforms, and export actions stay available in the player.
- **Export settings:** Choose output format, resolution, video codec, bitrate, and audio codec from the player when exporting a clip.

### Improved

- **Clip browsing:** The recent-replay list loads and updates more responsively, with clearer active-clip highlighting and previous/next navigation.
- **Desktop capture:** Windows Graphics Capture preparation and monitor-source selection improve capture behavior on supported Windows systems.
- **Media tools:** Updated FFmpeg and libmpv runtimes improve compatibility with demanding recordings; the application now uses .NET 10.
- **Accent icons:** Window and shortcut icons follow the selected accent color.

### Fixed

- Fixed player controls and trim actions being separated across two windows.
- Fixed several export format and audio-codec combinations that previously produced invalid output.

### Known limitations

- The original native crash reported for some AV1 clips has not been reproduced. Those clips may still show playback errors in libmpv; FFmpeg decoding alone does not establish a crash fix.

## [0.2.3] - 2026-09-06

### Added

- **Continuous recording:** Switch between Instant Replay and Recording from the main dashboard. Recording mode writes a normal continuous file, keeps automatic game detection, and hides replay-only buffer controls.
- **Replay library controls:** Filter clips by game or capture mode, select several clips, and move a selection to the Recycle Bin after one confirmation.
- **Accent themes:** Choose mint, blue, violet, rose, or amber and use the selected accent consistently across Captail and its recording indicator.
- **Extended hotkeys:** Bind F13-F24 keys from keyboards and macro layers, including while a fullscreen application owns input.

### Improved

- **Replay player:** Resize the window, browse every saved clip in the sidebar, move between clips, delete clips, control volume with the wheel, slider, or keyboard, and use a true fullscreen view with auto-hiding controls.
- **Playback compatibility:** High-frame-rate HEVC and AV1 previews prefer D3D11 hardware decoding, drop late frames under load, fall back to a compatible preview proxy when needed, and mix every selected audio track for playback.
- **Capture fidelity:** Non-native game resolutions stretch to the configured canvas, and HDR Game Capture initializes explicit tone-mapping levels instead of producing black frames.
- **Capture recovery:** Captail can replace a hung capture process after graphics-device loss and rebuild the recording pipeline automatically.
- **Game-aware audio and folders:** Detected-game audio follows the active game across output devices, and a bundled game catalog gives per-game folders friendlier names.
- **Fullscreen feedback:** Save, recording, and recovery notifications follow the active monitor and keep their topmost position over fullscreen applications.
- **Safer settings changes:** Changing the replay folder or per-game organization no longer restarts active capture.
- **Borderless desktop capture:** Desktop capture uses the automatic OBS path, while the Microsoft Store package requests Windows borderless-capture capability.

### Fixed

- Fixed About-menu GitHub, bug-report, and feature-request links doing nothing in packaged and Portable builds.
- Fixed clip switching leaving the embedded player black or unresponsive.
- Fixed microphone and other selected tracks being silent during multi-track preview.
- Removed the light native line around the borderless player and reduced flicker while resizing it.
- Fixed Recording mode status text, game detection, notifications, tray actions, and output naming using Instant Replay wording or behavior.
- Fixed stretched 4:3 games being recorded as a small image in one corner of the output.

## [0.2.2] - 2026-08-25

### Added

- **Per-application audio routing:** Select individual running applications, assign each one to a recording track, and route the microphone independently. Available track count follows the selected audio format.
- **Useful process discovery:** The routing window keeps selected apps first, then shows applications currently producing audio and every other running process. Real application icons, search, process counts, and live level meters make sources easy to identify.
- **Main-window source controls:** Routed applications and microphone appear as compact source buttons that can be enabled or disabled without reopening Settings.

### Improved

- **Multi-track editing:** The clip editor now displays every audio track found in a replay, uses recorded routing metadata for useful labels, expands for larger track sets, and keeps footer metadata readable.
- **Application-audio recovery:** Routed capture sources recover after process exits or restarts without stopping the replay buffer.
- **Localized guidance:** Per-application routing includes concise contextual help in every supported interface language.

### Fixed

- Prevented Instant Replay shutdown from accessing a disposed tray icon and crashing.
- Restored the tray icon and replay-status indicator reliably after Windows startup.
- Corrected swapped or misleading audio-track labels in ordinary and per-application recordings.
- Prevented search text clipping and hover-animation flicker in the application routing window.
- Prevented the last audio track and editor actions from being clipped when a replay contains several tracks.

## [0.2.1] - 2026-08-21

### Added

- **Replay player:** Open a recent replay for immediate playback without entering edit mode, then continue into Trim when needed. The player supports seeking, fullscreen playback, keyboard controls, and temporary speed feedback from `0.25×` to `2×`.
- **Replay-off game reminder:** An optional notification warns once when Captail detects a game while Instant Replay is disabled. It never starts recording without user action.
- **Unsaved-settings guard:** Editing settings reveals a compact notice with Cancel and Done actions in the title bar. Close, `Alt+F4`, and `Esc` attempts keep the settings open and use a short shake to draw attention to pending changes.

### Improved

- **Lower Game Capture idle load:** When no plausible game is running, Captail releases the replay output and keeps only a low-rate detector active. The normal replay pipeline resumes automatically after a game is detected.
- **Cleaner secondary actions:** GitHub, bug reports, feature requests, and privacy information now live in one compact About menu while the version and update state remain directly visible.
- **Replay status indicator:** Removed the dark halo and made the indicator fully opaque for consistent contrast on bright backgrounds.

### Fixed

- Prevented Game Capture from treating unrelated fullscreen applications as games while waiting for a real game candidate.
- Generated unplated Microsoft Store taskbar icons at every required target size and added package validation so placeholder-sized icons cannot ship unnoticed.
- Prevented changed settings from being lost when the settings window is dismissed accidentally.

## [0.2.0] - 2026-08-14

### Added

- **Eleven interface languages:** Captail now supports English, Russian, Ukrainian, Simplified Chinese, Spanish, Brazilian Portuguese, German, French, Japanese, Korean, and Polish. First launch follows Windows when its language is supported, otherwise it uses English. Simplified Chinese was contributed by [@zhuyouyi](https://github.com/zhuyouyi).
- **Compact language menu:** The title-bar language control now opens a focused native-name selector instead of cycling through languages.
- **Display identification:** A button beside the monitor selector briefly shows each display number on the matching screen.
- **Built-in feedback links:** The footer now opens dedicated GitHub forms for sanitized bug reports and focused feature requests.

### Improved

- **Safer automatic game detection:** Desktop mode recognizes common fullscreen game installations even when Game Capture cannot produce usable frames. Captail keeps desktop video active and associates the replay with the detected game instead of losing coverage or filing it under an unrelated application.
- **More useful bug reports:** Captail can prefill version, package channel, Windows, GPU, driver, recording settings, and a short sanitized diagnostic excerpt. The complete local log, personal paths, identifiers, device names, and recorded content are not attached.
- **Localized layout checks:** Release validation now checks all language dictionaries, formatting placeholders, critical translations, and compact UI regions.

### Fixed

- Kept bottom-corner replay indicators above the Windows taskbar and clock by positioning them inside each monitor's working area.
- Prevented the indicator's position timer from repeatedly raising it above Snipping Tool and other newer topmost system overlays.
- Made the indicator visible in Windows screenshots while keeping it excluded from Captail replay recordings.
- Returned the indicator to the chosen physical screen corner after a game is detected, while retaining taskbar-safe placement on the desktop.
- Fixed clipped long labels and incorrect free-space wording in supported translations.

## [0.1.9] - 2026-08-11

### Added

- **Replay status indicator:** An optional, click-through indicator now shows when Instant Replay is active, recovering, unavailable, or has just saved a replay. It is enabled by default and can be placed in any screen corner.

### Improved

- The indicator stays out of Captail recordings where Windows capture protection is available and keeps its animation stable instead of restarting on repeated status updates.

### Fixed

- Prevented the Windows Graphics Capture border from appearing around the desktop on Windows 10. Desktop capture now prefers DXGI there, with WGC retained as a fallback for displays DXGI cannot access; Windows 11 continues to use WGC directly.

## [0.1.8] - 2026-08-06

### Improved

- **Reliable Microsoft Store updates:** Store installations now keep application state inside package-managed locations and stop capture cleanly during package updates or removal.
- **Cleaner uninstallation:** The regular installer now closes Captail before removal and deletes its application data after uninstalling.
- **Correct per-game replay folders:** Automatic capture now files replays under the game Captail actively selected, instead of an inactive application that still had an old capture hook.

### Fixed

- Prevented Microsoft Store builds from loading libobs media DLLs into the bundled FFmpeg tools, which could stop replay metadata, waveform, and trim operations before FFmpeg started.
- Added the Microsoft Visual C++ runtime dependency required by OBS and other native components on clean Windows installations.

## [0.1.7] - 2026-08-04

### Added

- **Fast embedded replay preview:** The clip editor now uses a hardware-accelerated built-in player with responsive seeking, simultaneous playback of selected audio tracks, fullscreen viewing, keyboard controls, and a fullscreen progress bar.
- **Clear loading states:** The replay library and clip preview now distinguish loading, empty, failed, and ready states instead of appearing blank while work is in progress.
- **Microsoft Store availability:** Captail can now be installed from Microsoft Store with Store-managed updates.

### Improved

- **Safer clip editing:** Saving and overwriting show a focused progress overlay, release the preview file before replacement, retry short Windows file-lock races, and keep temporary working files out of the replay library.
- **Automatic capture switching:** Desktop mode uses Game Capture only while the hooked game is producing video and remains the foreground application. Alt-tabbing returns recording to the desktop instead of leaving a stale game frame active.

### Fixed

- Fixed black or incorrectly cropped video in the clip editor while keeping fast hardware-accelerated playback.
- Fixed native video covering overwrite confirmation and saving overlays.
- Fixed non-game applications such as Telegram being selected as the active automatic capture source.
- Fixed closing Captail leaving its installation or Portable folder locked by a running game. Game Capture hooks now load from a validated per-user cache instead of the application directory.
- Fixed misaligned loading indicators and saving text in the replay library and clip editor.

## [0.1.6] - 2026-08-03

### Added

- Multi-track replays can now mix all enabled audio tracks into one playback-friendly track when saving or overwriting a trimmed clip. Video remains untouched; only audio is re-encoded.

### Fixed

- Settings selected in the window now remain visible when the recording pipeline rejects a change, making it possible to correct the failing option without re-entering resolution, audio, and other pending choices.
- NVIDIA HEVC encoding no longer requests B-frames, fixing encoder startup on hardware such as the GeForce GTX 1080 where HEVC B-frames are unsupported.

## [0.1.5] - 2026-08-02

### Fixed

- Update downloads now close their file handles before promoting verified packages or replacing an invalid cached package, preventing Windows file-lock errors during one-click updates.

### Upgrade notes

- Captail 0.1.3 and 0.1.4 cannot complete an in-app update because the bug is inside those installed versions. Download and run the 0.1.5 Setup EXE once; later in-app updates will work normally.

## [0.1.4] - 2026-08-02

### Added

- Replay library with every saved clip in a vertically scrollable list.
- Built-in clip editor with responsive video preview, a single trim range, separate system/game and microphone track controls, save-as-copy, and confirmed overwrite.
- Clip details showing estimated trimmed size, original size, resolution, frame rate, and codec.
- Automatic desktop-to-game capture switching, plus a game-only mode that leaves the desktop out of recordings.

### Changed

- Replay cards now reveal compact actions on hover instead of using a large edge glow.
- FFmpeg and FFplay are included with Captail, so clip preview and trimming need no separate download.

### Fixed

- Clean installations now receive the FFmpeg runtime required by the editor.
- Preview rendering keeps the complete frame visible instead of showing only its upper-left region.

## [0.1.3] - 2026-07-26

### Added

- Concise English and Russian help tooltips for replay, video, and audio settings.
- Dashboard footer with repository access, current version, and one-click updates for installed and Portable builds.

### Fixed

- Watchdog checks no longer mistake an in-progress pipeline startup for a stopped recording module.
- Consecutive replay saves now advance the rolling window so later clips contain only footage recorded since the previous save.
- Save controls and notifications now show the currently available replay duration instead of always showing the configured maximum.

## [0.1.2] - 2026-07-22

### Fixed

- Settings, audio-source changes, replay toggles, and replay saves no longer block the UI while libobs starts, stops, or writes a replay.
- Failed settings changes now roll back configuration, hotkeys, autostart state, and the recording pipeline instead of leaving Captail partially configured.
- Rapid pipeline operations are serialized to prevent save, restart, watchdog recovery, and shutdown races.
- Configuration writes are atomic and automatically recover from the last valid backup after a damaged file.
- Game Capture now uses the selected game's client size for source resolution and avoids an unnecessary scene-composition pass.
- Installer upgrades request a graceful Captail shutdown and uninstall removes its startup entry.

### Changed

- Moved libobs lifetime operations to a dedicated thread and reduced synchronous disk, device, process, and log work on the UI thread.
- Hardened native library loading, OBS runtime acquisition, dependency locking, installer downloads, and GitHub Actions against dependency substitution.
- Added automated capability, codec, recovery, and high-frame-rate Game Capture diagnostics.
- Validated AV1 Game Capture at 2560x1440 and 240 unique frames per second on an NVIDIA GeForce RTX 5070, including concurrent synthetic GPU load.

## [0.1.1] - 2026-07-21

### Fixed

- Saving a replay now shows a "Saving replay…" notification immediately; the "Replay saved" confirmation replaces it once the file is on disk, instead of appearing only after the write finished.
- Overlay notifications no longer let a previous notification's fade-out dismiss a newer notification that appeared during it.

### Changed

- Renamed remaining solution, project, namespace, icon, and native bridge identifiers to Captail.
- Added a real interface screenshot and an OBS Replay Buffer comparison to the README.
- Standardized repository comments and diagnostic messages in English.

## [0.1.0] - 2026-07-20

First public preview.

### Added

- Desktop and selected-game capture through libobs.
- AV1, HEVC, and H.264 hardware encoder detection.
- 30–240 FPS and source/720p/1080p/1440p/4K output options.
- System or game audio, microphone, volume controls, boost, and separate tracks.
- Rolling replay buffer with duration and size limits.
- Save and replay-toggle global hotkeys.
- Watchdog recovery for stopped or stalled recording pipelines.
- Tray controls, double-click restore, startup integration, and overlay notifications.
- English interface with live Russian language switching.

### Known limitations

- First public preview; hardware-specific bugs are expected.
- NVIDIA RTX 40 and RTX 50 series are tested. Other GPU families need public testing.
- Release binaries are not Authenticode-signed.
