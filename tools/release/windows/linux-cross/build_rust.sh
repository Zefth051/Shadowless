#!/usr/bin/env bash
set -euo pipefail

SRC="${SRC:?Set SRC to the Shadowless repository checkout}"
XWIN_DIR="${XWIN_DIR:?Set XWIN_DIR to the xwin splat directory}"
WORK_DIR="${WORK_DIR:?Set WORK_DIR to the cross-build working directory}"

CARGO_OFFLINE_FLAG=()
if [[ "${CARGO_OFFLINE:-0}" == "1" ]]; then
  CARGO_OFFLINE_FLAG=(--offline)
fi

export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER="${CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER:-lld-link}"
export CC_x86_64_pc_windows_msvc="${CC_x86_64_pc_windows_msvc:-clang-cl}"
export AR_x86_64_pc_windows_msvc="${AR_x86_64_pc_windows_msvc:-llvm-lib}"
export CFLAGS_x86_64_pc_windows_msvc="${CFLAGS_x86_64_pc_windows_msvc:--imsvc $XWIN_DIR/crt/include -imsvc $XWIN_DIR/sdk/include/ucrt -imsvc $XWIN_DIR/sdk/include/um -imsvc $XWIN_DIR/sdk/include/shared}"
XWIN_FLAGS="-L native=$XWIN_DIR/crt/lib/x86_64 -L native=$XWIN_DIR/sdk/lib/um/x86_64 -L native=$XWIN_DIR/sdk/lib/ucrt/x86_64"

echo "=== 1/4: shadowless-app.exe ==="
RUSTFLAGS="$XWIN_FLAGS -L native=$WORK_DIR/mpv-import" \
  cargo +stable build "${CARGO_OFFLINE_FLAG[@]}" --release --target x86_64-pc-windows-msvc \
  --target-dir "$SRC/apps/shadowless-app/target" \
  --manifest-path "$SRC/apps/shadowless-app/Cargo.toml" \
  --features mpv,shadowless-core-proto/production

echo "=== 2/4: shadowless-core.exe ==="
RUSTFLAGS="$XWIN_FLAGS" \
  cargo +stable build "${CARGO_OFFLINE_FLAG[@]}" --release --target x86_64-pc-windows-msvc \
  --target-dir "$SRC/target" \
  --manifest-path "$SRC/Cargo.toml" \
  -p shadowless-core-proto --features production,public-updates --bin shadowless-core

echo "=== 3/4: shadowless-overlay.exe ==="
RUSTFLAGS="$XWIN_FLAGS" \
  cargo +stable build "${CARGO_OFFLINE_FLAG[@]}" --release --target x86_64-pc-windows-msvc \
  --target-dir "$SRC/apps/overlay-win/target" \
  --manifest-path "$SRC/apps/overlay-win/Cargo.toml" \
  --bin shadowless-overlay

echo "=== 4/4: Shadowless.exe (shadowless-launch, +crt-static) ==="
RUSTFLAGS="$XWIN_FLAGS -C target-feature=+crt-static" \
  cargo +stable build "${CARGO_OFFLINE_FLAG[@]}" --release --target x86_64-pc-windows-msvc \
  --target-dir "$SRC/target/launch-static" \
  --manifest-path "$SRC/Cargo.toml" \
  -p shadowless-core-proto --features production --bin shadowless-launch

ls -lh \
  "$SRC/apps/shadowless-app/target/x86_64-pc-windows-msvc/release/shadowless-app.exe" \
  "$SRC/target/x86_64-pc-windows-msvc/release/shadowless-core.exe" \
  "$SRC/apps/overlay-win/target/x86_64-pc-windows-msvc/release/shadowless-overlay.exe" \
  "$SRC/target/launch-static/x86_64-pc-windows-msvc/release/shadowless-launch.exe"
