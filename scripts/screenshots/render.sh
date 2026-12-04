#!/bin/bash
# Build and run only the explicit offscreen entry point, never cargo run.
set -euo pipefail
[[ $(uname -s) == Darwin ]] || {
    echo 'Offscreen screenshots require macOS.' >&2; exit 1;
}
[[ $# -ge 2 && -n ${PWRDISK_FIXTURE_ROOT:-} ]] || {
    echo "usage: fixtures.sh $0 SCENARIO.json... OUTPUT_DIR" >&2; exit 1;
}
repo=$(cd "$(dirname "$0")/../.." && pwd)
# Every argument but the last is a scenario; all share one build.
scenarios=()
for scenario in "${@:1:$#-1}"; do
    # Before the slow rebuild: pair.sh's argument order given here would
    # otherwise read the output directory as a scenario.
    [[ -f $scenario ]] || {
        echo "$0: no scenario file: $scenario" >&2; exit 1;
    }
    dir=$(cd "$(dirname "$scenario")" && pwd)
    scenarios+=("$dir/$(basename "$scenario")")
done
mkdir -p "${!#}"
out=$(cd "${!#}" && pwd)
cd "$repo"
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$repo/target}
# Cargo can consider the other worktree's same-version path crates fresh.
# Keep the expensive GPUI cache, but never reuse a PwrDisk binary across roots.
cargo clean -p disktree-app -p disktree-core -p disktree-link -p disktree-mcp
cargo build --locked -p disktree-app --features screenshots
for scenario in "${scenarios[@]}"; do
    PWRDISK_SCREENSHOT_CHECKOUT="$repo" \
        "$CARGO_TARGET_DIR/debug/pwrdisk" offscreen-screenshots \
        "$scenario" "$PWRDISK_FIXTURE_ROOT" "$out"
done
