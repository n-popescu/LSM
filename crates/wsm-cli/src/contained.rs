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
    host: Mutex<Child>,
    bridge: Arc<Mutex<Option<Child>>>,
    /// `wsm-coherence --app-view`: the windows on Hyprland, in Linux mode.
    view: Mutex<Option<Child>>,
    coherence: PathBuf,
}

impl Contained {
    pub fn alive(&self) -> bool { matches!(self.host.lock().unwrap().try_wait(), Ok(None)) }

    /// Show the windows on Hyprland too (Linux mode) or not (macOS mode, where macOS shows them).
    pub fn on_hyprland(&self, show: bool) {
        let mut v = self.view.lock().unwrap();
        if let Some(c) = v.as_mut() && (!show || !matches!(c.try_wait(), Ok(None))) {
            let _ = c.kill();
            let _ = c.wait();
            *v = None;
        }
        if show && v.is_none() {
            match Command::new(&self.coherence).arg("--app-view").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
                Ok(c) => { log::info!("contained: windows on Hyprland (pid {})", c.id()); *v = Some(c); }
                Err(e) => log::warn!("contained: starting the Hyprland view: {e}"),
            }
        }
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
        self.on_hyprland(false);
        if let Some(mut c) = self.bridge.lock().unwrap().take() { let _ = c.kill(); let _ = c.wait(); }
        let mut h = self.host.lock().unwrap();
        let _ = h.kill();
        let _ = h.wait();
        log::info!("contained: app host stopped");
    }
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
    let _ = std::fs::remove_file(&info_path);
    let opt = |k: &str| hypr::get_option(k).filter(|v| !v.is_empty() && v != "[[EMPTY]]").unwrap_or_default();
    let layout = opt("input:kb_layout");
    let mut c = Command::new(&coherence);
    c.arg("--app-host").args(["--kb-layout", if layout.is_empty() { "us" } else { layout.split(',').next().unwrap_or("us") }]);
    let (variant, options) = (opt("input:kb_variant"), opt("input:kb_options"));
    if !variant.is_empty() { c.args(["--kb-variant", variant.split(',').next().unwrap_or("")]); }
    if !options.is_empty() { c.args(["--kb-options", &options]); }
    let mut host = c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()
        .with_context(|| format!("starting {}", coherence.display()))?;
    if let Some(e) = host.stderr.take() {
        let _ = std::thread::Builder::new().name("apphost-stderr".into()).spawn(move || {
            for l in BufReader::new(e).lines().map_while(Result::ok) { log::warn!("contained (app host): {l}"); }
        });
    }
    let t0 = Instant::now();
    let info: Value = loop {
        if let Ok(s) = std::fs::read_to_string(&info_path) && let Ok(v) = serde_json::from_str(&s) { break v; }
        if let Some(s) = host.try_wait()? { bail!("the app host exited at start ({s}; wsm logs apphost)"); }
        if t0.elapsed() > Duration::from_secs(20) { let _ = host.kill(); bail!("the app host did not come up in 20 s"); }
        std::thread::sleep(Duration::from_millis(50));
    };
    let port = info["port"].as_u64().context("apphost.json has no port")? as u16;
    let token = info["token"].as_str().context("apphost.json has no token")?.to_string();
    log::info!("contained: app host pid {} on port {port}, keyboard {layout}", host.id());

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
    Ok(Contained { stop, host: Mutex::new(host), bridge, view: Mutex::new(None), coherence })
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
    #[test]
    fn bridge_command_runs_apps_in_the_gui_session() {
        let c = super::remote_command(4242, "abc");
        assert!(c.contains("wsmbridge apps --host 10.0.2.2 --port 4242 --token abc"));
        assert!(c.contains("launchctl asuser"));
    }
}
