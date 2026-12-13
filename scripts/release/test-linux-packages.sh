#!/usr/bin/env bash
# Check the files a user downloads, including legacy links and checksums.
set -euo pipefail
export LC_ALL=C
version=${1:?pass the workspace version}
out=$(realpath "${2:?pass the package directory}")
target_dir=${CARGO_TARGET_DIR:-target}
binary="$target_dir/portable/pwrdisk"
glibc=$(scripts/release/linux-glibc.sh "$binary")
arch=$(uname -m)
case "$arch" in
    x86_64) stable=x64; deb_arch=amd64; machine=X86-64 ;;
    aarch64) stable=arm64; deb_arch=arm64; machine=AArch64 ;;
    *) exit 1 ;;
esac
readelf -h "$binary" | grep 'Machine:' | grep -F "$machine"
name="pwrdisk-$version-$arch-linux"
deb="PwrDisk-$version-linux-$deb_arch.deb"
native="PwrDisk-$version-linux-$arch"
alias_name="PwrDisk-linux-$stable"
(
    cd "$out"
    cmp "$name.tar.gz" "pwrdisk-$arch-linux.tar.gz"
    cmp "$name.tar.gz" "$alias_name.tar.gz"
    cmp "$deb" "PwrDisk-linux-$deb_arch.deb"
    cmp "$deb" "$alias_name.deb"
    cmp "$native.rpm" "$alias_name.rpm"
    cmp "$native.pacman" "$alias_name.pacman"
    for file in "$name.tar.gz" "$deb" "$native.rpm" "$native.pacman"; do
        sha256sum "$file" | diff - "$file.sha256"
    done
    # Validate completeness as well as the checksums of listed downloads.
    sha256sum -c "$alias_name-SHA256SUMS"
    printf '%s\n' *.deb *.rpm *.pacman *.tar.gz | sort \
        | diff - <(awk '{print $2}' "$alias_name-SHA256SUMS" | sort)
)

work=$(mktemp -d)
trap 'rm -r -- "$work"' EXIT
test "$(dpkg-deb -f "$out/$deb" Package)" = pwrdisk
test "$(dpkg-deb -f "$out/$deb" Architecture)" = "$deb_arch"
test "$(dpkg-deb -f "$out/$deb" Version)" = "${version/-/\~}"
depends=$(dpkg-deb -f "$out/$deb" Depends)
grep -w libvulkan1 <<<"$depends"
# dpkg-shlibdeps uses the distro's symbol tables and may require a newer
# package version than the symbol names alone indicate.
libc=$(sed -nE 's/.*libc6 \(>= ([^)]+)\).*/\1/p' <<<"$depends")
dpkg --compare-versions "${libc:?missing libc6 dependency}" ge "$glibc"
dpkg-deb -x "$out/$deb" "$work/deb"

rpm_query() {
    rpm --dbpath "$work/rpmdb" -qp "$@" "$out/$native.rpm"
}
test "$(rpm_query --qf '%{NAME} %{VERSION}-%{RELEASE} %{ARCH}')" = \
    "pwrdisk ${version/-/\~}-1 $arch"
rpm_query --requires | grep -Fx vulkan-loader
rpm_query --requires | grep -Fx "glibc >= $glibc"
mkdir "$work/rpm" "$work/pacman"
bsdtar -xf "$out/$native.rpm" -C "$work/rpm"
bsdtar -xf "$out/$native.pacman" -C "$work/pacman"
info="$work/pacman/.PKGINFO"
grep -Fx "pkgname = pwrdisk" "$info"
grep -Fx "pkgver = ${version/-/}-1" "$info"
grep -Fx "arch = $arch" "$info"
grep -Fx "depend = vulkan-icd-loader" "$info"
grep -Fx "depend = glibc>=$glibc" "$info"

check_install() {
    local prefix=$1 bindir=$2
    local desktop="$prefix/share/applications/pwrdisk.desktop"
    cmp "$binary" "$prefix/bin/pwrdisk"
    "$prefix/bin/pwrdisk" --help | grep -F 'usage: pwrdisk'
    desktop-file-validate "$desktop"
    grep -Fx "Exec=$bindir/pwrdisk %f" "$desktop"
    grep -Fx "Exec=$bindir/pwrdisk --disk" "$desktop"
    grep -Fx "X-AppVersion=$version" "$desktop"
    grep -Fx 'Icon=pwrdisk' "$desktop"
    local icons="$prefix/share/icons/hicolor/scalable/apps"
    cmp assets/disktree.svg "$icons/pwrdisk.svg"
}
for format in deb rpm pacman; do
    prefix="$work/$format/usr"
    check_install "$prefix" /usr/bin
    cmp LICENSE "$prefix/share/doc/pwrdisk/copyright"
    cmp THIRD_PARTY_LICENSES "$prefix/share/doc/pwrdisk/THIRD_PARTY_LICENSES"
    helper="$prefix/bin/pwrdisk-migrate-local"
    cmp packaging/pwrdisk-migrate-local "$helper"
    scripts/release/test-linux-deb-migration.sh "$helper"
done

tar -xzf "$out/$name.tar.gz" -C "$work"
for file in README.md LICENSE THIRD_PARTY_LICENSES; do
    cmp "$file" "$work/$name/$file"
done
# Never let exported make/install overrides escape the temporary prefix.
unset BINDIR APPDIR ICONDIR
PREFIX="$work/local" PATH="$work/local/bin:$PATH" "$work/$name/install.sh"
check_install "$work/local" "$work/local/bin"

# All four installations are byte-identical. Verify the trailer once against
# the actual static binaries built by xtask, including the foreign target.
for target in x86_64 aarch64; do
    "$work/local/bin/pwrdisk" extract-scanner "$target" "$work/$target"
    scanner="$target_dir/$target-unknown-linux-musl/release/disktree-scan"
    cmp "$scanner" "$work/$target"
    readelf -l "$work/$target" > "$work/headers"
    if grep -w INTERP "$work/headers"; then
        echo "$target scanner needs a dynamic loader" >&2
        exit 1
    fi
done
