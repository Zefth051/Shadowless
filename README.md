<p align="center">
  <img src="docs/banner.svg" alt="Shadowless — Instant replay that stays on." width="920">
</p>

<p align="center">
  <a href="https://github.com/Zefth051/Shadowless/releases"><img src="https://img.shields.io/github/v/release/Zefth051/Shadowless?include_prereleases&sort=semver&color=b69af7" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--2.0--or--later-b69af7" alt="GPL-2.0-or-later"></a>
  <img src="https://img.shields.io/badge/platform-Windows%20%26%20Linux-b69af7" alt="Windows & Linux">
</p>

<p align="center">
  <strong>Save what just happened.</strong><br>
  Lightweight, open-source instant replay for Windows and Linux — built to stay recording.
</p>

<p align="center">
  <a href="https://github.com/Zefth051/Shadowless/releases/download/v0.1.0/Shadowless-0.1.0-Setup-win-x64.exe"><img src="docs/readme-download.svg" alt="Download Shadowless for Windows" width="286"></a>
  <a href="https://github.com/Zefth051/Shadowless/releases/download/v0.1.0/Shadowless-0.1.0-linux-x86_64.AppImage"><img src="docs/readme-download-linux.svg" alt="Download Shadowless for Linux" width="286"></a>
</p>

<p align="center">
  <sub>
    <a href="https://github.com/Zefth051/Shadowless/releases/download/v0.1.0/Shadowless-0.1.0-Portable-win-x64.zip">Windows Portable (.zip)</a>
    &nbsp;·&nbsp;
    <a href="https://github.com/Zefth051/Shadowless/releases">All releases</a>
    &nbsp;·&nbsp;
    <a href="https://github.com/Zefth051/Shadowless/releases/download/v0.1.0/SHA256SUMS.txt">SHA-256</a>
  </sub>
</p>

---

## Visual Showcase

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/screenshots/dashboard.webp" alt="Shadowless Overlay Dashboard" width="100%"><br>
      <sub><strong>Overlay Dashboard</strong> — Instant Clip & Recording tiles with Recent replays.</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/screenshots/editor.webp" alt="Shadowless Quick Editor and Audio Mixer" width="100%"><br>
      <sub><strong>Quick Editor</strong> — Fast frame-accurate trimming with a live 2-card multi-track Audio Mixer.</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <img src="docs/screenshots/library.webp" alt="Shadowless Clips Library organized by game" width="100%"><br>
      <sub><strong>Clips Library</strong> — Clean automatic organization grouped by detected game.</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/screenshots/settings-audio.webp" alt="Shadowless Audio Settings with Noise Suppression" width="100%"><br>
      <sub><strong>Audio Settings</strong> — One-toggle AI noise suppression and automatic input sensitivity meter.</sub>
    </td>
  </tr>
</table>

---

## Why Shadowless?

- **Always-on Instant Replay (`Alt+Z`)** — Low-overhead hardware encoding powered by `gpu-screen-recorder` on Linux (Wayland / X11) and Shadowless's own native engine (Windows Graphics Capture / DXGI and Media Foundation) on Windows 10/11.
- **Built-in Quick Editor & Multi-Track Audio Mixer** — Trim clips instantly with live independent PC, Microphone, and Master controls, and export as separate tracks or a single mixed track.
- **AI Microphone Noise Suppression** — Built-in **DeepFilterNet3** on Linux, paired with a live automatic input sensitivity meter and 0% idle CPU.
- **Automatic Game Detection** — Recognizes ~10,000+ games, automatically sorts clips into per-game folders, and updates Discord Rich Presence.
- **Native & Lightweight** — Written in Rust + Slint. No Electron, no accounts, no cloud uploads, no telemetry — just local files under `GPL-2.0-or-later`.

---

## Quick Start

**Windows 10/11 (x64)**
1. Download `Shadowless-0.1.0-Setup-win-x64.exe` (or the portable `.zip`) above.
2. Run the installer and launch **Shadowless**.
3. Press `Alt+Z` to open the overlay, enable Instant Replay, and save clips.

**Linux (x86_64 AppImage)**
1. Make it executable: `chmod +x Shadowless-0.1.0-linux-x86_64.AppImage`
2. Launch: `./Shadowless-0.1.0-linux-x86_64.AppImage`
3. Press `Alt+Z` to open the overlay, enable Instant Replay, and save clips.

Want to build from source or contribute? See [CONTRIBUTING.md](.github/CONTRIBUTING.md) and the project guides in [docs/](docs/).

---

## Roadmap

- [ ] Automatic per-app audio separation & game-only capture
- [ ] DeepFilterNet3 noise suppression parity on Windows
- [ ] Automatic clipping on Steam achievements
- [ ] Customizable themes, language packs & modular editor add-ons
- [ ] Signed installers & native Linux packages (Flatpak / AUR)

---

## License & Notices

Shadowless is open-source software licensed under [GNU GPL-2.0-or-later](LICENSE).  
See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for upstream attributions and bundled component licenses, [PRIVACY.md](docs/PRIVACY.md) for privacy details, and [SECURITY.md](.github/SECURITY.md) to report vulnerabilities.
