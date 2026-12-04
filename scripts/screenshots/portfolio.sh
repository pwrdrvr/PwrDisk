#!/bin/bash
# The portfolio pictures: every scenario in portfolio/, over riley's invented
# home on the Studio image, in one build. Light theme, 2x, window only.
set -euo pipefail
[[ $(uname -s) == Darwin ]] || {
    echo 'Offscreen screenshots require macOS.' >&2; exit 1;
}
[[ $# == 1 ]] || { echo "usage: $0 OUTPUT_DIR" >&2; exit 1; }
scripts=$(cd "$(dirname "$0")" && pwd)
# Only studio.sh's own mount: a Fixtures root from the caller is not riley.
if [[ ${PWRDISK_FIXTURE_ROOT:-} != /Volumes/Studio/riley ]]; then
    exec "$scripts/studio.sh" "$0" "$@"
fi
exec "$scripts/render.sh" "$scripts"/portfolio/*.json "$1"
