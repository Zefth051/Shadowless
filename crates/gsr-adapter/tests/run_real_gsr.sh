#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 || ${1:-} != --owner-authorised ]]; then
    echo "Usage: $0 --owner-authorised /absolute/path/to/gpu-screen-recorder" >&2
    exit 2
fi

if [[ $(uname -s) != Linux || $EUID == 0 || -z ${WAYLAND_DISPLAY:-} ||
      -z ${XDG_RUNTIME_DIR:-} || -z ${DBUS_SESSION_BUS_ADDRESS:-} ]]; then
    echo "Run as the desktop user from the authorised Linux Wayland session." >&2
    exit 2
fi

recorder=$2
if [[ $recorder != /* || ! -f $recorder || ! -x $recorder || -u $recorder || -g $recorder ]]; then
    echo "Supply the absolute path to an installed, unprivileged GSR executable." >&2
    exit 2
fi
command -v cargo >/dev/null || { echo "Cargo is required." >&2; exit 2; }
command -v ffprobe >/dev/null || { echo "ffprobe is required." >&2; exit 2; }

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)
umask 077
run_dir=$(mktemp -d /tmp/shadowless-real-gsr.XXXXXXXX)
trap 'rm -f -- "$run_dir/portal-token"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir "$run_dir/clips"
: > "$run_dir/portal-token"
echo "Private run directory: $run_dir"
echo "A portal picker will open after the fixture builds."

SHADOWLESS_GSR_OWNER_AUTHORISED=1 \
    SHADOWLESS_GSR_FIXTURE_BIN="$recorder" \
    SHADOWLESS_GSR_FIXTURE_DIR="$run_dir" \
    cargo test --manifest-path "$repo/Cargo.toml" --offline --locked -p gsr-adapter \
    --test real_gsr owner_authorised_portal_replay -- --ignored --exact --nocapture
