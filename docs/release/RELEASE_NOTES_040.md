# Shadowless 0.4.0

Instant Replay can keep running after you close the Shadowless window. The new interface combines the dashboard overlay, clip library, Media Player, Quick Editor and settings.

On first start, Shadowless imports compatible 0.3 settings, including shortcuts, audio choices and your save folder. Your clips stay where they are, and the original 0.3 settings file is left untouched, so you can go back to 0.3. See `INSTALL.md`.

## Audio recording

Shadowless 0.4.0 records **PC** and **Microphone** on separate tracks when both sources are enabled. Choose output and input devices, adjust their levels, and mute the mic independently.

Single, Groups, Individual and app exclusions are deferred to 0.4.1. Your saved choices are kept. Before capture, Shadowless lists any explicitly excluded apps that will be heard on PC and asks you to confirm once for that list. Existing multitrack clips still work in playback and the Quick Editor.

## Windows

- **Requirements.** Windows 10 22H2 or Windows 11 x64, plus the Microsoft Visual C++ 2015-2022 Redistributable (x64), 14.44 or later.
  - When the runtime is missing, Setup offers to download it from Microsoft and verifies Microsoft's signature before installing it.
  - The portable `Shadowless.exe` explains what to install if the runtime is missing.
  - Shadowless does not ship Microsoft's DLLs itself.
- **Audio.** OBS uses WASAPI desktop loopback and microphone input on Windows 10 and 11. With System default selected, PC follows the Windows default playback device.
- **Continuous recording.** Start a standalone recording and pause or resume it as needed. On supported setups, you can record while Instant Replay keeps running, and save replay clips during the recording.
- **Videos folder.** Shadowless follows your Windows Videos folder, including when it has been moved. A save folder you chose yourself still takes precedence.
- **Upgrading.** Setup reuses the existing install folder and removes known 0.3 program files and matching old shortcuts. If you installed 0.3 with Setup, upgrade with 0.4.0 Setup.
  - Quit 0.3 from the tray first. A running 0.3 blocks 0.4 from starting.
  - If you switch to the portable ZIP while 0.3 is still installed, the 0.3 uninstaller can later remove the settings both versions use.
- **Microsoft Store.** The Store build stays on 0.3 for now.

## Linux

- **Desktop portal capture.** Capture goes through the desktop portal. The old direct capture path and its permissions helper are gone, so capture no longer asks for an administrator password, even after a restart.
- **Audio.** GSR records the output device and microphone directly. With System default selected, PC follows the PipeWire default output.
- **Launch at login.** Shadowless uses the same XDG autostart entry as 0.3 (`~/.config/autostart/io.github.zefth051.Shadowless.desktop`). It never edits your compositor configuration.
- **Built-in playback.** The AppImage includes libmpv, so you do not need to install `mpv`.
- **Hyprland users.** Older versions may have added a block between `-- BEGIN SHADOWLESS AUTOSTART` and `-- END SHADOWLESS AUTOSTART`. If your session already runs XDG autostart entries, as UWSM does, you can remove that block. If you leave it, the second launch hands over to the first.

## Known limitations

- **In-app updates are disabled in 0.4.0.** 0.3 installations are offered this release by their own updater, but updates from 0.4.0 onwards are manual until signed update manifests are available.
- **Windows clip playback needs the Vulkan loader.** Clip playback inside the app needs `vulkan-1.dll`, which GPU drivers install. Without it, Shadowless still records and saves, and the player shows "Playback is unavailable".
- **Pause and resume** work for standalone recordings only. Windows cannot add markers to new recordings. Existing clips with chapters remain readable.
- **Quick Editor.** A cut that starts partway through a long MKV clip is blocked. The default MP4 format supports these cuts.
- **Migration.** Some 0.3 settings are recorded but not applied: capture layers, idle compression, continuous-recording preferences and scene settings. If a crash interrupts migration and Shadowless reports that nothing carried over, restart it to retry.
- **English-only text.** Notification style and size labels are still in English.
- **Library scope.** The library looks for clips in the selected save folder and one game-folder level below it.
- **Window does not open after a crash.** If the window fails to open after a startup crash, run `Shadowless --quit` and start Shadowless again.

## Verify your download

Check each file against `SHA256SUMS.txt` from the same release:
- **Linux:** `sha256sum -c SHA256SUMS.txt`.
- **Windows:** `Get-FileHash <file> -Algorithm SHA256`, then compare the result with the matching entry.

## Source code

The complete corresponding source for these binaries is attached to this release:
- the common archive (project, engine and licence texts);
- one archive per platform (bundled libraries, build recipes and instructions);
- the checksums of all of them.

Developed with AI assistance from Anthropic Claude and OpenAI Codex. Shadowless is derived from Captail by FaulMit and keeps its GPL-2.0-or-later attribution. Third-party notices are in `licenses/` and `THIRD_PARTY_NOTICES.md` inside each package.
