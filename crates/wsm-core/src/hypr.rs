//! Hyprland integration through `hyprctl` (JSON output): find a process's window, move it between
//! workspaces, fullscreen it. The macOS desktop is a QEMU GTK window; while "hidden" it lives on a
//! special (scratchpad) workspace so the guest keeps rendering, like the hidden GPU window on Windows.
use serde_json::Value;
use std::process::Command;
use std::time::{Duration, Instant};

/// The special workspace that parks hidden desktops.
pub const HIDDEN: &str = "special:wsm";

/// Running inside a Hyprland session with hyprctl on PATH?
pub fn available() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() && crate::hostinfo::which("hyprctl").is_some()
}

fn hyprctl(args: &[&str]) -> Option<String> {
    let o = Command::new("hyprctl").args(args).output().ok()?;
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
    hyprctl(&["--batch", &cmds.iter().map(|c| format!("dispatch {c}")).collect::<Vec<_>>().join(" ; ")]).is_some()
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
    fn resolution_policy() {
        assert_eq!(guest_resolution(2560, 1440), (2560, 1440));
        assert_eq!(guest_resolution(3840, 2160), (1920, 1080));
        assert_eq!(guest_resolution(1920, 1080), (1920, 1080));
        assert_eq!(guest_resolution(5120, 1440), (2560, 720));
        assert_eq!(guest_resolution(3440, 1440), (3440, 1440));
    }
}
