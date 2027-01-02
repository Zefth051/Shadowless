<p align="center">
  <img src="docs/banner.svg" alt="Shadowless — Instant replay that stays on." width="920">
</p>

<p align="center">
  <strong>Save the moment after it happens.</strong><br>
  Open-source instant replay, recording and quick editing for Windows and Linux. No account, no cloud, no telemetry.
</p>

<p align="center">
  <a href="https://github.com/Zefth051/Shadowless/releases/latest"><img src="https://img.shields.io/github/v/release/Zefth051/Shadowless?sort=semver&label=latest%20release&color=b69af7" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20%26%20Linux-b69af7" alt="Windows and Linux">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--2.0--or--later-b69af7" alt="GPL-2.0-or-later"></a>
</p>

## Download

<p align="center">
  <a href="https://github.com/Zefth051/Shadowless/releases/download/v0.1.0/Shadowless-0.1.0-Setup-win-x64.exe"><img src="docs/readme-download.svg" alt="Download Shadowless for Windows" width="286"></a>
  <a href="https://github.com/Zefth051/Shadowless/releases/download/v0.1.0/Shadowless-0.1.0-linux-x86_64.AppImage"><img src="docs/readme-download-linux.svg" alt="Download Shadowless for Linux" width="286"></a>
</p>

| System | File | Needs |
| --- | --- | --- |
| **Windows 10 / 11** (recommended) | [Setup](https://github.com/Zefth051/Shadowless/releases/download/v0.1.0/Shadowless-0.1.0-Setup-win-x64.exe) | x64, Windows 10 2004 or newer, GPU with H.264 or HEVC encoding |
| **Windows 10 / 11**, no install | [Portable ZIP](https://github.com/Zefth051/Shadowless/releases/download/v0.1.0/Shadowless-0.1.0-Portable-win-x64.zip) | Same, plus the [Visual C++ Redistributable](https://aka.ms/vc14/vc_redist.x64.exe) |
| **Linux** | [AppImage](https://github.com/Zefth051/Shadowless/releases/download/v0.1.0/Shadowless-0.1.0-linux-x86_64.AppImage) | x86_64, Wayland (Hyprland or Plasma 6), PipeWire, FFmpeg, an up-to-date distribution |

[Release notes](https://github.com/Zefth051/Shadowless/releases/tag/v0.1.0) · [SHA-256 checksums](https://github.com/Zefth051/Shadowless/releases/download/v0.1.0/SHA256SUMS.txt)

**First clip:** start Shadowless, press `Alt+X`, turn on **Instant Clip**, and press `Ctrl+Shift+F10` when something good happens.

## Features

| | |
| --- | --- |
| **Instant Replay** | Keeps the last moments ready and saves them with one shortcut. It survives resolution changes and Alt+Tab. |
| **Low-overhead capture** | The GPU does the encoding. Windows uses a native DXGI / Windows Graphics Capture engine; Linux uses GPU Screen Recorder. |
| **Multi-track audio** | PC and microphone on separate tracks, with levels, mute and devices you can change while recording. |
| **Quick Edit and Compose** | Trim a clip, mix each track, add audio, and export separate tracks or one mix. |
| **10,000+ games** | Detects the game you play, names the clip after it and files it in its own folder. |
| **Light when idle** | The window's process closes after two minutes hidden. Written in Rust and Slint, without Electron. |

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/screenshots/dashboard.webp" alt="Overlay dashboard with Instant Clip, Recording and recent replays"></td>
    <td width="50%"><img src="docs/screenshots/editor.webp" alt="Quick Editor with the audio mixer and the timeline"></td>
  </tr>
  <tr>
    <td align="center"><sub>Dashboard</sub></td>
    <td align="center"><sub>Quick Editor</sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/library.webp" alt="Clip library grouped by game"></td>
    <td width="50%"><img src="docs/screenshots/settings-audio.webp" alt="Audio settings on Linux"></td>
  </tr>
  <tr>
    <td align="center"><sub>Clips by game</sub></td>
    <td align="center"><sub>Audio settings (Linux)</sub></td>
  </tr>
</table>

## Next

- Audio per application on Windows
- Microphone noise suppression on Windows (Linux already has DeepFilterNet3)
- MKV and AV1 recording on Windows
- Signed installers, Flatpak and AUR packages

## Build, contribute, license

[Contributing](.github/CONTRIBUTING.md) · [Build and release](docs/RELEASING.md) · [Privacy](docs/PRIVACY.md) · [Report a security problem](.github/SECURITY.md)

Shadowless is [GPL-2.0-or-later](LICENSE). It includes FFmpeg under the LGPL and other components listed in the [third-party notices](THIRD_PARTY_NOTICES.md).
