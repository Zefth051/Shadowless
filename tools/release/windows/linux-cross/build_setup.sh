#!/usr/bin/env bash
set -euo pipefail

SRC="${SRC:?Set SRC to the Shadowless repository checkout}"
WORK_DIR="${WORK_DIR:?Set WORK_DIR to the cross-build working directory}"
OUT_DIR="${OUT_DIR:?Set OUT_DIR to the output directory}"
INNO_SETUP_EXE="${INNO_SETUP_EXE:?Set INNO_SETUP_EXE to innosetup-7.1.0-x64.exe}"

# shellcheck source=/dev/null
. "$SRC/version.env"

WINE_BIN="${WINE_BIN:-wine}"
export WINEPREFIX="${WINEPREFIX:-$WORK_DIR/wine-iscc}"
export WINEDEBUG="${WINEDEBUG:--all}"
ISCC_DIR="${ISCC_DIR:-C:\\IS7}"
ISCC_EXE="${ISCC_EXE:-$ISCC_DIR\\ISCC.exe}"

EXPECTED_INNO_SHA256="0362a383ed217d4c4239b5933866dd96d3eb2102737da92f80f6057a4b40df2f"

if [[ -z "${DISPLAY:-}" && -z "${WAYLAND_DISPLAY:-}" ]]; then
  echo "ERROR: DISPLAY or WAYLAND_DISPLAY is required for Wine/Inno Setup (or run under xvfb-run)." >&2
  exit 1
fi

echo "$EXPECTED_INNO_SHA256  $INNO_SETUP_EXE" | sha256sum -c -

STAGE="$WORK_DIR/stage"
mkdir -p "$WINEPREFIX" "$OUT_DIR"

ISCC_UNIX="$(winepath -u "$ISCC_EXE" 2>/dev/null || true)"
if [[ -z "$ISCC_UNIX" || ! -f "$ISCC_UNIX" ]]; then
  echo "=== Installing Inno Setup 7.1.0 into isolated WINEPREFIX ($WINEPREFIX) ==="
  "$WINE_BIN" "$INNO_SETUP_EXE" \
    /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CURRENTUSER "/DIR=$ISCC_DIR"
fi

STAGE_WIN="$(winepath -w "$STAGE")"
OUT_WIN="$(winepath -w "$OUT_DIR")"

echo "=== Building Setup EXE via ISCC.exe ==="
(
  cd "$SRC"
  "$WINE_BIN" "$ISCC_EXE" \
    "/DAppVersion=$SHADOWLESS_VERSION" \
    "/DSourceDir=$STAGE_WIN" \
    "/DOutputDir=$OUT_WIN" \
    'installer\Shadowless.iss'
)

ls -lh "$OUT_DIR"/*Setup*.exe
