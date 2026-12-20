//! Linux tray icons in the macOS menu bar. The host's StatusNotifierItems (what Waybar's tray
//! shows: Steam, Discord, nm-applet, ...), their icons and their menus (dbusmenu) are read with
//! `busctl`; the app bridge serves them (`tray/list`, `trayicon/<id>` as PNG). In the guest the WSM
//! Bridge app (`wsmbridge tray`) gives each one its own menu bar icon with its real image and menu.
//! Without the bridge, a JXA menu bar app (`~/Applications/Linux/.Linux Tray.app`) shows one
//! text-only "Linux" menu with a submenu per tray icon.
//! The other way needs nothing: macOS's own menu bar extras are part of the menu bar, which Linux
//! mode shows as a window.
use serde_json::Value;
use std::process::Command;

fn busctl(args: &[&str]) -> Option<Value> {
    let o = Command::new("busctl").args(["--user", "--json=short", "--"]).args(args).stderr(std::process::Stdio::null()).output().ok()?;
    if !o.status.success() { return None; }
    serde_json::from_slice(&o.stdout).ok()
}

fn prop(service: &str, path: &str, iface: &str, name: &str) -> Option<Value> {
    busctl(&["get-property", service, path, iface, name]).map(|v| v["data"].clone())
}

/// `service/path` as the watcher lists it; a bare service means `/StatusNotifierItem`.
pub fn split_item(s: &str) -> (String, String) {
    match s.find('/') {
        Some(i) => (s[..i].to_string(), s[i..].to_string()),
        None => (s.to_string(), "/StatusNotifierItem".to_string()),
    }
}

/// A bridge-safe id for an item.
pub fn item_id(s: &str) -> String { crate::linuxapps::sanitize(&s.replace(['/', ':'], "_")) }

fn items() -> Vec<String> {
    prop("org.kde.StatusNotifierWatcher", "/StatusNotifierWatcher", "org.kde.StatusNotifierWatcher", "RegisteredStatusNotifierItems")
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())).unwrap_or_default()
}

/// One dbusmenu entry, flattened: depth, id, label, enabled.
#[derive(Debug, PartialEq)]
pub struct Entry { pub depth: usize, pub id: i64, pub label: String, pub enabled: bool }

/// The `(ia{sv}av)` layout as busctl prints it in JSON.
pub fn flatten(node: &Value, depth: usize, out: &mut Vec<Entry>) {
    let Some(a) = node.as_array() else { return };
    let (Some(id), Some(props), Some(kids)) = (a.first().and_then(Value::as_i64), a.get(1), a.get(2).and_then(Value::as_array)) else { return };
    let p = |k: &str| props.get(k).map(|v| &v["data"]);
    if depth > 0 {
        if p("visible").and_then(Value::as_bool) == Some(false) { return; }
        let sep = p("type").and_then(Value::as_str) == Some("separator");
        // Mnemonics: "_Quit" -> "Quit", "__" -> "_".
        let label = if sep { "-".into() } else { p("label").and_then(Value::as_str).unwrap_or("").replace("__", "\u{0}").replace('_', "").replace('\u{0}', "_") };
        if label.is_empty() && kids.is_empty() { return; }
        out.push(Entry { depth, id, label, enabled: p("enabled").and_then(Value::as_bool) != Some(false) });
    }
    for k in kids { flatten(&k["data"], depth + 1, out); }
}

fn menu(service: &str, path: &str) -> Vec<Entry> {
    let Some(mp) = prop(service, path, "org.kde.StatusNotifierItem", "Menu").and_then(|v| v.as_str().map(str::to_string)) else { return Vec::new() };
    let _ = busctl(&["call", service, &mp, "com.canonical.dbusmenu", "AboutToShow", "i", "0"]);
    let Some(v) = busctl(&["call", service, &mp, "com.canonical.dbusmenu", "GetLayout", "iias", "0", "-1", "0"]) else { return Vec::new() };
    let mut out = Vec::new();
    if let Some(root) = v["data"].get(1) { flatten(root, 0, &mut out); }
    out
}

fn clean(s: &str) -> String { s.replace(['\t', '\n'], " ") }

// ------------------------------------------------------------------------------------------ icons

/// Menu bar icons are 22 pt; 44 px covers Retina.
const ICON_PX: u32 = 44;

/// `IconPixmap` (`a(iiay)`: width, height, ARGB32 in network order) as busctl prints it: the size
/// closest to 44 px, as RGBA.
pub fn pick_pixmap(v: &Value) -> Option<(u32, u32, Vec<u8>)> {
    let best = v.as_array()?.iter().filter_map(|e| {
        let a = e.as_array()?;
        let (w, h) = (a.first()?.as_u64()? as u32, a.get(1)?.as_u64()? as u32);
        let px: Vec<u8> = a.get(2)?.as_array()?.iter().map(|b| b.as_u64().unwrap_or(0) as u8).collect();
        (w > 0 && h > 0 && px.len() == (w * h * 4) as usize).then_some((w, h, px))
    }).min_by_key(|(w, _, _)| (*w as i64 - ICON_PX as i64).abs())?;
    let (w, h, mut px) = best;
    for p in px.as_chunks_mut::<4>().0 { p.rotate_left(1); } // ARGB -> RGBA
    Some((w, h, px))
}

/// A PNG of RGBA pixels, uncompressed (stored deflate blocks): tray icons are a few KB.
pub fn png_rgba(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 { c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }; }
        }
        !c
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend(kind);
        out.extend(data);
        let c = crc32(&out[start..]);
        out.extend(c.to_be_bytes());
    }
    let mut raw = Vec::with_capacity((w * 4 + 1) as usize * h as usize);
    for row in rgba.chunks_exact((w * 4) as usize) { raw.push(0); raw.extend(row); }
    let mut z = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (i, b) in blocks.iter().enumerate() {
        z.push(u8::from(i + 1 == blocks.len()));
        z.extend((b.len() as u16).to_le_bytes());
        z.extend((!(b.len() as u16)).to_le_bytes());
        z.extend(*b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw { a = (a + x as u32) % 65521; b = (b + a) % 65521; }
    z.extend(((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend(w.to_be_bytes());
    ihdr.extend(h.to_be_bytes());
    ihdr.extend([8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// A named icon: the item's own theme path first, then the icon themes (tray icons often live in
/// `status/` or `panel/`, not `apps/`).
fn find_tray_icon(name: &str, theme_path: Option<&str>) -> Option<std::path::PathBuf> {
    use std::path::{Path, PathBuf};
    if Path::new(name).is_absolute() { return Path::new(name).exists().then(|| PathBuf::from(name)); }
    if let Some(tp) = theme_path.filter(|t| !t.is_empty()) {
        for ext in ["png", "svg"] {
            let f = Path::new(tp).join(format!("{name}.{ext}"));
            if f.exists() { return Some(f); }
        }
        for size in ["48x48", "64x64", "32x32", "scalable", "24x24", "22x22", "128x128"] {
            for cat in ["apps", "status", "panel"] {
                for ext in ["png", "svg"] {
                    let f = Path::new(tp).join("hicolor").join(size).join(cat).join(format!("{name}.{ext}"));
                    if f.exists() { return Some(f); }
                }
            }
        }
    }
    let mut roots: Vec<PathBuf> = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".icons")).into_iter().collect();
    roots.extend(std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into()).split(':').map(|d| Path::new(d).join("icons")));
    for root in &roots {
        for theme in ["hicolor", "Papirus", "Papirus-Dark", "breeze", "breeze-dark", "Adwaita"] {
            for size in ["48x48", "64x64", "scalable", "32x32", "24x24", "22x22", "symbolic"] {
                for cat in ["status", "panel", "apps"] {
                    for ext in ["png", "svg"] {
                        let f = root.join(theme).join(size).join(cat).join(format!("{name}.{ext}"));
                        if f.exists() { return Some(f); }
                    }
                }
            }
        }
    }
    crate::linuxapps::find_icon(name)
}

/// An icon file as a 44 px PNG (SVG through rsvg-convert or ImageMagick).
fn file_png(f: &std::path::Path) -> Option<Vec<u8>> {
    if f.extension().is_some_and(|e| e == "png") { return std::fs::read(f).ok(); }
    let px = ICON_PX.to_string();
    let o = if wsm_core::hostinfo::which("rsvg-convert").is_some() {
        Command::new("rsvg-convert").args(["-w", &px, "-h", &px]).arg(f).output().ok()?
    } else {
        let m = ["magick", "convert"].into_iter().find_map(wsm_core::hostinfo::which)?;
        Command::new(m).args(["-background", "none", "-resize", &format!("{px}x{px}")]).arg(f).arg("png:-").output().ok()?
    };
    (o.status.success() && o.stdout.starts_with(b"\x89PNG")).then_some(o.stdout)
}

/// FNV-1a, as a short hex tag that changes with the icon.
fn tag(b: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &x in b { h = (h ^ x as u64).wrapping_mul(0x100_0000_01b3); }
    format!("{h:016x}")
}

/// Icons by item id: (what they were made from, PNG, tag). Rebuilt only when the source changes.
type IconCache = std::sync::Mutex<std::collections::HashMap<String, (String, Vec<u8>, String)>>;
type MakePng = Box<dyn Fn() -> Option<Vec<u8>>>;

fn icon_cache() -> &'static IconCache {
    static C: std::sync::OnceLock<IconCache> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// The item's icon tag (empty without one), filling the cache.
fn icon_tag(id: &str, svc: &str, path: &str) -> String {
    let p = |k: &str| prop(svc, path, "org.kde.StatusNotifierItem", k);
    let name = p("IconName").and_then(|v| v.as_str().map(str::to_string)).filter(|n| !n.is_empty());
    let (source, make): (String, MakePng) = match name {
        Some(n) => {
            let tp = p("IconThemePath").and_then(|v| v.as_str().map(str::to_string));
            (format!("name:{n}:{}", tp.clone().unwrap_or_default()), Box::new(move || find_tray_icon(&n, tp.as_deref()).and_then(|f| file_png(&f))))
        }
        None => {
            let Some(v) = p("IconPixmap") else { return String::new() };
            let pm = pick_pixmap(&v);
            (format!("pixmap:{}", tag(v.to_string().as_bytes())), Box::new(move || pm.as_ref().map(|(w, h, px)| png_rgba(*w, *h, px))))
        }
    };
    let mut c = icon_cache().lock().unwrap();
    if let Some((s, _, t)) = c.get(id) && *s == source { return t.clone(); }
    let png = make().unwrap_or_default();
    let t = if png.is_empty() { String::new() } else { tag(&png) };
    c.insert(id.to_string(), (source, png, t.clone()));
    t
}

/// `trayicon/<id>`: the PNG the last list described.
pub fn icon_png(id: &str) -> Option<Vec<u8>> {
    icon_cache().lock().unwrap().get(id).map(|(_, p, _)| p.clone()).filter(|p| !p.is_empty())
}

/// `item<TAB>id<TAB>title<TAB>icon tag` lines, each followed by its `menu<TAB>id<TAB>entry id<TAB>depth<TAB>label<TAB>1|0` lines.
pub fn list() -> String {
    let mut out = String::new();
    for it in items() {
        let (svc, path) = split_item(&it);
        let s = |k: &str| prop(&svc, &path, "org.kde.StatusNotifierItem", k).and_then(|v| v.as_str().map(str::to_string)).filter(|t| !t.is_empty());
        let title = s("Title").or_else(|| s("Id")).unwrap_or_else(|| svc.clone());
        let id = item_id(&it);
        out.push_str(&format!("item\t{id}\t{}\t{}\n", clean(&title), icon_tag(&id, &svc, &path)));
        for e in menu(&svc, &path) {
            out.push_str(&format!("menu\t{id}\t{}\t{}\t{}\t{}\n", e.id, e.depth, clean(&e.label), if e.enabled { 1 } else { 0 }));
        }
    }
    out
}

/// `activate` (the icon's left click) or a menu entry id.
pub fn act(id: &str, what: &str) -> String {
    let Some(it) = items().into_iter().find(|i| item_id(i) == id) else { return "unknown".into() };
    let (svc, path) = split_item(&it);
    let ok = if what == "activate" {
        Command::new("busctl").args(["--user", "--", "call", &svc, &path, "org.kde.StatusNotifierItem", "Activate", "ii", "0", "0"]).status().is_ok_and(|s| s.success())
    } else if let Ok(entry) = what.parse::<i64>() {
        let Some(mp) = prop(&svc, &path, "org.kde.StatusNotifierItem", "Menu").and_then(|v| v.as_str().map(str::to_string)) else { return "error".into() };
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as u32).unwrap_or(0);
        Command::new("busctl").args(["--user", "--", "call", &svc, &mp, "com.canonical.dbusmenu", "Event", "isvu", &entry.to_string(), "clicked", "s", "", &ts.to_string()])
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
    } else { false };
    log::info!("tray: {what} on {it}: {}", if ok { "ok" } else { "failed" });
    if ok { "ok".into() } else { "error".into() }
}

/// The menu bar app (JXA, stay-open, no Dock icon): polls the bridge every 5 s, rebuilds its menu
/// when the list changed, and sends clicks back.
pub const APPLET: &str = r#"ObjC.import('Cocoa');
var app = Application.currentApplication(); app.includeStandardAdditions = true;
var item = null, last = '', target = null;
function call(path) {
  try { return app.doShellScript('c=$(cat "$HOME/.wsm/bridge") && u="${c%% *}/${c#* }/' + path + '" && { /usr/bin/curl -fsS -m 3 "http://127.0.0.1:$u" || /usr/bin/curl -fsS -m 3 "http://10.0.2.2:$u"; }'); } catch (e) { return null; }
}
if (!$.WSMTrayTarget) {
  ObjC.registerSubclass({ name: 'WSMTrayTarget', methods: { 'click:': { types: ['void', ['id']], implementation: function (s) {
    var r = s.representedObject.js.split('|'); call('tray/' + r[0] + '?p=' + r[1]); refresh(); } } } });
}
function add(menu, title, rep, enabled) {
  if (title === '-') { menu.addItem($.NSMenuItem.separatorItem); return null; }
  var mi = $.NSMenuItem.alloc.initWithTitleActionKeyEquivalent($(title), rep ? 'click:' : null, $(''));
  if (rep) { mi.target = target; mi.representedObject = $(rep); }
  mi.enabled = enabled; menu.addItem(mi); return mi;
}
function refresh() {
  var t = call('tray/list');
  if (t === null || t === last) return;
  last = t;
  var lines = t.split(/\r?\n|\r/).filter(function (l) { return l.length; });
  if (!lines.length) { if (item) { item.visible = false; } return; }
  if (!item) {
    item = $.NSStatusBar.systemStatusBar.statusItemWithLength(-1);
    var img = $.NSImage.imageWithSystemSymbolNameAccessibilityDescription('tray.full', 'Linux');
    if (img && !img.isNil()) item.button.image = img; else item.button.title = 'Linux';
  }
  item.visible = true;
  var root = $.NSMenu.alloc.init, stack = [], cur = null;
  lines.forEach(function (l) {
    var f = l.split('\t');
    if (f[0] === 'item') {
      cur = $.NSMenu.alloc.init;
      var top = add(root, f[2], null, true); top.submenu = cur;
      add(cur, 'Open', f[1] + '|activate', true); add(cur, '-');
      stack = [cur];
    } else if (f[0] === 'menu' && cur) {
      var depth = parseInt(f[3], 10);
      stack.length = Math.min(stack.length, depth);
      var parent = stack[stack.length - 1] || cur;
      var mi = add(parent, f[4], f[1] + '|' + f[2], f[5] === '1');
      if (mi) { var sub = $.NSMenu.alloc.init; stack[depth] = sub; mi.submenu = sub; }
    }
  });
  // Entries that got no children keep no empty submenu.
  function prune(m) { for (var i = 0; i < m.numberOfItems; i++) { var it = m.itemAtIndex(i); if (it.hasSubmenu) { if (it.submenu.numberOfItems === 0) { it.submenu = null; } else { prune(it.submenu); } } } }
  prune(root);
  item.menu = root;
}
function run() { target = $.WSMTrayTarget.alloc.init; refresh(); }
function idle() { refresh(); return 5; }
"#;

/// Guest script with the WSM Bridge: retire the JXA applet and run `wsmbridge tray` (one instance;
/// a new URL restarts it).
pub fn bridge_script(url: &str) -> String {
    let open = crate::linuxapps::gui_open(&format!("-n -g -a {} --args tray --url {}", crate::bridge::APP, crate::linuxapps::sq(url)));
    format!(r#"pkill -f "Linux Tray.app/Contents/MacOS" 2>/dev/null
if [ "$(cat ~/.wsm/tray.url 2>/dev/null)" != {u} ]; then pkill -f "wsmbridge tray" 2>/dev/null; sleep 0.3; fi
mkdir -p ~/.wsm && printf %s {u} > ~/.wsm/tray.url
pgrep -f "wsmbridge tray" >/dev/null || {open}
echo "tray: WSM Bridge"
"#, u = crate::linuxapps::sq(url))
}

/// Guest script: build the menu bar app once (rebuilt when the applet source changes) and start it.
pub fn install_script() -> String {
    let fp = format!("{:x}", APPLET.len() * 31 + APPLET.bytes().map(|b| b as usize).sum::<usize>());
    format!(r#"A="$HOME/Applications/Linux/.Linux Tray.app"
if [ "$(cat ~/.wsm/tray.v 2>/dev/null)" != {fp} ] || [ ! -d "$A" ]; then
  T=$(mktemp -d)
  cat > "$T/t.js" <<'WSM_TRAY'
{APPLET}WSM_TRAY
  pkill -f "Linux Tray.app" 2>/dev/null
  rm -rf "$A"
  if osacompile -l JavaScript -s -o "$A" "$T/t.js"; then
    /usr/libexec/PlistBuddy -c "Add :LSUIElement bool true" -c "Set :CFBundleIdentifier org.wsm.linux-tray" "$A/Contents/Info.plist" >/dev/null 2>&1 ||
      /usr/libexec/PlistBuddy -c "Add :CFBundleIdentifier string org.wsm.linux-tray" "$A/Contents/Info.plist" >/dev/null 2>&1
    codesign -f -s - "$A" >/dev/null 2>&1
    printf %s {fp} > ~/.wsm/tray.v
    echo "tray app built"
  else
    echo "tray app failed"
  fi
  rm -rf "$T"
fi
pgrep -f "Linux Tray.app/Contents/MacOS" >/dev/null || {open}
"#, open = crate::linuxapps::gui_open(r#"-g "$HOME/Applications/Linux/.Linux Tray.app""#))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_and_menus() {
        assert_eq!(split_item(":1.42/org/ayatana/NotificationItem/steam"), (":1.42".into(), "/org/ayatana/NotificationItem/steam".into()));
        assert_eq!(split_item("org.kde.StatusNotifierItem-12-1"), ("org.kde.StatusNotifierItem-12-1".into(), "/StatusNotifierItem".into()));
        assert_eq!(item_id(":1.42/org/x"), "_1.42_org_x");
        let layout: Value = serde_json::from_str(r#"[0,{"children-display":{"type":"s","data":"submenu"}},[
            {"type":"(ia{sv}av)","data":[1,{"label":{"type":"s","data":"_Library"}},[]]},
            {"type":"(ia{sv}av)","data":[2,{"type":{"type":"s","data":"separator"}},[]]},
            {"type":"(ia{sv}av)","data":[3,{"label":{"type":"s","data":"Hidden"},"visible":{"type":"b","data":false}},[]]},
            {"type":"(ia{sv}av)","data":[4,{"label":{"type":"s","data":"Status"}},[
                {"type":"(ia{sv}av)","data":[5,{"label":{"type":"s","data":"Away__now"},"enabled":{"type":"b","data":false}},[]]}]]}]]"#).unwrap();
        let mut out = Vec::new();
        flatten(&layout, 0, &mut out);
        assert_eq!(out, vec![
            Entry { depth: 1, id: 1, label: "Library".into(), enabled: true },
            Entry { depth: 1, id: 2, label: "-".into(), enabled: true },
            Entry { depth: 1, id: 4, label: "Status".into(), enabled: true },
            Entry { depth: 2, id: 5, label: "Away_now".into(), enabled: false },
        ]);
    }

    #[test]
    fn icons() {
        // 2x1 ARGB: opaque red, half-transparent blue; plus a 64 px candidate that loses to 44.
        let v: Value = serde_json::from_str(r#"[[2,1,[255,255,0,0,128,0,0,255]],[64,64,[1,2,3]]]"#).unwrap();
        let (w, h, px) = pick_pixmap(&v).unwrap();
        assert_eq!((w, h, px), (2, 1, vec![255, 0, 0, 255, 0, 0, 255, 128]));
        let png = png_rgba(2, 1, &[255, 0, 0, 255, 0, 0, 255, 128]);
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]), "IEND CRC");
        // Python's zlib and a PNG reader agree, when there is one.
        let py = Command::new("python3").args(["-c", "import sys,zlib,struct;d=sys.stdin.buffer.read();i=d.index(b'IDAT');n=struct.unpack('>I',d[i-4:i])[0];r=zlib.decompress(d[i+4:i+4+n]);print(r.hex())"])
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().and_then(|mut c| { use std::io::Write; c.stdin.take().unwrap().write_all(&png)?; c.wait_with_output() });
        if let Ok(o) = py && o.status.success() { assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "00ff0000ff0000ff80"); }
        assert_eq!(tag(b"a").len(), 16);
        let s = bridge_script("http://10.0.2.2:5/t/");
        assert!(Command::new("sh").args(["-n", "-c", &s]).status().unwrap().success(), "{s}");
        assert!(s.contains("--args tray --url 'http://10.0.2.2:5/t/'"), "{s}");
    }

    #[test]
    fn guest_script() {
        let s = install_script();
        assert!(Command::new("sh").args(["-n", "-c", &s]).status().unwrap().success(), "{s}");
        assert!(s.contains("\"$HOME/Applications/Linux/.Linux Tray.app\""), "{s}");
    }
}

#[cfg(test)]
mod live {
    /// With WSM_TRAY_TEST set (a fake watcher on the session bus): the real busctl path.
    #[test]
    fn against_session_bus() {
        if std::env::var_os("WSM_TRAY_TEST").is_none() { return; }
        let l = super::list();
        println!("{l}");
        let id = l.lines().next().unwrap().split('\t').nth(1).unwrap().to_string();
        assert!(l.contains("\tSteam\n") && l.contains("\t5\t2\tAway_now\t0\n") && l.contains("\t2\t1\t-\t1\n"), "{l}");
        assert_eq!(super::act(&id, "activate"), "ok");
        assert_eq!(super::act(&id, "6"), "ok");
    }
}
