#!/usr/bin/env bash
# Turn Apple's full macOS installer package (InstallAssistant.pkg, from Apple's software update
# catalog) into the installer disk image `wsm base build --iso` takes: an Apple Partition Map disk
# with one HFS+ volume "Install macOS <Name>", holding what `createinstallmedia` would put there:
#
#   /Install macOS <Name>.app                                  (the package's Payload)
#   /Install macOS <Name>.app/Contents/SharedSupport/SharedSupport.dmg  (a copy of the whole .pkg)
#   /BaseSystem/BaseSystem.dmg, BaseSystem.chunklist           (from SharedSupport's update zip)
#
# SharedSupport.dmg is the *package*, not the dmg inside it: the package's postinstall hard-links
# PACKAGE_PATH there, and Tahoe 26.7's installer opens it as a "pkgdmg" (finds the dmg's offset in the
# xar and checks the package's footer). The bare dmg fails with "pkgdmg is missing a footer" and
# "the installer is damaged".
#
# Not bootable on a Mac (no boot.efi or .IAPhysicalMedia): wsm boots BaseSystem itself and only
# needs the volume to run startosinstall from.
#
#   sudo packaging/linux/installer-from-pkg.sh InstallAssistant.pkg "macOS Tahoe 26.7.4.img"
#
# Root: creating, mounting and filling an HFS+ volume. Needs hfsprogs (mkfs.hfsplus), parted,
# util-linux, cpio, python3 and 7z; pbzx.py and bxdiff.py next to it. Scratch space: about twice the
# size of SharedSupport.dmg (it and the update zip inside it, both temporary), next
# to the output (WSM_INSTALLER_TMP to put it elsewhere).
set -euo pipefail
# Never stop silently: name the command that failed.
trap 'printf "error: line %s: %s failed (status %s)\n" "$LINENO" "$BASH_COMMAND" "$?" >&2' ERR

say() { printf '\033[1m==> %s\033[0m\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
# Exactly LENGTH bytes of the package from OFFSET. (Not `tail | head -c`: head closes the pipe
# early, tail dies of SIGPIPE, and pipefail turns that into a failure.)
range() { dd if="$pkg" iflag=skip_bytes,count_bytes skip="$1" count="$2" bs=4M status=none; }

[[ $# -eq 2 ]] || die "usage: sudo $0 InstallAssistant.pkg OUTPUT.img"
[[ $EUID -eq 0 ]] || die "run it with sudo: it creates and mounts an HFS+ volume"
pkg=$(realpath "$1"); out=$(realpath -m "$2")
here=$(cd "$(dirname "$0")" && pwd)
[[ -f $pkg ]] || die "$pkg not found"
[[ ! -e $out ]] || die "$out exists already"
for t in mkfs.hfsplus parted losetup cpio python3 7z blkid; do
    command -v "$t" >/dev/null || die "$t is missing (mkfs.hfsplus: pacman -S hfsprogs)"
done
owner=${SUDO_UID:-0}:${SUDO_GID:-0}
mnt=""; loop=""; tmp=""
cleanup() {
    [[ -n $mnt ]] && mountpoint -q "$mnt" && umount "$mnt"
    [[ -n $mnt ]] && rmdir "$mnt" 2>/dev/null
    [[ -n $loop ]] && losetup -d "$loop"
    [[ -n $tmp ]] && rm -rf "$tmp"
    return 0
}
trap cleanup EXIT

# The package is a xar archive: find Payload and SharedSupport.dmg (offset, length, encoding).
say "reading $pkg"
members=$(python3 -I - "$pkg" <<'EOF'
import struct, sys, zlib
import xml.etree.ElementTree as ET
f = open(sys.argv[1], "rb")
magic, hsize, _ver, toc_len, _toc_raw, _ck = struct.unpack(">4sHHQQI", f.read(28))
if magic != b"xar!":
    sys.exit("not a xar package")
f.seek(hsize)
root = ET.fromstring(zlib.decompress(f.read(toc_len)))
heap = hsize + toc_len
for e in root.iter("file"):
    d = e.find("data")
    if d is not None:
        print(e.findtext("name"), heap + int(d.findtext("offset")), int(d.findtext("length")), d.find("encoding").get("style"))
EOF
)
read -r _ pay_off pay_len _ <<<"$(grep '^Payload ' <<<"$members")" || die "no Payload in the package"
read -r _ ss_off ss_len ss_enc <<<"$(grep '^SharedSupport.dmg ' <<<"$members")" || die "no SharedSupport.dmg in the package (not a full installer?)"
[[ $ss_enc == application/octet-stream ]] || die "SharedSupport.dmg is stored as $ss_enc, expected uncompressed"
(( ss_off + ss_len <= $(stat -c %s "$pkg") )) || die "the package is incomplete (download not finished?)"

# Which installer: the app's name comes from the payload.
app=$(range "$pay_off" "$pay_len" | python3 -I "$here/pbzx.py" | cpio -t --quiet 2>/dev/null \
    | sed -n 's|^\./Applications/\(Install macOS [^/]*\.app\)$|\1|p')
[[ -n $app ]] || die "no 'Install macOS *.app' in the payload"
vol=${app%.app}
say "$app, SharedSupport.dmg $(( ss_len / 1048576 )) MiB"

# Disk: APM with one HFS+ partition (what the guest's build script mounts in Recovery).
pkg_size=$(stat -c %s "$pkg")
size=$(( (pkg_size + 3 * 1024 * 1024 * 1024) / 1048576 ))   # MiB: the package + app + BaseSystem + slack
say "creating $out ($size MiB, sparse)"
truncate -s "${size}M" "$out"
chown "$owner" "$out"
parted -s "$out" mklabel mac mkpart "'$vol'" hfs+ 1MiB 100%   # inner quotes: parted splits names on spaces
loop=$(losetup -P --show -f "$out")
udevadm settle 2>/dev/null || sleep 1
part=$(lsblk -lnpb -o NAME,SIZE "$loop" | awk 'NR > 1 { print $2, $1 }' | sort -n | tail -1 | cut -d' ' -f2)
[[ -b $part ]] || die "no partition device on $loop"
mkfs.hfsplus -v "$vol" "$part" >/dev/null
mnt=$(mktemp -d)
mount -t hfsplus -o rw "$part" "$mnt"

say "installing the app"
range "$pay_off" "$pay_len" | python3 -I "$here/pbzx.py" | (cd "$mnt" && cpio -idm --quiet --no-absolute-filenames)
mv "$mnt/Applications/$app" "$mnt/"
rmdir "$mnt/Applications"
ss="$mnt/$app/Contents/SharedSupport"
mkdir -p "$ss"; chmod 0755 "$ss"

say "copying the package as SharedSupport.dmg (several minutes)"
dd if="$pkg" of="$ss/SharedSupport.dmg" bs=16M status=progress
[[ $(stat -c %s "$ss/SharedSupport.dmg") -eq $pkg_size ]] || die "SharedSupport.dmg came out short (disk full?)"
chmod 0644 "$ss/SharedSupport.dmg"

# BaseSystem: SharedSupport.dmg holds the update zip (com_apple_MobileAsset_MacSoftwareUpdate/*.zip).
# Older installers have the image in its AssetData/Restore ([x86_64]BaseSystem.dmg). Tahoe 26.7+ has
# only AssetData/payloadv2/basesystem_patches/x86_64BaseSystem.dmg, a BXDIFF50 "patch" against an
# empty source: bxdiff.py rebuilds the image from it. Either way Restore/BaseSystem.chunklist
# describes the result and is checked.
say "extracting BaseSystem (the update zip first: several minutes)"
tmp=$(mktemp -d "${WSM_INSTALLER_TMP:-$(dirname "$out")}/.wsm-installer.XXXXXX")
range "$ss_off" "$ss_len" > "$tmp/SharedSupport.dmg"
zip=$(7z l -slt "$tmp/SharedSupport.dmg" | sed -n 's|^Path = \(.*com_apple_MobileAsset_MacSoftwareUpdate/[^/]*\.zip\)$|\1|p' | sed -n 1p)
[[ -n $zip ]] || die "no MacSoftwareUpdate zip in SharedSupport.dmg"
7z e -y -o"$tmp" "$tmp/SharedSupport.dmg" "$zip" >/dev/null
rm -f "$tmp/SharedSupport.dmg"
z="$tmp/$(basename "$zip")"
listing=$(7z l -slt "$z" | sed -n 's#^Path = \(AssetData/.*BaseSystem\.\(dmg\|chunklist\)\)$#\1#p')
dmg=$(grep -m1 '^AssetData/Restore/x86_64BaseSystem\.dmg$' <<<"$listing" \
    || grep -m1 '^AssetData/Restore/BaseSystem\.dmg$' <<<"$listing" \
    || grep -m1 '^AssetData/payloadv2/basesystem_patches/x86_64BaseSystem\.dmg$' <<<"$listing") \
    || die "no x86-64 BaseSystem in the update zip"
chunk=$(grep -m1 '^AssetData/Restore/\(x86_64\)\?BaseSystem\.chunklist$' <<<"$listing") || die "no BaseSystem.chunklist in the update zip"
7z e -y -o"$tmp/bs" "$z" "$dmg" "$chunk" >/dev/null
rm -f "$z"
mkdir -p "$mnt/BaseSystem"
src="$tmp/bs/$(basename "$dmg")"
if [[ $(head -c 8 "$src") == BXDIFF50 ]]; then
    say "rebuilding BaseSystem.dmg from its BXDIFF50 form"
    python3 -I "$here/bxdiff.py" "$src" "$mnt/BaseSystem/BaseSystem.dmg" "$tmp/bs/$(basename "$chunk")"
else
    mv "$src" "$mnt/BaseSystem/BaseSystem.dmg"
fi
cp "$tmp/bs/$(basename "$chunk")" "$mnt/BaseSystem/BaseSystem.chunklist"
rm -rf "$tmp"; tmp=""

sync
umount "$mnt"; rmdir "$mnt"; mnt=""
losetup -d "$loop"; loop=""
say "done: $out"
echo "next: wsm base build --iso \"$out\""
