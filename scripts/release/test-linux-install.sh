#!/usr/bin/env bash
# Install on clean systems so the build host's -dev packages cannot mask
# a missing runtime dependency. Mount the assets and GUI check read-only.
set -euo pipefail
out=$(realpath "${1:?pass the package directory}")
run_image() {
    docker run --rm -i -v "$out:/dist:ro" \
        -v "$PWD/scripts/release/test-linux-window.sh:/window.sh:ro" \
        "$1" bash -eux
}

run_image "${PWRDISK_UBUNTU_IMAGE:-ubuntu:24.04}" <<'UBUNTU'
export DEBIAN_FRONTEND=noninteractive
apt-get update
arch=$(dpkg --print-architecture)
apt-get install -y --no-install-recommends "/dist/PwrDisk-linux-$arch.deb"
test "$(dpkg-query -W -f='${Architecture}' pwrdisk)" = "$arch"
/usr/bin/pwrdisk --help
for scanner in x86_64 aarch64; do
    /usr/bin/pwrdisk extract-scanner "$scanner" "/tmp/scan-$scanner"
done
apt-get install -y --no-install-recommends xvfb xauth xdotool dbus-daemon \
    mesa-vulkan-drivers fonts-dejavu-core python3-pil
dbus-run-session -- xvfb-run -a bash /window.sh

# The official Arch container is x86_64 only. Exercise ARM64 libalpm with
# Ubuntu providing the libraries (it has no Arch dependency database).
if [ "$(uname -m)" = aarch64 ]; then
    dpkg -r pwrdisk
    apt-get install -y --no-install-recommends pacman-package-manager
    printf '[options]\nArchitecture = auto\nSigLevel = Never\n' > /pacman.conf
    mkdir -p /var/lib/pacman
    pacman --config /pacman.conf -Udd --noconfirm /dist/PwrDisk-linux-*.pacman
    /usr/bin/pwrdisk --help
fi
UBUNTU

run_image fedora:latest <<'FEDORA'
dnf install -y --setopt=install_weak_deps=False /dist/PwrDisk-linux-*.rpm
/usr/bin/pwrdisk --help
FEDORA

if [[ $(uname -m) == x86_64 ]]; then
    run_image archlinux:base <<'ARCH'
pacman -Sy --noconfirm
pacman -U --noconfirm /dist/PwrDisk-linux-*.pacman
/usr/bin/pwrdisk --help
ARCH
fi
