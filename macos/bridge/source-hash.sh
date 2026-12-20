#!/bin/sh
# What the committed WSM-Bridge.zip was built from: SHA-256 of the bridge's sources, 16 hex digits.
here=$(cd "$(dirname "$0")" && pwd)
cat "$here/main.swift" "$here/Info.plist" "$here/build.sh" | { command -v sha256sum >/dev/null && sha256sum || shasum -a 256; } | cut -c1-16
