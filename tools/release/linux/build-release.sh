#!/usr/bin/env bash
# Linux release AppImage from a clean checkout: production Core/app (release paths, not shadowless-dev), overlay,
# and an already-built engine (engines/gsr output, unchanged since 0413). Installs nothing.
#   tools/release/linux/build-release.sh ENGINE_DIR OUT_DIR
#   ENGINE_DIR holds gpu-screen-recorder, gsr-source.tar.gz and ENGINE-BUILD.txt from
#   `engines/gsr/build.sh --work ENGINE_WORK --source-tarball ENGINE_WORK/gsr-source.tar.gz` (copy the binary from
#   ENGINE_WORK/build/). The tarball must equal the one this checkout's patch series produces (GSR_UPSTREAM_URL may
#   point at a local mirror), and the binary must be the one recorded in ENGINE-BUILD.txt.
# The packager's linuxdeploy/runtime pins follow upstream "continuous" tags that moved after 2026-12-11; seed
# .qa/appimage-tools from ~/.local/share/dev-artifacts/shadowless/appimage-tools-pinned/ (hashes are still checked).
set -euo pipefail
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-stable}"
engine=$(realpath "${1:?ENGINE_DIR}"); out=${2:?OUT_DIR}
root="$(git rev-parse --show-toplevel)"; cd "$root"
. ./version.env
export SHADOWLESS_VERSION_LABEL="v$SHADOWLESS_VERSION"
[ -z "$(git status --porcelain)" ] || { echo "working tree is dirty: commit first" >&2; exit 3; }
[ ! -e "$out" ] || { echo "refusing existing $out" >&2; exit 2; }
rec=$engine/ENGINE-BUILD.txt; [ -f "$rec" ] || { echo "missing $rec (engines/gsr/build.sh writes it)" >&2; exit 4; }
[ "$(sed -n 's/^binary: //p' "$rec")" = "$(sha256sum "$engine/gpu-screen-recorder" | cut -d' ' -f1)" ] \
  || { echo "engine binary is not the one recorded in $rec" >&2; exit 4; }
mkdir -p "$out/prebuilt"; out=$(realpath "$out"); p=$out/prebuilt
bash engines/gsr/build.sh --no-build --work "$out/engine-source" --source-tarball "$out/engine-source/expected.tar.gz" >/dev/null
[ "$(sha256sum < "$out/engine-source/expected.tar.gz")" = "$(sha256sum < "$engine/gsr-source.tar.gz")" ] \
  || { echo "engine source tarball does not match this checkout's engines/gsr patch series" >&2; exit 4; }
[ "$(sed -n 's/^source: //p' "$rec")" = "$(sha256sum "$engine/gsr-source.tar.gz" | cut -d' ' -f1)" ] \
  || { echo "engine was not built from this source tarball (ENGINE-BUILD.txt)" >&2; exit 4; }
rm -rf "$out/engine-source"
cargo build --release --offline -p shadowless-core-proto --features production,public-updates
(cd apps/shadowless-app && cargo build --release --offline --features layer,production)
(cd apps/overlay-layer && cargo build --release --offline)
cp target/release/shadowless-core "$p/shadowless-core"
cp apps/shadowless-app/target/release/shadowless-app "$p/shadowless-app"
cp apps/overlay-layer/target/release/overlay-layer "$p/shadowless-overlay"
cp assets/GameCatalog.json "$p/game-catalog.json"
cp "$engine/gpu-screen-recorder" "$engine/gsr-source.tar.gz" "$p/"
python3 -I linux/packaging/build_appimage.py --version "$SHADOWLESS_VERSION" --prebuilt "$p" --output-dir "$out/out"
{ echo "commit: $(git rev-parse HEAD)"; echo "built: $(date -u +%FT%TZ) $(rustc --version)"
  echo "binaries: core --features production; app --features layer,production; overlay-layer; label $SHADOWLESS_VERSION_LABEL"
  echo "engine: $engine"; sed 's/^/engine /' "$rec"; } > "$out/BUILD.txt"
img=$(ls "$out"/out/*.AppImage); (cd "$out" && "$img" --appimage-extract >/dev/null)
# SHADOWLESS_REGEN_NOTICES=1 (CI): the committed notices name the library versions of the owner's machine. Describe the
# ones bundled here instead, package again with them, and let the same gate below check the result.
if [ "${SHADOWLESS_REGEN_NOTICES:-}" = 1 ]; then
  python3 -I tools/release/linux/gen_notices.py --appdir "$out/squashfs-root" --repo . | tee "$out/notices.json"
  python3 -I -c 'import json,sys; d=json.load(open(sys.argv[1])); bad=d["unresolved"]+[p for p,n in d["fallback"] if n=="none"]
sys.exit("no licence text for: "+", ".join(bad) if bad else 0)' "$out/notices.json"
  rm -rf "$out/squashfs-root" "$out/out" "$out/out.symbols"
  python3 -I linux/packaging/build_appimage.py --version "$SHADOWLESS_VERSION" --prebuilt "$p" --output-dir "$out/out"
  (cd "$out" && "$img" --appimage-extract >/dev/null)
fi
python3 -I tools/release/linux/check_notices.py --appdir "$out/squashfs-root" --repo . | tee -a "$out/BUILD.txt" | tail -1
rm -rf "$out/squashfs-root"
cat "$out/out/SHA256SUMS.txt"
