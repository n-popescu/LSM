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
                    let gpu = crate::target_for(name).map(|(m, _)| m.gpu).unwrap_or(false);
                    let gsock = d.gpu_sock();
                    let child = Command::new(&coh).arg("--vnc").arg(&sock).args(["--mode", "desktop", "--window"])
                        .args(gpu.then_some("--host-cursor"))
                        .args(if gpu && gsock.exists() { vec!["--gpu".as_ref(), gsock.as_os_str()] } else { vec![] })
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
            .args(m.gpu.then_some("--host-cursor"))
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
/// on loopback, show it in the guest (10.0.2.2) as a native window of the WSM Bridge (Safari without it).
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
    let (m, key) = crate::target_for(name)?;
    let t = wsm_core::ssh::Target { user: &m.user, port: m.ssh_port, key: &key };
    let native = match crate::bridge::ensure(&t) { Ok(_) => true, Err(e) => { log::warn!("linux-window: {e:#}; using Safari"); false } };
    // Opens in the logged-in user's GUI session.
    crate::pooled_exec(name, vec![crate::bridge::view_command(&url, &format!("{title} (Linux)"))], false)?;
    if native { println!("'{title}' ({class}) is a macOS window now; type in it, resize or close it there. `wsm linux-window --stop` ends it."); }
    else { println!("'{title}' ({class}) is showing in macOS Safari; type there to control it. `wsm linux-window --stop` ends it."); }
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

/// What a clipboard holds, as far as the bridge cares. Files are host paths.
#[derive(Debug, Clone, PartialEq)]
enum Clip { Text(Vec<u8>), Image(Vec<u8>), Files(Vec<PathBuf>) }

const IMAGE_MAX: usize = 32 << 20;

/// macOS side: one long-running JXA process that watches the pasteboard's change count (in-process,
/// no polling over SSH) and says what changed: `text`, `image <bytes>` (PNG written to
/// `~/.wsm/clip.png`) or `files<TAB>path<TAB>...`.
const GUEST_WATCH: &str = r#"ObjC.import('AppKit');ObjC.import('Foundation');
var pb=$.NSPasteboard.generalPasteboard,last=pb.changeCount,home=$.NSHomeDirectory().js;
var out=$.NSFileHandle.fileHandleWithStandardOutput;
function say(s){out.writeData($(s+"\n").dataUsingEncoding($.NSUTF8StringEncoding));}
$.NSFileManager.defaultManager.createDirectoryAtPathWithIntermediateDirectoriesAttributesError(home+'/.wsm',true,$(),$());
say('ready');
while(true){delay(0.3);var c=pb.changeCount;if(c==last)continue;last=c;
var types=ObjC.deepUnwrap(pb.types)||[];
if(types.indexOf('public.file-url')>=0){var urls=pb.readObjectsForClassesOptions($([$.NSURL]),$.NSDictionary.dictionary);var a=[];
for(var i=0;urls&&i<urls.count;i++){var u=urls.objectAtIndex(i);if(u.isFileURL)a.push(u.path.js);}
if(a.length){say('files\t'+a.join('\t'));continue;}}
if(types.indexOf('public.utf8-plain-text')>=0){say('text');continue;}
var d=pb.dataForType('public.png');
if(d.isNil()){var t=pb.dataForType('public.tiff');if(!t.isNil()){var r=$.NSBitmapImageRep.imageRepWithData(t);if(!r.isNil())d=r.representationUsingTypeProperties(4,$.NSDictionary.dictionary);}}
if(!d.isNil()){d.writeToFileAtomically(home+'/.wsm/clip.png',true);say('image\t'+d.length);continue;}}"#;

/// Put a PNG or files on the macOS pasteboard (`$1`: PNG path, or `files` with paths following).
const GUEST_SET: &str = r#"ObjC.import('AppKit');function run(a){var pb=$.NSPasteboard.generalPasteboard;pb.clearContents;
if(a[0]=='files'){var u=[];for(var i=1;i<a.length;i++)u.push($.NSURL.fileURLWithPath(a[i]));return pb.writeObjects($(u));}
return pb.setDataForType($.NSData.dataWithContentsOfFile(a[0]),'public.png');}"#;

fn host_types() -> Vec<String> {
    Command::new("wl-paste").arg("--list-types").stderr(Stdio::null()).output().ok().filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect()).unwrap_or_default()
}

fn host_read(t: &str) -> Option<Vec<u8>> {
    let o = Command::new("wl-paste").args(["--no-newline", "--type", t]).stderr(Stdio::null()).output().ok()?;
    o.status.success().then_some(o.stdout)
}

/// `file:///a%20b` -> `/a b`
fn uri_path(u: &str) -> Option<PathBuf> {
    let p = u.trim().strip_prefix("file://")?;
    let p = p.strip_prefix("localhost").unwrap_or(p);
    p.starts_with('/').then(|| PathBuf::from(crate::linuxapps::url_decode(&p.replace('+', "%2B"))))
}

fn host_clip() -> Option<Clip> {
    let types = host_types();
    let has = |t: &str| types.iter().any(|x| x == t);
    if has("text/uri-list") && let Some(list) = host_read("text/uri-list") {
        let files: Vec<PathBuf> = String::from_utf8_lossy(&list).lines().filter(|l| !l.starts_with('#')).filter_map(uri_path).collect();
        if !files.is_empty() { return Some(Clip::Files(files)); }
    }
    let text = types.iter().any(|t| t.starts_with("text/plain") || t == "UTF8_STRING" || t == "STRING" || t == "TEXT");
    if !text && has("image/png") { return host_read("image/png").filter(|d| d.len() <= IMAGE_MAX).map(Clip::Image); }
    host_get().filter(|h| h.len() <= CLIP_MAX).map(Clip::Text)
}

fn host_put(c: &Clip) -> bool {
    let (ty, data) = match c {
        Clip::Text(d) => return host_set(d),
        Clip::Image(d) => ("image/png", d.clone()),
        Clip::Files(f) => ("text/uri-list", f.iter().map(|p| format!("{}\r\n", crate::shared::file_uri(p))).collect::<String>().into_bytes()),
    };
    let Ok(mut ch) = Command::new("wl-copy").args(["--type", ty]).stdin(Stdio::piped()).stderr(Stdio::null()).spawn() else { return false };
    let _ = ch.stdin.take().map(|mut i| i.write_all(&data));
    ch.wait().is_ok_and(|s| s.success())
}

impl Guest {
    /// The clipboard as the watcher described it.
    fn read(&self, line: &str, name: &str) -> Option<Clip> {
        let mut p = line.split('\t');
        match p.next()? {
            "text" => self.get().filter(|v| !v.is_empty() && v.len() <= CLIP_MAX).map(Clip::Text),
            "image" => {
                let o = self.cmd("cat ~/.wsm/clip.png").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
                (o.status.success() && !o.stdout.is_empty() && o.stdout.len() <= IMAGE_MAX).then_some(Clip::Image(o.stdout))
            }
            "files" => {
                let paths = crate::shared::Paths::load(name);
                let files: Vec<PathBuf> = p.filter_map(|g| paths.guest_to_host(g).or_else(|| { log::info!("clipboard: {g} is not in a shared folder; not offered to Linux"); None })).collect();
                (!files.is_empty()).then_some(Clip::Files(files))
            }
            _ => None,
        }
    }

    fn put(&self, c: &Clip, name: &str) -> bool {
        match c {
            Clip::Text(d) => self.set(d),
            Clip::Image(d) => {
                let Ok(mut ch) = self.cmd(&format!("mkdir -p ~/.wsm && cat > ~/.wsm/clip-in.png && osascript -l JavaScript -e {} \"$HOME/.wsm/clip-in.png\" >/dev/null", crate::linuxapps::sq(GUEST_SET)))
                    .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return false };
                let _ = ch.stdin.take().map(|mut i| i.write_all(d));
                ch.wait().is_ok_and(|s| s.success())
            }
            Clip::Files(f) => {
                let paths = crate::shared::Paths::load(name);
                let g: Vec<String> = f.iter().filter_map(|p| paths.host_to_guest(p)).collect();
                if g.is_empty() {
                    // Not in a shared folder: macOS gets the paths as text, which is what a paste into a terminal wants anyway.
                    return self.set(f.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n").as_bytes());
                }
                let args: String = g.iter().map(|x| format!(" {}", crate::linuxapps::sq(x))).collect();
                self.cmd(&format!("osascript -l JavaScript -e {} files{args} >/dev/null", crate::linuxapps::sq(GUEST_SET)))
                    .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
            }
        }
    }
}

fn describe(c: &Clip) -> String {
    match c { Clip::Text(d) => format!("text, {} bytes", d.len()), Clip::Image(d) => format!("image, {} KiB", d.len() / 1024), Clip::Files(f) => format!("{} file(s)", f.len()) }
}

enum Ev { Host, Guest(String), GuestGone }

/// Two-way clipboard (text, images, files) until the VM stops. Both sides push changes: Linux
/// through `wl-paste --watch`, macOS through the JXA watcher on the shared SSH connection.
fn sync(name: &str, g: &Guest) -> Result<()> {
    let d = dirs(name)?;
    log::info!("clipboard sync '{name}': started");
    let (tx, rx) = std::sync::mpsc::channel::<Ev>();
    let mut host_watch = {
        let tx = tx.clone();
        let mut ch = Command::new("wl-paste").args(["--watch", "sh", "-c", "cat >/dev/null; echo"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().context("wl-paste --watch")?;
        let out = ch.stdout.take().unwrap();
        std::thread::spawn(move || { for _ in std::io::BufRead::lines(std::io::BufReader::new(out)) { if tx.send(Ev::Host).is_err() { break; } } });
        ch
    };
    let start_guest = |tx: std::sync::mpsc::Sender<Ev>| -> Option<std::process::Child> {
        let mut ch = g.cmd(&format!("exec osascript -l JavaScript -e {}", crate::linuxapps::sq(GUEST_WATCH)))
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        let out = ch.stdout.take()?;
        std::thread::spawn(move || {
            for l in std::io::BufRead::lines(std::io::BufReader::new(out)).map_while(Result::ok) { if tx.send(Ev::Guest(l)).is_err() { return; } }
            let _ = tx.send(Ev::GuestGone);
        });
        Some(ch)
    };
    let mut guest_watch: Option<std::process::Child> = None;
    let mut next_guest_try = Instant::now();
    let mut last = host_clip();
    let mut gone = 0;
    let mut fails = 0u32;
    let result = loop {
        if guest_watch.is_none() && Instant::now() >= next_guest_try {
            guest_watch = start_guest(tx.clone());
            next_guest_try = Instant::now() + Duration::from_secs(5);
        }
        let ev = rx.recv_timeout(Duration::from_secs(1));
        if provider::running_pid(&d).is_none() {
            gone += 1;
            if gone > 10 { log::info!("clipboard sync '{name}': VM stopped, exiting"); break Ok(()); }
            continue;
        }
        gone = 0;
        match ev {
            Ok(Ev::Host) => {
                let Some(c) = host_clip() else { continue };
                if Some(&c) == last.as_ref() { continue; }
                if g.put(&c, name) { log::debug!("clipboard: Linux -> macOS ({})", describe(&c)); }
                else { log::warn!("clipboard: copying to macOS failed ({})", describe(&c)); }
                last = Some(c);
            }
            Ok(Ev::Guest(l)) if l == "ready" => { fails = 0; log::debug!("clipboard: macOS watcher running"); }
            Ok(Ev::Guest(l)) => {
                let Some(c) = g.read(&l, name) else { continue };
                if Some(&c) == last.as_ref() { continue; }
                if host_put(&c) { log::debug!("clipboard: macOS -> Linux ({})", describe(&c)); }
                else { log::warn!("clipboard: wl-copy failed ({})", describe(&c)); }
                last = Some(c);
            }
            Ok(Ev::GuestGone) => {
                if let Some(mut c) = guest_watch.take() { let _ = c.kill(); let _ = c.wait(); }
                fails += 1;
                // Usually nobody logged in on the macOS desktop yet, or the VM was suspended.
                if fails % 12 == 3 { log::warn!("clipboard: the macOS clipboard watcher keeps stopping ({fails} times); is a user logged in on the desktop?"); }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break Ok(()),
        }
    };
    let _ = host_watch.kill();
    if let Some(mut c) = guest_watch { let _ = c.kill(); }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_lists() {
        assert_eq!(uri_path("file:///home/n/a%20b+c.png"), Some(PathBuf::from("/home/n/a b+c.png")));
        assert_eq!(uri_path("file://localhost/x"), Some(PathBuf::from("/x")));
        assert_eq!(uri_path("https://x"), None);
        let p = PathBuf::from("/home/n/a b+c.png");
        assert_eq!(uri_path(&crate::shared::file_uri(&p)), Some(p));
    }
}
