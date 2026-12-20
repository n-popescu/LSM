//! macOS mode: Linux windows as macOS knows them. Each Linux window on the macOS workspace gets a
//! proxy in the guest (`wsmbridge proxies`): a real macOS window, title bar and traffic lights
//! included, whose transparent content area lies exactly under the Linux window, which Hyprland
//! draws on top of the macOS desktop. What the person does to the proxy happens to the Linux
//! window: dragging the title bar moves it, the green button or a resize resizes it, the yellow
//! one minimises it (out of sight on a special workspace until the Dock gives the proxy back),
//! the red one closes it, and a click on the title bar focuses it. Mission Control and Cmd-`
//! see the proxies as the windows they are.
//!
//! Still to come (docs/HANDOFF.md 4A): a macOS window in front of a proxy does not cover the
//! Linux window, which stays above every macOS window.
//!
//! The wire to the bridge is JSON lines over one SSH session (the bridge's source header).
//! Geometry crosses as guest points with a top-left origin; Hyprland's side is the layout's
//! logical pixels on the guest's monitor, scaled by the guest screen's width in points over the
//! monitor's logical width (the desktop surface is stretched over the monitor that way).

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use wsm_core::hypr;
use wsm_core::ssh::{self, Target};

/// reims-vgpu's own window (`gpu_window`): in macOS mode it is the desktop, over the guest's
/// monitor and under every Linux window.
pub const DESKTOP_CLASS: &str = "reims-vgpu";

/// What a Linux window loses in macOS mode, so the proxy's title bar meets it edge to edge and
/// macOS draws the only frame and shadow: (property, value), and "unset" gives each back.
const NATIVE_LOOK: [(&str, &str); 7] = [
    ("border_size", "0"), ("rounding", "0"), ("no_shadow", "1"), ("no_blur", "1"), ("no_dim", "1"), ("opaque", "1"),
    // Hyprland's own slide would trail every step of a drag in macOS.
    ("no_anim", "1"),
];

fn look(addr: &str, native: bool) -> impl Iterator<Item = String> + '_ {
    NATIVE_LOOK.iter().map(move |(p, v)| format!("setprop address:{addr} {p} {}", if native { v } else { &"unset" }))
}

/// Where minimised Linux windows wait for the Dock to give their proxy back.
pub const MINIMIZED: &str = "special:wsm-min";
/// How long a window keeps the geometry macOS gave it before Hyprland's is sent back: during a
/// drag, a stale reading would pull the proxy back under the pointer.
const HOLD: Duration = Duration::from_millis(250);
/// The tick of the sync loop; Hyprland is asked for its windows every third.
const TICK: Duration = Duration::from_millis(16);

/// A rect: x, y, width, height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct R { pub x: f64, pub y: f64, pub w: f64, pub h: f64 }

/// How the guest's points map onto the layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Map { pub origin: (f64, f64), pub scale: (f64, f64) }

impl Map {
    /// The guest screen of `guest` points shown over a monitor at `origin` of `size` logical pixels.
    pub fn new(origin: (i32, i32), size: (f64, f64), guest: (f64, f64)) -> Option<Map> {
        (size.0 > 0.0 && size.1 > 0.0 && guest.0 > 0.0 && guest.1 > 0.0)
            .then(|| Map { origin: (origin.0 as f64, origin.1 as f64), scale: (guest.0 / size.0, guest.1 / size.1) })
    }
    pub fn to_guest(self, at: (i32, i32), size: (i32, i32)) -> R {
        R { x: (at.0 as f64 - self.origin.0) * self.scale.0, y: (at.1 as f64 - self.origin.1) * self.scale.1,
            w: size.0 as f64 * self.scale.0, h: size.1 as f64 * self.scale.1 }
    }
    /// Layout pixels for a guest rect, rounded.
    pub fn to_host(self, r: R) -> ((i32, i32), (i32, i32)) {
        (((r.x / self.scale.0 + self.origin.0).round() as i32, (r.y / self.scale.1 + self.origin.1).round() as i32),
         ((r.w / self.scale.0).round().max(1.0) as i32, (r.h / self.scale.1).round().max(1.0) as i32))
    }
}

/// What was last sent for a window.
#[derive(Clone, Debug, PartialEq)]
struct Sent { title: String, r: (i64, i64, i64, i64) }

/// The bridge's lines for going from `before` to `now`: `set` for new and changed windows (not for
/// those `held`), `remove` for those gone. `before` is updated.
fn diff(before: &mut HashMap<String, Sent>, now: &[(String, String, R)], held: &HashSet<String>) -> Vec<Value> {
    let mut out = Vec::new();
    let ids: HashSet<&String> = now.iter().map(|(id, _, _)| id).collect();
    before.retain(|id, _| {
        let keep = ids.contains(id);
        if !keep { out.push(json!({"op": "remove", "id": id})); }
        keep
    });
    for (id, title, r) in now {
        let s = Sent { title: title.clone(), r: (r.x.round() as i64, r.y.round() as i64, r.w.round() as i64, r.h.round() as i64) };
        if before.get(id) == Some(&s) || (held.contains(id) && before.contains_key(id)) { continue; }
        out.push(json!({"op": "set", "id": id, "title": title, "x": s.r.0, "y": s.r.1, "w": s.r.2, "h": s.r.3}));
        before.insert(id.clone(), s);
    }
    out
}

/// The Hyprland dispatchers for one event of the bridge's, or none.
fn action(ev: &Value, map: &Map) -> Vec<String> {
    let (Some(kind), Some(id)) = (ev["ev"].as_str(), ev["id"].as_str()) else { return Vec::new() };
    if !id.starts_with("0x") || !id[2..].chars().all(|c| c.is_ascii_hexdigit()) { return Vec::new(); }
    let rect = || Some(R { x: ev["x"].as_f64()?, y: ev["y"].as_f64()?, w: ev["w"].as_f64()?, h: ev["h"].as_f64()? });
    match kind {
        "moved" | "resized" => {
            let Some(r) = rect() else { return Vec::new() };
            let ((x, y), (w, h)) = map.to_host(r);
            let mut v = vec![format!("movewindowpixel exact {x} {y},address:{id}")];
            if kind == "resized" { v.push(format!("resizewindowpixel exact {w} {h},address:{id}")); }
            v
        }
        "minimized" => vec![format!("movetoworkspacesilent {MINIMIZED},address:{id}")],
        "restored" => vec![format!("movetoworkspacesilent name:{},address:{id}", crate::session::MAC_WS),
                           format!("focuswindow address:{id}"), format!("alterzorder top,address:{id}")],
        "close" => vec![format!("closewindow address:{id}")],
        "focus" => vec![format!("focuswindow address:{id}"), format!("alterzorder top,address:{id}")],
        _ => Vec::new(),
    }
}

/// The proxies of one macOS-mode stretch: the bridge's SSH session and the loop that keeps it in
/// step with Hyprland. Dropping it ends both, and the bridge closes every proxy.
pub struct Proxies {
    stop: Arc<AtomicBool>,
    sh: Arc<Shared>,
}

impl Proxies {
    /// Still talking to the bridge (not ended, nor stopped).
    pub fn alive(&self) -> bool { !self.stop.load(Ordering::SeqCst) }
}

impl Drop for Proxies {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(mut c) = self.sh.child.lock().unwrap().take() { let _ = c.kill(); let _ = c.wait(); }
        // Linux mode: Hyprland's own look again.
        let styled: Vec<String> = self.sh.styled.lock().unwrap().drain().collect();
        let desk = self.sh.desktop.lock().unwrap().take();
        let mut cmds: Vec<String> = styled.iter().filter(|a| Some(*a) != desk.as_ref()).flat_map(|a| look(a, false)).collect();
        // The macOS desktop's own window waits out of sight (Linux mode shows macOS apps as windows).
        if let Some(d) = desk { cmds.push(format!("movetoworkspacesilent {},address:{d}", hypr::HIDDEN)); }
        if !cmds.is_empty() { hypr::batch_quiet(&cmds); }
    }
}

struct Shared {
    /// The bridge's session; `None` between two (`generation` counts them).
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Option<Child>>,
    generation: std::sync::atomic::AtomicU64,
    /// The desktop window, put away in Linux mode.
    desktop: Mutex<Option<String>>,
    /// Windows given the native look (`NATIVE_LOOK`), the desktop window among them.
    styled: Mutex<HashSet<String>>,
    map: Mutex<Option<Map>>,
    /// Windows whose geometry macOS just gave, until when.
    held: Mutex<HashMap<String, Instant>>,
    /// Windows the person minimised in macOS.
    minimized: Mutex<HashSet<String>>,
    /// What Hyprland last focused, so that only its changes bring a proxy to the front.
    active: Mutex<Option<String>>,
}

impl Shared {
    /// False when no bridge session takes it (the events thread starts the next one).
    fn send(&self, v: &Value) -> bool {
        let mut i = self.stdin.lock().unwrap();
        let Some(w) = i.as_mut() else { return false };
        if writeln!(w, "{v}").and_then(|_| w.flush()).is_ok() { return true; }
        *i = None;
        false
    }
}

/// The command that runs the bridge's proxies in the logged-in person's GUI session.
pub fn remote_command() -> String {
    let bin = format!("{}/Contents/MacOS/wsmbridge", crate::bridge::APP);
    format!("[ -x {bin} ] || {{ echo 'no WSM Bridge' >&2; exit 3; }}; \
             if sudo -n true 2>/dev/null; then exec sudo -n launchctl asuser \"$(id -u)\" sudo -n -u \"$(id -un)\" {bin} proxies; \
             else exec {bin} proxies; fi")
}

/// Starts the proxies (the bridge must be installed).
pub fn start(t: &Target, is_ours: fn(&str) -> bool) -> Result<Proxies> {
    let (mon_name, origin, size) = hypr::guest_monitor_geometry().context("no guest monitor in Hyprland")?;
    let stop = Arc::new(AtomicBool::new(false));
    let sh = Arc::new(Shared { stdin: Mutex::new(None), child: Mutex::new(None), generation: Default::default(), desktop: Mutex::default(), styled: Mutex::default(), map: Mutex::new(None),
                                held: Mutex::default(), minimized: Mutex::default(), active: Mutex::new(hypr::active_window()) });
    log::info!("proxies: started for the macOS workspace on {mon_name}");
    {
        let (sh, stop) = (sh.clone(), stop.clone());
        let (user, port, key) = (t.user.to_string(), t.port, t.key.to_path_buf());
        std::thread::Builder::new().name("proxies-events".into()).spawn(move || {
            // One bridge session after another: SSH is not up yet when a session boots the VM,
            // the bridge may be updated under it, the guest may sleep.
            let mut wait = Duration::from_secs(2);
            while !stop.load(Ordering::SeqCst) {
                let mut c = ssh::command(&Target { user: &user, port, key: &key }, None);
                c.arg(remote_command()).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
                let mut child = match c.spawn() {
                    Ok(c) => c,
                    Err(e) => { log::warn!("proxies: running ssh: {e}"); return; }
                };
                let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else { return };
                let _ = std::thread::Builder::new().name("proxies-stderr".into()).spawn(move || {
                    for l in BufReader::new(stderr).lines().map_while(Result::ok) { log::info!("proxies (bridge): {l}"); }
                });
                *sh.stdin.lock().unwrap() = child.stdin.take();
                *sh.child.lock().unwrap() = Some(child);
                sh.generation.fetch_add(1, Ordering::SeqCst);
                let began = Instant::now();
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    let Ok(ev) = serde_json::from_str::<Value>(&line) else { log::debug!("proxies: {line}"); continue };
                    if ev["ev"] == "hello" {
                        let guest = (ev["w"].as_f64().unwrap_or(0.0), ev["h"].as_f64().unwrap_or(0.0));
                        let m = Map::new(origin, size, guest);
                        log::info!("proxies: guest screen {}x{} points over {size:?} at {origin:?}: {m:?}", guest.0, guest.1);
                        *sh.map.lock().unwrap() = m;
                        continue;
                    }
                    let Some(map) = *sh.map.lock().unwrap() else { continue };
                    let id = ev["id"].as_str().unwrap_or_default().to_string();
                    match ev["ev"].as_str() {
                        Some("moved" | "resized") => { sh.held.lock().unwrap().insert(id.clone(), Instant::now() + HOLD); }
                        Some("minimized") => { sh.minimized.lock().unwrap().insert(id.clone()); }
                        Some("restored") => { sh.minimized.lock().unwrap().remove(&id); }
                        Some("focus") => { *sh.active.lock().unwrap() = Some(id.clone()); }
                        _ => {}
                    }
                    let cmds = action(&ev, &map);
                    if !cmds.is_empty() { hypr::batch_quiet(&cmds); }
                }
                *sh.stdin.lock().unwrap() = None;
                *sh.map.lock().unwrap() = None;
                if let Some(mut c) = sh.child.lock().unwrap().take() { let _ = c.kill(); let _ = c.wait(); }
                if stop.load(Ordering::SeqCst) { break; }
                if began.elapsed() > Duration::from_secs(60) { wait = Duration::from_secs(2); }
                log::info!("proxies: the bridge's session ended after {} s; again in {} s", began.elapsed().as_secs(), wait.as_secs());
                let until = Instant::now() + wait;
                while Instant::now() < until && !stop.load(Ordering::SeqCst) { std::thread::sleep(Duration::from_millis(200)); }
                wait = (wait * 2).min(Duration::from_secs(30));
            }
        })?;
    }
    {
        let (sh, stop) = (sh.clone(), stop.clone());
        std::thread::Builder::new().name("proxies-sync".into()).spawn(move || {
            let mut sent: HashMap<String, Sent> = HashMap::new();
            let mut generation = 0;
            let mut n = 0u64;
            let mut desktop: Option<String> = None;
            let mut lowered: Option<String> = None;
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(TICK);
                n += 1;
                // reims-vgpu's window is the desktop: Hyprland raises it when clicked, and it goes
                // back under the Linux windows at once (every tick, so they barely blink).
                if let Some(desk) = desktop.as_ref() && hypr::active_window().as_deref() == Some(desk.as_str()) && lowered.as_deref() != Some(desk.as_str()) {
                    hypr::batch_quiet(&[format!("alterzorder bottom,address:{desk}")]);
                    lowered = Some(desk.clone());
                } else if desktop.is_some() && hypr::active_window() != desktop {
                    lowered = None;
                }
                if !n.is_multiple_of(3) { continue; }
                let Some(map) = *sh.map.lock().unwrap() else { continue };
                // A new bridge session has no proxies yet: send everything again.
                let g = sh.generation.load(Ordering::SeqCst);
                if g != generation { sent.clear(); generation = g; }
                let clients = hypr::clients();
                // The desktop window: exactly over the monitor, frameless, under the rest.
                desktop = clients.iter().find(|c| c.class == DESKTOP_CLASS).map(|c| c.address.clone());
                if let Some(d) = clients.iter().find(|c| c.class == DESKTOP_CLASS) {
                    let (mx, my) = origin;
                    let (mw, mh) = (size.0.round() as i32, size.1.round() as i32);
                    let mut cmds = Vec::new();
                    if sh.styled.lock().unwrap().insert(d.address.clone()) {
                        if !d.floating { cmds.push(format!("setfloating address:{}", d.address)); }
                        cmds.extend(look(&d.address, true));
                    }
                    *sh.desktop.lock().unwrap() = Some(d.address.clone());
                    if d.workspace != crate::session::MAC_WS {
                        cmds.push(format!("movetoworkspacesilent name:{},address:{}", crate::session::MAC_WS, d.address));
                    }
                    if d.at != (mx, my) || d.size != (mw, mh) {
                        cmds.push(format!("resizewindowpixel exact {mw} {mh},address:{}", d.address));
                        cmds.push(format!("movewindowpixel exact {mx} {my},address:{}", d.address));
                        cmds.push(format!("alterzorder bottom,address:{}", d.address));
                    }
                    if !cmds.is_empty() { hypr::batch_quiet(&cmds); }
                }
                // A minimised window back on the macOS workspace (its Dock icon, the launcher) is
                // restored: its proxy comes out of the Dock too.
                let mut back = Vec::new();
                sh.minimized.lock().unwrap().retain(|id| {
                    let returned = clients.iter().any(|c| &c.address == id && c.workspace == crate::session::MAC_WS);
                    if returned { back.push(json!({"op": "front", "id": id})); }
                    !returned
                });
                let minimized = sh.minimized.lock().unwrap().clone();
                // Fullscreen windows (games) get none: a title bar above the screen's top would only
                // have macOS push the proxy down, and back again.
                let now: Vec<(String, String, R)> = clients.iter()
                    .filter(|c| !is_ours(&c.class) && c.floating && !c.fullscreen
                        && (c.workspace == crate::session::MAC_WS || (c.workspace == MINIMIZED && minimized.contains(&c.address))))
                    .map(|c| (c.address.clone(), c.title.clone(), map.to_guest(c.at, c.size)))
                    .collect();
                let held: HashSet<String> = {
                    let mut h = sh.held.lock().unwrap();
                    let t = Instant::now();
                    h.retain(|_, until| *until > t);
                    h.keys().cloned().collect()
                };
                // Minimised windows keep their proxy, minimised in the Dock, and no new geometry.
                let shown: Vec<_> = now.iter().filter(|(id, _, _)| !minimized.contains(id)).cloned().collect();
                let mut lines = diff(&mut sent, &now, &held.iter().chain(minimized.iter()).cloned().collect());
                // Each proxied window takes the native look once.
                let fresh: Vec<String> = {
                    let mut st = sh.styled.lock().unwrap();
                    now.iter().filter(|(a, _, _)| st.insert(a.clone())).map(|(a, _, _)| a.clone()).collect()
                };
                let cmds: Vec<String> = fresh.iter().flat_map(|a| look(a, true)).collect();
                if !cmds.is_empty() { hypr::batch_quiet(&cmds); }
                lines.extend(back);
                sh.minimized.lock().unwrap().retain(|id| now.iter().any(|(a, _, _)| a == id));
                // Hyprland's focus brings the proxy to the front in macOS.
                let active = hypr::active_window();
                {
                    let mut a = sh.active.lock().unwrap();
                    if active != *a {
                        if let Some(id) = &active && shown.iter().any(|(x, _, _)| x == id) { lines.push(json!({"op": "front", "id": id})); }
                        *a = active;
                    }
                }
                for l in &lines {
                    if !sh.send(l) { sent.clear(); break; }
                }
            }
        })?;
    }
    Ok(Proxies { stop, sh })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> Map { Map::new((1920, 0), (1280.0, 720.0), (2560.0, 1440.0)).unwrap() }

    #[test]
    fn geometry_round_trips_over_a_scaled_monitor_to_the_right() {
        let m = map();
        let r = m.to_guest((1920 + 100, 50), (400, 300));
        assert_eq!(r, R { x: 200.0, y: 100.0, w: 800.0, h: 600.0 });
        assert_eq!(m.to_host(r), ((2020, 50), (400, 300)));
        assert!(Map::new((0, 0), (0.0, 720.0), (1.0, 1.0)).is_none());
    }

    #[test]
    fn diff_sends_changes_once_and_removes_the_gone() {
        let mut sent = HashMap::new();
        let a = ("0xa".to_string(), "kitty".to_string(), R { x: 10.0, y: 20.0, w: 300.0, h: 200.0 });
        let none = HashSet::new();
        let l = diff(&mut sent, std::slice::from_ref(&a), &none);
        assert_eq!(l, vec![json!({"op": "set", "id": "0xa", "title": "kitty", "x": 10, "y": 20, "w": 300, "h": 200})]);
        assert!(diff(&mut sent, std::slice::from_ref(&a), &none).is_empty(), "nothing changed, nothing sent");
        let moved = (a.0.clone(), a.1.clone(), R { x: 15.0, ..a.2 });
        let held: HashSet<String> = ["0xa".to_string()].into();
        assert!(diff(&mut sent, std::slice::from_ref(&moved), &held).is_empty(), "a held window keeps macOS's geometry");
        assert_eq!(diff(&mut sent, std::slice::from_ref(&moved), &none).len(), 1);
        assert_eq!(diff(&mut sent, &[], &none), vec![json!({"op": "remove", "id": "0xa"})]);
    }

    #[test]
    fn events_become_dispatchers() {
        let m = map();
        let ev = json!({"ev": "resized", "id": "0xab", "x": 200, "y": 100, "w": 800, "h": 600});
        assert_eq!(action(&ev, &m), vec!["movewindowpixel exact 2020 50,address:0xab", "resizewindowpixel exact 400 300,address:0xab"]);
        assert_eq!(action(&json!({"ev": "moved", "id": "0xab", "x": 0, "y": 0, "w": 800, "h": 600}), &m), vec!["movewindowpixel exact 1920 0,address:0xab"]);
        assert_eq!(action(&json!({"ev": "minimized", "id": "0xab"}), &m), vec![format!("movetoworkspacesilent {MINIMIZED},address:0xab")]);
        assert_eq!(action(&json!({"ev": "close", "id": "0xab"}), &m), vec!["closewindow address:0xab"]);
        assert!(action(&json!({"ev": "close", "id": "0xab;exec rm"}), &m).is_empty(), "only window addresses");
        assert!(action(&json!({"ev": "hello", "w": 1}), &m).is_empty());
    }
}
