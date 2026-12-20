//! `wsm session` and `wsm mode`: one Hyprland session, two ways to use it, switched with a key.
//!
//! * **Linux mode**: your Hyprland as it is (bar, binds, tiling), with each macOS window as its own
//!   Hyprland window (wsm-coherence "apps").
//! * **macOS mode**: the macOS desktop (menu bar, Dock, Finder) fills the screen on the compositor's
//!   bottom layer (wsm-coherence "desktop"), the bar is hidden, your Super binds are switched off (a
//!   submap) so Super is Command for macOS, and Linux windows float on top of the desktop, drawn by
//!   Hyprland on the host GPU at full speed (games included). Every Linux app has a stand-in in the
//!   guest's Dock/Launchpad (see `linuxapps`), which launches and raises it.
//!
//! The agent (`wsm session agent`, one per Hyprland session) owns all of this: the coherence process,
//! the mode, the app bridge, Hyprland's event stream, and a lease that keeps the VM from idle-suspending.
//! `wsm mode` talks to it over `$XDG_RUNTIME_DIR/wsm-session-<signature>.sock` (and starts it if
//! needed). `wsm session start` is a display-manager session: Hyprland that starts in macOS mode and
//! suspends the VM when you log out.
use crate::linuxapps::{self, App};
use crate::{macapps, settings, shared, tray};
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use wsm_core::config;
use wsm_core::hypr;
use wsm_core::paths::{self, InstanceDirs};
use wsm_core::provider;
use wsm_core::ssh::Target;

/// The workspace macOS mode uses: empty of tiled windows, so the desktop shows.
pub const MAC_WS: &str = "macOS";
const SUBMAP: &str = "wsm-macos";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode { Linux, MacOs }

impl Mode {
    fn parse(s: &str) -> Option<Mode> {
        match s { "linux" => Some(Mode::Linux), "macos" | "mac" => Some(Mode::MacOs), _ => None }
    }
    fn name(self) -> &'static str { match self { Mode::Linux => "linux", Mode::MacOs => "macos" } }
}

/// The instance a session uses: `-n` when given, else `[session] instance`.
pub fn instance(cli_name: &str) -> String {
    if cli_name != "default" { cli_name.to_string() } else { config::load().session.instance }
}

fn control_path() -> Result<PathBuf> {
    let sig = hypr::instance().context("not inside a Hyprland session")?.signature;
    let rt = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    Ok(rt.join(format!("wsm-session-{sig}.sock")))
}

/// Send one command to the running agent.
fn ask(cmd: &str) -> Result<String> {
    let s = UnixStream::connect(control_path()?)?;
    s.set_read_timeout(Some(Duration::from_secs(180)))?;
    writeln!(&s, "{cmd}")?;
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// `wsm mode [macos|linux|toggle|status]`.
pub fn mode(name: &str, what: &str) -> Result<i32> {
    anyhow::ensure!(hypr::available(), "needs a Hyprland session (hyprctl and HYPRLAND_INSTANCE_SIGNATURE)");
    if what == "status" && ask("status").is_err() { println!("no session agent (wsm mode macos|linux starts one)"); return Ok(0); }
    println!("{}", mode_quiet(name, what)?);
    Ok(0)
}

/// `mode` without printing; starts the agent (in the asked mode) when there is none. `status` with
/// no agent is an error.
pub fn mode_quiet(name: &str, what: &str) -> Result<String> {
    if ask("status").is_err() {
        anyhow::ensure!(what != "status", "no session agent");
        let start = match what { "toggle" => "macos", m => m };
        spawn_agent(name, start)?;
        let t = Instant::now();
        while ask("status").is_err() {
            anyhow::ensure!(t.elapsed() < Duration::from_secs(20), "the session agent did not start (wsm logs wsm)");
            std::thread::sleep(Duration::from_millis(100));
        }
        return ask("status");
    }
    let r = ask(&if what == "status" { "status".to_string() } else { format!("mode {what}") })?;
    if let Some(e) = r.strip_prefix("error: ") { bail!("{e}"); }
    Ok(r)
}

fn spawn_agent(name: &str, mode: &str) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let home = paths::home()?;
    std::fs::create_dir_all(home.join("logs"))?;
    let err = std::fs::OpenOptions::new().create(true).append(true).open(home.join("logs").join("session.stderr.log"))?;
    let child = Command::new(std::env::current_exe()?).args(["-n", name, "session", "agent", "--mode", mode])
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(err).process_group(0).spawn()?;
    log::info!("session: started the agent (pid {}) in {mode} mode", child.id());
    Ok(())
}

/// `wsm session launcher`: the macOS app launcher (bound to the launcher key in macOS mode).
pub fn launcher() -> Result<i32> {
    let r = ask("launcher").context("no session agent (wsm mode macos)")?;
    if let Some(e) = r.strip_prefix("error: ") { bail!("{e}"); }
    Ok(0)
}

/// `wsm launch -- CMD...`: a Linux app, in the app host (so it can be contained in macOS mode)
/// unless it is one of `plain_apps`; with no session agent, started as usual.
pub fn launch(cmd: &[String]) -> Result<i32> {
    anyhow::ensure!(!cmd.is_empty(), "wsm launch needs a command");
    let line = cmd.join(" ");
    match ask(&format!("launch {line}")) {
        Ok(r) if !r.starts_with("error") => Ok(0),
        _ => {
            use std::os::unix::process::CommandExt;
            let mut c = std::process::Command::new("sh");
            c.args(["-c", &line]).stdin(std::process::Stdio::null()).process_group(0);
            c.spawn().with_context(|| format!("starting {line}"))?;
            Ok(0)
        }
    }
}

/// `wsm session contain CLASS`.
pub fn contain(class: &str) -> Result<i32> {
    let r = ask(&format!("contain {class}")).context("no session agent (wsm mode macos)")?;
    if let Some(e) = r.strip_prefix("error: ") { bail!("{e}"); }
    println!("{r}");
    Ok(0)
}

/// The Linux apps a logout would close (Wayland clients die with the compositor), by class.
fn open_linux_apps() -> Vec<String> {
    let mut v: Vec<String> = hypr::clients().into_iter().filter(|c| !is_ours(&c.class) && !c.class.is_empty() && c.class != NOTIFY_CLASS)
        .map(|c| c.class).collect();
    v.sort();
    v.dedup();
    v
}

/// Whether a logout that closes `apps` may go ahead: asked on a terminal; from a key bind, a
/// notification and a second press within 10 s.
fn confirm_exit(apps: &[String], marker: &Path) -> bool {
    use std::io::IsTerminal;
    let list = apps.join(", ");
    if std::io::stdin().is_terminal() {
        eprint!("wsm: logging out closes these Linux apps: {list}\n     (switch modes with `wsm mode toggle` instead to keep them). Log out anyway? [y/N] ");
        let mut a = String::new();
        let _ = std::io::stdin().read_line(&mut a);
        return matches!(a.trim(), "y" | "Y" | "yes");
    }
    let fresh = std::fs::metadata(marker).and_then(|m| m.modified()).ok()
        .and_then(|t| t.elapsed().ok()).is_some_and(|e| e < Duration::from_secs(10));
    if fresh { let _ = std::fs::remove_file(marker); return true; }
    let _ = std::fs::write(marker, b"");
    let _ = Command::new("notify-send").args(["-a", "wsm", "-u", "critical", "Log out closes your Linux apps",
        &format!("{list}\nPress again within 10 s to log out anyway, or switch modes with the toggle key to keep everything open.")])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    eprintln!("wsm: logging out would close {list}; run it again within 10 s to confirm (or --force)");
    false
}

/// `wsm session exit`: leave Hyprland. Linux apps close with it, so with any open it asks first
/// (switching modes keeps them). A VM whose screen is a GTK window would die with the compositor,
/// so it is suspended first.
pub fn exit(name: &str, force: bool) -> Result<i32> {
    let apps = open_linux_apps();
    let rt = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    if !force && !apps.is_empty() && !confirm_exit(&apps, &rt.join("wsm-exit-confirm")) {
        log::info!("session exit: not confirmed ({} Linux apps open)", apps.len());
        return Ok(1);
    }
    let d = InstanceDirs::new(&paths::home()?, name);
    if let Some(pid) = provider::running_pid(&d) && crate::desktop::qemu_has_gtk(pid) {
        eprintln!("wsm: suspending '{name}' first (its screen is a GTK window, which would die with Hyprland)");
        let _ = crate::rpc("suspend", name, json!({}));
    }
    let _ = ask("quit");
    hypr::batch(&["exit".to_string()]);
    Ok(0)
}

// ------------------------------------------------------------------------------------------ agent

/// A workspace as a dispatcher argument: numbered ones by number, the rest by name.
fn ws_arg(ws: &str) -> String {
    if ws.parse::<i64>().is_ok() { ws.to_string() } else { format!("name:{ws}") }
}

struct WinInfo {
    app: String,
    workspace: String,
    /// Where macOS mode took it from (workspace, was floating), to give it back in Linux mode.
    home: Option<(String, bool)>,
    /// Opened while in macOS mode on its workspace.
    born_on_mac: bool,
    opened: Instant,
}

enum Job {
    Init,
    Open(App),
    Launcher,
    /// Dark mode etc. may have changed on Linux since the last switch.
    Settings,
}

struct Agent {
    name: String,
    cfg: config::Session,
    exe: PathBuf,
    target: (String, u16, PathBuf),
    /// reims-vgpu instance: macOS's cursor is a hardware one, coherence keeps the host's.
    gpu: bool,
    mode: Mutex<Mode>,
    prev_ws: Mutex<Option<String>>,
    /// Windows macOS mode moved off the guest's monitor onto another one: (address, workspace
    /// they were on), given back in Linux mode.
    parked: Mutex<Vec<(String, String)>>,
    coherence: Mutex<Option<(Child, ChildStdin)>>,
    /// Whether `hide_bar` ran last (both are often the same toggle, so each runs only to change it).
    bar_hidden: Mutex<bool>,
    /// The person's own values of `MAC_INPUT`'s settings, while macOS mode holds them.
    saved_input: Mutex<Option<Vec<(String, String)>>>,
    /// macOS mode's proxy windows (`proxies`), dropped in Linux mode.
    proxies: Mutex<Option<crate::proxies::Proxies>>,
    /// The app host and its macOS side (`contained.rs`), once macOS mode first needs them.
    contained: Mutex<Option<crate::contained::Contained>>,
    quitting: Mutex<bool>,
    catalog: Mutex<Vec<App>>,
    adhoc: Mutex<HashMap<String, App>>,
    windows: Mutex<HashMap<String, WinInfo>>,
    launched: Mutex<HashMap<String, Instant>>,
    host_opened: Mutex<HashMap<String, Instant>>,
    jobs: Mutex<Option<mpsc::Sender<Job>>>,
}

fn sh(cmd: &str) {
    if cmd.trim().is_empty() { return; }
    match Command::new("sh").args(["-c", cmd]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status() {
        Ok(s) if !s.success() => log::debug!("session: `{cmd}` exited {:?}", s.code()),
        Err(e) => log::warn!("session: `{cmd}`: {e}"),
        _ => {}
    }
}

impl Agent {
    /// Keeps the reverse tunnel that puts the bridge on the guest's loopback up, for the agent's
    /// life: the ssh dies with the agent, and is started again when it exits (the VM restarted,
    /// or an old tunnel still holds the guest's port for a moment).
    fn keep_tunnel(&self, port: u16) {
        loop {
            if *self.quitting.lock().unwrap() { return; }
            let mut cmd = wsm_core::ssh::reverse_tunnel(&self.t(), port);
            cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::process::CommandExt;
                // SAFETY: only an async-signal-safe prctl between fork and exec.
                unsafe { cmd.pre_exec(|| rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::TERM)).map_err(Into::into)); }
            }
            let t = Instant::now();
            match cmd.status() {
                Ok(s) => log::debug!("session: bridge tunnel ended ({s}) after {} s", t.elapsed().as_secs()),
                Err(e) => log::warn!("session: bridge tunnel: {e}"),
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    }

    fn t(&self) -> Target<'_> { Target { user: &self.target.0, port: self.target.1, key: &self.target.2 } }

    fn job(&self, j: Job) {
        if let Some(tx) = self.jobs.lock().unwrap().as_ref() { let _ = tx.send(j); }
    }

    fn coherence_cmd(&self, c: &str) {
        let mut g = self.coherence.lock().unwrap();
        if let Some((_, stdin)) = g.as_mut() && writeln!(stdin, "{c}").is_err() {
            log::warn!("session: wsm-coherence is not listening ({c})");
        }
    }

    fn spawn_coherence(&self, mode: Mode) -> Result<()> {
        let d = InstanceDirs::new(&paths::home()?, &self.name);
        let exe = self.exe.with_file_name("wsm-coherence");
        anyhow::ensure!(exe.exists(), "{} not found next to wsm", exe.display());
        let log = std::fs::File::create(d.logs().join("coherence.log"))?;
        let mut cmd = Command::new(exe);
        if self.cfg.swap_ctrl_cmd { cmd.arg("--swap-ctrl-cmd"); }
        if self.gpu { cmd.arg("--host-cursor"); }
        if self.gpu && d.gpu_sock().exists() { cmd.arg("--gpu").arg(d.gpu_sock()); }
        let mut child = cmd.arg("--vnc").arg(d.vnc_sock())
            .args(["--ssh-port", &self.target.1.to_string(), "--user", &self.target.0]).arg("--key").arg(&self.target.2)
            .args(["--mode", if mode == Mode::MacOs { "desktop" } else { "apps" }, "--control"])
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(log).spawn()?;
        let stdin = child.stdin.take().context("coherence stdin")?;
        log::info!("session: wsm-coherence started (pid {})", child.id());
        std::fs::write(d.root.join("coherence.pid"), child.id().to_string())?;
        *self.coherence.lock().unwrap() = Some((child, stdin));
        Ok(())
    }

    /// Stop wsm-coherence; the supervisor starts it again (in the current mode) within 2 s.
    fn restart_coherence(&self) {
        if let Some((c, _)) = self.coherence.lock().unwrap().as_mut() {
            log::info!("session: restarting wsm-coherence (pid {}) to use the WSM Bridge", c.id());
            let _ = c.kill();
        }
    }

    /// Restart wsm-coherence if it dies (VM resumed with a new display socket, a crash).
    fn supervise(self: &Arc<Self>) {
        let me = self.clone();
        std::thread::Builder::new().name("coherence-watch".into()).spawn(move || loop {
            std::thread::sleep(Duration::from_secs(2));
            if *me.quitting.lock().unwrap() { return; }
            let exited = {
                let mut g = me.coherence.lock().unwrap();
                match g.as_mut().map(|(c, _)| c.try_wait()) {
                    Some(Ok(Some(st))) => { log::warn!("session: wsm-coherence exited ({st}); restarting it"); *g = None; true }
                    None => true,
                    _ => false,
                }
            };
            if exited {
                if provider::running_pid(&InstanceDirs::new(&paths::home().unwrap_or_default(), &me.name)).is_none() {
                    // The VM is down (suspended, stopped): bring it back, the session wants it.
                    if let Err(e) = crate::ensure_running(&me.name, false) { log::warn!("session: restarting the VM: {e:#}"); continue; }
                }
                let m = *me.mode.lock().unwrap();
                if let Err(e) = me.spawn_coherence(m) { log::warn!("session: {e:#}"); std::thread::sleep(Duration::from_secs(5)); }
            }
        }).ok();
    }

    /// Binds: the toggle everywhere; in macOS mode only the submap's (launcher, toggle, moving Linux
    /// windows with Super+Ctrl+drag), so every other Super shortcut is Command for macOS.
    /// hyprland.conf binds per submap, so one list serves both modes and is set once (`initial`).
    /// In hyprland.lua a key has one bind across all submaps (binding it in a submap replaces the
    /// plain one), so the toggle can't be in both: each switch sets that mode's binds.
    fn apply_binds(&self, mode: Mode, initial: bool) {
        let lua = matches!(hypr::dialect(), hypr::Dialect::Lua);
        if !lua && !initial { return; }
        let exe = self.exe.display().to_string();
        let (toggle, launch) = (self.cfg.toggle_key.trim(), self.cfg.launcher_key.trim());
        let plain = format!("bind {toggle}, exec, {exe} mode toggle");
        let mut binds = Vec::new();
        if !lua || mode == Mode::Linux {
            binds.push(plain.clone());
            // The same key opens the Linux app finder in Linux mode, starting apps through `wsm
            // launch` (into the app host). Hyprland keeps one bind per key and flags, submaps or
            // not, so the agent sets it here rather than the config beside the macOS one.
            if lua && self.cfg.contained && let Some(finder) = hosted_finder(&exe) {
                binds.push(format!("bind {launch}, exec, {finder}"));
            }
        }
        if !lua || mode == Mode::MacOs {
            binds.extend([
                format!("submap {SUBMAP}"),
                plain,
                format!("bind {launch}, exec, {exe} session launcher"),
                "bindm SUPER CTRL, mouse:272, movewindow".into(),
                "bindm SUPER CTRL, mouse:273, resizewindow".into(),
                "submap reset".into(),
            ]);
        }
        hypr::keywords(&binds);
    }

    fn set_mode(&self, want: Mode) -> String {
        let cur = *self.mode.lock().unwrap();
        if cur == want { return format!("already in {} mode", want.name()); }
        let t = Instant::now();
        match want {
            Mode::MacOs => {
                // Contained apps leave Hyprland first (macOS shows them now), remembering where they were.
                if let Some(c) = self.contained.lock().unwrap().as_ref() { c.on_hyprland(false); }
                // macOS takes the guest's monitor; with a second one, the windows on the guest
                // monitor's workspace move there and stay usable.
                let monitors = hypr::monitors();
                let guest = hypr::guest_monitor_name();
                let guest_ws = guest.as_ref().and_then(|g| monitors.iter().find(|(n, _)| n == g)).map(|(_, ws)| ws.clone());
                let other_ws = monitors.iter().find(|(n, _)| Some(n) != guest.as_ref()).map(|(_, ws)| ws.clone());
                if let Some(ws) = guest_ws.clone().or_else(hypr::active_workspace).filter(|w| w != MAC_WS) { *self.prev_ws.lock().unwrap() = Some(ws); }
                self.coherence_cmd("desktop");
                self.bar(false);
                self.apply_binds(Mode::MacOs, false);
                let mut cmds = Vec::new();
                if let (Some(from), Some(to)) = (guest_ws.filter(|w| w != MAC_WS), other_ws.filter(|w| w != MAC_WS)) {
                    let mut parked = self.parked.lock().unwrap();
                    for c in hypr::clients().iter().filter(|c| c.workspace == from && !is_ours(&c.class)) {
                        cmds.push(format!("movetoworkspacesilent {},address:{}", ws_arg(&to), c.address));
                        parked.push((c.address.clone(), from.clone()));
                    }
                }
                if let Some(g) = &guest { cmds.push(format!("focusmonitor {g}")); }
                cmds.push(format!("workspace name:{MAC_WS}"));
                cmds.push(format!("submap {SUBMAP}"));
                // Windows already there float, so the desktop is not covered.
                for c in hypr::clients().iter().filter(|c| c.workspace == MAC_WS && !c.floating && !is_ours(&c.class)) {
                    cmds.push(format!("setfloating address:{}", c.address));
                }
                hypr::batch(&cmds);
                self.job(Job::Settings);
            }
            Mode::Linux => {
                // The bridge closes every proxy; minimised Linux windows come back first.
                *self.proxies.lock().unwrap() = None;
                let min: Vec<String> = hypr::clients().iter().filter(|c| c.workspace == crate::proxies::MINIMIZED)
                    .map(|c| format!("movetoworkspacesilent name:{MAC_WS},address:{}", c.address)).collect();
                if !min.is_empty() { hypr::batch(&min); }
                self.coherence_cmd("apps");
                self.bar(true);
                let back = self.prev_ws.lock().unwrap().clone().unwrap_or_else(|| "1".into());
                let back_ws = if back.parse::<i64>().is_ok() { back.clone() } else { format!("name:{back}") };
                self.apply_binds(Mode::Linux, false);
                let mut cmds = vec!["submap reset".to_string()];
                // Give windows back: where they came from, tiled again if they were.
                let clients: HashMap<String, hypr::Client> = hypr::clients().into_iter().map(|c| (c.address.clone(), c)).collect();
                for (addr, w) in self.windows.lock().unwrap().iter_mut() {
                    let Some(c) = clients.get(addr) else { continue };
                    if c.workspace != MAC_WS { continue; }
                    let (ws, floating) = match w.home.take() {
                        Some((ws, f)) => (if ws.parse::<i64>().is_ok() { ws } else { format!("name:{ws}") }, f),
                        // No home recorded (opened in macOS mode, or before this agent): back where
                        // Linux mode was, tiled.
                        None => (back_ws.clone(), false),
                    };
                    w.born_on_mac = false;
                    cmds.push(format!("movetoworkspacesilent {ws},address:{addr}"));
                    if !floating && c.floating { cmds.push(format!("settiled address:{addr}")); }
                }
                // Windows this agent never tracked: the same.
                let tracked: HashSet<String> = self.windows.lock().unwrap().keys().cloned().collect();
                for c in clients.values().filter(|c| c.workspace == MAC_WS && !is_ours(&c.class) && !tracked.contains(&c.address)) {
                    cmds.push(format!("movetoworkspacesilent {back_ws},address:{}", c.address));
                    if c.floating { cmds.push(format!("settiled address:{}", c.address)); }
                }
                // And the windows parked on the other monitor go back to the guest's.
                for (addr, ws) in self.parked.lock().unwrap().drain(..) {
                    if clients.get(&addr).is_some_and(|c| c.workspace != MAC_WS && c.workspace != ws) {
                        cmds.push(format!("movetoworkspacesilent {},address:{addr}", ws_arg(&ws)));
                    }
                }
                if let Some(g) = hypr::guest_monitor_name() { cmds.push(format!("focusmonitor {g}")); }
                cmds.push(format!("workspace {back_ws}"));
                hypr::batch(&cmds);
            }
        }
        *self.mode.lock().unwrap() = want;
        self.mac_input(want == Mode::MacOs);
        self.start_proxies();
        if want == Mode::Linux && let Some(c) = self.contained.lock().unwrap().as_ref() { c.on_hyprland(true); }
        log::info!("session: {} mode in {} ms", want.name(), t.elapsed().as_millis());
        format!("{} mode", want.name())
    }

    fn app_for(&self, class: &str, title: &str) -> App {
        if let Some(a) = linuxapps::match_class(&self.catalog.lock().unwrap(), class) { return a.clone(); }
        let a = linuxapps::adhoc(class, title);
        self.adhoc.lock().unwrap().entry(a.id.clone()).or_insert_with(|| a.clone()).clone()
    }

    fn on_open(&self, addr: String, ws: &str, class: &str, title: &str) {
        if class == NOTIFY_CLASS { place_notification(&addr); return; }
        if is_ours(class) { return; }
        let app = self.app_for(class, title);
        let mac = *self.mode.lock().unwrap() == Mode::MacOs && ws == MAC_WS;
        log::debug!("session: window {addr} {class} ({}) on {ws}", app.id);
        if mac { hypr::batch(&[format!("setfloating address:{addr}"), format!("centerwindow address:{addr}")]); }
        let first = !self.windows.lock().unwrap().values().any(|w| w.app == app.id);
        self.windows.lock().unwrap().insert(addr, WinInfo { app: app.id.clone(), workspace: ws.into(), home: None, born_on_mac: mac, opened: Instant::now() });
        if first && self.cfg.dock_apps { self.job(Job::Open(app)); }
    }

    /// The app's most recently opened window.
    fn window_of(&self, id: &str) -> Option<String> {
        self.windows.lock().unwrap().iter().filter(|(_, w)| w.app == id).max_by_key(|(_, w)| w.opened).map(|(a, _)| a.clone())
    }

    fn raise(&self, addr: &str) {
        let mut cmds = Vec::new();
        if *self.mode.lock().unwrap() == Mode::MacOs {
            let c = hypr::clients().into_iter().find(|c| c.address == addr);
            if let Some(c) = &c && c.workspace != MAC_WS {
                // A window minimised from its proxy came from here: that is no home to go back to.
                if let Some(w) = self.windows.lock().unwrap().get_mut(addr) && w.home.is_none() && c.workspace != crate::proxies::MINIMIZED {
                    w.home = Some((c.workspace.clone(), c.floating));
                    w.workspace = MAC_WS.into();
                }
                cmds.push(format!("movetoworkspacesilent name:{MAC_WS},address:{addr}"));
                if !c.floating { cmds.push(format!("setfloating address:{addr}")); cmds.push(format!("centerwindow address:{addr}")); }
            }
        }
        cmds.push(format!("focuswindow address:{addr}"));
        cmds.push(format!("alterzorder top,address:{addr}"));
        hypr::batch(&cmds);
    }

    fn status(&self) -> String {
        let m = *self.mode.lock().unwrap();
        let n = self.windows.lock().unwrap().len();
        format!("{} mode, instance '{}', {n} Linux windows tracked", m.name(), self.name)
    }

    fn handle(&self, line: &str) -> String {
        let mut it = line.split_whitespace();
        match (it.next(), it.next()) {
            (Some("status"), _) => self.status(),
            (Some("mode"), Some(m)) => {
                let cur = *self.mode.lock().unwrap();
                let want = if m == "toggle" { if cur == Mode::MacOs { Mode::Linux } else { Mode::MacOs } } else {
                    match Mode::parse(m) { Some(w) => w, None => return format!("error: unknown mode {m} (macos, linux, toggle)") }
                };
                self.set_mode(want)
            }
            (Some("launcher"), _) => {
                if *self.mode.lock().unwrap() != Mode::MacOs { return "error: the macOS launcher is for macOS mode".into(); }
                self.coherence_cmd("focus");
                self.job(Job::Launcher);
                "ok".into()
            }
            (Some("contain"), Some(class)) => self.contain(class),
            (Some("launch"), Some(_)) => {
                let cmd = line.trim_start().strip_prefix("launch").unwrap_or("").trim();
                if self.launch_contained("launcher", cmd) { return "hosted".into(); }
                hypr::batch(&[format!("exec {cmd}")]);
                "plain".into()
            }
            (Some("quit"), _) => { *self.quitting.lock().unwrap() = true; "bye".into() }
            _ => format!("error: unknown command {line:?}"),
        }
    }

    fn bar(&self, show: bool) {
        let mut hidden = self.bar_hidden.lock().unwrap();
        if *hidden != show { return; }
        sh(if show { &self.cfg.show_bar } else { &self.cfg.hide_bar });
        *hidden = !show;
    }

    /// `MAC_INPUT` on (saving the person's values first) or off (giving them back).
    fn mac_input(&self, on: bool) {
        if !self.cfg.proxies { return; }
        let mut saved = self.saved_input.lock().unwrap();
        if on {
            if saved.is_none() {
                *saved = Some(MAC_INPUT.iter().filter_map(|(k, _)| hypr::get_option(k).map(|v| (k.to_string(), v))).collect());
            }
            hypr::set_options(&MAC_INPUT.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>());
        } else if let Some(v) = saved.take() {
            hypr::set_options(&v);
        }
    }

    /// macOS mode's proxy windows, unless they run already or are turned off.
    /// The app host (it runs whatever the mode: its apps are Hyprland windows in Linux mode and
    /// macOS windows in macOS mode).
    fn start_contained(&self) {
        if !self.cfg.contained { return; }
        self.start_contained_now();
    }

    fn start_contained_now(&self) {
        let mut c = self.contained.lock().unwrap();
        if c.as_ref().is_some_and(crate::contained::Contained::alive) { return; }
        *c = None;
        match crate::contained::start(&self.t()) {
            Ok(n) => *c = Some(n),
            Err(e) => log::warn!("session: no contained windows: {e:#}"),
        }
    }

    /// `wsm session contain CLASS`: an app open in Hyprland starts again in the app host. A running
    /// Wayland app cannot change compositors, so it is stopped (SIGTERM, as on logout) and started
    /// from its launcher entry; a single-instance app would otherwise only wake its old instance.
    fn contain(&self, class: &str) -> String {
        let clients: Vec<hypr::Client> = hypr::clients().into_iter()
            .filter(|c| c.class.eq_ignore_ascii_case(class) && !is_ours(&c.class)).collect();
        let cmd = {
            let cat = self.catalog.lock().unwrap();
            match linuxapps::match_class(&cat, class).and_then(|a| a.exec.clone()) {
                Some(c) => c,
                None => return format!("error: no launcher entry for {class} (it needs a .desktop file to start again)"),
            }
        };
        self.start_contained_now();
        if !self.contained.lock().unwrap().as_ref().is_some_and(crate::contained::Contained::alive) {
            return "error: the app host is not running (wsm logs wsm)".into();
        }
        let mut pids: Vec<i64> = clients.iter().map(|c| c.pid).filter(|p| *p > 1).collect();
        pids.sort();
        pids.dedup();
        for p in &pids { let _ = std::process::Command::new("kill").arg(p.to_string()).status(); }
        let t = Instant::now();
        while pids.iter().any(|p| Path::new(&format!("/proc/{p}")).exists()) {
            if t.elapsed() > Duration::from_secs(15) { return format!("error: {class} did not quit within 15 s (pids {pids:?})"); }
            std::thread::sleep(Duration::from_millis(100));
        }
        let launched = self.contained.lock().unwrap().as_ref().map(|c| c.launch(&cmd));
        match launched {
            Some(Ok(())) => {
                if *self.mode.lock().unwrap() == Mode::Linux && let Some(c) = self.contained.lock().unwrap().as_ref() { c.on_hyprland(true); }
                log::info!("session: {class} contained ({} window(s) closed in Hyprland): {cmd}", clients.len());
                format!("{class} starts again contained")
            }
            Some(Err(e)) => format!("error: {e:#}"),
            None => "error: the app host went away".into(),
        }
    }

    /// Run `cmd` in the app host, unless it is one of `plain_apps`; false when it does not.
    fn launch_contained(&self, id: &str, cmd: &str) -> bool {
        if !self.cfg.contained || crate::contained::is_plain(cmd, &self.cfg.plain_apps) { return false; }
        self.start_contained();
        let c = self.contained.lock().unwrap();
        let Some(c) = c.as_ref().filter(|c| c.alive()) else { return false };
        match c.launch(cmd) {
            Ok(()) => {
                if *self.mode.lock().unwrap() == Mode::Linux { c.ensure_view(); }
                log::info!("session: launching {id} contained: {cmd}");
                true
            }
            Err(e) => { log::warn!("session: launching {id} contained: {e:#}"); false }
        }
    }

    /// The app host's app ids that are the catalog app `id`.
    fn contained_of(&self, id: &str) -> Vec<String> {
        if self.contained.lock().unwrap().is_none() { return Vec::new(); }
        let cat = self.catalog.lock().unwrap();
        crate::contained::app_ids().into_iter().filter(|a| linuxapps::match_class(&cat, a).is_some_and(|x| x.id == id)).collect()
    }

    fn start_proxies(&self) {
        self.start_contained();
        if !(self.cfg.proxies || self.cfg.contained) || *self.mode.lock().unwrap() != Mode::MacOs { return; }
        let mut p = self.proxies.lock().unwrap();
        if p.as_ref().is_some_and(crate::proxies::Proxies::alive) { return; }
        // Contained windows replace the overlay (macOS windows lying under Hyprland's); the
        // desktop window is still kept in place.
        match crate::proxies::start(&self.t(), is_ours, self.cfg.proxies && !self.cfg.contained) {
            Ok(n) => *p = Some(n),
            Err(e) => log::warn!("session: no proxy windows: {e:#}"),
        }
    }

    /// Guest-side work, one at a time (each is an SSH command or a few).
    fn worker(self: Arc<Self>, rx: mpsc::Receiver<Job>, port: u16, token: String) {
        for j in rx {
            let t = self.t();
            match j {
                Job::Init => {
                    if let Err(e) = crate::ensure_running(&self.name, true) { log::warn!("session: SSH did not come up: {e:#}"); continue; }
                    let script = format!("mkdir -p ~/.wsm && umask 077 && printf '%s %s\\n' {port} {} > ~/.wsm/bridge", linuxapps::sq(&token));
                    if let Err(e) = wsm_core::ssh::exec(&t, &[script]) { log::warn!("session: writing ~/.wsm/bridge: {e:#}"); }
                    let bridge = match crate::bridge::ensure(&t) {
                        Ok(fresh) => {
                            // wsm-coherence chose its window source when it connected: restart it onto the bridge.
                            if fresh { self.restart_coherence(); }
                            // A session that began with the VM: proxies started before SSH or
                            // this bridge were there, and ended.
                            self.start_proxies();
                            true
                        }
                        Err(e) => { log::warn!("session: {e:#} (coherence uses the JXA window list, the tray a text menu, Linux windows Safari)"); false }
                    };
                    match wsm_core::ssh::exec(&t, &[settings::session_script()]) {
                        Ok(o) => for l in String::from_utf8_lossy(&o.stdout).lines() { log::info!("session: {l}"); },
                        Err(e) => log::warn!("session: macOS login/lock settings: {e:#}"),
                    }
                    if self.cfg.share_folders && let Err(e) = shared::setup(&self.name, &t) { log::warn!("session: shared folders: {e:#}"); }
                    if self.cfg.sync_settings { settings::apply(&self.name, &t); }
                    if self.cfg.tray {
                        let script = if bridge { tray::bridge_script(&format!("http://10.0.2.2:{port}/{token}/")) } else { tray::install_script() };
                        match wsm_core::ssh::exec(&t, &[script]) {
                            Ok(o) => for l in String::from_utf8_lossy(&o.stdout).lines() { log::info!("session: {l}"); },
                            Err(e) => log::warn!("session: Linux tray in macOS: {e:#}"),
                        }
                    }
                    if !self.cfg.dock_apps { continue; }
                    // macOS apps -> Linux launchers, then Linux apps -> macOS (named apart where they clash).
                    let linux_names: std::collections::HashSet<String> = self.catalog.lock().unwrap().iter().map(|a| a.name.to_lowercase()).collect();
                    let mac = macapps::sync(&t, &self.name, &linux_names).unwrap_or_else(|e| { log::warn!("session: macOS apps for the Linux launcher: {e:#}"); Vec::new() });
                    let apps = {
                        let mut c = self.catalog.lock().unwrap();
                        *c = linuxapps::with_clash_names(std::mem::take(&mut *c), &mac);
                        c.clone()
                    };
                    if let Err(e) = linuxapps::sync(&t, &apps) { log::warn!("session: syncing Linux apps into macOS: {e:#}"); }
                    let _ = wsm_core::ssh::exec(&t, &[format!("{}{}", linuxapps::dock_folder_script(), linuxapps::spotlight_script())]);
                    // Apps that already have windows get their stand-in running.
                    let running: Vec<String> = { let w = self.windows.lock().unwrap(); let mut v: Vec<String> = w.values().map(|w| w.app.clone()).collect(); v.dedup(); v };
                    for id in running {
                        let app = self.catalog.lock().unwrap().iter().find(|a| a.id == id).cloned().or_else(|| self.adhoc.lock().unwrap().get(&id).cloned());
                        if let Some(a) = app { self.open_stand_in(&t, &a); }
                    }
                }
                Job::Open(a) => self.open_stand_in(&t, &a),
                Job::Settings => if self.cfg.sync_settings { settings::apply(&self.name, &t) },
                Job::Launcher => {
                    let cmd = format!("{} || {}", linuxapps::gui_open("-a Apps"), linuxapps::gui_open("-a Launchpad"));
                    match wsm_core::ssh::exec(&t, &[cmd]) {
                        Ok(o) if !o.status.success() => log::warn!("session: launcher: {}", String::from_utf8_lossy(&o.stderr).trim()),
                        Err(e) => log::warn!("session: launcher: {e:#}"),
                        _ => {}
                    }
                }
            }
        }
    }

    /// A file outside the shared folders (and the sshfs mount): copy it to the host's cache. Edits
    /// stay on the Linux copy, which is why the shared folders are the place to keep work.
    fn fetch_from_guest(&self, guest: &str) -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?
            .join("wsm").join("from-macos").join(format!("{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis()));
        std::fs::create_dir_all(&base).ok()?;
        let file = Path::new(guest).file_name()?;
        let dest = base.join(file);
        let t = self.t();
        let o = wsm_core::ssh::exec(&t, &[format!("cat {}", linuxapps::sq(guest))]).ok().filter(|o| o.status.success())?;
        std::fs::write(&dest, &o.stdout).ok()?;
        Some(dest)
    }

    fn open_stand_in(&self, t: &Target, a: &App) {
        let path = format!("\"$HOME/Applications/Linux/\"{}.app", linuxapps::sq(&linuxapps::bundle_name(&a.name)));
        let have = wsm_core::ssh::exec(t, &[format!("test -d {path}")]).is_ok_and(|o| o.status.success());
        if !have && let Err(e) = linuxapps::ensure_one(t, a) { log::warn!("session: stand-in for {}: {e:#}", a.name); return; }
        self.host_opened.lock().unwrap().insert(a.id.clone(), Instant::now());
        if let Err(e) = wsm_core::ssh::exec(t, &[linuxapps::gui_open(&format!("-g -a {path}"))]) { log::debug!("session: opening the stand-in of {}: {e:#}", a.name); }
    }
}

/// macOS notification banners (wsm-coherence gives them their own window).
const NOTIFY_CLASS: &str = "wsm.macos.notificationcenter";

/// A macOS banner in Linux mode: floating, on every workspace, top right, without taking focus.
fn place_notification(addr: &str) {
    let mut cmds = vec![format!("setfloating address:{addr}"), format!("pin address:{addr}")];
    if let (Some((x, y, w, _)), Some(c)) = (hypr::focused_area(), hypr::clients().into_iter().find(|c| c.address == addr)) {
        cmds.push(format!("movewindowpixel exact {} {},address:{addr}", x + w - c.size.0 - 12, y + 12));
    }
    if hypr::active_window().as_deref() == Some(addr) { cmds.push("focuscurrentorlast".into()); }
    hypr::batch(&cmds);
}

/// Hyprland's input as macOS behaves, for macOS mode: focus on click, not on hover; no cursor
/// warp when a window is focused (a click on a proxy's title bar would jump the pointer to the
/// window's middle); no resizing from the edge of a floating window, whose top edge the macOS
/// title bar above it covers, so a drag there moves the window instead of resizing it.
const MAC_INPUT: [(&str, &str); 4] = [
    ("input:follow_mouse", "2"), ("input:float_switch_override_focus", "0"),
    ("cursor:no_warps", "true"), ("general:resize_on_border", "false"),
];

/// The app finder that starts what it opens through `wsm launch`: HyDE's, or plain rofi.
fn hosted_finder(exe: &str) -> Option<String> {
    let run = format!("-run-command '{exe} launch -- {{cmd}}'");
    let has = |p: &str| std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(p).is_file()));
    if has("hyde-shell") { Some(format!("hyde-shell rofilaunch d {run}")) } else if has("rofi") { Some(format!("rofi -show drun -show-icons {run}")) } else { None }
}

static SIGNALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn is_ours(class: &str) -> bool { class.starts_with("wsm.macos.") || class == "qemu" || class == "wsm-coherence" || class == crate::proxies::DESKTOP_CLASS }

fn recent(m: &Mutex<HashMap<String, Instant>>, id: &str, within: Duration) -> bool {
    m.lock().unwrap().get(id).is_some_and(|t| t.elapsed() < within)
}

impl linuxapps::Host for Agent {
    fn launch(&self, id: &str) -> String {
        // The stand-in started because we opened it for a window that already exists.
        if recent(&self.host_opened, id, Duration::from_secs(8)) { return "ok".into(); }
        if let Some(addr) = self.window_of(id) { self.raise(&addr); return "focused".into(); }
        let exec = self.catalog.lock().unwrap().iter().find(|a| a.id == id).and_then(|a| a.exec.clone());
        match exec {
            Some(cmd) => {
                log::info!("session: launching {id} from macOS: {cmd}");
                self.launched.lock().unwrap().insert(id.to_string(), Instant::now());
                if !self.launch_contained(id, &cmd) { hypr::batch(&[format!("exec {cmd}")]); }
                "launched".into()
            }
            None => "unknown".into(),
        }
    }
    fn focus(&self, id: &str) -> String {
        match self.window_of(id) { Some(a) => { self.raise(&a); "ok".into() } None => "none".into() }
    }
    fn alive(&self, id: &str) -> String {
        let yes = self.window_of(id).is_some() || !self.contained_of(id).is_empty() || recent(&self.launched, id, Duration::from_secs(30)) || recent(&self.host_opened, id, Duration::from_secs(10));
        if yes { "yes".into() } else { "no".into() }
    }
    fn open(&self, id: &str, args: &[String]) -> String {
        let Some(exec) = self.catalog.lock().unwrap().iter().find(|a| a.id == id).and_then(|a| a.exec_raw.clone()) else { return "unknown".into() };
        let paths = shared::Paths::load(&self.name);
        let mut host_args = Vec::new();
        for a in args {
            if a.contains("://") && !a.starts_with("file://") { host_args.push(a.clone()); continue; }
            let g = a.strip_prefix("file://").unwrap_or(a);
            match paths.guest_to_host(g) {
                Some(p) if p.exists() => host_args.push(p.display().to_string()),
                _ => match self.fetch_from_guest(g) {
                    Some(p) => host_args.push(p.display().to_string()),
                    None => log::warn!("session: could not bring {g} over from macOS"),
                },
            }
        }
        if host_args.is_empty() && !args.is_empty() { return "error".into(); }
        let cmd = linuxapps::exec_with(&exec, &host_args);
        log::info!("session: opening {} item(s) with {id} from macOS: {cmd}", host_args.len());
        self.launched.lock().unwrap().insert(id.to_string(), Instant::now());
        if !self.launch_contained(id, &cmd) { hypr::batch(&[format!("exec {cmd}")]); }
        "ok".into()
    }
    fn close(&self, id: &str) -> String {
        let addrs: Vec<String> = self.windows.lock().unwrap().iter().filter(|(_, w)| w.app == id).map(|(a, _)| a.clone()).collect();
        log::info!("session: closing {} window(s) of {id} (quit from macOS)", addrs.len());
        hypr::batch(&addrs.iter().map(|a| format!("closewindow address:{a}")).collect::<Vec<_>>());
        for a in self.contained_of(id) { crate::contained::close(&a); }
        "ok".into()
    }
}

/// Bridge port and token, kept per instance so the guest's `~/.wsm/bridge` stays valid.
fn bridge_identity(d: &InstanceDirs) -> (u16, String) {
    let p = d.root.join("bridge.json");
    if let Ok(v) = std::fs::read_to_string(&p).map(|s| serde_json::from_str::<serde_json::Value>(&s).unwrap_or_default())
        && let (Some(port), Some(tok)) = (v["port"].as_u64(), v["token"].as_str()) {
        return (port as u16, tok.to_string());
    }
    (0, provider::random_hex(16))
}

/// `wsm session agent`: runs until the Hyprland session ends.
pub fn agent(name: &str, start: Option<&str>) -> Result<i32> {
    anyhow::ensure!(hypr::available(), "needs a Hyprland session");
    let cfg = config::load().session;
    let ctl = control_path()?;
    if UnixStream::connect(&ctl).is_ok() { bail!("a session agent is already running for this Hyprland session"); }
    let _ = std::fs::remove_file(&ctl);
    let listener = UnixListener::bind(&ctl).with_context(|| format!("binding {}", ctl.display()))?;
    wsm_core::ssh::restrict_to_owner(&ctl);
    let start_mode = start.and_then(Mode::parse).or_else(|| Mode::parse(&cfg.start_mode)).unwrap_or(Mode::Linux);
    log::info!("session agent for '{name}' (pid {}), starting in {} mode", std::process::id(), start_mode.name());

    crate::ensure_running(name, false)?;
    let home = paths::home()?;
    let d = InstanceDirs::new(&home, name);
    let pid = provider::running_pid(&d).context("QEMU is not running")?;
    if crate::desktop::qemu_has_gtk(pid) {
        log::warn!("session: '{name}' shows its screen as a GTK window, which dies with Hyprland: use `wsm session exit` to log out, or set display = \"viewer\" in {} (then `wsm stop && wsm start`)",
            config::path().map(|p| p.display().to_string()).unwrap_or_default());
        if let Some(w) = hypr::window_of(pid) { hypr::hide(&w); }
    }
    // One wsm-coherence per instance: this agent's replaces `wsm gui apps`'s.
    crate::desktop::stop_helpers(&d);
    let _ = crate::rpc("lease", name, json!({"delta": 1}));
    let (m, key) = crate::target_for(name)?;
    let agent = Arc::new(Agent {
        name: name.to_string(), cfg: cfg.clone(), exe: std::env::current_exe()?,
        target: (m.user.clone(), m.ssh_port, key), gpu: m.gpu,
        mode: Mutex::new(Mode::Linux), prev_ws: Mutex::new(None), parked: Mutex::new(Vec::new()), coherence: Mutex::new(None), proxies: Mutex::new(None), contained: Mutex::new(None), saved_input: Mutex::new(None), bar_hidden: Mutex::new(false), quitting: Mutex::new(false),
        catalog: Mutex::new(if cfg.dock_apps { linuxapps::catalog() } else { Vec::new() }),
        adhoc: Mutex::default(), windows: Mutex::default(), launched: Mutex::default(), host_opened: Mutex::default(), jobs: Mutex::new(None),
    });
    agent.spawn_coherence(Mode::Linux)?;
    agent.supervise();

    // A config reload drops binds set at runtime: they are set again on `configreloaded`.
    agent.apply_binds(*agent.mode.lock().unwrap(), true);

    // Windows that exist already.
    for c in hypr::clients() {
        if !is_ours(&c.class) {
            let app = agent.app_for(&c.class, &c.title);
            agent.windows.lock().unwrap().insert(c.address.clone(), WinInfo { app: app.id, workspace: c.workspace, home: None, born_on_mac: false, opened: Instant::now() });
        }
    }

    let (port0, token) = bridge_identity(&d);
    let port = linuxapps::serve(port0, token.clone(), agent.clone() as Arc<dyn linuxapps::Host>)?;
    std::fs::write(d.root.join("bridge.json"), json!({"port": port, "token": token}).to_string())?;
    wsm_core::ssh::restrict_to_owner(&d.root.join("bridge.json"));
    log::info!("session: app bridge on 127.0.0.1:{port} (guest: 127.0.0.1:{port} through SSH, else 10.0.2.2:{port})");
    { let a = agent.clone(); std::thread::Builder::new().name("bridge-tunnel".into()).spawn(move || a.keep_tunnel(port))?; }
    let (tx, rx) = mpsc::channel();
    *agent.jobs.lock().unwrap() = Some(tx);
    { let a = agent.clone(); let tok = token.clone(); std::thread::Builder::new().name("guest-jobs".into()).spawn(move || a.worker(rx, port, tok))?; }
    agent.job(Job::Init);
    crate::desktop::start_clip_sync(name, &d);

    agent.start_contained();
    if start_mode == Mode::MacOs { agent.set_mode(Mode::MacOs); }

    // Control socket.
    { let a = agent.clone(); std::thread::Builder::new().name("control".into()).spawn(move || {
        for s in listener.incoming().flatten() {
            let mut line = String::new();
            if BufReader::new(&s).read_line(&mut line).is_err() { continue; }
            let reply = a.handle(line.trim());
            log::debug!("session: {:?} -> {reply}", line.trim());
            let _ = writeln!(&s, "{reply}");
            if *a.quitting.lock().unwrap() { break; }
        }
    })?; }

    // Hyprland's event stream: windows coming and going. It ends with the session.
    let ev = hypr::socket2().context("Hyprland's event socket not found")?;
    let s = UnixStream::connect(&ev).with_context(|| format!("connecting to {}", ev.display()))?;
    s.set_read_timeout(Some(Duration::from_secs(1)))?;
    let mut r = BufReader::new(s);
    let mut line = String::new();
    // Stopped by a signal (pkill, systemd, the session ending): still give Hyprland back as it was.
    #[cfg(target_os = "linux")]
    for sig in [rustix::process::Signal::TERM, rustix::process::Signal::INT, rustix::process::Signal::HUP] {
        // SAFETY: the action only stores to an atomic, which is async-signal-safe.
        let _ = unsafe { signal_hook_registry::register(sig.as_raw(), || SIGNALLED.store(true, std::sync::atomic::Ordering::SeqCst)) };
    }
    loop {
        if *agent.quitting.lock().unwrap() || SIGNALLED.load(std::sync::atomic::Ordering::SeqCst) { break; }
        line.clear();
        match r.read_line(&mut line) {
            Ok(0) => {
                log::info!("session: Hyprland closed its event socket (session ending)");
                if let Some(c) = agent.contained.lock().unwrap().as_ref() { c.shutdown(); }
                break;
            }
            Ok(_) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(e) => { log::warn!("session: event socket: {e}"); break; }
        }
        let Some((ev, data)) = hypr::parse_event(line.trim_end()) else { continue };
        match ev {
            "openwindow" => {
                let mut p = data.splitn(4, ',');
                if let (Some(a), Some(ws), Some(class), title) = (p.next(), p.next(), p.next(), p.next().unwrap_or("")) {
                    let addr = format!("0x{a}");
                    // A contained app opening a window while macOS shows them: macOS has it; the
                    // Hyprland one waits out of sight for Linux mode.
                    if *agent.mode.lock().unwrap() == Mode::MacOs && let Some(c) = agent.contained.lock().unwrap().as_ref()
                        && c.view_windows().iter().any(|w| w.address == addr) {
                        hypr::batch(&[format!("movetoworkspacesilent {},address:{addr}", crate::contained::AWAY)]);
                    }
                    agent.on_open(addr, ws, class, title);
                }
            }
            "closewindow" => { agent.windows.lock().unwrap().remove(&format!("0x{data}")); }
            "configreloaded" => {
                log::info!("session: Hyprland reloaded its config, setting the binds again");
                agent.apply_binds(*agent.mode.lock().unwrap(), true);
                if *agent.mode.lock().unwrap() == Mode::MacOs {
                    hypr::batch(&[format!("submap {SUBMAP}")]);
                    // The reload gave the file's values back: these are the person's again.
                    *agent.saved_input.lock().unwrap() = None;
                    agent.mac_input(true);
                }
            }
            "movewindowv2" => {
                let mut p = data.splitn(3, ',');
                if let (Some(a), Some(_), Some(ws)) = (p.next(), p.next(), p.next())
                    && let Some(w) = agent.windows.lock().unwrap().get_mut(&format!("0x{a}")) { w.workspace = ws.to_string(); }
            }
            _ => {}
        }
    }
    // Linux mode undoes all macOS mode did: binds, the bar, window looks, input settings, the
    // desktop window, windows' workspaces.
    if *agent.mode.lock().unwrap() == Mode::MacOs { log::info!("session: {}", agent.set_mode(Mode::Linux)); }
    *agent.quitting.lock().unwrap() = true;
    *agent.proxies.lock().unwrap() = None;
    *agent.contained.lock().unwrap() = None;
    agent.mac_input(false);
    let _ = std::fs::remove_file(&ctl);
    if let Some((mut c, stdin)) = agent.coherence.lock().unwrap().take() { drop(stdin); let _ = c.wait(); }
    let _ = std::fs::remove_file(d.root.join("coherence.pid"));
    if let Some(m) = shared::Paths::load(name).mac_home {
        // Lazy: a file manager with the folder open would otherwise keep it busy.
        let tool = ["fusermount3", "fusermount"].into_iter().find_map(wsm_core::hostinfo::which);
        if let Some(t) = tool { let _ = std::process::Command::new(t).arg("-uz").arg(&m).stderr(std::process::Stdio::null()).status(); }
    }
    let _ = crate::rpc("lease", name, json!({"delta": -1}));
    log::info!("session agent for '{name}' stopped");
    Ok(0)
}

// ------------------------------------------------------------------------- display-manager session

/// `wsm session start`: what the "macOS (wsm)" login session runs. Starts Hyprland (your config),
/// the agent in macOS mode inside it, and on logout does `[session] on_exit` to the VM.
pub fn start(name: &str) -> Result<i32> {
    let cfg = config::load().session;
    let hypr_bin = ["start-hyprland", "Hyprland"].into_iter().find_map(wsm_core::hostinfo::which).context("Hyprland is not installed")?;
    let rt = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set (start this from a login manager)")?);
    let t0 = std::time::SystemTime::now();
    log::info!("session start: {} for '{name}', then the agent in macOS mode; on exit: {}", hypr_bin.display(), cfg.on_exit);
    let mut child = Command::new(&hypr_bin).env("XDG_CURRENT_DESKTOP", "Hyprland").env("XDG_SESSION_DESKTOP", "Hyprland").env("WSM_SESSION", "1").spawn()?;
    // Wait for this Hyprland's instance directory, then start the agent inside it.
    let mut agent: Option<Child> = None;
    let deadline = Instant::now() + Duration::from_secs(30);
    while agent.is_none() && Instant::now() < deadline {
        if child.try_wait()?.is_some() { break; }
        std::thread::sleep(Duration::from_millis(250));
        let newest = std::fs::read_dir(rt.join("hypr")).into_iter().flatten().flatten()
            .filter(|e| e.path().join("hyprland.lock").exists() && e.path().join(".socket2.sock").exists())
            .filter(|e| e.metadata().and_then(|m| m.modified()).is_ok_and(|m| m >= t0))
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
        if let Some(e) = newest {
            let sig = e.file_name().to_string_lossy().into_owned();
            let lock = std::fs::read_to_string(e.path().join("hyprland.lock")).unwrap_or_default();
            let wl = lock.lines().nth(1).unwrap_or("wayland-1").trim().to_string();
            log::info!("session start: Hyprland {sig} is up ({wl})");
            agent = Command::new(std::env::current_exe()?).args(["-n", name, "session", "agent", "--mode", "macos"])
                .env("HYPRLAND_INSTANCE_SIGNATURE", &sig).env("WAYLAND_DISPLAY", &wl).stdin(Stdio::null()).spawn().ok();
        }
    }
    if agent.is_none() { log::warn!("session start: could not start the agent (Hyprland not found within 30 s)"); }
    let st = child.wait()?;
    log::info!("session start: Hyprland exited ({st})");
    if let Some(mut a) = agent {
        let t = Instant::now();
        while a.try_wait()?.is_none() && t.elapsed() < Duration::from_secs(5) { std::thread::sleep(Duration::from_millis(100)); }
        let _ = a.kill();
    }
    match cfg.on_exit.as_str() {
        "keep" => log::info!("session start: leaving '{name}' running (on_exit = keep)"),
        "shutdown" => { let _ = crate::rpc("shutdown", name, json!({})); }
        _ => match crate::rpc("suspend", name, json!({})) {
            Ok(_) => log::info!("session start: '{name}' suspended"),
            Err(e) => log::warn!("session start: suspending '{name}': {e:#}"),
        },
    }
    Ok(st.code().unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        assert_eq!(Mode::parse("macos"), Some(Mode::MacOs));
        assert_eq!(Mode::parse("mac"), Some(Mode::MacOs));
        assert_eq!(Mode::parse("linux"), Some(Mode::Linux));
        assert_eq!(Mode::parse("windows"), None);
        assert!(is_ours("wsm.macos.safari") && is_ours("qemu") && !is_ours("firefox"));
    }
}
