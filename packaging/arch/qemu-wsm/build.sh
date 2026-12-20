#!/usr/bin/env bash
# Build qemu-system-x86_64 with the VNC refresh patch and install it where wsm looks first
# ($WSM_HOME/runtime/qemu, default ~/.local/share/wsm/runtime/qemu). Only that one binary is
# replaced: qemu-img, the firmware and the option ROMs still come from the distribution, so the
# version built matches the installed qemu-system-x86 package.
#
# Why: stock QEMU's VNC server refreshes at most ~33 times a second, which caps `wsm gui apps`
# (per-app windows) at ~33 fps. Patched, it follows the monitor: 142 fps measured at 144 Hz.
# The full-desktop GTK window (`wsm gui start`) is not affected by the cap and doesn't need this.
#
#   packaging/arch/qemu-wsm/build.sh            build the installed version and install
#   QEMU_VERSION=10.1.2 .../build.sh            pick a version
#   .../build.sh --uninstall                    go back to the distribution's QEMU
#
# Build deps (Arch): sudo pacman -S --needed base-devel meson ninja python glib2 pixman gtk3 \
#                    libepoxy libslirp libaio liburing zstd
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
home=${WSM_HOME:-${XDG_DATA_HOME:-$HOME/.local/share}/wsm}
dest="$home/runtime/qemu"

if [[ ${1:-} == --uninstall ]]; then
    rm -f "$dest/qemu-system-x86_64"
    echo "removed $dest/qemu-system-x86_64; wsm uses the system QEMU again (restart the VM)"
    exit 0
fi

sys_qemu=$(PATH=/usr/bin:/usr/local/bin command -v qemu-system-x86_64 || true)
ver=${QEMU_VERSION:-}
if [[ -z $ver ]]; then
    [[ -n $sys_qemu ]] || { echo "install qemu-system-x86 first (or set QEMU_VERSION)" >&2; exit 1; }
    ver=$("$sys_qemu" --version | sed -n 's/^QEMU emulator version \([0-9.]*\).*/\1/p')
fi
echo "building QEMU $ver (patched) ..."

work=${WSM_QEMU_BUILD_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/wsm/qemu-build}
mkdir -p "$work"
tarball=${QEMU_TARBALL:-$work/qemu-$ver.tar.xz}
if [[ ! -f $tarball ]]; then
    curl -fL --proto '=https' "https://download.qemu.org/qemu-$ver.tar.xz" -o "$tarball.part"
    if command -v gpg >/dev/null && curl -fsL --proto '=https' "https://download.qemu.org/qemu-$ver.tar.xz.sig" -o "$tarball.sig"; then
        gpg --verify "$tarball.sig" "$tarball.part" 2>/dev/null \
            && echo "signature ok" \
            || echo "note: could not verify the signature (import the QEMU release key to check it)"
    fi
    mv "$tarball.part" "$tarball"
fi

src="$work/qemu-$ver"
rm -rf "$src"
tar -xf "$tarball" -C "$work"
patch -d "$src" -p1 < "$here/vnc-refresh-interval.patch"

cd "$src"
# Everything wsm's command line uses, built in (no loadable modules, so the GTK UI can't go
# missing), and nothing else: one target, no docs, no user-mode emulation.
./configure \
    --target-list=x86_64-softmmu \
    --prefix=/usr \
    --enable-kvm --enable-vnc --enable-slirp --enable-gtk --enable-opengl \
    --disable-modules --disable-docs --disable-user --disable-werror \
    --extra-cflags="-O2 -march=native -pipe"
ninja -C build qemu-system-x86_64

install -Dm755 build/qemu-system-x86_64 "$dest/qemu-system-x86_64"
echo
echo "installed $dest/qemu-system-x86_64"
echo "restart the VM to use it: wsm stop <name> && wsm start <name>   (wsm doctor shows which QEMU is used)"
