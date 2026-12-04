#!/bin/bash
# Run a command with riley's invented home on a hidden, sparse APFS image
# named Studio, as fixtures.sh does for the Fixtures image. The home is the
# portfolio and README data; studio_home.py describes it.
set -euo pipefail
[[ $(uname -s) == Darwin ]] || {
    echo 'Offscreen screenshots require macOS.' >&2; exit 1;
}
[[ $# -gt 0 ]] || { echo "usage: $0 COMMAND [ARG...]" >&2; exit 1; }
scripts=$(cd "$(dirname "$0")" && pwd)
mountpoint=/Volumes/Studio
[[ ! -e $mountpoint ]] || {
    echo "$mountpoint already exists; leaving it alone." >&2; exit 1;
}
scratch=$(mktemp -d "${TMPDIR:-/tmp}/pwrdisk-studio.XXXXXX")
mounted=0
cleanup() {
    status=$?
    trap - EXIT
    if [[ $mounted == 1 ]]; then
        if ! hdiutil detach "$mountpoint"; then
            echo "Detach failed: $mountpoint; image kept at $scratch" >&2
            exit 1
        fi
    fi
    rm -rf -- "$scratch"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# 1 TB in 512-byte sectors, so the meter reads 1.0 TB in decimal units. The
# sparse image grows only with what is written, a few megabytes.
hdiutil create -size 1953125000b -type SPARSE -fs APFS -volname Studio \
    "$scratch/studio.sparseimage"
hdiutil attach -nobrowse -mountpoint "$mountpoint" \
    "$scratch/studio.sparseimage"
mounted=1
export PWRDISK_FIXTURE_ROOT="$mountpoint/riley"
mkdir -p "$PWRDISK_FIXTURE_ROOT"
python3 "$scripts/studio_home.py" "$PWRDISK_FIXTURE_ROOT"
"$@"
