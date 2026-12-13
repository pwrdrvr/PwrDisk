#!/usr/bin/env bash
# Shared by pull requests and tagged releases on native GitHub runners.
set -euo pipefail
arch=$(uname -m)
case "$arch" in
    x86_64)
        tool=x86_64
        sha=494554fc9105c0bcea5c5e8e6cb9b4ac155ff5b22f27501c9e9e8d8803ca1c15 ;;
    aarch64)
        tool=arm64
        sha=c8fbda66464c76d0dff238ac6edbca5d818c14b333a10611f7dd9a492b7cefde ;;
    *) exit 1 ;;
esac
nfpm=2.49.2
url=https://github.com/goreleaser/nfpm/releases/download/v$nfpm
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
curl -fsSL --retry 3 "$url/nfpm_${nfpm}_Linux_$tool.tar.gz" -o "$dir/nfpm.tgz"
echo "$sha  $dir/nfpm.tgz" | sha256sum -c
tar -C "$dir" -xzf "$dir/nfpm.tgz" nfpm
sudo apt-get install -y --no-install-recommends \
    desktop-file-utils dpkg-dev rpm libarchive-tools

version=$(sed -n '/^\[workspace.package\]/,/^\[workspace.dependencies\]/{
    s/^version = "\(.*\)"/\1/p
}' Cargo.toml)
test "${RELEASE_TAG:-v$version}" = "v${version:?}"
test "${ARCH:-$arch}" = "$arch"
PATH="$dir:$PATH" scripts/release/linux-packages.sh "$version" dist
scripts/release/test-linux-packages.sh "$version" dist
scripts/release/test-linux-install.sh dist
