# Third-party notices

## Captail / original project

Shadowless is derived from [Captail by FaulMit](https://github.com/FaulMit/captail)
under GNU GPL-2.0-or-later. Original authors retain their copyrights; Shadowless's
renaming and modifications do not imply upstream endorsement. Preserve the
original history, attribution, license and corresponding modified source.

Before distributing, complete [the dependency/source audit](docs/DEPENDENCY_AUDIT.md)
for the exact runtime builds and include all required license/copyright texts.
Project links alone do not satisfy every redistribution requirement.

Shadowless dynamically uses and may redistribute selected components from OBS Studio 32.2.2.

## OBS Studio / libobs

- Project: https://github.com/obsproject/obs-studio
- Source release: https://github.com/obsproject/obs-studio/tree/32.2.2
- License: GNU General Public License, version 2 or later
- Local license text: `LICENSE`

`tools/AcquireObsRuntime.ps1` prepares the runtime. Distributions contain only components required for libobs, Replay Buffer, Windows capture, WASAPI audio, and supported hardware encoders.

Shadowless's `native/ProcessAudio` module narrowly adapts the process-loopback
activation, audio format, silent-buffer, timestamp, and packet-delivery portions
of OBS Studio 32.2.2 `plugins/win-wasapi/win-wasapi.cpp`. Window matching,
device capture, OBS UI properties, and other unrelated `win-wasapi`
functionality are not copied. `tools/AcquireObsPluginSdk.ps1` downloads the
pinned OBS 32.2.2 source archive with SHA-256 verification and extracts the
public libobs headers used to compile the module.

## FFmpeg

The standalone Windows x64 FFmpeg build pinned for the 0.4.0 candidate is
`n9.1-12-g79619c55e3`. Shadowless uses it for clip metadata, thumbnails,
and non-destructive trimming. The [FFmpeg source revision](https://github.com/FFmpeg/FFmpeg/tree/79619c55e3882426a7e511c5e41186c4ba3b2e12)
and [FFmpeg-Builds release](https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/expanded_assets/autobuild-2026-12-07-13-42)
identify the pinned build inputs.

The recorded shared build for Portable and Setup is LGPL-3.0-or-later, with
additional terms for linked components. See the [LGPL 3.0 text](licenses/LGPL-3.0.txt).
The acquisition script copies the selected archive's `LICENSE.txt` as
`ffmpeg/LICENSE.FFmpeg.txt`. The Store package uses the separately pinned
static build, whose configuration and redistribution review are pending.

The [FFmpeg source and notice evidence](licenses/third-party/ffmpeg/README.md#ffmpeg-91-windows-candidate)
lists source references for fontconfig, HarfBuzz, libvmaf, and rav1e and
tracks the remaining corresponding-source and notice work.

## mpv / libmpv

- Project: https://mpv.io/
- Source revision: `git-bcde6b93cc`
- Native Windows build: https://github.com/shinchiro/mpv-winbuild-cmake/releases/tag/20261111
- License: this pinned build uses a GPLv3-enabled dependency configuration. Its exact upstream build recipe enables FFmpeg `--enable-gpl --enable-version3` and links GPL components; the availability of LGPL builds of mpv does not describe this binary.

The release links upstream workflow `42927840447`, whose build recipes are at
`shinchiro/mpv-winbuild-cmake` commit `bda10a2816ce9908d419b3f4b564227330457e76`.
Exact source revisions and notices for its complete static dependency closure
remain unverified. See [the Windows 0.3.0 preflight](docs/RELEASE_PREFLIGHT.md).

Shadowless dynamically loads the replaceable `libmpv-2.dll` for embedded editor playback, hardware decoding, seeking, and local mixing of selected audio tracks. Shadowless does not bundle or launch the standalone `mpv.exe` player.

## Windows .NET runtime and MsQuic

The Windows 0.4.0 package includes the self-contained .NET 10.0.15 x64 runtime
under `engine/`, licensed under MIT. The upstream source is
[dotnet/runtime v10.0.15](https://github.com/dotnet/runtime/tree/v10.0.15)
at commit `a3788b714954`. The [runtime license](licenses/third-party/windows/dotnet-runtime-10.0.15-LICENSE.TXT)
and [upstream third-party notices](licenses/third-party/windows/dotnet-runtime-10.0.15-THIRD-PARTY-NOTICES.TXT)
ship with the package.

The upstream notices identify `engine/msquic.dll` as
[Microsoft MsQuic](https://github.com/microsoft/msquic), licensed under MIT. It is
MsQuic 2.5.12 (file version 2.5.12.0), byte-identical to the copy inside the
`Microsoft.NETCore.App.Runtime.win-x64` 10.0.15 runtime pack. The
[runtime notice index](licenses/third-party/windows/README.md) lists the covered runtime files.

## Other Windows runtime components

Shadowless on Windows requires Microsoft's Visual C++ Redistributable (x64).
Users obtain it [from Microsoft](https://aka.ms/vc14/vc_redist.x64.exe).
Shadowless does not distribute the redistributable installer or its DLLs.

`engine/Microsoft.DiaSymReader.Native.amd64.dll` (file version 14.50.35740.0) is a
member of the `Microsoft.NETCore.App.Runtime.win-x64` 10.0.15 runtime pack, which is
licensed under MIT, and ships byte-identical to the copy in that pack.

## NuGet dependencies

- NAudio — MIT License: https://github.com/naudio/NAudio
- H.NotifyIcon — MIT License: https://github.com/HavenDV/H.NotifyIcon
- System.Drawing.Common — MIT License: https://github.com/dotnet/runtime

Licenses and copyright notices from these projects remain applicable to their respective components.
Verified notice texts and their source/hash manifest are in `licenses/third-party/windows/`.
These files are included by future packaging runs; the existing 0.3.0 draft
does not contain this newly collected set.

## Discord Quest Completer game catalog

- Project: https://github.com/markterence/discord-quest-completer
- Source revision: `53191138e647304dc7dce6a6ace77ae19f8309c3`
- Source file: `src/assets/gamelist.json`
- License: MIT License
- Copyright: Mark Terence Tiglao, 2025

Shadowless embeds a reduced Windows executable-to-game-name index generated from
this catalog. `tools/UpdateGameCatalog.ps1` filters launcher and non-Windows
entries and records the exact source revision in the generated asset.

MIT License

Copyright (c) 2025 Mark Terence Tiglao

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

## DeepFilterNet3 (Linux microphone noise suppression)

- Project: https://github.com/Rikorose/DeepFilterNet
- Source revision: `7b14b895fe7fc42cab72b4a4c1e49c982bd6404b`
- Model: `DeepFilterNet3_ll_onnx.tar.gz` (low-latency variant, embedded via `default-model-ll`)
- License: dual-licensed under MIT License or Apache License 2.0 (at your option)
- Copyright: Hendrik Schröter

On Linux, Shadowless statically links a minimal mono C-ABI wrapper (`crates/dfn-capi`)
around `deep_filter` (pure-Rust `tract` inference engine pinned to `0.21.4`) into the
`gpu-screen-recorder` engine binary. Full license texts and crate dependency notices
are in `licenses/linux/0.4/gpu-screen-recorder/source-licenses/external_licenses/deepfilternet/`
and `licenses/linux/0.4/CRATES.md`.

## Crust (Windows capture reference patterns)

- Project: https://github.com/kleo6647/Crust
- License: MIT License
- Copyright: Copyright (c) 2026 kleo6647

Selected WinRT/Media Foundation and DXGI Desktop Duplication HLSL cursor-compositing
patterns in `crates/engine-win` were adapted from Crust under the MIT license.

## License texts and development disclosure

Relevant GNU license texts are included in `licenses/`. Exact component notices
and corresponding sources remain subject to [the dependency audit](docs/DEPENDENCY_AUDIT.md).
Shadowless is developed with AI assistance, including OpenAI Codex; this does not
change original authorship, attribution or third-party licensing.
