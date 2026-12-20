//! macOS follows Linux: dark/light mode, time zone and keyboard layout (and the wallpaper, if you ask
//! for it). Read from the host each time the session agent starts or switches to macOS mode; the
//! guest script only changes what differs, so re-applying costs one SSH round trip.
use crate::linuxapps::sq;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use wsm_core::ssh::Target;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Host {
    pub dark: Option<bool>,
    /// IANA name, e.g. `Europe/Paris`.
    pub timezone: Option<String>,
    /// macOS input source id, e.g. `com.apple.keylayout.French`.
    pub keyboard: Option<String>,
    /// A guest path to the image (already copied).
    pub wallpaper: Option<String>,
}

fn out(cmd: &str, args: &[&str]) -> Option<String> {
    let o = Command::new(cmd).args(args).stderr(std::process::Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Dark or light on Linux: the desktop portal's `color-scheme` (what apps follow), else GNOME/GTK's
/// setting through gsettings.
pub fn host_dark() -> Option<bool> {
    if let Some(s) = out("dbus-send", &["--session", "--print-reply=literal", "--reply-timeout=1000", "--dest=org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop", "org.freedesktop.portal.Settings.ReadOne", "string:org.freedesktop.appearance", "string:color-scheme"]) {
        match portal_scheme(&s) { Some(1) => return Some(true), Some(2) => return Some(false), _ => {} }
    }
    let gs = |key: &str| {
        let mut c = Command::new("gsettings");
        c.args(["get", "org.gnome.desktop.interface", key]).stderr(std::process::Stdio::null());
        // A DCONF_PROFILE naming a missing file (HyDE sets one) makes dconf read nothing and
        // answer every key's default ('default', light): read the user's database instead.
        if std::env::var_os("DCONF_PROFILE").is_some_and(|p| { let p = Path::new(&p); p.is_absolute() && !p.exists() }) { c.env_remove("DCONF_PROFILE"); }
        let o = c.output().ok()?;
        o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    if let Some(s) = gs("color-scheme") {
        if s.contains("dark") { return Some(true); }
        if s.contains("light") { return Some(false); }
        // 'default': fall back to the GTK theme name.
    }
    gs("gtk-theme").map(|t| t.to_lowercase().contains("dark"))
}

/// The portal's answer (`variant uint32 1`): 0 no preference, 1 dark, 2 light.
fn portal_scheme(reply: &str) -> Option<u32> {
    reply.split_whitespace().last()?.parse().ok()
}

pub fn host_timezone() -> Option<String> {
    if let Ok(t) = std::env::var("TZ") && t.contains('/') && !t.starts_with('/') { return Some(t.trim_start_matches(':').to_string()); }
    let link = std::fs::read_link("/etc/localtime").ok()?;
    zone_of(&link)
}

fn zone_of(p: &Path) -> Option<String> {
    let s = p.to_string_lossy();
    let z = s.split_once("zoneinfo/")?.1;
    (!z.is_empty()).then(|| z.trim_start_matches("posix/").to_string())
}

/// The first XKB layout Hyprland uses (`input:kb_layout`), else the system one.
pub fn host_xkb() -> Option<(String, String)> {
    let get = |k: &str| out("hyprctl", &["getoption", k, "-j"]).and_then(|j| serde_json::from_str::<serde_json::Value>(&j).ok())
        .and_then(|v| v["str"].as_str().map(str::to_string)).filter(|s| !s.trim().is_empty() && s != "[[EMPTY]]");
    if let Some(l) = get("input:kb_layout") {
        let v = get("input:kb_variant").unwrap_or_default();
        return Some((l.split(',').next()?.trim().to_string(), v.split(',').next().unwrap_or("").trim().to_string()));
    }
    let s = out("localectl", &["status"])?;
    let field = |k: &str| s.lines().find_map(|l| l.trim().strip_prefix(k)).map(|v| v.trim().split(',').next().unwrap_or("").to_string());
    Some((field("X11 Layout:")?, field("X11 Variant:").unwrap_or_default()))
}

/// XKB layout (and variant) -> macOS keyboard layout. Only layouts with a plain macOS equivalent.
pub fn mac_layout(layout: &str, variant: &str) -> Option<&'static str> {
    Some(match (layout, variant) {
        ("us", "intl" | "altgr-intl") => "com.apple.keylayout.USInternational-PC",
        ("us", "dvorak") => "com.apple.keylayout.Dvorak",
        ("us", "colemak") => "com.apple.keylayout.Colemak",
        ("us", _) => "com.apple.keylayout.US",
        ("gb", _) => "com.apple.keylayout.British-PC",
        ("fr", "bepo" | "bepo_afnor") => "com.apple.keylayout.French-PC",
        ("fr", _) => "com.apple.keylayout.French-PC",
        ("be", _) => "com.apple.keylayout.Belgian",
        ("ch", "fr") => "com.apple.keylayout.SwissFrench",
        ("ch", _) => "com.apple.keylayout.SwissGerman",
        ("de", _) => "com.apple.keylayout.German",
        ("at", _) => "com.apple.keylayout.Austrian",
        ("es", _) => "com.apple.keylayout.Spanish-ISO",
        ("pt", _) => "com.apple.keylayout.Portuguese",
        ("br", _) => "com.apple.keylayout.Brazilian-ABNT2",
        ("it", _) => "com.apple.keylayout.Italian-Pro",
        ("nl", _) => "com.apple.keylayout.Dutch",
        ("se", _) => "com.apple.keylayout.Swedish-Pro",
        ("no", _) => "com.apple.keylayout.Norwegian",
        ("dk", _) => "com.apple.keylayout.Danish",
        ("fi", _) => "com.apple.keylayout.Finnish",
        ("pl", _) => "com.apple.keylayout.PolishPro",
        ("cz", _) => "com.apple.keylayout.Czech",
        ("ru", _) => "com.apple.keylayout.RussianWin",
        ("ua", _) => "com.apple.keylayout.Ukrainian-PC",
        ("tr", _) => "com.apple.keylayout.Turkish-QWERTY-PC",
        ("ca", "fr" | "") => "com.apple.keylayout.Canadian-CSA",
        ("jp", _) => "com.apple.keylayout.US",
        _ => return None,
    })
}

/// The wallpaper hyprpaper or swww shows, if either is used.
pub fn host_wallpaper() -> Option<PathBuf> {
    if let Some(s) = out("swww", &["query"]) {
        // "DP-1: 2560x1440, scale: 1, currently displaying: image: /path/to/img.jpg"
        if let Some(p) = s.lines().next().and_then(|l| l.split_once("image: ")).map(|(_, p)| PathBuf::from(p.trim())) && p.is_file() { return Some(p); }
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let conf = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config")).join("hypr/hyprpaper.conf");
    let text = std::fs::read_to_string(conf).ok()?;
    text.lines().filter_map(|l| l.trim().strip_prefix("wallpaper")).filter_map(|r| r.trim_start().strip_prefix('='))
        .filter_map(|r| r.split_once(',').map(|(_, p)| p.trim().to_string()))
        .map(|p| PathBuf::from(p.strip_prefix("~/").map(|r| home.join(r).to_string_lossy().to_string()).unwrap_or(p)))
        .find(|p| p.is_file())
}

/// Run as the logged-in user inside their GUI session (System Events, input sources).
fn as_gui(cmd: &str) -> String {
    format!("if sudo -n true 2>/dev/null; then sudo -n launchctl asuser \"$(id -u)\" sudo -n -u \"$(id -un)\" {cmd}; else {cmd}; fi")
}

/// JXA that enables and selects an input source now (Text Input Sources API).
const SELECT_INPUT: &str = r#"ObjC.import('Carbon');ObjC.import('Foundation');
function run(argv){var want=argv[0];
var props=$.NSDictionary.dictionaryWithObjectForKey($(want),$.kTISPropertyInputSourceID);
var list=ObjC.castRefToObject($.TISCreateInputSourceList(props,true));
if(!list||list.count==0){return 'missing';}
var src=list.objectAtIndex(0);$.TISEnableInputSource(src);$.TISSelectInputSource(src);return 'ok';}"#;

pub fn script(h: &Host) -> String {
    let mut s = String::new();
    if let Some(dark) = h.dark {
        let (now, want) = (if dark { "Dark" } else { "" }, if dark { "true" } else { "false" });
        s.push_str(&format!(r#"cur=$(defaults read -g AppleInterfaceStyle 2>/dev/null)
if [ "$cur" != "{now}" ]; then
  {set}
  echo "appearance -> {label}"
fi
"#, label = if dark { "dark" } else { "light" },
            set = as_gui(&format!("osascript -e 'tell application \"System Events\" to tell appearance preferences to set dark mode to {want}' >/dev/null 2>&1 || {}",
                if dark { "defaults write -g AppleInterfaceStyle Dark" } else { "defaults delete -g AppleInterfaceStyle 2>/dev/null" }))));
    }
    if let Some(tz) = &h.timezone {
        s.push_str(&format!(r#"tz={z}
if [ -f "/usr/share/zoneinfo/$tz" ] && [ "$(readlink /etc/localtime | sed 's|.*zoneinfo/||')" != "$tz" ]; then
  sudo -n systemsetup -settimezone "$tz" >/dev/null 2>&1 || sudo -n ln -sf "/usr/share/zoneinfo/$tz" /etc/localtime
  echo "time zone -> $tz"
fi
"#, z = sq(tz)));
    }
    if let Some(kb) = &h.keyboard {
        s.push_str(&format!(r#"kb={k}
if ! defaults read com.apple.HIToolbox AppleSelectedInputSources 2>/dev/null | grep -q "$kb\""; then
  r=$({jxa})
  if [ "$r" != ok ]; then
    defaults write com.apple.HIToolbox AppleCurrentKeyboardLayoutInputSourceID "$kb"
    echo "keyboard -> $kb (at next login: $r)"
  else
    echo "keyboard -> $kb"
  fi
fi
"#, k = sq(kb), jxa = as_gui(&format!("osascript -l JavaScript -e {} \"$kb\" 2>/dev/null", sq(SELECT_INPUT)))));
    }
    if let Some(w) = &h.wallpaper {
        s.push_str(&format!(r#"wp={w}
if [ -f "$wp" ] && [ "$(cat ~/.wsm/wallpaper.applied 2>/dev/null)" != "$wp $(stat -f %m "$wp")" ]; then
  {set} && echo "$wp $(stat -f %m "$wp")" > ~/.wsm/wallpaper.applied && echo "wallpaper -> $wp"
fi
"#, w = sq(w), set = as_gui("osascript -e \"tell application \\\"System Events\\\" to tell every desktop to set picture to POSIX file \\\"$wp\\\"\" >/dev/null 2>&1")));
    }
    s
}

/// One login for both systems: the macOS desktop session logs in by itself (the instance's
/// autologin, as `wsm gui start` does), and macOS never locks or asks for its password on its own;
/// locking is Linux's job (hyprlock covers the macOS windows too, and a suspended VM cannot be used).
pub fn session_script() -> String {
    // No macOS hibernation: WSM suspends the whole VM instead, and OpenCore's Apple Account patch
    // answers the VM query with the hibernate counter, which a hibernation would raise above 0.
    r#"[ "$(pmset -g | awk '/hibernatemode/ {print $2}')" = 0 ] || sudo -n pmset -a hibernatemode 0 2>/dev/null
if sudo -n true 2>/dev/null && [ -f /etc/kcpassword ]; then
  u=$(id -un); LW=/Library/Preferences/com.apple.loginwindow
  if [ "$(defaults read $LW autoLoginUser 2>/dev/null)" != "$u" ]; then
    sudo -n defaults write $LW autoLoginUser "$u"
    sudo -n defaults write $LW lastUserName "$u"
    echo "macOS logs in by itself from now on"
  fi
  if ! pgrep -u "$(id -u)" -x Dock >/dev/null 2>&1; then
    # Nobody logged in on the screen: the login window restarts and logs in automatically.
    sudo -n pkill -x loginwindow 2>/dev/null
    i=0; while [ $i -lt 60 ] && ! pgrep -u "$(id -u)" -x Dock >/dev/null 2>&1; do sleep 0.5; i=$((i+1)); done
    pgrep -u "$(id -u)" -x Dock >/dev/null 2>&1 && echo "macOS desktop session logged in" || echo "macOS desktop session did not come up"
  fi
fi
# A cold boot brings the session back: apps and their windows reopen at login after a shutdown
# (GPU instances can't be saved to disk, and wsm shuts macOS down through the login window).
if [ "$(defaults read com.apple.loginwindow TALLogoutSavesState 2>/dev/null)" != 1 ]; then
  defaults write com.apple.loginwindow TALLogoutSavesState -bool true
  defaults write com.apple.loginwindow LoginwindowLaunchesRelaunchApps -bool true
  defaults write -g NSQuitAlwaysKeepsWindows -bool true
  echo "macOS reopens apps and windows after a restart"
fi
if [ ! -f ~/.wsm/nolock ]; then
  mkdir -p ~/.wsm
  pw=$(sudo -n cat /var/db/wsm/firstboot-password 2>/dev/null)
  if [ -n "$pw" ]; then sysadminctl -screenLock off -password "$pw" >/dev/null 2>&1; fi
  defaults write com.apple.screensaver askForPassword -int 0
  defaults -currentHost write com.apple.screensaver idleTime -int 0
  sudo -n pmset -a displaysleep 0 sleep 0 >/dev/null 2>&1
  touch ~/.wsm/nolock
  echo "macOS screen lock off (Linux locks both)"
fi
"#.into()
}

static LAST: Mutex<Option<Host>> = Mutex::new(None);

/// Read the host settings and apply what changed since the last time.
pub fn apply(name: &str, t: &Target) {
    let cfg = wsm_core::config::load();
    let mut h = Host { dark: host_dark(), timezone: host_timezone(), ..Default::default() };
    if let Some((l, v)) = host_xkb() {
        h.keyboard = mac_layout(&l, &v).map(str::to_string);
        if h.keyboard.is_none() { log::info!("settings: no macOS equivalent known for keyboard layout {l} {v}; set it in macOS"); }
    }
    if cfg.session.sync_wallpaper && let Some(p) = host_wallpaper() {
        h.wallpaper = crate::shared::Paths::load(name).host_to_guest(&p).or_else(|| copy_wallpaper(t, &p));
    }
    if LAST.lock().unwrap().as_ref() == Some(&h) { return; }
    let s = script(&h);
    if s.is_empty() { return; }
    match wsm_core::ssh::exec(t, &[format!("mkdir -p ~/.wsm\n{s}")]) {
        Ok(o) => {
            for l in String::from_utf8_lossy(&o.stdout).lines() { log::info!("settings: {l}"); }
            *LAST.lock().unwrap() = Some(h);
        }
        Err(e) => log::warn!("settings: {e:#}"),
    }
}

fn copy_wallpaper(t: &Target, p: &Path) -> Option<String> {
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_else(|| "jpg".into());
    let data = std::fs::read(p).ok()?;
    let dest = format!(".wsm/wallpaper.{ext}");
    let mut c = wsm_core::ssh::command(t, None);
    c.arg(format!("mkdir -p ~/.wsm && cat > ~/{dest} && printf %s \"$HOME/{dest}\""));
    let mut ch = c.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn().ok()?;
    use std::io::Write;
    ch.stdin.take()?.write_all(&data).ok()?;
    let o = ch.wait_with_output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_values() {
        assert_eq!(zone_of(Path::new("/usr/share/zoneinfo/Europe/Paris")).as_deref(), Some("Europe/Paris"));
        assert_eq!(zone_of(Path::new("../usr/share/zoneinfo/posix/America/New_York")).as_deref(), Some("America/New_York"));
        assert_eq!(zone_of(Path::new("/etc/foo")), None);
        assert_eq!(portal_scheme("   variant       uint32 1\n"), Some(1));
        assert_eq!(portal_scheme(""), None);
        assert_eq!(mac_layout("fr", ""), Some("com.apple.keylayout.French-PC"));
        assert_eq!(mac_layout("ch", "fr"), Some("com.apple.keylayout.SwissFrench"));
        assert_eq!(mac_layout("xx", ""), None);
    }

    #[test]
    fn guest_script_parses() {
        let h = Host { dark: Some(true), timezone: Some("Europe/Paris".into()), keyboard: Some("com.apple.keylayout.French-PC".into()), wallpaper: Some("/Users/a/Linux/Pictures/it's.jpg".into()) };
        let s = script(&h);
        assert!(Command::new("sh").args(["-n", "-c", &s]).status().unwrap().success(), "{s}");
        assert!(script(&Host::default()).is_empty());
        assert!(Command::new("sh").args(["-n", "-c", &session_script()]).status().unwrap().success());
    }
}
