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

echo "== apps"
python3 "$here/fake-apphost.py" "$work/f.jpg" "$work/apps-in.log" > "$work/aport" &
asrv=$!
sleep 1
"$bin" apps --host 127.0.0.1 --port "$(cat "$work/aport")" --token tok --selftest 2> "$work/apps.log" &
ap=$!
sleep 4
"$bin" windows --once > "$work/w4.json"
wait $ap || { cat "$work/apps.log"; echo "wsmbridge apps selftest failed"; exit 1; }
kill $asrv 2>/dev/null || true
cat "$work/apps.log"; echo "from the bridge:"; sort "$work/apps-in.log" | uniq -c | head -20
grep -q "selftest ok" "$work/apps.log" || { echo "no frames shown"; exit 1; }
python3 -c "import json,sys; w=json.load(open(sys.argv[1])); m=[x for x in w if x['title']=='CI contained']; print(m); assert m and m[0]['w']>=320, 'contained window missing or wrong size'" "$work/w4.json"
grep -q "key 7 30 1" "$work/apps-in.log" && grep -q "key 7 30 0" "$work/apps-in.log" || { echo "the A key did not reach the app host as evdev 30"; exit 1; }
grep -q "^focus" "$work/apps-in.log" || { echo "no focus sent"; exit 1; }
grep -q "formats=5" "$work/apps-in.log" && grep -q "delta frame" "$work/apps-in.log" || { echo "the bridge did not take lossless deltas"; exit 1; }
grep -q "could not read" "$work/apps.log" && { echo "a delta frame the bridge could not read"; exit 1; }

echo "== proxies"
# A Linux window's stand-in: placed where the agent says, then moved, resized, minimised, restored
# and closed through AppKit (--selftest), each of which must come back as an event.
mkfifo "$work/prox.in"
"$bin" proxies --selftest < "$work/prox.in" > "$work/prox.out" 2> "$work/prox.log" &
px=$!
exec 7> "$work/prox.in"
echo '{"op":"set","id":"0xa","title":"CI Linux proxy","x":200,"y":150,"w":640,"h":400}' >&7
for _ in $(seq 25); do
    sleep 0.2
    "$bin" windows --once > "$work/w3.json"
    grep -q 'CI Linux proxy' "$work/w3.json" && break
done
python3 -c "
import json,sys
w=[x for x in json.load(open(sys.argv[1])) if x['title']=='CI Linux proxy']
print(w)
assert w, 'proxy window missing'
x=w[0]
# CGWindowList bounds hold the title bar above the content rect the agent gave.
assert x['x']==200 and x['w']==640 and x['y']+x['h']==550 and x['h']>400, 'proxy at the wrong place'
" "$work/w3.json"
echo '{"op":"selftest","id":"0xa"}' >&7
sleep 9
exec 7>&-
wait $px || true
cat "$work/prox.log"; cat "$work/prox.out"
python3 -c "
import json,sys
ev=[json.loads(l) for l in open(sys.argv[1]) if l.strip()]
kinds=[e['ev'] for e in ev]
print(kinds)
assert kinds[0]=='hello' and ev[0]['w']>0
for k in ['focus','moved','resized','minimized','restored','close']: assert k in kinds, k+' missing'
m=[e for e in ev if e['ev']=='moved'][0]
assert (m['x'],m['y'],m['w'],m['h'])==(240,180,640,400), m
r=[e for e in ev if e['ev']=='resized'][-1]
assert (r['w'],r['h'])==(500,300), r
assert all(e.get('id')=='0xa' for e in ev[1:])
" "$work/prox.out"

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
