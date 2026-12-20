//! Where macOS's windows are. The WSM Bridge app (`wsmbridge windows`, every 16 ms) or, without it, a
//! JavaScript-for-Automation script in the guest polls
//! CGWindowListCopyWindowInfo (front-to-back order, bounds in points = framebuffer pixels on the
//! non-Retina VGA display) every 50 ms and prints the list as one JSON line whenever it changes. Only
//! geometry crosses SSH; pixels come from the framebuffer QEMU already has.
use crate::rfb::Rect;
use serde::Deserialize;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct GWin {
    pub id: u64,
    #[serde(default)]
    pub pid: i64,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub layer: i64,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl GWin { pub fn rect(&self) -> Rect { Rect::new(self.x, self.y, self.w, self.h) } }

pub const GUEST_SCRIPT: &str = r#"ObjC.import('CoreGraphics'); ObjC.import('Foundation');
var out = $.NSFileHandle.fileHandleWithStandardOutput;
function s(o) { return (o === undefined || o.isNil()) ? '' : ObjC.unwrap(o); }
function n(o) { return (o === undefined || o.isNil()) ? 0 : Math.round(ObjC.unwrap(o)); }
function snap() {
  var a = ObjC.castRefToObject($.CGWindowListCopyWindowInfo(1 | 16, 0));
  var r = [];
  for (var i = 0; i < a.count; i++) {
    var w = a.objectAtIndex(i);
    if (ObjC.unwrap(w.objectForKey('kCGWindowAlpha')) === 0) continue;
    var b = w.objectForKey('kCGWindowBounds');
    r.push({id: n(w.objectForKey('kCGWindowNumber')), pid: n(w.objectForKey('kCGWindowOwnerPID')),
      owner: s(w.objectForKey('kCGWindowOwnerName')), title: s(w.objectForKey('kCGWindowName')),
      layer: n(w.objectForKey('kCGWindowLayer')),
      x: n(b.objectForKey('X')), y: n(b.objectForKey('Y')), w: n(b.objectForKey('Width')), h: n(b.objectForKey('Height'))});
  }
  return JSON.stringify(r);
}
var last = '';
while (true) {
  var j = snap();
  if (j !== last) { out.writeData($(j + '\n').dataUsingEncoding($.NSUTF8StringEncoding)); last = j; }
  delay(0.05);
}
"#;

/// Run a JXA script from stdin in the logged-in user's GUI session: through `launchctl asuser` when
/// passwordless sudo exists (always reaches the WindowServer), else directly (works when the same
/// user is logged in at the console).
const GUI_SESSION: &str = "if sudo -n true 2>/dev/null; then exec sudo -n launchctl asuser \"$(id -u)\" osascript -l JavaScript -; \
    else exec osascript -l JavaScript -; fi";

#[derive(Clone)]
pub struct Ssh { pub user: String, pub port: u16, pub key: PathBuf, pub control: PathBuf }

impl Ssh {
    /// Short commands share one connection (`control`, this process's own: a master left by an
    /// earlier, killed coherence is never reused).
    pub fn command(&self, remote: &str) -> Command {
        self.build(remote, &["-o", "ControlMaster=auto", "-o", &format!("ControlPath={}", self.control.display()), "-o", "ControlPersist=120"])
    }

    /// The long-lived window stream gets a connection of its own: through a shared master it once
    /// stalled after the first update and coherence showed no macOS windows.
    fn stream(&self, remote: &str) -> Command {
        self.build(remote, &["-o", "ControlPath=none"])
    }

    fn build(&self, remote: &str, mux: &[&str]) -> Command {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new("ssh");
        c.args(["-i", &self.key.display().to_string(), "-p", &self.port.to_string(),
            "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null", "-o", "LogLevel=ERROR",
            "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"])
            .args(mux)
            .arg(format!("{}@127.0.0.1", self.user)).arg(remote);
        // ssh ends with coherence, even when the agent kills it: otherwise each restart left its
        // window stream running in macOS and a stale connection behind.
        // SAFETY: only an async-signal-safe prctl between fork and exec.
        unsafe {
            c.pre_exec(|| rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::TERM)).map_err(Into::into));
        }
        c
    }

    /// Run a short JXA snippet in the GUI session (used to raise windows, close them).
    pub fn jxa(&self, script: &str) {
        let Ok(mut ch) = self.command(GUI_SESSION).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return };
        let _ = ch.stdin.take().map(|mut i| i.write_all(script.as_bytes()));
        let _ = ch.wait();
    }

    /// Bring app `pid` to the front (its windows above every other app's).
    pub fn activate(&self, pid: i64) {
        self.jxa(&format!("ObjC.import('AppKit'); $.NSRunningApplication.runningApplicationWithProcessIdentifier({pid}).activateWithOptions(3);"));
    }
}

/// The window list from the native WSM Bridge when it is installed (16 ms, little CPU), else from the
/// JXA script on stdin. Both print the same JSON lines.
pub const WATCH_COMMAND: &str = "b=\"$HOME/Applications/WSM Bridge.app/Contents/MacOS/wsmbridge\"; \
    if [ -x \"$b\" ]; then \
      if sudo -n true 2>/dev/null; then exec sudo -n launchctl asuser \"$(id -u)\" \"$b\" windows; else exec \"$b\" windows; fi; \
    fi; \
    if sudo -n true 2>/dev/null; then exec sudo -n launchctl asuser \"$(id -u)\" osascript -l JavaScript -; \
    else exec osascript -l JavaScript -; fi";

/// Keep `out` updated with the guest's window list; reconnects if the stream dies.
pub fn watch(ssh: Ssh, out: Arc<Mutex<Option<Vec<GWin>>>>, wake: impl Fn() + Send + 'static) {
    std::thread::spawn(move || {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let t = std::time::Instant::now();
            match ssh.stream(WATCH_COMMAND).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
                Ok(mut ch) => {
                    // The bridge ignores stdin; the JXA fallback reads its script from it.
                    if let Some(mut i) = ch.stdin.take() { let _ = i.write_all(GUEST_SCRIPT.as_bytes()); }
                    let mut updates = 0u64;
                    for line in BufReader::new(ch.stdout.take().unwrap()).lines().map_while(Result::ok) {
                        match serde_json::from_str::<Vec<GWin>>(&line) {
                            Ok(v) => {
                                if updates == 0 { log::info!("window list from macOS: first update after {} ms ({} windows)", t.elapsed().as_millis(), v.len()); }
                                log::trace!("window list: {} windows", v.len());
                                updates += 1;
                                *out.lock().unwrap() = Some(v);
                                wake();
                            }
                            Err(e) => log::debug!("window watcher: unparsable line ({e}): {}", line.chars().take(200).collect::<String>()),
                        }
                    }
                    let mut err = String::new();
                    if let Some(mut e) = ch.stderr.take() { let _ = std::io::Read::read_to_string(&mut e, &mut err); }
                    let st = ch.wait();
                    log::warn!("window watcher stopped after {} ({updates} updates, exit {:?}): {}; reconnecting (attempt {attempt})",
                        wsm_core::logging::human(t.elapsed()), st.ok().and_then(|s| s.code()), err.trim().chars().take(300).collect::<String>());
                }
                Err(e) => log::warn!("window watcher: cannot run ssh: {e}"),
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

/// `id:x,y,w,h[:owner];...` for tests without a macOS guest.
pub fn fake(spec: &str) -> Vec<GWin> {
    spec.split(';').filter(|s| !s.is_empty()).filter_map(|w| {
        let mut p = w.split(':');
        let id = p.next()?.parse().ok()?;
        let r: Vec<i32> = p.next()?.split(',').filter_map(|v| v.parse().ok()).collect();
        let owner = p.next().unwrap_or("Fake").to_string();
        (r.len() == 4).then(|| GWin { id, pid: id as i64, owner, title: format!("window {id}"), layer: 0, x: r[0], y: r[1], w: r[2], h: r[3] })
    }).collect()
}

/// One host window: a macOS window plus its open popups/menus (so they appear inside it), or the
/// menu bar with any menus it dropped down.
#[derive(Clone, Debug, PartialEq)]
pub struct HostWin {
    pub key: u64,
    pub pid: i64,
    pub app: String,
    pub title: String,
    pub rect: Rect,
    /// Guest windows in front of this one (minus its own parts): their pixels are someone else's.
    pub occluders: Vec<Rect>,
}

pub const MENUBAR_KEY: u64 = 0;
/// Not shown on the host: system chrome, and the bridge's views of Linux windows (the Linux window
/// itself is already there).
const SYSTEM: [&str; 3] = ["Window Server", "Dock", "WSM Bridge"];
/// Notification banners: their own host window each (placed top right by the session agent), not
/// part of the menu bar, which would otherwise stretch down to them. Only above the desktop: the
/// same owner's desktop widgets sit at the desktop level (a large negative layer) and are not apps.
const NOTIFY: [&str; 2] = ["NotificationCenter", "Notification Center"];

pub fn layout(wins: &[GWin], screen: Rect) -> Vec<HostWin> {
    let normal = |w: &GWin| (w.layer == 0 || (w.layer > 0 && NOTIFY.contains(&w.owner.as_str()))) && w.w >= 50 && w.h >= 30 && !SYSTEM.contains(&w.owner.as_str());
    let mut host: Vec<(HostWin, Vec<usize>)> = Vec::new(); // (window, indices of its guest parts)
    let mut bar = HostWin { key: MENUBAR_KEY, pid: 0, app: "macOS".into(), title: "macOS menu bar".into(), rect: Rect::default(), occluders: vec![] };
    let mut bar_parts = Vec::new();
    for (i, w) in wins.iter().enumerate() {
        if normal(w) {
            let title = if w.title.is_empty() { w.owner.clone() } else { format!("{} - {}", w.title, w.owner) };
            host.push((HostWin { key: w.id, pid: w.pid, app: w.owner.clone(), title, rect: w.rect(), occluders: vec![] }, vec![i]));
        }
    }
    for (i, w) in wins.iter().enumerate() {
        if normal(w) || w.w <= 0 || w.h <= 0 { continue; }
        if w.owner == "Window Server" && w.y == 0 && w.h <= 40 {
            bar.rect = bar.rect.union(&w.rect());
            bar_parts.push(i);
        } else if w.layer > 0 && !SYSTEM.contains(&w.owner.as_str()) {
            // A popup/menu: into its app's window when it touches one, else onto the menu bar.
            match host.iter_mut().find(|(h, _)| h.pid == w.pid && !h.rect.intersect(&w.rect()).is_empty()) {
                Some((h, parts)) => { h.rect = h.rect.union(&w.rect()); parts.push(i); }
                None => { bar.rect = bar.rect.union(&w.rect()); bar_parts.push(i); }
            }
        }
    }
    if !bar.rect.is_empty() {
        // The bar spans the screen; dropped-down menus extend it downwards.
        bar.rect = bar.rect.union(&Rect::new(0, 0, screen.w, bar.rect.h.min(40)));
        host.insert(0, (bar, bar_parts));
    }
    host.into_iter().map(|(mut h, parts)| {
        let front = *parts.iter().min().unwrap_or(&0);
        h.rect = h.rect.intersect(&screen);
        h.occluders = wins.iter().enumerate()
            .filter(|(j, o)| *j < front && !parts.contains(j) && o.w > 0 && o.h > 0 && covers(o))
            .map(|(_, o)| o.rect().intersect(&h.rect)).filter(|r| !r.is_empty()).collect();
        h
    }).filter(|h| !h.rect.is_empty()).collect()
}

/// Whether a window in front hides what is behind it. Not the Dock: on Tahoe it owns a transparent
/// full-screen window in front of every app, which blacked out whole app windows. Not desktop-level
/// windows (widgets) either.
fn covers(w: &GWin) -> bool {
    w.owner != "Dock" && w.layer >= 0
}

/// Spans of row `y` in `[x0, x1)` not covered by any occluder.
pub fn visible_spans(y: i32, x0: i32, x1: i32, occ: &[Rect], out: &mut Vec<(i32, i32)>) {
    out.clear();
    out.push((x0, x1));
    for r in occ.iter().filter(|r| y >= r.y && y < r.bottom()) {
        let mut next = Vec::with_capacity(out.len() + 1);
        for &(a, b) in out.iter() {
            if r.right() <= a || r.x >= b { next.push((a, b)); continue; }
            if r.x > a { next.push((a, r.x)); }
            if r.right() < b { next.push((r.right(), b)); }
        }
        *out = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn w(id: u64, pid: i64, owner: &str, layer: i64, x: i32, y: i32, ww: i32, h: i32) -> GWin {
        GWin { id, pid, owner: owner.into(), title: String::new(), layer, x, y, w: ww, h }
    }

    #[test]
    fn popups_join_their_window_and_occlusion_is_front_only() {
        let screen = Rect::new(0, 0, 1920, 1080);
        let wins = vec![
            w(9, 1, "Window Server", 25, 0, 0, 1920, 24),   // menu bar (front)
            w(5, 2, "Safari", 101, 300, 300, 200, 300),      // Safari context menu, spills out
            w(4, 2, "Safari", 0, 100, 100, 400, 300),        // Safari window
            w(3, 3, "Terminal", 0, 350, 150, 600, 400),      // Terminal, behind Safari
        ];
        let l = layout(&wins, screen);
        assert_eq!(l[0].key, MENUBAR_KEY);
        assert_eq!(l[0].rect, Rect::new(0, 0, 1920, 24));
        let safari = l.iter().find(|h| h.key == 4).unwrap();
        assert_eq!(safari.rect, Rect::new(100, 100, 400, 500));   // grew to include its menu
        assert!(safari.occluders.iter().all(|r| r.y < 24), "only the menu bar is in front of Safari");
        let term = l.iter().find(|h| h.key == 3).unwrap();
        assert!(term.occluders.contains(&Rect::new(350, 150, 150, 250)), "Safari covers part of Terminal");
    }

    #[test]
    fn spans_subtract_occluders() {
        let mut v = Vec::new();
        visible_spans(5, 0, 100, &[Rect::new(10, 0, 20, 10), Rect::new(50, 0, 10, 10)], &mut v);
        assert_eq!(v, vec![(0, 10), (30, 50), (60, 100)]);
        visible_spans(50, 0, 100, &[Rect::new(10, 0, 20, 10)], &mut v);
        assert_eq!(v, vec![(0, 100)]);
    }

    #[test]
    fn fake_spec_parses() {
        let screen = Rect::new(0, 0, 1920, 1080);
        let wins = vec![w(9, 1, "Window Server", 25, 0, 0, 1920, 24), w(7, 5, "NotificationCenter", 23, 1540, 40, 370, 90)];
        let l = layout(&wins, screen);
        assert_eq!(l[0].rect, Rect::new(0, 0, 1920, 24), "the banner does not stretch the menu bar");
        assert!(l.iter().any(|h| h.key == 7 && h.app == "NotificationCenter"));
        let dock = w(5, 4, "Dock", 20, 0, 0, 1920, 1080);
        let l = layout(&[dock, w(6, 7, "Safari", 0, 276, 32, 1324, 940)], screen);
        assert!(l.iter().any(|h| h.app == "Safari" && h.occluders.is_empty()), "the Dock's full-screen window hides nothing");
        let widget = w(8, 6, "Notification Center", -2147483601, 8, 38, 180, 180);
        assert!(layout(&[widget], screen).is_empty(), "desktop widgets are not windows");
        let l = layout(&[w(3, 2, "WSM Bridge", 0, 100, 100, 640, 480), w(4, 3, "Notes", 0, 0, 30, 400, 300)], screen);
        assert!(l.iter().all(|h| h.app != "WSM Bridge"), "a Linux window's macOS view is not mirrored back");
        let f = fake("1:0,0,100,80;2:50,50,200,100:Notes");
        assert_eq!(f.len(), 2);
        assert_eq!(f[1].owner, "Notes");
    }
}
