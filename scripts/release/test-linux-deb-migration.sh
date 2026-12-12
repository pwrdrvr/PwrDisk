#!/bin/sh
# Use an isolated home while testing the helper installed by the .deb.
set -eu

repo=$(cd "$(dirname "$0")/../.." && pwd)
helper=${1:-/usr/bin/pwrdisk-migrate-local}
package_binary="$(dirname "$helper")/pwrdisk"
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT
export HOME="$fixture/home"
export XDG_DATA_HOME="$fixture/data"
bin="$HOME/.local/bin/pwrdisk"
launcher="$HOME/.local/share/applications/pwrdisk.desktop"

# The tarball defaults to ~/.local even with XDG_DATA_HOME set.
mkdir -p "$(dirname "$bin")" "$(dirname "$launcher")"
cp /bin/false "$bin"
sed -e "s|@BINDIR@|$HOME/.local/bin|g" -e 's|@VERSION@|0.26.0|g' \
    "$repo/packaging/pwrdisk.desktop.in" > "$launcher"
"$helper"
test ! -e "$launcher"
test "$(readlink "$bin")" = "$package_binary"
"$bin" --help >/dev/null
set -- "$XDG_DATA_HOME"/pwrdisk-local-backup.*
test "$#" -eq 1
cmp "$1/pwrdisk" /bin/false
grep -Fxq 'X-AppVersion=0.26.0' "$1/pwrdisk.desktop"

# A second run must leave the backup and compatibility link alone.
"$helper"
set -- "$XDG_DATA_HOME"/pwrdisk-local-backup.*
test "$#" -eq 1
test "$(readlink "$bin")" = "$package_binary"

# A stale launcher can outlive the local binary.
rm -- "$bin"
cp -- "$1/pwrdisk.desktop" "$launcher"
"$helper"
test ! -e "$launcher"
test "$(readlink "$bin")" = "$package_binary"
"$bin" --help >/dev/null

# A custom entry can keep the default command while changing its name.
mkdir -p "$XDG_DATA_HOME/applications"
custom="$XDG_DATA_HOME/applications/pwrdisk.desktop"
sed 's/^Name=PwrDisk$/Name=My disk usage/' "$1/pwrdisk.desktop" > "$custom"
cp -- "$custom" "$fixture/custom-expected"
if "$helper"; then
    echo "Expected the migration to refuse a custom launcher" >&2
    exit 1
fi
cmp "$fixture/custom-expected" "$custom"

# The local binary can also outlive the launcher and take precedence on PATH.
export XDG_DATA_HOME="$fixture/binary-only"
rm -- "$bin"
cp /bin/false "$bin"
"$helper"
test ! -e "$launcher"
test "$(readlink "$bin")" = "$package_binary"
PATH="$(dirname "$bin"):$PATH" pwrdisk --help >/dev/null
set -- "$XDG_DATA_HOME"/pwrdisk-local-backup.*
test "$#" -eq 1
cmp "$1/pwrdisk" /bin/false
test ! -e "$1/pwrdisk.desktop"
