# Shadowless Linux AppImage

The x86_64 AppImage ships the unified Rust app, headless Core, resident
layer-shell overlay, game catalog, and patched GSR 6.2.1
recorder. This build uses the production paths and capture backend. In-app
public updates are disabled.

## Build and package

Run from a clean Git checkout on the oldest supported build host. You need the
Rust toolchain and offline Cargo dependencies, a C++ compiler, binutils, libmpv
development files, and the pinned GSR release's build dependencies. Use a local
GSR mirror via `GSR_UPSTREAM_URL` if available.

```sh
set -eu
. ./version.env
version=$SHADOWLESS_VERSION
test -z "$(git status --porcelain --untracked-files=no)"
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-stable}"

mkdir -p .qa
work=$(mktemp -d "$PWD/.qa/appimage-build.XXXXXX")
prebuilt="$work/prebuilt"
mkdir "$prebuilt"

cargo build --release --offline -p shadowless-core-proto --features production
(cd apps/shadowless-app && SHADOWLESS_VERSION_LABEL="v$version" \
    cargo build --release --offline --features layer,production)
(cd apps/overlay-layer && cargo build --release --offline)

install -m755 target/release/shadowless-core "$prebuilt/shadowless-core"
install -m755 apps/shadowless-app/target/release/shadowless-app "$prebuilt/shadowless-app"
install -m755 apps/overlay-layer/target/release/overlay-layer "$prebuilt/shadowless-overlay"
install -m644 assets/GameCatalog.json "$prebuilt/game-catalog.json"

engines/gsr/build.sh --work "$work/gsr" --source-tarball "$prebuilt/gsr-source.tar.gz"
install -m755 "$work/gsr/build/gpu-screen-recorder" "$prebuilt/gpu-screen-recorder"

python3 -m unittest discover -s linux/tests/packaging
python3 linux/packaging/build_appimage.py --version "$version" --prebuilt "$prebuilt"
```

If the payload is already built, run the last command with its directory.
Supply the five files above and the corresponding `gsr-source.tar.gz` produced
by the same engine build. Supply unstripped Rust binaries. The packager checks
the embedded `vX.Y.Z · <rev>` app label and rejects a dirty-tree `+` suffix.

The packager uses SHA-256-pinned linuxdeploy, appimagetool, and AppImage runtime
downloads. linuxdeploy scans `usr` to bundle libmpv and its dependency closure.
The packager extracts the finished image and runs `AppRun --help` as a smoke
test. The image and `SHA256SUMS.txt` go into `artifacts/release/linux-<version>/`
by default. Debug symbol files for Core, the app, and the overlay go in the
sibling `linux-<version>.symbols/` directory. Choose an unused directory when
passing `--output-dir`. The bundle records its glibc baseline and file hashes in
`BUNDLE_MANIFEST.txt`. The workspace under `.qa/appimage-build.*` can be removed
after packaging.

## Host requirements

Use native Wayland on Hyprland or Plasma 6 with compatible graphics drivers and
PipeWire/pipewire-pulse. Install `ffmpeg`, `ffprobe`, and `pactl` through the
distribution. Hyprland also needs `hyprctl`. Plasma uses the desktop shortcut
portal. Host tool shims preserve the host library search path. The recorder is
included. Input Overlay is disabled.

```sh
sha256sum -c SHA256SUMS.txt
chmod +x Shadowless-$version-linux-x86_64.AppImage
./Shadowless-$version-linux-x86_64.AppImage --check-dependencies
./Shadowless-$version-linux-x86_64.AppImage
```

If FUSE is unavailable, use `--appimage-extract-and-run`. Keep the AppImage in
a permanent location before first launch so the portal desktop identity can
reference it. Verify runtime behavior on a clean target system before distributing.

## Source and license gate

The engine's corresponding source archive, provenance, upstream pin, patches,
and build script are under `usr/share/doc/shadowless/engine/`. Preserve
Shadowless/Captail attribution and all component notices. For binary
distribution, complete [the dependency audit](../../docs/DEPENDENCY_AUDIT.md)
for the exact files in `BUNDLE_MANIFEST.txt`, including libmpv, FFmpeg, and their
transitive libraries. Include applicable licenses and make corresponding
source and build inputs available to recipients.
