#!/usr/bin/env bash
# Build a self-contained development bundle (Linux): Core + app (libmpv playback) + resident overlay.
# Default backend is the MOCK one (no capture). Real capture needs the owner-authorised GSR run
# (docs/migration/AUTH_TEST_GSR.md). Nothing is installed, no privileges used.
# usage: tools/dev/build-dev-linux.sh [outdir=dist/shadowless-VERSION-dev]
set -eu
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-stable}"
root="$(git rev-parse --show-toplevel)"; cd "$root"
. ./version.env
out="${1:-dist/shadowless-$SHADOWLESS_VERSION-dev}"; mkdir -p "$out"
cargo build --release --offline -p shadowless-core-proto
(cd apps/shadowless-app && cargo build --release --offline --features layer)
(cd apps/overlay-layer && cargo build --release --offline)
install -m755 target/release/shadowless-core "$out/shadowless-core"
install -m755 apps/shadowless-app/target/release/shadowless-app "$out/shadowless-app"
install -m755 apps/overlay-layer/target/release/overlay-layer "$out/shadowless-overlay"
# Ship without the symbol table (most of the app's size); keep it beside the bundle, matched by build-id/debuglink,
# so a field backtrace can still be symbolised. Not inside $out, so the bundle and its MANIFEST stay unchanged.
symbols="${out%/}.symbols"; mkdir -p "$symbols"
for bin in shadowless-core shadowless-app shadowless-overlay; do
  objcopy --only-keep-debug "$out/$bin" "$symbols/$bin.debug"
  objcopy --strip-all --add-gnu-debuglink="$symbols/$bin.debug" "$out/$bin"
done
install -m755 tools/dev/shadowless-dev.sh "$out/shadowless-dev.sh"
install -m644 assets/GameCatalog.json "$out/game-catalog.json"
# Input overlay access helper (run only through pkexec when the user grants access in Settings > Input; Core finds it
# next to its own binary and runs a hash-checked copy). Built, never executed here.
c++ -std=c++17 -O2 -Wall -Wextra -Werror linux/helper/input_setup/main.cpp -o "$out/shadowless-input-setup"
chmod 755 "$out/shadowless-input-setup"
cat > "$out/README.txt" <<'TXT'
Shadowless dev (Linux, development bundle, NOT a release)
- ./shadowless-dev.sh up [--gsr] | ui | status | down : Core + overlay run in the background and outlive the UI. Mock backend by default (capture simulated); --gsr = real recorder (owner-authorised test only).
- shadowless-core serve ...    : headless Core; real capture (GSR) is only for the owner-authorised run.
- Requires libmpv and a Wayland session. No privileges, no install, nothing written outside the clips folder and
  the spawned Core's temp directory.
- Optional runtime pieces: curl (in-app updates, public builds only), pkexec/polkit (input overlay access).
- shadowless-input-setup: polkit helper used only when you grant input access in Settings > Input. It writes
  /etc/udev/rules.d/71-shadowless-input-access.rules for the devices you picked; Revoke removes it.
TXT
(cd "$out" && sha256sum shadowless-* game-catalog.json > SHA256SUMS)
echo "bundle: $out"; ls -l "$out"
