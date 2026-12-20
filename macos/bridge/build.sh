#!/bin/sh
# Build "WSM Bridge.app" (x86_64 for the VM, arm64 so CI's Apple-silicon runners can test it),
# ad-hoc signed, zipped to packaging/macos/WSM-Bridge.zip with its source hash beside it.
# Needs Xcode's command line tools (macOS). CI runs this; the result is committed so Linux builds
# of wsm embed it without a Mac.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
out=${1:-$root/packaging/macos}
hash=$("$here/source-hash.sh")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
app="$work/WSM Bridge.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
for arch in x86_64 arm64; do
    xcrun swiftc -O -target "$arch-apple-macos13.0" -o "$work/wsmbridge-$arch" "$here/main.swift" \
        -framework AppKit -framework CoreGraphics -framework ImageIO
done
lipo -create -output "$app/Contents/MacOS/wsmbridge" "$work/wsmbridge-x86_64" "$work/wsmbridge-arm64"
sed "s/SOURCE_HASH/$hash/" "$here/Info.plist" > "$app/Contents/Info.plist"
printf '%s\n' "$hash" > "$app/Contents/Resources/version"
codesign --force --sign - "$app"
mkdir -p "$out"
rm -f "$out/WSM-Bridge.zip"
# Fixed timestamps keep the zip stable across rebuilds of the same binary.
(cd "$work" && find "WSM Bridge.app" -exec touch -h -t 202601010000 {} + && ditto -c -k --keepParent --norsrc --noextattr "WSM Bridge.app" "$out/WSM-Bridge.zip")
printf '%s\n' "$hash" > "$out/WSM-Bridge.source-hash"
echo "built $out/WSM-Bridge.zip ($hash)"
