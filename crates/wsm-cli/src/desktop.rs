//! Linux desktop: show the macOS screen on a Hyprland workspace, and bridge the clipboard.
//!
//! The VM always runs with a display. With a desktop session and QEMU's GTK UI it is QEMU's own
//! window (redraws at the monitor's refresh rate); on Hyprland that window lives on the hidden
//! special workspace until `wsm gui start` moves it to a real one. Without GTK the screen is served
//! on the instance's VNC socket and TigerVNC shows it (QEMU's VNC server is capped at ~33 Hz).
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wsm_core::hypr;
use wsm_core::paths::{self, InstanceDirs};
use wsm_core::provider;
use wsm_core::ssh::{self, Target};

pub struct Opts {
    pub workspace: Option<String>,
    pub fullscreen: bool,
    pub clipboard: bool,
}

fn dirs(name: &str) -> Result<InstanceDirs> { Ok(InstanceDirs::new(&paths::home()?, name)) }
fn viewer_pid(d: &InstanceDirs) -> PathBuf { d.root.join("viewer.pid") }
fn clip_pid(d: &InstanceDirs) -> PathBuf { d.root.join("clip.pid") }
fn shown_marker(d: &InstanceDirs) -> PathBuf { d.root.join("gui.shown") }
fn coherence_pid(d: &InstanceDirs) -> PathBuf { d.root.join("coherence.pid") }

fn read_pid(p: &Path) -> Option<u32> {
    let pid = std::fs::read_to_string(p).ok()?.trim().parse().ok()?;
    provider::pid_alive(pid).then_some(pid)
}

/// QEMU's own command line says which display it runs (the CLI's environment may differ from wsmd's).
pub(crate) fn qemu_has_gtk(pid: u32) -> bool {
    std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|b| b.split(|&c| c == 0).any(|a| a.starts_with(b"gtk")))
}

fn workspace(o: &Opts) -> String {
    o.workspace.clone().or_else(|| std::env::var("WSM_WORKSPACE").ok()).unwrap_or_else(|| "name:macOS".into())
}

fn spawn_detached(cmd: &mut Command) -> Result<u32> {
    use std::os::unix::process::CommandExt;
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    Ok(cmd.spawn()?.id())
}

pub fn start(name: &str, o: Opts) -> Result<i32> {
    let t0 = Instant::now();
    crate::ensure_running(name, false)?;
    let d = dirs(name)?;
    let pid = provider::running_pid(&d).context("QEMU is not running")?;
    let ws = workspace(&o);
    log::info!("gui start '{name}': QEMU {pid}, workspace {ws}, fullscreen {}, clipboard {}, hyprland {}", o.fullscreen, o.clipboard, hypr::available());
    let mode = if qemu_has_gtk(pid) {
        if hypr::available() {
            let t = wsm_core::timed!(2_000, "gui start '{name}': finding QEMU's window");
            let w = hypr::wait_window(pid, Duration::from_secs(10)).context("QEMU's window did not appear")?;
            drop(t);
            log::debug!("gui start '{name}': window {} on {} (fullscreen {})", w.address, w.workspace, w.fullscreen);
            anyhow::ensure!(hypr::show(&w, &ws, o.fullscreen), "hyprctl could not move the window");
        }
        "window"
    } else {
        let p = match read_pid(&viewer_pid(&d)) {
            Some(p) => p,
            None => {
                let sock = d.vnc_sock();
                let t = Instant::now();
                while !sock.exists() && t.elapsed() < Duration::from_secs(10) { std::thread::sleep(Duration::from_millis(50)); }
                let coh = std::env::current_exe()?.with_file_name("wsm-coherence");
                let p = if coh.exists() && std::env::var_os("WAYLAND_DISPLAY").is_some() {
                    // Our own viewer: damage-only copies, follows the patched QEMU's refresh rate.
                    let log = std::fs::File::create(d.logs().join("viewer.log"))?;
                    use std::os::unix::process::CommandExt;
                    let child = Command::new(&coh).arg("--vnc").arg(&sock).args(["--mode", "desktop", "--window"])
                        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(log).process_group(0).spawn()?;
                    log::info!("gui start '{name}': wsm-coherence desktop window (pid {})", child.id());
                    child.id()
                } else {
                    let viewer = ["vncviewer", "xtigervncviewer"].into_iter().find_map(wsm_core::hostinfo::which)
                        .context("no window display and no VNC viewer: install `qemu-ui-gtk` (window, full refresh rate) or `tigervnc`")?;
                    let mut c = Command::new(&viewer);
                    // Local socket: raw pixels beat any encoder's CPU cost; full colour, no resizing games.
                    c.arg(&sock).args(["-PreferredEncoding=raw", "-AutoSelect=0", "-FullColor=1", "-RemoteResize=0", "-Shared=1"]);
                    if o.fullscreen && !hypr::available() { c.arg("-FullScreen=1"); }
                    log::warn!("gui start '{name}': using {} over VNC", viewer.display());
                    spawn_detached(&mut c)?
                };
                std::fs::write(viewer_pid(&d), p.to_string())?;
                p
            }
        };
        if hypr::available() && let Some(w) = hypr::wait_window(p, Duration::from_secs(10)) {
            hypr::show(&w, &ws, o.fullscreen);
        }
        let patched = wsm_core::hostinfo::qemu_vnc_refresh_patched(&provider::Runtime::new(paths::runtime_dir(&paths::home()?)).qemu());
        if patched { "viewer" } else { "viewer, ~33 Hz (stock QEMU; /usr/share/wsm/qemu-wsm/build.sh lifts the cap)" }
    };
    // A visible desktop is in use even without SSH traffic: hold a lease so idle-suspend leaves it.
    if !shown_marker(&d).exists() {
        let _ = crate::rpc("lease", name, json!({"delta": 1}));
        std::fs::write(shown_marker(&d), "")?;
    }
    if o.clipboard { start_clip_sync(name, &d); }
    auto_tune(name, &d);
    let place = if hypr::available() { format!(" on workspace {ws}") } else { String::new() };
    log::info!("gui start '{name}': shown ({mode}) in {:.2}s", t0.elapsed().as_secs_f64());
    println!("macOS desktop{place} ({mode}) in {:.1}s", t0.elapsed().as_secs_f64());
    Ok(0)
}

pub fn stop(name: &str) -> Result<i32> {
    let d = dirs(name)?;
    if let Some(pid) = provider::running_pid(&d)
        && qemu_has_gtk(pid) && hypr::available() && let Some(w) = hypr::window_of(pid) {
        hypr::hide(&w);
    }
    log::info!("gui stop '{name}'");
    for f in [viewer_pid(&d), clip_pid(&d), coherence_pid(&d)].into_iter().chain(linux_pids(&d)) {
        if let Some(p) = read_pid(&f) {
            log::debug!("gui stop '{name}': stopping {} (pid {p})", f.file_name().unwrap_or_default().to_string_lossy());
            stop_helper(p);
        }
        let _ = std::fs::remove_file(f);
    }
    if shown_marker(&d).exists() {
        let _ = crate::rpc("lease", name, json!({"delta": -1}));
        let _ = std::fs::remove_file(shown_marker(&d));
    }
    println!("desktop hidden; the VM keeps running (`wsm stop` suspends it)");
    Ok(0)
}

/// Per-app mode: every macOS window becomes its own Hyprland window (wsm-coherence), and the full
/// desktop window stays parked.
pub fn apps(name: &str, clipboard: bool) -> Result<i32> {
    let t0 = Instant::now();
    crate::ensure_running(name, true)?;
    let d = dirs(name)?;
    let pid = provider::running_pid(&d).context("QEMU is not running")?;
    if qemu_has_gtk(pid) && hypr::available() && let Some(w) = hypr::wait_window(pid, Duration::from_secs(5)) {
        hypr::hide(&w);
    }
    if read_pid(&coherence_pid(&d)).is_none() {
        let exe = std::env::current_exe()?.with_file_name("wsm-coherence");
        anyhow::ensure!(exe.exists(), "{} not found next to wsm", exe.display());
        let (m, key) = crate::target_for(name)?;
        let log = std::fs::File::create(d.logs().join("coherence.log"))?;
        use std::os::unix::process::CommandExt;
        let child = Command::new(exe)
            .arg("--vnc").arg(d.vnc_sock()).args(["--ssh-port", &m.ssh_port.to_string(), "--user", &m.user]).arg("--key").arg(&key)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(log).process_group(0).spawn()?;
        std::fs::write(coherence_pid(&d), child.id().to_string())?;
        log::info!("gui apps '{name}': wsm-coherence started (pid {})", child.id());
    } else {
        log::debug!("gui apps '{name}': wsm-coherence already running");
    }
    if !shown_marker(&d).exists() {
        let _ = crate::rpc("lease", name, json!({"delta": 1}));
        std::fs::write(shown_marker(&d), "")?;
    }
    if clipboard { start_clip_sync(name, &d); }
    auto_tune(name, &d);
    println!("macOS apps as Hyprland windows in {:.1}s (`wsm gui stop` ends it; log: {})",
        t0.elapsed().as_secs_f64(), d.logs().join("coherence.log").display());
    Ok(0)
}

/// Stop this instance's desktop helpers (VNC viewer, `wsm gui apps`'s wsm-coherence): the session
/// agent runs its own.
pub(crate) fn stop_helpers(d: &InstanceDirs) {
    for f in [viewer_pid(d), coherence_pid(d)] {
        if let Some(p) = read_pid(&f) { log::info!("stopping {} (pid {p})", f.file_name().unwrap_or_default().to_string_lossy()); stop_helper(p); }
        let _ = std::fs::remove_file(f);
    }
}

fn linux_pids(d: &InstanceDirs) -> Vec<PathBuf> {
    std::fs::read_dir(&d.root).into_iter().flatten().flatten().map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("linux-") && n.to_string_lossy().ends_with(".pid")))
        .collect()
}

/// Linux window -> macOS: capture it (hyprland-toplevel-export, works on hidden workspaces), serve it
/// on loopback, open it in Safari in the guest at 10.0.2.2.
pub fn linux_window(name: &str, sel: Option<String>, fps: u32, stop: bool) -> Result<i32> {
    let d = dirs(name)?;
    if stop {
        for p in linux_pids(&d) {
            if let Some(pid) = read_pid(&p) { log::info!("linux-window: stopping stream (pid {pid})"); stop_helper(pid); }
            let _ = std::fs::remove_file(p);
        }
        println!("stopped Linux window streams");
        return Ok(0);
    }
    anyhow::ensure!(hypr::available(), "needs a Hyprland session (hyprctl)");
    let sel = sel.context("which window? give part of its class or title (see `hyprctl clients`)")?;
    let (addr, title, class) = hypr::find_window(&sel).with_context(|| format!("no Hyprland window matches '{sel}'"))?;
    crate::ensure_running(name, true)?;
    let pidf = d.root.join(format!("linux-{}.pid", addr.trim_start_matches("0x")));
    anyhow::ensure!(read_pid(&pidf).is_none(), "'{title}' is already shown in macOS");
    let exe = std::env::current_exe()?.with_file_name("wsm-coherence");
    anyhow::ensure!(exe.exists(), "{} not found next to wsm", exe.display());
    use std::io::BufRead;
    use std::os::unix::process::CommandExt;
    let log = std::fs::File::create(d.logs().join(format!("linux-window-{class}.log")))?;
    let mut child = Command::new(exe).args(["--export", &addr, "--title", &format!("{title} (Linux)"), "--fps", &fps.to_string()])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(log).process_group(0).spawn()?;
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut line)?;
    let (port, token) = line.trim().split_once(' ').context("exporter did not start (see its log)")?;
    std::fs::write(&pidf, child.id().to_string())?;
    log::info!("linux-window: streaming '{title}' ({class}, {addr}) on port {port} at {fps} fps (pid {})", child.id());
    let url = format!("http://10.0.2.2:{port}/{token}/");
    // Open in the logged-in user's GUI session.
    let open = format!("if sudo -n true 2>/dev/null; then sudo -n launchctl asuser \"$(id -u)\" open -a Safari '{url}'; else open -a Safari '{url}'; fi");
    crate::pooled_exec(name, vec![open], false)?;
    println!("'{title}' ({class}) is showing in macOS Safari; type there to control it. `wsm linux-window --stop` ends it.");
    Ok(0)
}

pub fn status(name: &str) -> Result<i32> {
    let d = dirs(name)?;
    let Some(pid) = provider::running_pid(&d) else { println!("not running"); return Ok(0) };
    let gtk = qemu_has_gtk(pid);
    let place = if gtk && hypr::available() { hypr::window_of(pid).map(|w| w.workspace) } else { None };
    println!("display: {}", if gtk { "window" } else { "vnc" });
    match place.as_deref() {
        Some(w) if w == hypr::HIDDEN => println!("window: hidden ({w})"),
        Some(w) => println!("window: workspace {w}"),
        None if !gtk => println!("viewer: {}", if read_pid(&viewer_pid(&d)).is_some() { "open" } else { "closed" }),
        None => {}
    }
    println!("per-app windows: {}", if read_pid(&coherence_pid(&d)).is_some() { "on" } else { "off" });
    println!("clipboard sync: {}", if read_pid(&clip_pid(&d)).is_some() { "on" } else { "off" });
    Ok(0)
}

/// First desktop use of an instance: apply `wsm tune` once, in the background (needs SSH up).
/// Skipped when GPU passthrough gives macOS real graphics, or with WSM_NO_TUNE=1.
fn auto_tune(name: &str, d: &InstanceDirs) {
    let marker = d.root.join("tuned");
    if marker.exists() || std::env::var_os("WSM_NO_TUNE").is_some() { return; }
    if crate::target_for(name).is_ok_and(|(m, _)| !m.passthrough.is_empty()) { return; }
    let Ok(exe) = std::env::current_exe() else { return };
    log::info!("'{name}': first desktop use, applying `wsm tune` in the background");
    let _ = spawn_detached(Command::new(exe).args(["--name", name, "tune"]));
}

/// Our own helper processes (viewer, clipboard bridge, coherence) get SIGTERM, not SIGKILL, so they
/// can log why they stop and close their sockets.
fn stop_helper(pid: u32) {
    let _ = Command::new("kill").arg(pid.to_string()).stderr(Stdio::null()).status();
}

pub(crate) fn start_clip_sync(name: &str, d: &InstanceDirs) {
    if read_pid(&clip_pid(d)).is_some() { return; }
    if wsm_core::hostinfo::which("wl-paste").is_none() || wsm_core::hostinfo::which("wl-copy").is_none() {
        log::warn!("clipboard sync off: install wl-clipboard"); 
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    if let Ok(p) = spawn_detached(Command::new(exe).args(["--name", name, "clip", "sync"])) {
        log::debug!("'{name}': clipboard bridge started (pid {p})");
        let _ = std::fs::write(clip_pid(d), p.to_string());
    }
}

// ------------------------------------------------------------------ clipboard

const CLIP_MAX: usize = 4 << 20;

struct Guest { user: String, port: u16, key: PathBuf, control: PathBuf }

impl Guest {
    fn new(name: &str) -> Result<Self> {
        let (m, key) = crate::target_for(name)?;
        // Short path: ControlPath must fit in sun_path (108 bytes).
        let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        Ok(Guest { user: m.user, port: m.ssh_port, key, control: dir.join(format!("wsm-clip-{}", m.ssh_port)) })
    }
    fn cmd(&self, remote: &str) -> Command {
        let t = Target { user: &self.user, port: self.port, key: &self.key };
        let mut c = ssh::command(&t, Some(&self.control));
        c.arg(remote);
        c
    }
    fn get(&self) -> Option<Vec<u8>> {
        let t = Instant::now();
        let o = self.cmd("pbpaste").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        if t.elapsed() > Duration::from_secs(1) { log::warn!("slow: clipboard read from macOS took {} ms", t.elapsed().as_millis()); }
        o.status.success().then_some(o.stdout)
    }
    fn set(&self, data: &[u8]) -> bool {
        let Ok(mut ch) = self.cmd("pbcopy").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return false };
        let _ = ch.stdin.take().map(|mut i| i.write_all(data));
        ch.wait().is_ok_and(|s| s.success())
    }
}

fn host_get() -> Option<Vec<u8>> {
    // Text only; an empty or non-text clipboard makes wl-paste fail, which is "nothing to sync".
    let o = Command::new("wl-paste").args(["--no-newline", "--type", "text"]).stderr(Stdio::null()).output().ok()?;
    o.status.success().then_some(o.stdout)
}

fn host_set(data: &[u8]) -> bool {
    let Ok(mut ch) = Command::new("wl-copy").arg("--type").arg("text/plain;charset=utf-8").stdin(Stdio::piped()).stderr(Stdio::null()).spawn() else { return false };
    let _ = ch.stdin.take().map(|mut i| i.write_all(data));
    ch.wait().is_ok_and(|s| s.success())
}

pub fn clip(name: &str, action: &str) -> Result<i32> {
    let g = Guest::new(name)?;
    match action {
        "push" => {
            let data = host_get().context("host clipboard is empty or not text")?;
            anyhow::ensure!(g.set(&data), "pbcopy in the guest failed");
        }
        "pull" => {
            let data = g.get().context("pbpaste in the guest failed")?;
            anyhow::ensure!(host_set(&data), "wl-copy failed");
        }
        "sync" => sync(name, &g)?,
        _ => bail!("unknown clip action {action}"),
    }
    Ok(0)
}

/// Two-way text clipboard until the VM stops. Polling both sides (500 ms) keeps it simple and
/// cheap: the guest read is one round trip on the multiplexed SSH connection.
fn sync(name: &str, g: &Guest) -> Result<()> {
    let d = dirs(name)?;
    log::info!("clipboard sync '{name}': started");
    let mut last = host_get().unwrap_or_default();
    let (mut gone, mut guest_failures) = (0, 0u32);
    loop {
        std::thread::sleep(Duration::from_millis(500));
        if provider::running_pid(&d).is_none() {
            gone += 1;
            if gone > 20 { log::info!("clipboard sync '{name}': VM stopped, exiting"); return Ok(()); }
            continue;
        }
        gone = 0;
        if let Some(h) = host_get().filter(|h| h.len() <= CLIP_MAX && *h != last) {
            if g.set(&h) { log::debug!("clipboard: host -> macOS, {} bytes", h.len()); last = h; }
            else { log::warn!("clipboard: copying {} bytes to macOS failed (pbcopy)", h.len()); }
            continue;
        }
        match g.get() {
            Some(v) => {
                guest_failures = 0;
                if !v.is_empty() && v.len() <= CLIP_MAX && v != last {
                    if host_set(&v) { log::debug!("clipboard: macOS -> host, {} bytes", v.len()); last = v; }
                    else { log::warn!("clipboard: wl-copy failed ({} bytes)", v.len()); }
                }
            }
            None => {
                guest_failures += 1;
                // Every 30 s while it keeps failing: usually no logged-in macOS desktop session.
                if guest_failures % 60 == 10 { log::warn!("clipboard: reading the macOS clipboard keeps failing ({guest_failures} times); is a user logged in on the desktop?"); }
            }
        }
    }
}
