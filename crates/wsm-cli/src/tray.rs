//! Linux tray icons in the macOS menu bar (experimental). The host's StatusNotifierItems (what
//! Waybar's tray shows: Steam, Discord, nm-applet, ...) and their menus (dbusmenu) are read with
//! `busctl`; the bridge serves them as text, and a small menu bar app in the guest
//! (`~/Applications/Linux/.Linux Tray.app`) shows a "Linux" menu with one submenu per tray icon.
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

/// `item<TAB>id<TAB>title` lines, each followed by its `menu<TAB>id<TAB>entry id<TAB>depth<TAB>label<TAB>1|0` lines.
pub fn list() -> String {
    let mut out = String::new();
    for it in items() {
        let (svc, path) = split_item(&it);
        let s = |k: &str| prop(&svc, &path, "org.kde.StatusNotifierItem", k).and_then(|v| v.as_str().map(str::to_string)).filter(|t| !t.is_empty());
        let title = s("Title").or_else(|| s("Id")).unwrap_or_else(|| svc.clone());
        let id = item_id(&it);
        out.push_str(&format!("item\t{id}\t{}\n", clean(&title)));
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
  try { return app.doShellScript('c=$(cat "$HOME/.wsm/bridge") && /usr/bin/curl -fsS -m 3 "http://10.0.2.2:${c%% *}/${c#* }/' + path + '"'); } catch (e) { return null; }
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
