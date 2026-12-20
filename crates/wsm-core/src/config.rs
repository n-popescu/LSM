//! Host settings: `$XDG_CONFIG_HOME/wsm/config.toml` (default `~/.config/wsm/config.toml`;
//! Windows: `<home>\config.toml`). Every key is optional; a missing or broken file means defaults.
//!
//! ```toml
//! display = "auto"          # auto | gtk | viewer (Linux: how the macOS screen reaches the host)
//! background = "on-demand"  # on-demand | always | off
//! audio = "auto"            # auto | off | pipewire | pa | alsa (macOS sound through the host)
//! gpu_window = false        # GPU instances (Linux): also open reims-vgpu's own Vulkan window
//! gpu_suspend = "pause"     # pause | shutdown: what suspending a GPU/passthrough instance does
//! monitor = ""              # Hyprland output the macOS desktop is sized for (e.g. "DP-1"); empty: the focused one
//!
//! [session]
//! instance = "default"
//! start_mode = "linux"      # linux | macos: the mode `wsm session agent` starts in
//! launcher_key = "SUPER, A" # Hyprland bind that opens the macOS app launcher in macOS mode
//! toggle_key = "SUPER CTRL, M"
//! on_exit = "suspend"       # what `wsm session start` does to the VM when Hyprland exits: suspend | keep | shutdown
//! hide_bar = "pkill -USR1 -x waybar"
//! show_bar = "pkill -USR1 -x waybar"
//! dock_apps = true          # Linux applications in the macOS Dock and ~/Applications/Linux
//! share_folders = true      # Linux Desktop/Documents/Downloads/... in macOS ~/Linux; macOS home at ~/wsm/<instance>
//! sync_settings = true      # dark mode, time zone and keyboard layout follow Linux
//! sync_wallpaper = false    # the Linux wallpaper (hyprpaper/swww) on the macOS desktop too
//! swap_ctrl_cmd = false     # Linux mode: Ctrl works as Command in macOS windows (Ctrl+C/V/Z/S...)
//! tray = true               # Linux tray icons (Waybar's tray) in a "Linux" menu of the macOS menu bar
//! ```
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub display: String,
    pub background: String,
    pub audio: String,
    /// Linux GPU instances: let reims-vgpu open its own window (zero-copy Vulkan) besides the VNC
    /// socket coherence and the viewer read. Off: the device runs headless.
    pub gpu_window: bool,
    /// GPU and passthrough instances can't be saved to disk (the device blocks migration).
    /// "pause": suspending freezes the VM in RAM (instant resume, RAM stays used); "shutdown":
    /// macOS shuts down (apps reopen at the next boot).
    pub gpu_suspend: String,
    /// Hyprland output (`hyprctl monitors`) whose size and refresh rate the guest desktop follows.
    /// Empty: whichever monitor has focus when the instance is created or started.
    pub monitor: String,
    pub session: Session,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct Session {
    pub instance: String,
    pub start_mode: String,
    pub launcher_key: String,
    pub toggle_key: String,
    pub on_exit: String,
    pub hide_bar: String,
    pub show_bar: String,
    pub dock_apps: bool,
    pub share_folders: bool,
    pub sync_settings: bool,
    pub sync_wallpaper: bool,
    pub tray: bool,
    pub swap_ctrl_cmd: bool,
    /// macOS mode: each Linux window gets a macOS window (title bar, minimise, zoom, close,
    /// Mission Control) that it follows (`wsmbridge proxies`).
    pub proxies: bool,
    /// macOS mode: Linux apps started from macOS run in wsm's app host and each window is
    /// contained in a real macOS window (`wsm-coherence --app-host`, `wsmbridge apps`).
    pub contained: bool,
    /// Apps that stay plain Hyprland apps (not in the app host): part of the program's name, any
    /// case. GPU-heavy apps belong here: the app host copies every frame once more.
    pub plain_apps: Vec<String>,
}

impl Default for Config {
    fn default() -> Self { Config { display: "auto".into(), background: "on-demand".into(), audio: "auto".into(), gpu_window: false, gpu_suspend: "pause".into(), monitor: String::new(), session: Session::default() } }
}

impl Default for Session {
    fn default() -> Self {
        Session {
            instance: "default".into(),
            start_mode: "linux".into(),
            launcher_key: "SUPER, A".into(),
            toggle_key: "SUPER CTRL, M".into(),
            on_exit: "suspend".into(),
            hide_bar: "pkill -USR1 -x waybar".into(),
            show_bar: "pkill -USR1 -x waybar".into(),
            dock_apps: true,
            share_folders: true,
            sync_settings: true,
            sync_wallpaper: false,
            tray: true,
            swap_ctrl_cmd: false,
            proxies: true,
            contained: true,
            plain_apps: ["steam", "minecraft", "prismlauncher", "lunar", "gamescope", "lutris", "heroic", "bottles", "wine", "proton", "obs", "blender", "mpv", "vlc", "claude-desktop", "wsm"].iter().map(|s| s.to_string()).collect(),
        }
    }
}

pub fn path() -> Option<PathBuf> {
    if cfg!(windows) { return crate::paths::home().ok().map(|h| h.join("config.toml")); }
    let base = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("wsm").join("config.toml"))
}

pub fn parse(s: &str) -> Result<Config, String> {
    toml::from_str(s).map_err(|e| e.to_string())
}

/// The current settings (read on every call: they are small and may change while wsmd runs).
pub fn load() -> Config {
    let Some(p) = path() else { return Config::default() };
    match std::fs::read_to_string(&p) {
        Ok(s) => parse(&s).unwrap_or_else(|e| {
            log::warn!("{}: {e}; using defaults", p.display());
            Config::default()
        }),
        Err(_) => Config::default(),
    }
}

/// Set one key (`display`, or `session.on_exit`) in the file, keeping everything else as written.
pub fn set(key: &str, value: &str) -> std::io::Result<PathBuf> {
    let p = path().ok_or_else(|| std::io::Error::other("no config directory (HOME unset)"))?;
    let old = std::fs::read_to_string(&p).unwrap_or_default();
    if let Some(d) = p.parent() { std::fs::create_dir_all(d)?; }
    std::fs::write(&p, set_in(&old, key, value))?;
    Ok(p)
}

/// Text edit behind `set`: replace `name = ...` inside the right table, or add it there.
pub fn set_in(text: &str, key: &str, value: &str) -> String {
    let (table, name) = key.rsplit_once('.').map(|(t, n)| (Some(t), n)).unwrap_or((None, key));
    let line = format!("{name} = {}", toml::Value::String(value.into()));
    let mut out: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    let (mut done, mut seen_table) = (false, table.is_none());
    for l in text.lines() {
        let t = l.trim();
        if t.starts_with('[') && t.ends_with(']') {
            // Leaving the target table without having found the key: add it at its end.
            if !done && current.as_deref() == table && (table.is_some() || out.iter().all(|x| !x.trim().starts_with('['))) {
                while out.last().is_some_and(|x| x.trim().is_empty()) { out.pop(); }
                out.push(line.clone());
                out.push(String::new());
                done = true;
            }
            current = Some(t.trim_matches(|c| c == '[' || c == ']').trim().to_string());
            if current.as_deref() == table { seen_table = true; }
        } else if !done && current.as_deref() == table
            && t.split_once('=').is_some_and(|(k, _)| k.trim() == name) && !t.starts_with('#') {
            out.push(line.clone());
            done = true;
            continue;
        }
        out.push(l.to_string());
    }
    if !done {
        if !seen_table {
            if out.last().is_some_and(|x| !x.trim().is_empty()) { out.push(String::new()); }
            out.push(format!("[{}]", table.unwrap_or_default()));
        }
        out.push(line);
    }
    let mut s = out.join("\n");
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_partial_files() {
        assert_eq!(parse("").unwrap(), Config::default());
        let c = parse("display = \"viewer\"\n[session]\non_exit = \"keep\"\n").unwrap();
        assert_eq!((c.display.as_str(), c.session.on_exit.as_str(), c.session.instance.as_str()), ("viewer", "keep", "default"));
        assert!(parse("display = 3").is_err());
    }

    #[test]
    fn edits_keep_the_rest() {
        assert_eq!(set_in("", "display", "viewer"), "display = \"viewer\"\n");
        let t = "# mine\ndisplay = \"gtk\"\n\n[session]\non_exit = \"keep\"\n";
        assert_eq!(set_in(t, "display", "viewer"), "# mine\ndisplay = \"viewer\"\n\n[session]\non_exit = \"keep\"\n");
        assert_eq!(set_in(t, "background", "always"), "# mine\ndisplay = \"gtk\"\nbackground = \"always\"\n\n[session]\non_exit = \"keep\"\n");
        assert_eq!(set_in(t, "session.on_exit", "suspend"), "# mine\ndisplay = \"gtk\"\n\n[session]\non_exit = \"suspend\"\n");
        assert_eq!(set_in("display = \"gtk\"\n", "session.instance", "mac"), "display = \"gtk\"\n\n[session]\ninstance = \"mac\"\n");
        for (t, k) in [(t, "display"), (t, "background"), (t, "session.on_exit"), (t, "session.start_mode")] {
            assert!(parse(&set_in(t, k, "x")).is_ok(), "{k}");
        }
    }
}
