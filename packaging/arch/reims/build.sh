#!/usr/bin/env bash
# Build reims-vgpu (github.com/tqmane/reims-vgpu) for wsm's GPU instances on Linux.
#
# reims-vgpu is a paravirtual GPU: macOS gets a Metal device (reims-graphics-pci, with its own
# guest kexts) and the host runs the work on its GPU through Vulkan; NVIDIA, AMD and Intel all
# work. This builds the pinned commit's QEMU, with wsm's VNC refresh patch so per-app windows
# keep up with the monitor, and installs it where wsm looks:
#
#   $WSM_HOME/runtime/reims/  (default ~/.local/share/wsm/runtime/reims; or WSM_REIMS_DIR)
#     bin/qemu-system-x86_64, bin/reims-vgpu-compile, share/qemu/, ReimsGraphics.rom,
#     kexts/{set.toml,Graft.kext,ReimsGraphics.kext,RgfxGate.kext}, build.json
#
#   packaging/arch/reims/build.sh              build the pinned commit and install
#   REIMS_REV=<commit> .../build.sh            another commit (untested with wsm)
#   REIMS_SRC=~/src/reims-vgpu .../build.sh    use an existing checkout as is
#   WSM_BUILD_JOBS=4 .../build.sh               fewer parallel jobs (the VM running beside it needs the RAM)
#   .../build.sh --uninstall                   remove it (GPU instances can't start without it)
#
# Then: wsm create -n gpu --gpu   (wsm doctor checks the host first)
#
# Needs: rustup (the repository pins a nightly toolchain; rustup fetches it), and (Arch)
#   sudo pacman -S --needed base-devel git python ninja meson pkgconf flex bison cmake clang \
#     glib2 pixman libslirp zlib dtc pipewire libpulse alsa-lib libusb gnutls \
#     vulkan-icd-loader vulkan-headers vulkan-tools wayland libxkbcommon libdecor libdrm mesa gtk3
# Host, to run it: Linux 7.2+, /dev/udmabuf for the kvm group, your GPU's Vulkan driver
# (nvidia-utils / vulkan-radeon / vulkan-intel). Guest: macOS 26.4 or later.
set -euo pipefail

REPO=https://github.com/tqmane/reims-vgpu
PIN=3089c857a20580b1772dad5ab2ff3f7de2896214   # 2026-12-09, Linux/KVM x86-64 guests on Vulkan

here=$(cd "$(dirname "$0")" && pwd)
home=${WSM_HOME:-${XDG_DATA_HOME:-$HOME/.local/share}/wsm}
dest=${WSM_REIMS_DIR:-$home/runtime/reims}
say() { printf '\033[1m==> %s\033[0m\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

if [[ ${1:-} == --uninstall ]]; then
    rm -rf "$dest"
    echo "removed $dest"
    exit 0
fi

[[ $(uname -s) == Linux && $(uname -m) == x86_64 ]] || die "this builds the x86-64 Linux host side only"
command -v cargo >/dev/null || die "install rustup (pacman -S rustup && rustup default stable), then run this again"
command -v rustup >/dev/null || die "the repository pins a nightly toolchain: install rustup (pacman -S rustup), not the rust package"
for t in git make ninja meson pkg-config clang cmake; do
    command -v "$t" >/dev/null || die "$t is missing: see the package list at the top of $0"
done
pkg-config --exists vulkan || die "the Vulkan headers/loader are missing (pacman -S vulkan-icd-loader vulkan-headers)"

if [[ -n ${REIMS_SRC:-} ]]; then
    src=$REIMS_SRC
    [[ -f $src/Makefile ]] || die "REIMS_SRC=$src is not a reims-vgpu checkout"
else
    rev=${REIMS_REV:-$PIN}
    src=${WSM_REIMS_BUILD_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/wsm/reims-vgpu}
    if [[ ! -d $src/.git ]]; then
        say "cloning $REPO"
        git clone --filter=blob:none "$REPO" "$src"
    fi
    git -C "$src" fetch --quiet origin "$rev" 2>/dev/null || git -C "$src" fetch --quiet origin
    # A previous run's VNC patch is undone with the submodule's checkout below.
    git -C "$src" checkout --quiet --force "$rev"
fi
commit=$(git -C "$src" rev-parse HEAD)

say "fetching QEMU's source (vendor/qemu)"
git -C "$src" submodule update --init --depth 1 vendor/qemu 2>/dev/null || git -C "$src" submodule update --init vendor/qemu
git -C "$src/vendor/qemu" checkout --quiet --force HEAD -- .

# wsm's VNC refresh patch: QEMU_VNC_REFRESH_MS lets the VNC socket (coherence windows, the viewer)
# refresh at the monitor's rate instead of stock QEMU's ~33 Hz. Optional: skipped if it no
# longer applies to this QEMU.
patch=$here/../qemu-wsm/vnc-refresh-interval.patch
[[ -f $patch ]] || patch=/usr/share/wsm/qemu-wsm/vnc-refresh-interval.patch
if [[ -f $patch ]] && (cd "$src/vendor/qemu" && patch -p1 --dry-run -s <"$patch" >/dev/null 2>&1); then
    (cd "$src/vendor/qemu" && patch -p1 -s <"$patch")
    vnc=patched
else
    echo "note: wsm's VNC refresh patch does not apply to this QEMU; per-app windows stay at ~33 Hz"
    vnc=stock
fi

# wsm's headless-mode patch: without its own window (REIMS_VGPU_WINDOW=0, how wsm runs it) the
# library offers macOS a fixed 1920x1080 at 60 Hz; REIMS_VGPU_HEADLESS_MODE=<w>x<h>@<hz> sets the
# mode instead, so the desktop matches the monitor. Undone by the checkout above on the next run.
hpatch=$here/headless-mode.patch
[[ -f $hpatch ]] || hpatch=/usr/share/wsm/reims/headless-mode.patch
if [[ -f $hpatch ]] && (cd "$src" && patch -p1 --dry-run -s <"$hpatch" >/dev/null 2>&1); then
    (cd "$src" && patch -p1 -s <"$hpatch")
    headless=patched
else
    echo "note: wsm's headless-mode patch does not apply to this reims-vgpu; macOS stays at 1920x1080, 60 Hz"
    headless=stock
fi

# wsm's GPU export patch (after headless-mode, whose graphics.rs it continues): with
# REIMS_VGPU_EXPORT_SOCKET set, display 0's frames go to wsm-coherence as dma-bufs, so the macOS
# desktop reaches the monitor's rate with no read-back into QEMU and no VNC frames.
gpatch=$here/gpu-export.patch
[[ -f $gpatch ]] || gpatch=/usr/share/wsm/reims/gpu-export.patch
# The patch adds this file; the checkout above leaves an earlier run's copy, untracked, in place.
xfile=crates/reims-vgpu/src/graphics/export.rs
git -C "$src" ls-files --error-unmatch "$xfile" >/dev/null 2>&1 || rm -f "$src/$xfile"
if [[ $headless == patched && -f $gpatch ]] && (cd "$src" && patch -p1 --dry-run -s <"$gpatch" >/dev/null 2>&1); then
    (cd "$src" && patch -p1 -s <"$gpatch")
    export_frames=patched
else
    echo "note: wsm's GPU export patch does not apply to this reims-vgpu; the desktop's frames go through VNC"
    export_frames=stock
fi

say "building reims-vgpu $commit (the Vulkan library, then QEMU; 10-30 minutes the first time)"
# QEMU_CONFIGURE reaches QEMU's configure (the Makefile adds --target-list and --enable-reims-vgpu).
# Every audio backend wsm can pick, GTK off (the device's frames reach wsm over VNC), our prefix.
make -C "$src" qemu -j"${WSM_BUILD_JOBS:-$(nproc)}" \
    QEMU_CONFIGURE="--prefix=$dest --enable-kvm --enable-slirp --enable-vnc --disable-sdl --disable-gtk --disable-docs"
build=$src/build/qemu
[[ -x $build/qemu-system-x86_64 ]] || die "the build produced no $build/qemu-system-x86_64"
"$build/qemu-system-x86_64" -device help 2>/dev/null | grep -q '"reims-graphics-pci"' \
    || die "the built QEMU has no reims-graphics-pci device (was the Vulkan library found?)"

say "installing into $dest"
# Staged, then swapped in whole: a failed install never leaves a half-updated runtime.
stage=$(mktemp -d "${dest%/*}/.reims-stage.XXXXXX" 2>/dev/null || { mkdir -p "${dest%/*}"; mktemp -d "${dest%/*}/.reims-stage.XXXXXX"; })
trap 'rm -rf "$stage"' EXIT
DESTDIR=$stage ninja -C "$build" install >/dev/null
tmp=$stage$dest
install -m755 "$build/reims-vgpu-compile" "$tmp/bin/reims-vgpu-compile"
install -m644 "$src/firmware/prebuilt/ReimsGraphics.rom" "$tmp/ReimsGraphics.rom"
mkdir -p "$tmp/kexts"
cp -a "$src/guest/prebuilt/set.toml" "$src"/guest/prebuilt/*.kext "$tmp/kexts/"
printf '{\n  "reims": "%s",\n  "repo": "%s",\n  "vnc_refresh": "%s",\n  "headless_mode": "%s",\n  "gpu_export": "%s",\n  "built": "%s"\n}\n' \
    "$commit" "$REPO" "$vnc" "$headless" "$export_frames" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >"$tmp/build.json"
rm -rf "$dest.old"
[[ -e $dest ]] && mv "$dest" "$dest.old"
mv "$tmp" "$dest"
rm -rf "$dest.old"

say "done: $dest"
cat <<EOF
Next:
  wsm doctor                      checks the kernel (7.2+), /dev/udmabuf and Vulkan
  wsm create -n gpu --gpu         a GPU instance (Metal); its macOS must be 26.4 or later
  wsm -n gpu gui start            the desktop, or [session] instance = "gpu" for the shared session
EOF
