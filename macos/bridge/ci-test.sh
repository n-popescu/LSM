#!/bin/bash
# CI (macOS runner): exercise the built bridge for real: the window list, and a viewer window fed by
# a fake exporter that records what the viewer sends back. Usage: ci-test.sh path/to/WSM-Bridge.zip
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
ditto -x -k "$1" "$work"
bin="$work/WSM Bridge.app/Contents/MacOS/wsmbridge"
file "$bin"
"$bin" version

echo "== windows"
open -a TextEdit; sleep 3
"$bin" windows --once > "$work/w.json"
python3 -c "import json,sys; w=json.load(open(sys.argv[1])); print(len(w),'windows:',sorted({x['owner'] for x in w})); assert all(set(x)>={'id','pid','owner','title','layer','x','y','w','h'} for x in w); assert any(x['owner']=='TextEdit' for x in w), 'TextEdit missing'" "$work/w.json"
# Streaming mode prints on change and keeps going.
( "$bin" windows --interval 20 > "$work/stream.txt" & p=$!; sleep 1; osascript -e 'tell application "TextEdit" to quit saving no' || true; sleep 1; kill $p ) || true
test "$(wc -l < "$work/stream.txt")" -ge 2 || { echo "the window list did not update when TextEdit quit"; cat "$work/stream.txt" | cut -c1-300; exit 1; }

echo "== view"
sips -s format jpeg -z 240 320 /System/Library/CoreServices/CoreTypes.bundle/Contents/Resources/GenericApplicationIcon.icns --out "$work/f.jpg" >/dev/null
sips -s format png -z 44 44 /System/Library/CoreServices/CoreTypes.bundle/Contents/Resources/GenericApplicationIcon.icns --out "$work/i.png" >/dev/null
python3 "$here/fake-exporter.py" "$work/f.jpg" "$work/posts.log" "$work/i.png" > "$work/port" &
srv=$!
sleep 1
port=$(cat "$work/port")
"$bin" view --url "http://127.0.0.1:$port/tok/" --title "CI Linux window" --selftest 2> "$work/view.log" &
v=$!
sleep 6
"$bin" windows --once > "$work/w2.json"
cat "$work/view.log"
echo "posts:"; cat "$work/posts.log" || true
grep -q "frame 1 320x240" "$work/view.log" || { echo "no frame shown"; exit 1; }
python3 -c "import json,sys; w=json.load(open(sys.argv[1])); m=[x for x in w if x['title']=='CI Linux window']; print(m); assert m and m[0]['w']>=320, 'viewer window missing or wrong size'" "$work/w2.json"
grep -q '"key": *"a"' "$work/posts.log" && grep -q '"meta": *true' "$work/posts.log" || { echo "Cmd+A did not reach the exporter"; exit 1; }
grep -q '"key": *"Enter"' "$work/posts.log" || { echo "Return did not reach the exporter"; exit 1; }
screencapture -x "$work/../bridge-view.png" || true
kill $v 2>/dev/null || true

echo "== tray"
"$bin" tray --url "http://127.0.0.1:$port/tok/" --selftest 2> "$work/tray.log" &
tr=$!
sleep 5
"$bin" tray --url "http://127.0.0.1:$port/tok/" 2> "$work/tray2.log" || true
"$bin" windows --once > "$work/w3.json"
kill $tr 2>/dev/null || true
cat "$work/tray.log" "$work/tray2.log"
echo "posts:"; cat "$work/posts.log"
grep -q "tray 2 items: steam image 18, nm text" "$work/tray.log" || { echo "tray items missing or without the icon"; exit 1; }
grep -q "GET /tok/tray/steam?p=1" "$work/posts.log" || { echo "the tray menu click did not reach the host"; exit 1; }
grep -q "already running" "$work/tray2.log" || { echo "a second tray instance did not step aside"; exit 1; }
python3 -c "import json,sys; w=json.load(open(sys.argv[1])); print('status items:', [x for x in w if x['owner']=='WSM Bridge'])" "$work/w3.json"
kill $srv 2>/dev/null || true
echo "bridge OK"
