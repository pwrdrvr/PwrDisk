#!/bin/bash
# PwrDisk's product-page screenshots and social card, from riley's invented
# home on the Studio image (studio.sh): never this computer's files. The
# pages live in the pwrdrvr.github.io repo (pwrdrvr.com/pwrdisk/), not here,
# so the images never enter this repo's history; the README shows them from
# there.
#
#   scripts/site/screenshots.sh ~/pwrdrvr/pwrdrvr.github.io/public/pwrdisk
#
# Writes OUT/screenshots/*.webp, OUT/og-card.png and the pages' icons. macOS
# only: the offscreen renderer is Metal. Needs ImageMagick (`magick`),
# libwebp (`cwebp`) and Google Chrome. Every scenario sets `marketing`, so
# Settings shows a release install, not this checkout's build. Reserve CPUs
# first (docs/agents/local-cpu-checkout.md): it builds a debug binary.
set -euo pipefail
[[ $(uname -s) == Darwin ]] || {
    echo 'Offscreen screenshots require macOS.' >&2; exit 1;
}
[[ $# == 1 ]] || {
    echo "usage: $0 OUT_DIR (pwrdrvr.github.io/public/pwrdisk)" >&2; exit 2;
}
site=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$site/../.." && pwd)
# Check the tools before studio.sh builds and mounts anything.
chrome="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
for tool in magick cwebp; do
    command -v "$tool" >/dev/null || {
        echo "needs $tool (brew install imagemagick webp)" >&2; exit 1;
    }
done
[[ -x $chrome ]] || { echo "needs Google Chrome in /Applications" >&2; exit 1; }
# Only studio.sh's own mount: a Fixtures root from the caller is not riley.
if [[ ${PWRDISK_FIXTURE_ROOT:-} != /Volumes/Studio/riley ]]; then
    exec "$repo/scripts/screenshots/studio.sh" "$0" "$@"
fi

mkdir -p "$1"
dest=$(cd "$1" && pwd)
out="$dest/screenshots"
# The PNGs stay in the gitignored .local/ to look at; each run starts over.
work="$repo/.local/site-screenshots"
rm -rf -- "$work"
mkdir -p "$out" "$work/card"

"$repo/scripts/screenshots/render.sh" "$site"/scenarios/*.json "$work"

# Only this run's images: a shot that was dropped or renamed must not stay
# published from an earlier run.
rm -f "$out"/*.webp
# 1600 x 1000 logical windows render at 2x. 2400 pixels wide is sharp at
# the pages' widest image (1200 CSS pixels) on a 2x display.
webp() {
    magick "$1" -resize 2400x "$work/resized.png"
    cwebp -quiet -q 82 -m 6 "$work/resized.png" -o "$2"
}
for shot in treemap treemap-light marked review agent \
    agent-request; do
    webp "$work/$shot.png" "$out/$shot.webp"
done
# Settings › Agents (MCP) fills only its left 960 x 800 logical pixels.
magick "$work/mcp.png" -crop "$((960 * 2))x$((800 * 2))+0+0" +repage \
    "$work/mcp-crop.png"
cwebp -quiet -q 82 -m 6 "$work/mcp-crop.png" -o "$out/mcp.webp"
# Worth a look: the side panel alone, at its own 2x pixels. The panel is
# the window's right 372 logical pixels, below the 48-pixel toolbar and
# above the 30-pixel status bar.
magick "$work/suggestion.png" -gravity NorthEast \
    -crop "$((372 * 2))x$(((1000 - 48 - 30) * 2))+0+$((48 * 2))" +repage \
    "$work/panel.png"
cwebp -quiet -q 82 -m 6 "$work/panel.png" -o "$out/worth-a-look.webp"

# The pages' icons, from the app icon's source.
sed 's/viewBox="0 0 1024 1024" width="1024" height="1024"/viewBox="100 100 824 824"/' \
    "$repo/packaging/macos/AppIcon.svg" >"$dest/favicon.svg"
# The icon's source must still have the canvas the sed above replaces.
grep -q 'viewBox="100 100 824 824"' "$dest/favicon.svg" || {
    echo "AppIcon.svg's canvas changed; update the favicon crop" >&2; exit 1;
}
magick -background none -density 300 "$repo/assets/disktree.svg" \
    -resize 180x180 "$dest/apple-touch-icon.png"
magick -background none -density 300 "$dest/favicon.svg" \
    -resize 32x32 "$dest/favicon-32.png"

# The social card, from its HTML source beside copies of what it shows.
cp "$site/og-card.html" "$dest/favicon.svg" "$work/card/"
magick "$work/treemap.png" -resize 1400x "$work/card/treemap.png"
"$chrome" --headless=new --hide-scrollbars --virtual-time-budget=4000 \
    --window-size=1200,630 --screenshot="$dest/og-card.png" \
    "file://$work/card/og-card.html" 2>/dev/null

echo "Wrote $(ls "$out" | wc -l | tr -d ' ') screenshots to $out and" \
    "$dest/og-card.png."
echo "Look at each one before committing there: the fixtures change with" \
    "the app."
