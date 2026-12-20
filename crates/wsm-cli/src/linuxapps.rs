//! Linux applications inside macOS: a stand-in app per Linux application in `~/Applications/Linux`
//! of the guest (so they are in the Dock, Spotlight, Launchpad/Apps and Cmd-Tab), and the loopback
//! bridge those stand-ins call. The other direction (macOS apps in Linux launchers) is `macapps`.
//!
//! Each stand-in is a stay-open AppleScript applet (`osacompile -s`) with the Linux app's name and
//! icon. Opening it asks the host to launch or raise the Linux app; clicking it in the Dock or
//! Cmd-Tabbing to it raises the Linux window; it quits itself when the app's last window closes,
//! and quitting it (Dock menu, Cmd-Q) closes the Linux windows. While a Linux app has windows its
//! stand-in runs, so the Dock shows it as running, like any Mac app.
//!
//! The bridge listens on 127.0.0.1, which the guest reaches as 10.0.2.2 (QEMU user networking), and
//! takes `GET /<token>/<action>/<app id>`. The guest learns port and token from `~/.wsm/bridge`,
//! and reaches it on its own 127.0.0.1 through the agent's reverse SSH tunnel (macOS's Local
//! Network privacy silently blocks GUI apps from the host's 10.0.2.2), else on 10.0.2.2.
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// One launchable application, from a `.desktop` file (or made up for a window without one).
#[derive(Debug, Clone, PartialEq)]
pub struct App {
    /// Stable id: the desktop file id, sanitised (`org.mozilla.firefox`), or `wm-<class>`.
    pub id: String,
    pub name: String,
    /// Command line with the field codes removed; None for windows without a desktop file.
    pub exec: Option<String>,
    pub icon: Option<String>,
    pub wm_class: Option<String>,
    /// The Exec line as written (field codes kept), for opening files with the app.
    pub exec_raw: Option<String>,
    /// `MimeType=`: what Finder's "Open With" offers this app for.
    pub mimes: Vec<String>,
}

/// Desktop file id -> safe id: letters, digits, `.`, `-`, `_`.
pub fn sanitize(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect()
}

/// Parse the `[Desktop Entry]` group. None for entries that should not be shown.
pub fn parse_desktop(id: &str, text: &str, desktop: &str) -> Option<App> {
    let mut group = "";
    let mut kv: HashMap<&str, &str> = HashMap::new();
    for l in text.lines() {
        let l = l.trim();
        if l.starts_with('[') { group = l; continue; }
        if group != "[Desktop Entry]" || l.starts_with('#') { continue; }
        if let Some((k, v)) = l.split_once('=') { kv.entry(k.trim()).or_insert(v.trim()); }
    }
    let yes = |k: &str| kv.get(k).is_some_and(|v| v.eq_ignore_ascii_case("true"));
    if kv.get("Type").copied() != Some("Application") || yes("NoDisplay") || yes("Hidden") || yes("Terminal") { return None; }
    let listed = |k: &str| kv.get(k).map(|v| v.split(';').any(|d| !d.is_empty() && desktop.split(':').any(|x| x.eq_ignore_ascii_case(d))));
    if listed("OnlyShowIn") == Some(false) || listed("NotShowIn") == Some(true) { return None; }
    let exec = kv.get("Exec").map(|e| strip_field_codes(e)).filter(|e| !e.is_empty())?;
    Some(App {
        id: sanitize(id),
        name: kv.get("Name")?.to_string(),
        exec: Some(exec),
        icon: kv.get("Icon").map(|s| s.to_string()).filter(|s| !s.is_empty()),
        wm_class: kv.get("StartupWMClass").map(|s| s.to_string()),
        exec_raw: kv.get("Exec").map(|s| s.to_string()),
        mimes: kv.get("MimeType").map(|m| m.split(';').filter(|x| !x.is_empty()).map(str::to_string).collect()).unwrap_or_default(),
    })
}

/// `%f %u %F %U %i %c %k` and friends mean nothing when launching without files; `%%` is `%`.
pub fn strip_field_codes(exec: &str) -> String {
    let mut out = String::new();
    let mut it = exec.chars();
    while let Some(c) = it.next() {
        if c == '%' {
            if let Some('%') = it.next() { out.push('%') }
        } else {
            out.push(c);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The Exec line with files or URLs in place of its field codes (desktop entry spec), as a shell
/// command. `%f`/`%u` take the first, `%F`/`%U` all; an Exec without any gets them appended.
pub fn exec_with(exec: &str, args: &[String]) -> String {
    let words = split_exec(exec);
    let mut out: Vec<String> = Vec::new();
    let mut used = false;
    for w in &words {
        match w.as_str() {
            "%F" | "%U" => { out.extend(args.iter().map(|a| sq(a))); used = true; }
            "%f" | "%u" => { if let Some(a) = args.first() { out.push(sq(a)); } used = true; }
            _ => {
                let mut o = String::new();
                let mut it = w.chars().peekable();
                while let Some(c) = it.next() {
                    if c != '%' { o.push(c); continue; }
                    match it.next() {
                        Some('%') => o.push('%'),
                        Some('f' | 'u') => { if let Some(a) = args.first() { o.push_str(a); } used = true; }
                        _ => {}
                    }
                }
                if !o.is_empty() { out.push(sq(&o)); }
            }
        }
    }
    if !used { out.extend(args.iter().map(|a| sq(a))); }
    out.join(" ")
}

/// Exec quoting: words split on spaces, `"..."` groups with `\` escapes.
fn split_exec(exec: &str) -> Vec<String> {
    let (mut words, mut cur, mut q, mut any) = (Vec::new(), String::new(), false, false);
    let mut it = exec.chars();
    while let Some(c) = it.next() {
        match c {
            '"' => { q = !q; any = true; }
            '\\' if q => { if let Some(n) = it.next() { cur.push(n); } }
            ' ' | '\t' if !q => { if any || !cur.is_empty() { words.push(std::mem::take(&mut cur)); any = false; } }
            _ => cur.push(c),
        }
    }
    if any || !cur.is_empty() { words.push(cur); }
    words
}

fn data_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    let sys = std::env::var("XDG_DATA_DIRS").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    home.into_iter().chain(sys.split(':').map(PathBuf::from)).collect()
}

/// Every application the host's menus would show, by id (the first data dir wins, as in XDG).
/// Desktop file ids of wsm's entries for macOS apps (`wsm-macos-<bundle id>`).
fn is_mac_entry(id: &str) -> bool { id.starts_with("wsm-macos-") }

pub fn catalog() -> Vec<App> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "Hyprland".into());
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    for d in data_dirs() {
        let dir = d.join("applications");
        let mut stack = vec![dir.clone()];
        while let Some(p) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&p) else { continue };
            for e in rd.flatten() {
                let path = e.path();
                if path.is_dir() { stack.push(path); continue; }
                if path.extension().is_none_or(|x| x != "desktop") { continue; }
                // Desktop file id: path under applications/ with '/' -> '-'.
                let rel = path.strip_prefix(&dir).unwrap_or(&path).with_extension("");
                let id = rel.to_string_lossy().replace('/', "-");
                if !seen.insert(id.clone()) { continue; }
                // Our own launcher entries for macOS apps (macapps): not Linux apps, and a stand-in
                // of one would put "Safari (Linux)" in macOS.
                if is_mac_entry(&id) { continue; }
                if let Ok(text) = std::fs::read_to_string(&path) && let Some(a) = parse_desktop(&id, &text, &desktop) {
                    apps.push(a);
                }
            }
        }
    }
    apps.sort_by_key(|a| a.name.to_lowercase());
    log::debug!("linux apps: {} in the catalog", apps.len());
    apps
}

/// Which catalog entry a window belongs to: StartupWMClass, desktop id, the id's last part
/// (`org.gnome.Nautilus` for class `nautilus`), the Exec program, or a Steam game's id.
pub fn match_class<'a>(apps: &'a [App], class: &str) -> Option<&'a App> {
    let c = class.to_lowercase();
    if c.is_empty() { return None; }
    if let Some(game) = c.strip_prefix("steam_app_") {
        let needle = format!("rungameid/{game}");
        if let Some(a) = apps.iter().find(|a| a.exec.as_deref().is_some_and(|e| e.contains(&needle))) { return Some(a); }
    }
    let prog = |a: &App| a.exec.as_deref().and_then(|e| e.split_whitespace().find(|w| !w.contains('=') && *w != "env"))
        .map(|p| p.rsplit('/').next().unwrap_or(p).to_lowercase());
    apps.iter().find(|a| a.wm_class.as_deref().is_some_and(|w| w.eq_ignore_ascii_case(&c)))
        .or_else(|| apps.iter().find(|a| a.id.eq_ignore_ascii_case(&c)))
        .or_else(|| apps.iter().find(|a| a.id.rsplit('.').next().is_some_and(|l| l.eq_ignore_ascii_case(&c))))
        .or_else(|| apps.iter().find(|a| prog(a).as_deref() == Some(c.as_str())))
}

/// A stand-in for a window no desktop file describes (a game, a script's window).
pub fn adhoc(class: &str, title: &str) -> App {
    let name = if let Some(g) = class.strip_prefix("steam_app_") {
        if title.is_empty() { format!("Steam game {g}") } else { title.to_string() }
    } else if !title.is_empty() && title.len() <= 40 { title.to_string() } else { class.to_string() };
    let icon = class.strip_prefix("steam_app_").map(|g| format!("steam_icon_{g}"));
    App { id: sanitize(&format!("wm-{class}")), name, exec: None, icon, wm_class: Some(class.to_string()), exec_raw: None, mimes: Vec::new() }
}

/// The best PNG (or SVG) for an icon name: absolute paths as they are, else the hicolor theme and
/// a few common ones, largest raster first, then scalable, then pixmaps.
pub fn find_icon(icon: &str) -> Option<PathBuf> {
    let p = Path::new(icon);
    if p.is_absolute() { return p.exists().then(|| p.to_path_buf()); }
    let themes = ["hicolor", "Papirus", "Papirus-Dark", "breeze", "Adwaita", "AdwaitaLegacy"];
    let sizes = ["512x512", "256x256", "192x192", "128x128", "scalable", "96x96", "64x64", "48x48"];
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(h) = std::env::var_os("HOME") { roots.push(PathBuf::from(h).join(".icons")); }
    roots.extend(data_dirs().into_iter().map(|d| d.join("icons")));
    for size in sizes {
        for root in &roots {
            for theme in themes {
                for ext in ["png", "svg"] {
                    let f = root.join(theme).join(size).join("apps").join(format!("{icon}.{ext}"));
                    if f.exists() { return Some(f); }
                }
            }
        }
    }
    data_dirs().into_iter().map(|d| d.join("pixmaps")).chain([PathBuf::from("/usr/share/pixmaps")])
        .flat_map(|d| ["png", "svg"].map(|e| d.join(format!("{icon}.{e}")))).find(|f| f.exists())
}

/// A 256 px PNG of the app's icon in `dir`, or None (the stand-in keeps the generic applet icon).
fn icon_png(app: &App, dir: &Path) -> Option<PathBuf> {
    let src = find_icon(app.icon.as_deref()?)?;
    let out = dir.join(format!("{}.png", app.id));
    if src.extension().is_some_and(|e| e == "png") {
        std::fs::copy(&src, &out).ok()?;
        // The copy keeps the source's mode, and some icons are read-only (cups): the guest's copy
        // would be too, and no later upload could replace it.
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o644)).ok()?; }
        return Some(out);
    }
    let ok = if wsm_core::hostinfo::which("rsvg-convert").is_some() {
        std::process::Command::new("rsvg-convert").args(["-w", "256", "-h", "256", "-o"]).arg(&out).arg(&src).status()
    } else if let Some(m) = ["magick", "convert"].into_iter().find_map(wsm_core::hostinfo::which) {
        std::process::Command::new(m).args(["-background", "none", "-resize", "256x256"]).arg(&src).arg(&out).status()
    } else {
        log::debug!("icon {}: SVG and no rsvg-convert or ImageMagick", src.display());
        return None;
    };
    ok.is_ok_and(|s| s.success()).then_some(out)
}

/// Single-quote for sh.
pub fn sq(s: &str) -> String { format!("'{}'", s.replace('\'', "'\\''")) }

/// A file name macOS accepts for the bundle (no '/', no ':', not hidden).
pub fn bundle_name(name: &str) -> String {
    let n: String = name.chars().map(|c| if matches!(c, '/' | ':') || c.is_control() { '-' } else { c }).collect();
    let n = n.trim().trim_start_matches('.').to_string();
    if n.is_empty() { "Linux app".into() } else { n }
}

/// The stand-in's AppleScript.
pub fn applet_source(id: &str) -> String {
    format!(r#"property appId : "{id}"
property wasFront : false
property misses : 0

on call(action)
	try
		return do shell script "c=$(cat \"$HOME/.wsm/bridge\") && u=\"${{c%% *}}/${{c#* }}/" & action & "/" & appId & "\" && {{ /usr/bin/curl -fsS -m 2 \"http://127.0.0.1:$u\" || /usr/bin/curl -fsS -m 2 \"http://10.0.2.2:$u\"; }}"
	on error
		return "error"
	end try
end call

on openWith(args)
	-- Files (as POSIX paths) or URLs, opened on Linux; the host maps shared paths or copies the file.
	try
		do shell script "c=$(cat \"$HOME/.wsm/bridge\") && u=\"${{c%% *}}/${{c#* }}/open/" & appId & "\" && {{ /usr/bin/curl -fsS -m 60 -G" & args & " \"http://127.0.0.1:$u\" || /usr/bin/curl -fsS -m 60 -G" & args & " \"http://10.0.2.2:$u\"; }}"
	end try
end openWith

on open theItems
	set args to ""
	repeat with f in theItems
		set args to args & " --data-urlencode " & quoted form of ("p=" & POSIX path of f)
	end repeat
	my openWith(args)
end open

on open location theURL
	my openWith(" --data-urlencode " & quoted form of ("p=" & theURL))
end open location

on run
	my call("launch")
end run

on reopen
	my call("focus")
end reopen

on idle
	-- Cmd-Tab or a Dock click made this frontmost: raise the Linux window.
	set isFront to ((path to frontmost application as text) is (path to me as text))
	if isFront and not wasFront then my call("focus")
	set wasFront to isFront
	set r to my call("alive")
	if r is "no" then
		quit
	else if r is "error" then
		set misses to misses + 1
		if misses > 5 then quit
	else
		set misses to 0
	end if
	return 1
end idle

on quit
	-- Quit from the Dock or Cmd-Q: close the Linux app's windows (it asks about unsaved work itself).
	if my call("alive") is "yes" then my call("close")
	continue quit
end quit
"#)
}

/// What a stand-in depends on: when this changes the stand-in is rebuilt.
fn fingerprint(a: &App, icon: Option<&Path>) -> String {
    let icon_t = icon.and_then(|p| std::fs::metadata(p).ok()?.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    format!("v3|{}|{}|{icon_t}|{}", a.id, a.name, a.mimes.join(","))
}

/// Guest shell script that builds (or rebuilds) one stand-in from `~/.wsm/icons/<id>.png`.
pub fn build_script(a: &App) -> String {
    let name = bundle_name(&a.name);
    let doc = doc_types_script(a);
    format!(r#"A="$HOME/Applications/Linux/"{name}".app"
T=$(mktemp -d)
cat > "$T/s.applescript" <<'WSM_APPLET'
{src}WSM_APPLET
rm -rf "$A"
if osacompile -s -o "$A" "$T/s.applescript"; then
  P="$A/Contents/Info.plist"
  for k in CFBundleName CFBundleDisplayName CFBundleIdentifier; do /usr/libexec/PlistBuddy -c "Delete :$k" "$P" >/dev/null 2>&1; done
  /usr/libexec/PlistBuddy -c "Add :CFBundleName string "{name} -c "Add :CFBundleDisplayName string "{name} -c "Add :CFBundleIdentifier string org.wsm.linux."{id} "$P"
  I="$HOME/.wsm/icons/"{id}".png"
  # The icon: osacompile names droplet.icns (the applet opens files) and adds an Assets.car whose
  # CFBundleIconName icon macOS prefers, so both go and both .icns get the app's.
  R="$A/Contents/Resources"
  if [ -f "$I" ] && sips -s format icns "$I" --out "$R/applet.icns" >/dev/null 2>&1; then
    cp "$R/applet.icns" "$R/droplet.icns"; rm -f "$R/Assets.car"
    /usr/libexec/PlistBuddy -c "Delete :CFBundleIconName" "$P" >/dev/null 2>&1
  fi
{doc}  codesign -f -s - "$A" >/dev/null 2>&1 || true
  touch "$A"
  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$A" >/dev/null 2>&1 || true
  echo "built "{name}
else
  echo "failed "{name}
fi
rm -rf "$T"
"#, name = sq(&name), id = sq(&a.id), src = applet_source(&a.id))
}

/// PlistBuddy lines declaring what the stand-in opens: file extensions from its MIME types (as an
/// alternate handler, so it never takes over a default from a Mac app) and URL schemes from
/// `x-scheme-handler/*` (a Linux browser can then be macOS's default browser).
pub fn doc_types_script(a: &App) -> String {
    let mime = crate::shared::mime();
    let mut exts: Vec<String> = Vec::new();
    let mut schemes: Vec<String> = Vec::new();
    for m in &a.mimes {
        if let Some(sch) = m.strip_prefix("x-scheme-handler/") { schemes.push(sch.to_string()); continue; }
        for e in mime.exts_of(m) { if !exts.contains(&e) { exts.push(e); } }
    }
    let ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'));
    exts.retain(|e| ok(e));
    schemes.retain(|e| ok(e) && e != "file");
    if exts.is_empty() && schemes.is_empty() { return String::new(); }
    let mut c = vec![];
    if !exts.is_empty() {
        c.extend(["Add :CFBundleDocumentTypes array".to_string(), "Add :CFBundleDocumentTypes:0 dict".into(),
            "Add :CFBundleDocumentTypes:0:CFBundleTypeName string Document".into(), "Add :CFBundleDocumentTypes:0:CFBundleTypeRole string Editor".into(),
            "Add :CFBundleDocumentTypes:0:LSHandlerRank string Alternate".into(), "Add :CFBundleDocumentTypes:0:CFBundleTypeExtensions array".into()]);
        c.extend(exts.iter().take(400).map(|e| format!("Add :CFBundleDocumentTypes:0:CFBundleTypeExtensions: string {e}")));
    }
    if !schemes.is_empty() {
        c.extend(["Add :CFBundleURLTypes array".to_string(), "Add :CFBundleURLTypes:0 dict".into(),
            "Add :CFBundleURLTypes:0:CFBundleURLName string Links".into(), "Add :CFBundleURLTypes:0:CFBundleURLSchemes array".into()]);
        c.extend(schemes.iter().map(|s| format!("Add :CFBundleURLTypes:0:CFBundleURLSchemes: string {s}")));
    }
    let args: String = c.iter().map(|x| format!(" -c {}", sq(x))).collect();
    format!("  /usr/libexec/PlistBuddy{args} \"$P\" >/dev/null 2>&1 || true\n")
}

/// Bring the guest's stand-ins in line with `apps`: build new or changed ones (icons first, in one
/// copy), remove those whose app is gone. Runs in the background; logs what it did.
pub fn sync(target: &wsm_core::ssh::Target, apps: &[App]) -> Result<()> {
    let t0 = std::time::Instant::now();
    let tmp = std::env::temp_dir().join(format!("wsm-icons-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    let have = wsm_core::ssh::exec(target, &["mkdir -p ~/.wsm/icons ~/Applications/Linux && chmod -R u+w ~/.wsm/icons && cat ~/.wsm/apps.list 2>/dev/null; true".into()])?;
    let have: HashMap<String, String> = String::from_utf8_lossy(&have.stdout).lines()
        .filter_map(|l| l.split_once('\t').map(|(id, fp)| (id.to_string(), fp.to_string()))).collect();
    let mut want: Vec<(&App, String)> = Vec::new();
    let mut list = String::new();
    for a in apps {
        let icon = icon_png(a, &tmp);
        let fp = format!("{}|{}", fingerprint(a, icon.as_deref()), bundle_name(&a.name));
        list.push_str(&format!("{}\t{fp}\n", a.id));
        if have.get(&a.id) != Some(&fp) { want.push((a, fp)); }
    }
    let keep: HashSet<&str> = apps.iter().map(|a| a.id.as_str()).collect();
    let gone: Vec<&String> = have.keys().filter(|id| !keep.contains(id.as_str()) && !id.starts_with("wm-")).collect();
    if want.is_empty() && gone.is_empty() {
        log::debug!("linux apps: {} stand-ins up to date", apps.len());
        let _ = std::fs::remove_dir_all(&tmp);
        return Ok(());
    }
    // Icons of the ones to build, in one scp.
    let wanted: HashSet<&str> = want.iter().map(|(a, _)| a.id.as_str()).collect();
    for e in std::fs::read_dir(&tmp)?.flatten() {
        if !wanted.contains(e.path().file_stem().unwrap_or_default().to_string_lossy().as_ref()) { let _ = std::fs::remove_file(e.path()); }
    }
    if std::fs::read_dir(&tmp)?.next().is_some() {
        let src = format!("{}/.", tmp.display());
        let copied = wsm_core::ssh::copy(target, &src, ":.wsm/icons/", true).unwrap_or(1) == 0;
        let _ = std::fs::remove_dir_all(&tmp);
        // Not built with the generic icon and recorded as done: the next session tries again.
        anyhow::ensure!(copied, "copying the stand-ins' icons failed");
    }
    let _ = std::fs::remove_dir_all(&tmp);
    let mut built = 0;
    for chunk in want.chunks(15) {
        let script: String = chunk.iter().map(|(a, _)| build_script(a)).collect();
        match wsm_core::ssh::exec(target, &[script]) {
            Ok(o) => {
                let out = String::from_utf8_lossy(&o.stdout);
                built += out.lines().filter(|l| l.starts_with("built ")).count();
                for l in out.lines().filter(|l| l.starts_with("failed ")) { log::warn!("linux apps: osacompile {l}"); }
            }
            Err(e) => log::warn!("linux apps: building stand-ins: {e:#}"),
        }
    }
    // Remove stand-ins of uninstalled apps by their recorded name.
    for id in &gone {
        if let Some(name) = have.get(*id).and_then(|fp| fp.rsplit('|').next()) {
            let _ = wsm_core::ssh::exec(target, &[format!("rm -rf \"$HOME/Applications/Linux/\"{}.app", sq(name))]);
        }
    }
    // Ad hoc stand-ins (games, ...) stay listed so they are not rebuilt each session.
    let adhoc: String = have.iter().filter(|(id, _)| id.starts_with("wm-")).map(|(id, fp)| format!("{id}\t{fp}\n")).collect();
    let all = format!("{list}{adhoc}");
    let _ = wsm_core::ssh::exec(target, &[format!("printf %s {} > ~/.wsm/apps.list", sq(&all))]);
    log::info!("linux apps: {built} stand-ins built, {} removed, {} total, in {:.1}s", gone.len(), apps.len(), t0.elapsed().as_secs_f64());
    Ok(())
}

/// Build one stand-in now (a window whose app has none yet), with its icon.
pub fn ensure_one(target: &wsm_core::ssh::Target, a: &App) -> Result<()> {
    let tmp = std::env::temp_dir().join(format!("wsm-icon-{}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    if let Some(p) = icon_png(a, &tmp) {
        let _ = wsm_core::ssh::copy(target, &p.display().to_string(), &format!(":.wsm/icons/{}.png", a.id), false);
    }
    let _ = std::fs::remove_dir_all(&tmp);
    let fp = format!("{}|{}", fingerprint(a, None), bundle_name(&a.name));
    let script = format!("mkdir -p ~/.wsm/icons ~/Applications/Linux\n{}printf '%s\\t%s\\n' {} {} >> ~/.wsm/apps.list\n", build_script(a), sq(&a.id), sq(&fp));
    let o = wsm_core::ssh::exec(target, &[script])?;
    anyhow::ensure!(String::from_utf8_lossy(&o.stdout).contains("built "), "osacompile failed: {}", String::from_utf8_lossy(&o.stderr).trim());
    Ok(())
}

/// Show a "Linux" folder (grid) next to the Trash, once.
pub fn dock_folder_script() -> String {
    r#"if ! defaults read com.apple.dock persistent-others 2>/dev/null | grep -q 'Applications/Linux'; then
  defaults write com.apple.dock persistent-others -array-add "<dict><key>tile-data</key><dict><key>file-data</key><dict><key>_CFURLString</key><string>file://$HOME/Applications/Linux/</string><key>_CFURLStringType</key><integer>15</integer></dict><key>file-label</key><string>Linux</string><key>displayas</key><integer>1</integer><key>showas</key><integer>2</integer><key>arrangement</key><integer>1</integer></dict><key>tile-type</key><string>directory-tile</string></dict>"
  killall Dock
fi
"#.into()
}

/// Linux apps named like a macOS app (Firefox on both) become "Firefox (Linux)" in macOS.
pub fn with_clash_names(mut apps: Vec<App>, mac: &[crate::macapps::MacApp]) -> Vec<App> {
    let mac: HashSet<String> = mac.iter().map(|m| m.name.to_lowercase()).collect();
    for a in &mut apps { if mac.contains(&a.name.to_lowercase()) { a.name = format!("{} (Linux)", a.name); } }
    apps
}

/// Spotlight (and Tahoe's Apps view, which searches through it) finds the stand-ins only on an
/// indexed volume: turn indexing on for the system volume if `wsm tune` (before 0.2) turned it off,
/// and index the stand-ins now rather than whenever Spotlight gets to them.
pub fn spotlight_script() -> String {
    r#"if sudo -n true 2>/dev/null && mdutil -s / 2>/dev/null | grep -q 'disabled'; then sudo -n mdutil -i on / >/dev/null 2>&1; fi
mdimport "$HOME/Applications/Linux" >/dev/null 2>&1 || true
"#.into()
}

/// Run `open` in the logged-in user's GUI session (SSH sessions are outside it).
pub fn gui_open(args: &str) -> String {
    format!("if sudo -n true 2>/dev/null; then sudo -n launchctl asuser \"$(id -u)\" /usr/bin/open {args}; else /usr/bin/open {args}; fi")
}

// ------------------------------------------------------------------------------------------ bridge

/// What the bridge asks of the agent.
pub trait Host: Send + Sync {
    fn launch(&self, id: &str) -> String;
    fn focus(&self, id: &str) -> String;
    fn alive(&self, id: &str) -> String;
    fn close(&self, id: &str) -> String;
    /// Open files (guest paths) or URLs with the app.
    fn open(&self, id: &str, args: &[String]) -> String;
}

/// `%XX` and `+` decoding of a query value.
pub fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => { out.push(v); i += 2; }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The `p=` values of a query string.
pub fn query_params(q: &str) -> Vec<String> {
    q.split('&').filter_map(|kv| kv.strip_prefix("p=")).map(url_decode).collect()
}

/// Parse `GET /<token>/<action>/<id>[?query] HTTP/1.x`.
pub fn parse_request<'a>(line: &'a str, token: &str) -> Option<(&'a str, &'a str, &'a str)> {
    let target = line.strip_prefix("GET ")?.split_whitespace().next()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut p = path.trim_start_matches('/').splitn(3, '/');
    let (t, action, id) = (p.next()?, p.next()?, p.next()?);
    (t == token && !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))).then_some((action, id, query))
}

/// Serve the bridge on 127.0.0.1 (`port` 0: any free one). Returns the port.
pub fn serve(port: u16, token: String, host: std::sync::Arc<dyn Host>) -> Result<u16> {
    let l = std::net::TcpListener::bind(("127.0.0.1", port)).or_else(|_| std::net::TcpListener::bind(("127.0.0.1", 0)))
        .context("binding the app bridge")?;
    let port = l.local_addr()?.port();
    std::thread::Builder::new().name("app-bridge".into()).spawn(move || {
        for s in l.incoming().flatten() {
            let (host, token) = (host.clone(), token.clone());
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
                let mut r = BufReader::new(&s);
                let mut line = String::new();
                if r.read_line(&mut line).is_err() { return; }
                if let Some(("trayicon", id, _)) = parse_request(line.trim(), &token) {
                    let (code, ty, png) = match crate::tray::icon_png(id) { Some(p) => ("200 OK", "image/png", p), None => ("404 Not Found", "text/plain", Vec::new()) };
                    let _ = write!(&s, "HTTP/1.0 {code}\r\nContent-Type: {ty}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.len());
                    let _ = (&s).write_all(&png);
                    return;
                }
                let body = match parse_request(line.trim(), &token) {
                    Some(("launch", id, _)) => host.launch(id),
                    Some(("focus", id, _)) => host.focus(id),
                    Some(("alive", id, _)) => host.alive(id),
                    Some(("close", id, _)) => host.close(id),
                    Some(("open", id, q)) => host.open(id, &query_params(q)),
                    Some(("tray", "list", _)) => crate::tray::list(),
                    Some(("tray", id, q)) => crate::tray::act(id, query_params(q).first().map(String::as_str).unwrap_or("activate")),
                    Some((a, _, _)) => { log::debug!("app bridge: unknown action {a}"); "unknown".into() }
                    None => { log::warn!("app bridge: refused a request (bad token or path)"); "denied".into() }
                };
                let code = if body == "denied" { "403 Forbidden" } else { "200 OK" };
                let _ = write!(&s, "HTTP/1.0 {code}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            });
        }
    })?;
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIREFOX: &str = "[Desktop Entry]\nType=Application\nName=Firefox\nName[fr]=Firefox FR\nExec=/usr/lib/firefox/firefox %u\nIcon=firefox\nStartupWMClass=firefox\n\n[Desktop Action new-window]\nName=New Window\nExec=firefox --new-window %u\n";

    #[test]
    fn parses_desktop_entries() {
        let a = parse_desktop("firefox", FIREFOX, "Hyprland").unwrap();
        assert_eq!((a.name.as_str(), a.exec.as_deref(), a.icon.as_deref()), ("Firefox", Some("/usr/lib/firefox/firefox"), Some("firefox")));
        assert!(parse_desktop("x", "[Desktop Entry]\nType=Application\nName=X\nExec=x\nNoDisplay=true\n", "Hyprland").is_none());
        assert!(is_mac_entry("wsm-macos-com.apple.Safari") && !is_mac_entry("org.wsm.foo"));
        assert!(parse_desktop("x", "[Desktop Entry]\nType=Application\nName=X\nExec=x\nOnlyShowIn=KDE;\n", "Hyprland").is_none());
        assert!(parse_desktop("x", "[Desktop Entry]\nType=Application\nName=X\nExec=x\nOnlyShowIn=KDE;Hyprland;\n", "Hyprland").is_some());
        assert!(parse_desktop("x", "[Desktop Entry]\nType=Link\nName=X\nURL=x\n", "Hyprland").is_none());
        assert_eq!(strip_field_codes("steam %U --x=%%done"), "steam --x=%done");
    }

    #[test]
    fn opens_files_through_exec() {
        assert_eq!(exec_with("gimp-2.10 %U", &["/a b.png".into(), "/c".into()]), "'gimp-2.10' '/a b.png' '/c'");
        assert_eq!(exec_with("\"/opt/My App/run\" --file=%f -x", &["/it's".into()]), "'/opt/My App/run' '--file=/it'\\''s' '-x'");
        assert_eq!(exec_with("mpv", &["/v.mkv".into()]), "'mpv' '/v.mkv'");
        assert_eq!(exec_with("foo %i %c %%x", &[]), "'foo' '%x'");
        let a = parse_desktop("gimp", "[Desktop Entry]\nType=Application\nName=GIMP\nExec=gimp %U\nMimeType=image/png;x-scheme-handler/https;\n", "").unwrap();
        assert_eq!(a.mimes, vec!["image/png", "x-scheme-handler/https"]);
        let sc = doc_types_script(&a);
        assert!(sc.contains("CFBundleURLSchemes: string https"), "{sc}");
        if !crate::shared::mime().exts_of("image/png").is_empty() { assert!(sc.contains("CFBundleTypeExtensions: string png") && sc.contains("LSHandlerRank string Alternate"), "{sc}"); }
        assert!(std::process::Command::new("sh").args(["-n", "-c", &build_script(&a)]).status().unwrap().success());
    }

    #[test]
    fn matches_windows_to_apps() {
        let apps = vec![
            parse_desktop("firefox", FIREFOX, "").unwrap(),
            parse_desktop("org.gnome.Nautilus", "[Desktop Entry]\nType=Application\nName=Files\nExec=nautilus --new-window %U\n", "").unwrap(),
            parse_desktop("game", "[Desktop Entry]\nType=Application\nName=Hades\nExec=steam steam://rungameid/1145360\nIcon=steam_icon_1145360\n", "").unwrap(),
            parse_desktop("kitty", "[Desktop Entry]\nType=Application\nName=kitty\nExec=env FOO=1 kitty\n", "").unwrap(),
        ];
        assert_eq!(match_class(&apps, "firefox").unwrap().name, "Firefox");
        assert_eq!(match_class(&apps, "org.gnome.Nautilus").unwrap().name, "Files");
        assert_eq!(match_class(&apps, "nautilus").unwrap().name, "Files");
        assert_eq!(match_class(&apps, "steam_app_1145360").unwrap().name, "Hades");
        assert_eq!(match_class(&apps, "kitty").unwrap().name, "kitty");
        assert!(match_class(&apps, "unknown").is_none());
        let g = adhoc("steam_app_42", "Some Game");
        assert_eq!((g.id.as_str(), g.name.as_str(), g.icon.as_deref()), ("wm-steam_app_42", "Some Game", Some("steam_icon_42")));
    }

    #[test]
    fn bridge_requests_and_names() {
        assert_eq!(parse_request("GET /tok/focus/org.mozilla.firefox HTTP/1.1", "tok"), Some(("focus", "org.mozilla.firefox", "")));
        assert_eq!(parse_request("GET /tok/open/gimp?p=%2FUsers%2Fa%20b.png&p=x HTTP/1.1", "tok"), Some(("open", "gimp", "p=%2FUsers%2Fa%20b.png&p=x")));
        assert_eq!(query_params("p=%2FUsers%2Fa%20b.png&p=c+d&q=1&p=50%"), vec!["/Users/a b.png", "c d", "50%"]);
        assert_eq!(parse_request("GET /bad/focus/x HTTP/1.1", "tok"), None);
        assert_eq!(parse_request("GET /tok/focus/../etc HTTP/1.1", "tok"), None);
        assert_eq!(parse_request("POST /tok/focus/x HTTP/1.1", "tok"), None);
        assert_eq!(bundle_name("a/b: c"), "a-b- c");
        assert_eq!(bundle_name(".hidden"), "hidden");
        assert_eq!(sq("it's"), "'it'\\''s'");
        assert!(build_script(&adhoc("x", "Name 'quoted'")).contains("'Name '\\''quoted'\\'''"));
    }

    #[test]
    fn guest_scripts_are_valid_sh() {
        let apps = [adhoc("steam_app_1", "Game: \"Quotes\" & 'more' $(x)"), parse_desktop("firefox", FIREFOX, "").unwrap()];
        let mut all: String = apps.iter().map(build_script).collect();
        all.push_str(&dock_folder_script());
        all.push_str(&spotlight_script());
        all.push_str(&gui_open(&format!("-g -a {}", sq("x y"))));
        let st = std::process::Command::new("sh").args(["-n", "-c", &all]).status().unwrap();
        assert!(st.success(), "sh -n failed for:\n{all}");
        // The applet source survives the quoted heredoc untouched.
        assert!(all.contains("property appId : \"wm-steam_app_1\""));
    }

    #[test]
    fn bridge_serves_over_http() {
        struct H;
        impl Host for H {
            fn launch(&self, id: &str) -> String { format!("launched {id}") }
            fn focus(&self, _: &str) -> String { "ok".into() }
            fn alive(&self, id: &str) -> String { if id == "a" { "yes".into() } else { "no".into() } }
            fn close(&self, _: &str) -> String { "ok".into() }
            fn open(&self, id: &str, a: &[String]) -> String { format!("{id}:{}", a.join("|")) }
        }
        let port = serve(0, "t0k".into(), std::sync::Arc::new(H)).unwrap();
        let get = |p: &str| {
            let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(s, "GET {p} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let mut out = String::new();
            std::io::Read::read_to_string(&mut s, &mut out).unwrap();
            out
        };
        assert!(get("/t0k/alive/a").ends_with("\r\n\r\nyes"));
        assert!(get("/t0k/launch/firefox").ends_with("launched firefox"));
        assert!(get("/nope/alive/a").starts_with("HTTP/1.0 403"));
        assert!(get("/t0k/open/gimp?p=%2Fa%20b&p=c").ends_with("gimp:/a b|c"));
    }
}
