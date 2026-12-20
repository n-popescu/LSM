//! Contained Linux windows: apps started from macOS in macOS mode run in wsm's app host (a
//! headless compositor, `wsm-coherence --app-host`) instead of Hyprland, and each of their windows
//! is a real macOS window (`wsmbridge apps` in the guest): macOS stacks, moves, minimises and
//! focuses them like its own, and their input goes back to the app.
//!
//! The app host lives as long as the session agent (its apps die with it, as Hyprland's die with
//! a logout); the bridge side runs alongside it whatever the mode, so the macOS windows keep their
//! places across mode switches.

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wsm_core::hypr;
use wsm_core::ssh::{self, Target};

/// Where the app host keeps its sockets and `apphost.json` (as `apphost::dir` in wsm-coherence).
pub fn dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("wsm-apps")
}

pub struct Contained {
    stop: Arc<AtomicBool>,
    /// The app host's pid. It outlives this agent (a restarted agent adopts it, and its apps go
    /// on); only the Hyprland session ending stops it (`shutdown`).
    host_pid: u32,
    bridge: Arc<Mutex<Option<Child>>>,
    /// `wsm-coherence --app-view`: the windows on Hyprland. It runs in both modes; in macOS mode
    /// its windows wait out of sight (`AWAY`), so they come back where they were.
    view: Mutex<Option<Child>>,
    /// Hyprland windows of the view put away for macOS mode: address -> where they were.
    homes: Mutex<Vec<(String, Home)>>,
    coherence: PathBuf,
}

impl Contained {
    pub fn alive(&self) -> bool { UnixStream::connect(dir().join("apphost.sock")).is_ok() }

    /// Stop the app host and its apps (the session is ending).
    pub fn shutdown(&self) {
        if self.host_pid <= 1 { return; }
        let _ = Command::new("kill").arg(self.host_pid.to_string()).status();
        log::info!("contained: app host {} stopped", self.host_pid);
    }

    /// Keep the Hyprland view running (it ends with the app host; started again when it is not).
    pub fn ensure_view(&self) {
        let mut v = self.view.lock().unwrap();
        if v.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None))) { return; }
        match Command::new(&self.coherence).arg("--app-view").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            Ok(c) => { log::info!("contained: windows on Hyprland (pid {})", c.id()); *v = Some(c); }
            Err(e) => { log::warn!("contained: starting the Hyprland view: {e}"); *v = None; }
        }
    }

    /// The Hyprland windows that are the view's (contained apps shown as Hyprland windows).
    pub fn view_windows(&self) -> Vec<hypr::Client> {
        let pid = self.view.lock().unwrap().as_ref().map(|c| c.id() as i64);
        let Some(pid) = pid else { return Vec::new() };
        hypr::clients().into_iter().filter(|c| c.pid == pid).collect()
    }

    /// Linux mode shows contained apps as Hyprland windows, where they were before macOS mode;
    /// macOS mode puts those away (macOS shows them) and remembers where they were.
    pub fn on_hyprland(&self, show: bool) {
        self.ensure_view();
        let mut homes = self.homes.lock().unwrap();
        let mut cmds = Vec::new();
        if show {
            let wins = self.view_windows();
            for (addr, h) in homes.drain(..) {
                if !wins.iter().any(|c| c.address == addr && c.workspace == AWAY) { continue; }
                cmds.extend(restore_cmds(&addr, &h));
            }
            // Windows opened in macOS mode have no place yet: the workspace Linux mode shows.
            let here = hypr::active_workspace().unwrap_or_else(|| "1".into());
            let here = if here.parse::<i64>().is_ok() { here } else { format!("name:{here}") };
            let placed: Vec<String> = cmds.clone();
            for c in wins.iter().filter(|c| c.workspace == AWAY && !placed.iter().any(|x| x.ends_with(&format!("address:{}", c.address)))) {
                cmds.push(format!("movetoworkspacesilent {here},address:{}", c.address));
            }
        } else {
            for c in self.view_windows().into_iter().filter(|c| c.workspace != AWAY) {
                cmds.push(format!("movetoworkspacesilent {AWAY},address:{}", c.address));
                homes.push((c.address.clone(), Home { workspace: c.workspace, floating: c.floating, at: c.at, size: c.size }));
            }
        }
        if !cmds.is_empty() { hypr::batch(&cmds); }
    }

    /// Start `cmd` (a shell command line) inside the app host.
    pub fn launch(&self, cmd: &str) -> Result<()> {
        let s = Command::new(&self.coherence).args(["--app-run", "sh", "-c", cmd]).stdin(Stdio::null()).status()?;
        if !s.success() { bail!("wsm-coherence --app-run: {s}"); }
        Ok(())
    }
}

impl Drop for Contained {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(mut c) = self.view.lock().unwrap().take() { let _ = c.kill(); let _ = c.wait(); }
        if let Some(mut c) = self.bridge.lock().unwrap().take() { let _ = c.kill(); let _ = c.wait(); }
        log::info!("contained: leaving the app host ({}) running for the next agent", self.host_pid);
    }
}

/// Where the view's windows wait while macOS shows the apps.
pub const AWAY: &str = "special:wsm-contained";

#[derive(Debug, Clone, PartialEq)]
pub struct Home { pub workspace: String, pub floating: bool, pub at: (i32, i32), pub size: (i32, i32) }

/// The Hyprland commands that put a window back as it was.
pub fn restore_cmds(addr: &str, h: &Home) -> Vec<String> {
    let ws = if h.workspace.parse::<i64>().is_ok() { h.workspace.clone() } else { format!("name:{}", h.workspace) };
    let mut v = vec![format!("movetoworkspacesilent {ws},address:{addr}")];
    if h.floating {
        v.push(format!("setfloating address:{addr}"));
        v.push(format!("movewindowpixel exact {} {},address:{addr}", h.at.0, h.at.1));
        v.push(format!("resizewindowpixel exact {} {},address:{addr}", h.size.0, h.size.1));
    }
    v
}

/// Whether `cmd` (a launcher's command line) is an app that stays a plain Hyprland app: one of
/// `plain` (case-insensitive, part of the program's name or of its first argument that is a path).
pub fn is_plain(cmd: &str, plain: &[String]) -> bool {
    let words: Vec<String> = cmd.split_whitespace().filter(|w| !w.contains('=') && *w != "env")
        .take(3).map(|w| w.rsplit('/').next().unwrap_or(w).to_lowercase()).collect();
    plain.iter().map(|p| p.to_lowercase()).any(|p| !p.is_empty() && words.iter().any(|w| w.contains(&p)))
}

/// The command that runs `wsmbridge apps` in the logged-in person's GUI session.
fn remote_command(port: u16, token: &str) -> String {
    let bin = format!("{}/Contents/MacOS/wsmbridge", crate::bridge::APP);
    let run = format!("{bin} apps --host 10.0.2.2 --port {port} --token {token}");
    format!("[ -x {bin} ] || {{ echo 'no WSM Bridge' >&2; exit 3; }}; \
             if sudo -n true 2>/dev/null; then exec sudo -n launchctl asuser \"$(id -u)\" sudo -n -u \"$(id -un)\" {run}; \
             else exec {run}; fi")
}

/// Starts the app host (with the person's keyboard layout from Hyprland) and its macOS side.
pub fn start(t: &Target) -> Result<Contained> {
    let coherence = std::env::current_exe()?.with_file_name("wsm-coherence");
    let info_path = dir().join("apphost.json");
    let running = std::fs::read_to_string(&info_path).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|_| UnixStream::connect(dir().join("apphost.sock")).is_ok());
    let (info, host_pid) = match running {
        Some(v) => { let pid = v["pid"].as_u64().unwrap_or(0) as u32; log::info!("contained: adopting the running app host ({pid})"); (v, pid) }
        None => spawn_host(&coherence, &info_path)?,
    };
    let port = info["port"].as_u64().context("apphost.json has no port")? as u16;
    let token = info["token"].as_str().context("apphost.json has no token")?.to_string();
    log::info!("contained: app host pid {host_pid} on port {port}");
    start_bridge(t, port, token, coherence, host_pid)
}

/// A new app host, on its own (its own process group, its errors in a file): it outlives the agent.
fn spawn_host(coherence: &std::path::Path, info_path: &std::path::Path) -> Result<(Value, u32)> {
    use std::os::unix::process::CommandExt;
    let _ = std::fs::remove_file(info_path);
    std::fs::create_dir_all(dir())?;
    let opt = |k: &str| hypr::get_option(k).filter(|v| !v.is_empty() && v != "[[EMPTY]]").unwrap_or_default();
    let layout = opt("input:kb_layout");
    let mut c = Command::new(coherence);
    c.arg("--app-host").args(["--kb-layout", if layout.is_empty() { "us" } else { layout.split(',').next().unwrap_or("us") }]);
    let (variant, options) = (opt("input:kb_variant"), opt("input:kb_options"));
    if !variant.is_empty() { c.args(["--kb-variant", variant.split(',').next().unwrap_or("")]); }
    if !options.is_empty() { c.args(["--kb-options", &options]); }
    let err = std::fs::File::create(dir().join("apphost.stderr.log"))?;
    let mut host = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(err).process_group(0).spawn()
        .with_context(|| format!("starting {}", coherence.display()))?;
    let t0 = Instant::now();
    let info: Value = loop {
        if let Ok(s) = std::fs::read_to_string(info_path) && let Ok(v) = serde_json::from_str(&s) { break v; }
        if let Some(s) = host.try_wait()? { bail!("the app host exited at start ({s}; wsm logs apphost)"); }
        if t0.elapsed() > Duration::from_secs(20) { let _ = host.kill(); bail!("the app host did not come up in 20 s"); }
        std::thread::sleep(Duration::from_millis(50));
    };
    log::info!("contained: started the app host (pid {}), keyboard {layout}", host.id());
    // Reaped by whoever waits; it is not this agent's to wait for (it lives on).
    let pid = host.id();
    std::thread::spawn(move || { let _ = host.wait(); });
    Ok((info, pid))
}

fn start_bridge(t: &Target, port: u16, token: String, coherence: PathBuf, host_pid: u32) -> Result<Contained> {
    let (stop, bridge) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(None::<Child>)));
    {
        let (stop, bridge) = (stop.clone(), bridge.clone());
        let (user, sport, key) = (t.user.to_string(), t.port, t.key.to_path_buf());
        std::thread::Builder::new().name("contained-bridge".into()).spawn(move || {
            // One bridge session after another (SSH not up yet, the bridge updated, the guest asleep).
            let mut wait = Duration::from_secs(2);
            while !stop.load(Ordering::SeqCst) {
                let mut c = ssh::command(&Target { user: &user, port: sport, key: &key }, None);
                c.arg(remote_command(port, &token)).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
                let began = Instant::now();
                match c.spawn() {
                    Ok(mut child) => {
                        let err = child.stderr.take();
                        *bridge.lock().unwrap() = Some(child);
                        if let Some(e) = err { for l in BufReader::new(e).lines().map_while(Result::ok) { log::info!("contained (bridge): {l}"); } }
                        if let Some(mut c) = bridge.lock().unwrap().take() { let _ = c.wait(); }
                    }
                    Err(e) => log::warn!("contained: running ssh: {e}"),
                }
                if stop.load(Ordering::SeqCst) { break; }
                wait = if began.elapsed() > Duration::from_secs(60) { Duration::from_secs(2) } else { (wait * 2).min(Duration::from_secs(30)) };
                std::thread::sleep(wait);
            }
        })?;
    }
    Ok(Contained { stop, host_pid, bridge, view: Mutex::new(None), homes: Mutex::new(Vec::new()), coherence })
}

/// One request to the app host's sway (its IPC: type 0 runs commands, 4 is the tree).
fn ipc(ty: u32, payload: &str) -> Result<Value> {
    let mut s = UnixStream::connect(dir().join("sway.sock"))?;
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut m = b"i3-ipc".to_vec();
    m.extend((payload.len() as u32).to_ne_bytes());
    m.extend(ty.to_ne_bytes());
    m.extend(payload.as_bytes());
    s.write_all(&m)?;
    let mut h = [0u8; 14];
    s.read_exact(&mut h)?;
    let mut b = vec![0; u32::from_ne_bytes(h[6..10].try_into()?) as usize];
    s.read_exact(&mut b)?;
    Ok(serde_json::from_slice(&b)?)
}

/// The app ids of the windows in the app host.
pub fn app_ids() -> Vec<String> {
    fn walk(n: &Value, out: &mut Vec<String>) {
        if let Some(a) = n["app_id"].as_str().filter(|a| !a.is_empty()) { out.push(a.to_string()); }
        for k in ["nodes", "floating_nodes"] { for c in n[k].as_array().into_iter().flatten() { walk(c, out); } }
    }
    let mut out = Vec::new();
    if let Ok(t) = ipc(4, "") { walk(&t, &mut out); }
    out
}

/// Close the app host's windows of `app_id` (as their close buttons would).
pub fn close(app_id: &str) {
    // sway's criteria are regexes: the app id literally.
    let q: String = app_id.chars().filter(|c| *c != '"').flat_map(|c| if r"\.+*?()[]{}|^$".contains(c) { vec!['\\', c] } else { vec![c] }).collect();
    if let Err(e) = ipc(0, &format!("[app_id=\"^{q}$\"] kill")) { log::debug!("contained: closing {app_id}: {e:#}"); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_apps_are_recognised_by_their_program() {
        let plain: Vec<String> = ["steam", "prismlauncher", "obs"].iter().map(|s| s.to_string()).collect();
        assert!(is_plain("/usr/bin/steam %U", &plain));
        assert!(is_plain("env GDK_SCALE=2 prismlauncher", &plain));
        assert!(is_plain("flatpak run com.obsproject.Studio", &plain), "a flatpak's app id");
        assert!(!is_plain("/usr/bin/discord --url -- %u", &plain));
        assert!(!is_plain("kitty", &[]));
    }

    #[test]
    fn a_floating_window_goes_back_to_its_place() {
        let h = Home { workspace: "3".into(), floating: true, at: (100, 200), size: (800, 600) };
        assert_eq!(restore_cmds("0xa", &h), ["movetoworkspacesilent 3,address:0xa", "setfloating address:0xa",
            "movewindowpixel exact 100 200,address:0xa", "resizewindowpixel exact 800 600,address:0xa"]);
        let t = Home { workspace: "web".into(), floating: false, at: (0, 0), size: (0, 0) };
        assert_eq!(restore_cmds("0xb", &t), ["movetoworkspacesilent name:web,address:0xb"]);
    }

    #[test]
    fn bridge_command_runs_apps_in_the_gui_session() {
        let c = remote_command(4242, "abc");
        assert!(c.contains("wsmbridge apps --host 10.0.2.2 --port 4242 --token abc"));
        assert!(c.contains("launchctl asuser"));
    }
}
