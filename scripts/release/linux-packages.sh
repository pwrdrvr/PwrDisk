#!/usr/bin/env bash
# Run from the repository root after cargo xtask portable.
set -euo pipefail
umask 022
version=${1:?pass the workspace version}
out=$(realpath -m "${2:?pass a new output directory}")
binary="${CARGO_TARGET_DIR:-target}/portable/pwrdisk"
arch=$(uname -m)
case "$arch" in
    x86_64) stable=x64 ;;
    aarch64) stable=arm64 ;;
    *) echo "Unsupported Linux architecture: $arch" >&2; exit 1 ;;
esac
DEB_ARCH=$(dpkg --print-architecture)
GLIBC_MIN=$(scripts/release/linux-glibc.sh "$binary")
export DEB_ARCH GLIBC_MIN
name="pwrdisk-$version-$arch-linux"
deb="PwrDisk-$version-linux-$DEB_ARCH.deb"
native="PwrDisk-$version-linux-$arch"
alias_name="PwrDisk-linux-$stable"
mkdir -p "$(dirname "$out")"
mkdir "$out"
work=$(mktemp -d)
trap 'rm -r -- "$work"' EXIT

# Keep the original archive layout and installer. The scanners follow the
# stripped ELF, so no packaging step may strip the executable again.
mkdir "$work/$name"
cp "$binary" packaging/install.sh packaging/pwrdisk.desktop.in \
    assets/disktree.svg README.md LICENSE THIRD_PARTY_LICENSES "$work/$name/"
echo "$version" > "$work/$name/VERSION"
tar -C "$work" -czf "$out/$name.tar.gz" "$name"

scripts/release/linux-deb.sh "$version" "$binary" "$out"
dpkg-deb -x "$out/$deb" "$work/root"
config="$PWD/packaging/linux-nfpm.yaml"
cd "$work/root"
# Pre-releases sort before the final version as 1.0.0~rc.1 in RPM and
# 1.0.0rc.1 in pacman. A literal hyphen separates pkgver and pkgrel.
PKG_VERSION=${version/-/\~} nfpm package --config "$config" \
    --packager rpm --target "$out/$native.rpm"
PKG_VERSION=${version/-/} nfpm package --config "$config" \
    --packager archlinux --target "$out/$native.pacman"

cd "$out"
# Retain both published download URLs as well as the x64/arm64 aliases.
cp "$name.tar.gz" "pwrdisk-$arch-linux.tar.gz"
if [[ $DEB_ARCH == amd64 ]]; then
    cp "$deb" PwrDisk-linux-amd64.deb
fi
cp "$deb" "$alias_name.deb"
cp "$name.tar.gz" "$alias_name.tar.gz"
for ext in rpm pacman; do
    cp "$native.$ext" "$alias_name.$ext"
done
sha256sum -- *.deb *.rpm *.pacman *.tar.gz \
    > "$alias_name-SHA256SUMS"
for asset in "$name.tar.gz" "$deb" "$native.rpm" "$native.pacman"; do
    sha256sum "$asset" > "$asset.sha256"
done
