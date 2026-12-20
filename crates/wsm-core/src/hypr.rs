//! Hyprland integration through `hyprctl` (JSON output): find a process's window, move it between
//! workspaces, fullscreen it. The macOS desktop is a QEMU GTK window; while "hidden" it lives on a
//! special (scratchpad) workspace so the guest keeps rendering, like the hidden GPU window on Windows.
use serde_json::Value;
use std::process::Command;
use std::time::{Duration, Instant};

/// The special workspace that parks hidden desktops.
pub const HIDDEN: &str = "special:wsm";

/// A running Hyprland session.
#[derive(Debug, Clone, PartialEq)]
pub struct Instance {
    pub signature: String,
    /// Its Wayland socket (e.g. `wayland-1`), when known.
    pub wl_socket: Option<String>,
    /// Found on disk rather than inherited: commands must be pointed at it explicitly.
    pub discovered: bool,
}

/// The Hyprland session to talk to: this process's own, else the newest live one of this user.
/// wsmd started by systemd at login has no `HYPRLAND_INSTANCE_SIGNATURE`, but still has to hide
/// the QEMU window and read the monitor's refresh rate.
pub fn instance() -> Option<Instance> {
    if let Some(sig) = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE") {
        return Some(Instance { signature: sig.to_string_lossy().into_owned(), wl_socket: std::env::var("WAYLAND_DISPLAY").ok(), discovered: false });
    }
    instance_in(&std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("hypr"))
}

fn instance_in(base: &std::path::Path) -> Option<Instance> {
    let mut best: Option<(std::time::SystemTime, Instance)> = None;
    for e in std::fs::read_dir(base).ok()?.flatten() {
        // hyprland.lock: the compositor's pid, then its Wayland socket name.
        let Ok(lock) = std::fs::read_to_string(e.path().join("hyprland.lock")) else { continue };
        let mut lines = lock.lines();
        let Some(pid) = lines.next().and_then(|l| l.trim().parse::<u32>().ok()) else { continue };
        if !std::path::Path::new(&format!("/proc/{pid}")).exists() { continue; }
        let t = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        let inst = Instance {
            signature: e.file_name().to_string_lossy().into_owned(),
            wl_socket: lines.next().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()),
            discovered: true,
        };
        if best.as_ref().is_none_or(|(bt, _)| t > *bt) { best = Some((t, inst)); }
    }
    best.map(|b| b.1)
}

/// Running inside (or next to) a Hyprland session, with hyprctl on PATH?
pub fn available() -> bool {
    crate::hostinfo::which("hyprctl").is_some() && instance().is_some()
}

/// Environment that puts a child process (QEMU's GTK window) into the Hyprland session when this
/// process wasn't started inside it. Empty when it was, or when there is none.
pub fn session_env() -> Vec<(String, String)> {
    match instance() {
        Some(i) if i.discovered => {
            let mut e = vec![("HYPRLAND_INSTANCE_SIGNATURE".to_string(), i.signature)];
            if std::env::var_os("WAYLAND_DISPLAY").is_none() && let Some(w) = i.wl_socket {
                e.push(("WAYLAND_DISPLAY".into(), w));
            }
            e
        }
        _ => Vec::new(),
    }
}

fn hyprctl(args: &[&str]) -> Option<String> {
    let mut c = Command::new("hyprctl");
    if let Some(i) = instance().filter(|i| i.discovered) { c.args(["--instance", &i.signature]); }
    let t = std::time::Instant::now();
    let o = match c.args(args).output() {
        Ok(o) => o,
        Err(e) => { log::debug!("hyprctl {args:?}: {e}"); return None; }
    };
    if t.elapsed() > Duration::from_millis(500) { log::warn!("slow: hyprctl {} took {} ms", args.first().unwrap_or(&""), t.elapsed().as_millis()); }
    if !o.status.success() { log::debug!("hyprctl {args:?} exited {:?}: {}", o.status.code(), String::from_utf8_lossy(&o.stderr).trim()); }
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

fn json(args: &[&str]) -> Option<Value> {
    serde_json::from_str(&hyprctl(args)?).ok()
}

#[derive(Debug, Clone)]
pub struct Window {
    pub address: String,
    pub workspace: String,
    pub fullscreen: bool,
}

/// The first mapped window owned by `pid`.
pub fn window_of(pid: u32) -> Option<Window> {
    let clients = json(&["clients", "-j"])?;
    clients.as_array()?.iter().find(|c| c["pid"].as_u64() == Some(pid as u64) && c["mapped"].as_bool() != Some(false)).map(|c| Window {
        address: c["address"].as_str().unwrap_or_default().to_string(),
        workspace: c["workspace"]["name"].as_str().unwrap_or_default().to_string(),
        // Older Hyprland: bool; newer: 0 (none) / 1 (maximised) / 2 (fullscreen) ...
        fullscreen: match &c["fullscreen"] { Value::Bool(b) => *b, Value::Number(n) => n.as_u64().unwrap_or(0) >= 2, _ => false },
    })
}

/// A window whose class or title contains `sel` (case-insensitive), or whose address is `sel`:
/// (address, title, class).
pub fn find_window(sel: &str) -> Option<(String, String, String)> {
    let clients = json(&["clients", "-j"])?;
    let s = sel.to_lowercase();
    clients.as_array()?.iter().find(|c| {
        let f = |k: &str| c[k].as_str().unwrap_or_default().to_lowercase();
        f("address") == s || f("class").contains(&s) || f("title").contains(&s)
    }).map(|c| (
        c["address"].as_str().unwrap_or_default().to_string(),
        c["title"].as_str().unwrap_or_default().to_string(),
        c["class"].as_str().unwrap_or_default().to_string(),
    ))
}

/// Wait for `pid` to map a window (QEMU's GTK window appears ~100 ms after start).
pub fn wait_window(pid: u32, limit: Duration) -> Option<Window> {
    let t = Instant::now();
    loop {
        if let Some(w) = window_of(pid) { return Some(w); }
        if t.elapsed() > limit { return None; }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Run dispatchers in one hyprctl call (one IPC round trip, applied atomically from our side).
pub fn batch(cmds: &[String]) -> bool {
    let ok = hyprctl(&["--batch", &cmds.iter().map(|c| format!("dispatch {c}")).collect::<Vec<_>>().join(" ; ")]).is_some();
    if ok { log::debug!("hyprctl: {}", cmds.join(" ; ")); } else { log::warn!("hyprctl failed: {}", cmds.join(" ; ")); }
    ok
}

/// Park the window on the hidden special workspace without switching the user's view.
pub fn hide(w: &Window) -> bool {
    batch(&[format!("movetoworkspacesilent {HIDDEN},address:{}", w.address)])
}

/// Bring the window to `workspace`, switch there, focus it and (optionally) make it fullscreen.
pub fn show(w: &Window, workspace: &str, fullscreen: bool) -> bool {
    let mut cmds = vec![
        format!("movetoworkspace {workspace},address:{}", w.address),
        format!("focuswindow address:{}", w.address),
    ];
    if fullscreen && !w.fullscreen { cmds.push("fullscreen 0".into()); }
    batch(&cmds)
}

/// A client window as `hyprctl clients -j` reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct Client {
    pub address: String,
    pub class: String,
    pub title: String,
    pub workspace: String,
    pub floating: bool,
    pub pid: i64,
    /// Logical size.
    pub size: (i32, i32),
}

pub fn clients() -> Vec<Client> {
    let Some(v) = json(&["clients", "-j"]) else { return Vec::new() };
    v.as_array().map(|a| a.iter().filter(|c| c["mapped"].as_bool() != Some(false)).map(|c| Client {
        address: c["address"].as_str().unwrap_or_default().to_string(),
        class: c["class"].as_str().unwrap_or_default().to_string(),
        title: c["title"].as_str().unwrap_or_default().to_string(),
        workspace: c["workspace"]["name"].as_str().unwrap_or_default().to_string(),
        floating: c["floating"].as_bool().unwrap_or(false),
        pid: c["pid"].as_i64().unwrap_or(0),
        size: (c["size"][0].as_i64().unwrap_or(0) as i32, c["size"][1].as_i64().unwrap_or(0) as i32),
    }).collect()).unwrap_or_default()
}

/// Name of the focused workspace (`name:` prefix not included, as Hyprland reports it).
pub fn active_workspace() -> Option<String> {
    json(&["activeworkspace", "-j"])?["name"].as_str().map(str::to_string)
}

/// Address of the focused window.
pub fn active_window() -> Option<String> {
    json(&["activewindow", "-j"])?["address"].as_str().map(str::to_string).filter(|a| !a.is_empty())
}

/// `hyprctl keyword ...` lines in one call (binds, submaps).
pub fn keywords(lines: &[String]) -> bool {
    let ok = hyprctl(&["--batch", &lines.iter().map(|l| format!("keyword {l}")).collect::<Vec<_>>().join(" ; ")]).is_some();
    if !ok { log::warn!("hyprctl keyword failed: {}", lines.join(" ; ")); }
    ok
}

/// The event socket (`openwindow>>...` lines) of the session.
pub fn socket2() -> Option<std::path::PathBuf> {
    let sig = instance()?.signature;
    let rt = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from);
    rt.map(|r| r.join("hypr").join(&sig).join(".socket2.sock")).filter(|p| p.exists())
        .or_else(|| Some(std::path::PathBuf::from(format!("/tmp/hypr/{sig}/.socket2.sock"))).filter(|p| p.exists()))
}

/// One event line: (`openwindow`, `ADDR,WS,CLASS,TITLE`). Addresses come without `0x`.
pub fn parse_event(line: &str) -> Option<(&str, &str)> {
    line.split_once(">>")
}

/// The focused monitor's usable area in layout coordinates (x, y, w, h): bars' reserved space excluded.
pub fn focused_area() -> Option<(i32, i32, i32, i32)> {
    let mons = json(&["monitors", "-j"])?;
    let m = mons.as_array()?.iter().find(|m| m["focused"].as_bool() == Some(true)).or(mons.as_array()?.first())?;
    let scale = m["scale"].as_f64().filter(|s| *s > 0.0).unwrap_or(1.0);
    let (w, h) = ((m["width"].as_f64()? / scale) as i32, (m["height"].as_f64()? / scale) as i32);
    let r = |i: usize| m["reserved"][i].as_i64().unwrap_or(0) as i32; // left, top, right, bottom
    Some((m["x"].as_i64()? as i32 + r(0), m["y"].as_i64()? as i32 + r(1), w - r(0) - r(2), h - r(1) - r(3)))
}

/// Physical size and refresh rate of the focused monitor.
pub fn focused_monitor() -> Option<(u32, u32, f64)> {
    let mons = json(&["monitors", "-j"])?;
    let m = mons.as_array()?.iter().find(|m| m["focused"].as_bool() == Some(true)).or(mons.as_array()?.first())?;
    Some((m["width"].as_u64()? as u32, m["height"].as_u64()? as u32, m["refreshRate"].as_f64().unwrap_or(60.0)))
}

/// Guest desktop size for a monitor: native up to ~6 MP (3440x1440 ultrawides included); bigger (4K,
/// 5K, super-ultrawide) get exactly half in each direction, which keeps the aspect ratio and scales
/// crisply 2:1. The guest renders in software, so its per-frame cost grows with the pixel count.
pub fn guest_resolution(w: u32, h: u32) -> (u32, u32) {
    let (w, h) = if w as u64 * h as u64 > 3840 * 1600 { (w / 2, h / 2) } else { (w, h) };
    (w.clamp(640, 3840) & !7, h.clamp(480, 2160) & !1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events() {
        assert_eq!(parse_event("openwindow>>55d1a,2,firefox,Mozilla Firefox"), Some(("openwindow", "55d1a,2,firefox,Mozilla Firefox")));
        assert_eq!(parse_event("garbage"), None);
    }

    #[test]
    #[cfg(target_os = "linux")] // liveness is checked through /proc
    fn finds_live_instance_on_disk() {
        let dir = std::env::temp_dir().join(format!("wsm-hypr-test-{}", std::process::id()));
        let live = dir.join("hypr").join("live_sig");
        let dead = dir.join("hypr").join("dead_sig");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::write(live.join("hyprland.lock"), format!("{}\nwayland-1\n", std::process::id())).unwrap();
        std::fs::write(dead.join("hyprland.lock"), "4000000000\nwayland-2\n").unwrap();
        let i = instance_in(&dir.join("hypr")).unwrap();
        assert_eq!((i.signature.as_str(), i.wl_socket.as_deref(), i.discovered), ("live_sig", Some("wayland-1"), true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolution_policy() {
        assert_eq!(guest_resolution(2560, 1440), (2560, 1440));
        assert_eq!(guest_resolution(3840, 2160), (1920, 1080));
        assert_eq!(guest_resolution(1920, 1080), (1920, 1080));
        assert_eq!(guest_resolution(5120, 1440), (2560, 720));
        assert_eq!(guest_resolution(3440, 1440), (3440, 1440));
    }
}
