//! The app host: Linux apps contained in windows of the other side. They run in wsm's own headless
//! compositor (sway, with no screen and no input devices) instead of Hyprland, and each window is
//! shown as a window of its own: a real macOS window in macOS mode (`wsmbridge apps`), a real
//! Hyprland window in Linux mode (`wsm-coherence --app-view`). Whoever shows them sends the input
//! back. The wire is `appwire.rs`.
//!
//! Why a compositor of its own:
//! - Its seat and cursor are its own, so input aimed at a contained window never moves the
//!   person's pointer or focus in Hyprland.
//! - Each window sits alone on an output of its own, sized to it: it always renders (nothing
//!   covers it), its menus stay inside it (sway keeps popups on their output), and resizing it is
//!   changing that output's mode.
//!
//! Capture is wlr-screencopy of the window's output, with damage: a frame comes only when the
//! window changed, and only once a viewer asked for the next one.

use crate::appwire::{self, Msg, FMT_BGRX};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{c_char, c_int, c_void, CString};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool};
use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{zwp_virtual_keyboard_manager_v1 as vkbd_mgr, zwp_virtual_keyboard_v1 as vkbd};
use wayland_protocols_wlr::virtual_pointer::v1::client::{zwlr_virtual_pointer_manager_v1 as vptr_mgr, zwlr_virtual_pointer_v1 as vptr};
use wayland_protocols_wlr::screencopy::v1::client::{zwlr_screencopy_frame_v1 as copy_frame, zwlr_screencopy_manager_v1 as copy_mgr};

/// A new window's size until someone resizes it (sway would give it the whole lobby).
const FIRST_SIZE: (u32, u32) = (1100, 750);
/// Outputs sit this far apart in sway's layout, so no two ever touch (wider than any mode).
const SPACING: i32 = 10_000;
const REFRESH_HZ: u32 = 180;

/// `$XDG_RUNTIME_DIR/wsm-apps`: sway's IPC socket, its Wayland display's name, the app host's
/// socket and `apphost.json` (TCP port and token).
pub fn dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("wsm-apps")
}

pub struct Opts {
    /// TCP port for the guest (0: any free one).
    pub port: u16,
    pub layout: String,
    pub variant: String,
    pub options: String,
    /// The sway binary.
    pub sway: String,
}

// ---------------------------------------------------------------- sway's IPC

pub struct Ipc(UnixStream);

impl Ipc {
    pub fn connect(path: &Path) -> Result<Ipc> {
        Ok(Ipc(UnixStream::connect(path).with_context(|| format!("connecting to sway at {}", path.display()))?))
    }
    fn send(&mut self, ty: u32, payload: &str) -> Result<()> {
        let mut m = b"i3-ipc".to_vec();
        m.extend((payload.len() as u32).to_ne_bytes());
        m.extend(ty.to_ne_bytes());
        m.extend(payload.as_bytes());
        self.0.write_all(&m)?;
        Ok(())
    }
    fn recv(&mut self) -> Result<(u32, Value)> {
        let mut h = [0u8; 14];
        self.0.read_exact(&mut h).context("sway closed its IPC socket")?;
        if &h[..6] != b"i3-ipc" { bail!("not sway IPC"); }
        let n = u32::from_ne_bytes(h[6..10].try_into()?) as usize;
        let ty = u32::from_ne_bytes(h[10..14].try_into()?);
        let mut b = vec![0; n];
        self.0.read_exact(&mut b)?;
        Ok((ty, serde_json::from_slice(&b)?))
    }
    fn call(&mut self, ty: u32, payload: &str) -> Result<Value> {
        self.send(ty, payload)?;
        loop {
            let (t, v) = self.recv()?;
            if t == ty { return Ok(v); }
        }
    }
    /// One or more sway commands; an error names the first that failed.
    pub fn run(&mut self, cmd: &str) -> Result<()> {
        let v = self.call(0, cmd)?;
        for r in v.as_array().into_iter().flatten() {
            if r["success"] != json!(true) { bail!("sway: '{cmd}': {}", r["error"].as_str().unwrap_or("failed")); }
        }
        Ok(())
    }
    fn outputs(&mut self) -> Result<Vec<String>> {
        Ok(self.call(3, "")?.as_array().into_iter().flatten().filter_map(|o| o["name"].as_str().map(String::from)).collect())
    }
}

// ---------------------------------------------------------------- shared state

pub struct Frame { pub w: u32, pub h: u32, pub px: Vec<u8> }

struct WinInfo { title: String, app_id: String, output: String, origin: i32, w: u32, h: u32, frame: Option<Arc<Frame>>, seq: u64 }

enum Out { Msg(Msg), Frame(u32, Arc<Frame>) }

struct Client { id: u64, tx: Sender<Out>, wants: HashSet<u32>, seen: HashMap<u32, u64> }

enum Cmd { Add(u32, String), Remove(u32), Capture(u32), Input(Msg), Size(u32, u32, u32) }

struct Hub {
    wins: Mutex<BTreeMap<u32, WinInfo>>,
    clients: Mutex<Vec<Client>>,
    cmds: Mutex<Sender<Cmd>>,
    wake: OwnedFd,
    ipc: Mutex<Ipc>,
    focused: Mutex<Option<u32>>,
    /// sway's buttons held through `seat cursor press`.
    pointer: Mutex<HashSet<u32>>,
    token: String,
}

impl Hub {
    fn cmd(&self, c: Cmd) {
        let _ = self.cmds.lock().unwrap().send(c);
        let _ = rustix::io::write(&self.wake, &[1]);
    }
    fn window_msg(id: u32, w: &WinInfo) -> Msg {
        Msg::Window { id, w: w.w, h: w.h, title: w.title.clone(), app_id: w.app_id.clone() }
    }
    fn broadcast(&self, m: Msg) {
        for c in self.clients.lock().unwrap().iter() { let _ = c.tx.send(Out::Msg(m.clone())); }
    }
    /// A new frame of `id`: to every viewer waiting for one.
    fn publish(&self, id: u32, f: Frame) {
        let mut wins = self.wins.lock().unwrap();
        let Some(w) = wins.get_mut(&id) else { return };
        let resized = (f.w, f.h) != (w.w, w.h);
        (w.w, w.h) = (f.w, f.h);
        let f = Arc::new(f);
        w.frame = Some(f.clone());
        w.seq += 1;
        let (seq, info) = (w.seq, resized.then(|| Self::window_msg(id, w)));
        drop(wins);
        for c in self.clients.lock().unwrap().iter_mut() {
            if let Some(m) = &info { let _ = c.tx.send(Out::Msg(m.clone())); }
            if c.wants.remove(&id) { c.seen.insert(id, seq); let _ = c.tx.send(Out::Frame(id, f.clone())); }
        }
    }
    /// Viewer `cid` is ready for `id`'s next frame: the latest if it hasn't had it, else the next.
    fn want(&self, cid: u64, id: u32) {
        let wins = self.wins.lock().unwrap();
        let Some(w) = wins.get(&id) else { return };
        let mut clients = self.clients.lock().unwrap();
        let Some(c) = clients.iter_mut().find(|c| c.id == cid) else { return };
        match &w.frame {
            Some(f) if c.seen.get(&id).copied().unwrap_or(0) < w.seq => {
                c.seen.insert(id, w.seq);
                let _ = c.tx.send(Out::Frame(id, f.clone()));
            }
            _ => { c.wants.insert(id); drop(clients); drop(wins); self.cmd(Cmd::Capture(id)); }
        }
    }
    /// Pointer input through sway's own seat cursor (`seat seat0 cursor ...`): the virtual
    /// pointer's absolute motion lands in the wrong place on sway's spread-out layout.
    fn pointer(&self, m: &Msg) {
        let cmds = {
            let wins = self.wins.lock().unwrap();
            let mut p = self.pointer.lock().unwrap();
            pointer_cmds(m, |id| wins.get(&id).map(|w| (w.origin, w.w, w.h)), &mut p)
        };
        log::debug!("app host: {m:?} -> {cmds:?}");
        if cmds.is_empty() { return; }
        if let Err(e) = self.ipc.lock().unwrap().run(&cmds.join("; ")) { log::debug!("app host: {e:#}"); }
    }

    fn focus(&self, id: u32) {
        let mut f = self.focused.lock().unwrap();
        if *f == Some(id) { return; }
        if let Err(e) = self.ipc.lock().unwrap().run(&format!("[con_id={id}] focus")) { log::debug!("app host: {e:#}"); }
        *f = Some(id);
    }
}

// ---------------------------------------------------------------- Wayland side (capture, input)

struct Pool { _fd: OwnedFd, ptr: *mut u8, len: usize, pool: wl_shm_pool::WlShmPool }
impl Drop for Pool {
    fn drop(&mut self) {
        self.pool.destroy();
        // SAFETY: mapped by `pool` with this length, and no slice of it outlives a dispatch.
        unsafe { let _ = rustix::mm::munmap(self.ptr.cast(), self.len); }
    }
}

#[derive(Default)]
struct Win {
    output: String,
    frame: Option<copy_frame::ZwlrScreencopyFrameV1>,
    buf: Option<wl_buffer::WlBuffer>,
    fmt: Option<(wl_shm::Format, u32, u32, u32)>,
    pool: Option<Pool>,
    want: bool,
    size: (u32, u32),
    /// Until then, captures copy at once instead of waiting for the window to change: right
    /// after it appeared or was resized, when it may have drawn before the capture asked.
    plain_until: Option<Instant>,
    /// When the capture under way started, and whether it waits for damage.
    started: Option<(Instant, bool)>,
}

struct St {
    hub: Arc<Hub>,
    shm: wl_shm::WlShm,
    copy: copy_mgr::ZwlrScreencopyManagerV1,
    kbd: vkbd::ZwpVirtualKeyboardV1,
    outputs: HashMap<u32, (wl_output::WlOutput, Option<String>)>,
    wins: HashMap<u32, Win>,
    t0: Instant,
    keys: HashSet<u32>,
    /// Scrolls with it: whole wheel notches, which apps take as such (sway's `seat cursor press
    /// button4` gives them 1/120 of one, twice).
    ptr: vptr::ZwlrVirtualPointerV1,
    /// Scrolling not yet a whole notch (x, y).
    scroll: (f32, f32),
    xkb: Xkb,
}

/// Whole notches in `acc` once `d` is added (the rest stays); turning back drops what was left.
fn notches(acc: &mut f32, d: f32) -> i32 {
    if *acc * d < 0.0 { *acc = 0.0; }
    *acc += d;
    let n = (*acc / NOTCH).trunc();
    *acc -= n * NOTCH;
    (n as i32).clamp(-20, 20)
}

impl St {
    fn ms(&self) -> u32 { self.t0.elapsed().as_millis() as u32 }
    fn output(&self, name: &str) -> Option<wl_output::WlOutput> {
        self.outputs.values().find(|(_, n)| n.as_deref() == Some(name)).map(|(o, _)| o.clone())
    }
    fn start_captures(&mut self, qh: &QueueHandle<St>) {
        let ids: Vec<u32> = self.wins.iter().filter(|(_, w)| w.want && w.frame.is_none()).map(|(i, _)| *i).collect();
        for id in ids {
            let Some(o) = self.output(&self.wins[&id].output) else {
                log::debug!("app host: window {id}: output {} not bound yet ({:?})", self.wins[&id].output, self.outputs.values().map(|o| o.1.clone()).collect::<Vec<_>>());
                continue;
            };
            let w = self.wins.get_mut(&id).unwrap();
            w.want = false;
            w.fmt = None;
            w.frame = Some(self.copy.capture_output(0, &o, qh, id));
            w.started = None;
        }
    }
    fn input(&mut self, m: Msg) {
        let t = self.ms();
        match m {
            Msg::Key { code, pressed, .. } => {
                // A key already down (or up) changes nothing: xkb would count it twice.
                if pressed == self.keys.contains(&code) { return; }
                self.kbd.key(t, code, pressed as u32);
                if pressed { self.keys.insert(code); } else { self.keys.remove(&code); }
                if let Some((d, l, k, g)) = self.xkb.key(code, pressed) { self.kbd.modifiers(d, l, k, g); }
            }
            Msg::Release { .. } => {
                for k in std::mem::take(&mut self.keys) {
                    self.kbd.key(t, k, 0);
                    if let Some((d, l, lk, g)) = self.xkb.key(k, false) { self.kbd.modifiers(d, l, lk, g); }
                }
            }
            Msg::Scroll { dx, dy, .. } => {
                let (nx, ny) = (notches(&mut self.scroll.0, dx), notches(&mut self.scroll.1, dy));
                if nx == 0 && ny == 0 { return; }
                if wayland_client::Proxy::version(&self.ptr) >= 2 { self.ptr.axis_source(wl_pointer::AxisSource::Wheel); }
                for (n, axis) in [(ny, wl_pointer::Axis::VerticalScroll), (nx, wl_pointer::Axis::HorizontalScroll)] {
                    if n != 0 { self.ptr.axis_discrete(t, axis, n as f64 * NOTCH as f64, n); }
                }
                self.ptr.frame();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for St {
    fn event(s: &mut Self, r: &wl_registry::WlRegistry, e: wl_registry::Event, _: &GlobalListContents, _: &Connection, qh: &QueueHandle<Self>) {
        match e {
            wl_registry::Event::Global { name, interface, version } if interface == "wl_output" => {
                s.outputs.insert(name, (r.bind(name, version.min(4), qh, name), None));
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some((o, _)) = s.outputs.remove(&name) { o.release(); }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for St {
    fn event(s: &mut Self, _: &wl_output::WlOutput, e: wl_output::Event, global: &u32, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Name { name } = e && let Some(o) = s.outputs.get_mut(global) { o.1 = Some(name); }
    }
}

impl Dispatch<copy_frame::ZwlrScreencopyFrameV1, u32> for St {
    fn event(s: &mut Self, f: &copy_frame::ZwlrScreencopyFrameV1, e: copy_frame::Event, id: &u32, _: &Connection, qh: &QueueHandle<Self>) {
        let id = *id;
        let Some(w) = s.wins.get_mut(&id) else { f.destroy(); return };
        match e {
            copy_frame::Event::Buffer { format: WEnum::Value(fmt), width, height, stride } => {
                // Formats it can turn into BGRX, BGRX itself first (sway on NVIDIA offers only BGR888).
                if bytes_per_pixel(fmt).is_some_and(|b| stride >= width * b) && w.fmt.is_none_or(|(f, ..)| rank(fmt) < rank(f)) {
                    w.fmt = Some((fmt, width, height, stride));
                }
            }
            copy_frame::Event::BufferDone => {
                let Some((fmt, width, height, stride)) = w.fmt else { log::warn!("app host: window {id}: no buffer format it can read"); f.destroy(); w.frame = None; return };
                let len = (stride * height) as usize;
                if w.pool.as_ref().is_none_or(|p| p.len != len) {
                    w.pool = None;
                    match new_pool(&s.shm, len, qh) { Ok(p) => w.pool = Some(p), Err(e) => { log::warn!("app host: {e:#}"); f.destroy(); w.frame = None; return; } }
                }
                let b = w.pool.as_ref().unwrap().pool.create_buffer(0, width as i32, height as i32, stride as i32, fmt, qh, ());
                let plain = w.plain_until.is_none_or(|t| Instant::now() < t);
                if plain { f.copy(&b); } else { f.copy_with_damage(&b); }
                w.started = Some((Instant::now(), !plain));
                w.buf = Some(b);
            }
            copy_frame::Event::Ready { .. } => {
                let (fmt, width, height, stride) = w.fmt.unwrap();
                let p = w.pool.as_ref().unwrap();
                // SAFETY: the compositor finished writing (ready), and the pool maps `len` bytes.
                let src = unsafe { std::slice::from_raw_parts(p.ptr, p.len) };
                let px = to_bgrx(src, fmt, width, height, stride);
                w.size = (width, height);
                if w.plain_until.is_none() { w.plain_until = Some(Instant::now() + Duration::from_secs(1)); }
                f.destroy();
                w.frame = None;
                if let Some(b) = w.buf.take() { b.destroy(); }
                s.hub.publish(id, Frame { w: width, h: height, px });
            }
            copy_frame::Event::Failed => {
                log::debug!("app host: capture of window {id} failed");
                f.destroy();
                w.frame = None;
                if let Some(b) = w.buf.take() { b.destroy(); }
                w.want = true;
            }
            _ => {}
        }
    }
}

delegate_noop!(St: ignore wl_shm::WlShm);
delegate_noop!(St: ignore wl_shm_pool::WlShmPool);
delegate_noop!(St: ignore wl_buffer::WlBuffer);
delegate_noop!(St: ignore wl_seat::WlSeat);
delegate_noop!(St: ignore copy_mgr::ZwlrScreencopyManagerV1);
delegate_noop!(St: ignore vkbd_mgr::ZwpVirtualKeyboardManagerV1);
delegate_noop!(St: ignore vptr_mgr::ZwlrVirtualPointerManagerV1);
delegate_noop!(St: ignore vptr::ZwlrVirtualPointerV1);
delegate_noop!(St: ignore vkbd::ZwpVirtualKeyboardV1);

fn bytes_per_pixel(f: wl_shm::Format) -> Option<u32> {
    use wl_shm::Format::*;
    match f { Xrgb8888 | Argb8888 | Xbgr8888 | Abgr8888 => Some(4), Bgr888 | Rgb888 => Some(3), _ => None }
}

fn rank(f: wl_shm::Format) -> u8 {
    use wl_shm::Format::*;
    match f { Xrgb8888 | Argb8888 => 0, Xbgr8888 | Abgr8888 => 1, _ => 2 }
}

/// Rows of `fmt` (little-endian, as wl_shm defines them) to packed BGRX.
fn to_bgrx(src: &[u8], fmt: wl_shm::Format, w: u32, h: u32, stride: u32) -> Vec<u8> {
    use wl_shm::Format::*;
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    for row in src.chunks_exact(stride as usize).take(h as usize) {
        match fmt {
            Xrgb8888 | Argb8888 => px.extend_from_slice(&row[..(w * 4) as usize]),
            Xbgr8888 | Abgr8888 => for c in row[..(w * 4) as usize].as_chunks::<4>().0 { px.extend([c[2], c[1], c[0], 255]); },
            // BGR888 is R, G, B in memory; RGB888 is B, G, R.
            Bgr888 => for c in row[..(w * 3) as usize].as_chunks::<3>().0 { px.extend([c[2], c[1], c[0], 255]); },
            _ => for c in row[..(w * 3) as usize].as_chunks::<3>().0 { px.extend([c[0], c[1], c[2], 255]); },
        }
    }
    px
}

/// sway's button names for Linux input codes (BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA).
fn sway_button(code: u32) -> Option<&'static str> {
    Some(match code { 0x110 => "button1", 0x111 => "button3", 0x112 => "button2", 0x113 => "button8", 0x114 => "button9", _ => return None })
}

/// One notch of a wheel, in the wire's scroll pixels.
const NOTCH: f32 = 15.0;

/// The sway commands for one pointer message. `win` gives a window's origin in sway's layout and
/// its size; `held` is the buttons down and the scrolling left over (x, y) from earlier messages.
fn pointer_cmds(m: &Msg, win: impl Fn(u32) -> Option<(i32, u32, u32)>, held: &mut HashSet<u32>) -> Vec<String> {
    let mut out = Vec::new();
    match *m {
        Msg::Pointer { id, x, y } => {
            let Some((ox, w, h)) = win(id) else { return out };
            let (x, y) = (x.clamp(0.0, w.saturating_sub(1) as f32) as i32, y.clamp(0.0, h.saturating_sub(1) as f32) as i32);
            out.push(format!("seat seat0 cursor set {} {y}", ox + x));
        }
        Msg::Button { id, button, pressed } => {
            let Some(b) = sway_button(button).filter(|_| win(id).is_some()) else { return out };
            if pressed { held.insert(button); } else if !held.remove(&button) { return out; }
            out.push(format!("seat seat0 cursor {} {b}", if pressed { "press" } else { "release" }));
        }
        Msg::Release { .. } => {
            for b in std::mem::take(held) {
                if let Some(b) = sway_button(b) { out.push(format!("seat seat0 cursor release {b}")); }
            }
        }
        _ => {}
    }
    out
}

fn new_pool(shm: &wl_shm::WlShm, len: usize, qh: &QueueHandle<St>) -> Result<Pool> {
    let fd = rustix::fs::memfd_create("wsm-apphost", rustix::fs::MemfdFlags::CLOEXEC)?;
    rustix::fs::ftruncate(&fd, len as u64)?;
    // SAFETY: a fresh shared mapping of a memfd of this length.
    let ptr = unsafe { rustix::mm::mmap(std::ptr::null_mut(), len, rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE, rustix::mm::MapFlags::SHARED, &fd, 0)? } as *mut u8;
    let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
    Ok(Pool { _fd: fd, ptr, len, pool })
}

/// The keymap the virtual keyboard types with (the person's layout, from Hyprland), as xkb text.
/// The keyboard's xkb state: the app host works out the modifiers itself, since wlroots leaves a
/// virtual keyboard's modifiers to its client (keys alone never press Shift or AltGr for apps).
struct Xkb {
    state: *mut c_void,
    update: unsafe extern "C" fn(*mut c_void, u32, c_int) -> c_int,
    mods: unsafe extern "C" fn(*mut c_void, c_int) -> u32,
    layout: unsafe extern "C" fn(*mut c_void, c_int) -> u32,
}

impl Xkb {
    /// Key `code` (evdev) went down or up: the modifiers to send (depressed, latched, locked,
    /// group) when they changed.
    fn key(&mut self, code: u32, pressed: bool) -> Option<(u32, u32, u32, u32)> {
        // SAFETY: a live xkb_state, libxkbcommon's own functions; xkb codes are evdev + 8.
        unsafe {
            if (self.update)(self.state, code + 8, pressed as c_int) == 0 { return None; }
            Some(((self.mods)(self.state, 1), (self.mods)(self.state, 2), (self.mods)(self.state, 4), (self.layout)(self.state, 0x80)))
        }
    }
}

fn keymap(layout: &str, variant: &str, options: &str) -> Result<(String, Xkb)> {
    type P = *mut c_void;
    #[repr(C)]
    struct Names { rules: *const c_char, model: *const c_char, layout: *const c_char, variant: *const c_char, options: *const c_char }
    unsafe extern "C" {
        fn dlopen(name: *const c_char, flags: c_int) -> P;
        fn dlsym(lib: P, name: *const c_char) -> P;
        fn free(p: P);
    }
    let (l, v, o) = (CString::new(layout)?, CString::new(variant)?, CString::new(options)?);
    // SAFETY: libxkbcommon's documented C API, with the signatures it declares.
    unsafe {
        let lib = dlopen(c"libxkbcommon.so.0".as_ptr(), 2);
        if lib.is_null() { bail!("libxkbcommon.so.0 not found"); }
        let sym = |n: &std::ffi::CStr| { let p = dlsym(lib, n.as_ptr()); if p.is_null() { bail!("libxkbcommon lacks {n:?}") } Ok(p) };
        let ctx_new: unsafe extern "C" fn(c_int) -> P = std::mem::transmute::<P, unsafe extern "C" fn(c_int) -> P>(sym(c"xkb_context_new")?);
        let km_new: unsafe extern "C" fn(P, *const Names, c_int) -> P = std::mem::transmute::<P, unsafe extern "C" fn(P, *const Names, c_int) -> P>(sym(c"xkb_keymap_new_from_names")?);
        let as_str: unsafe extern "C" fn(P, c_int) -> *mut c_char = std::mem::transmute::<P, unsafe extern "C" fn(P, c_int) -> *mut c_char>(sym(c"xkb_keymap_get_as_string")?);
        let ctx = ctx_new(0);
        if ctx.is_null() { bail!("xkb_context_new failed"); }
        let opt = |c: &CString| if c.as_bytes().is_empty() { std::ptr::null() } else { c.as_ptr() };
        let names = Names { rules: std::ptr::null(), model: std::ptr::null(), layout: opt(&l), variant: opt(&v), options: opt(&o) };
        let km = km_new(ctx, &names, 0);
        if km.is_null() { bail!("no xkb keymap for layout '{layout}' variant '{variant}'"); }
        let s = as_str(km, 1);
        if s.is_null() { bail!("xkb_keymap_get_as_string failed"); }
        let text = std::ffi::CStr::from_ptr(s).to_string_lossy().into_owned();
        free(s.cast());
        let state_new: unsafe extern "C" fn(P) -> P = std::mem::transmute::<P, unsafe extern "C" fn(P) -> P>(sym(c"xkb_state_new")?);
        let state = state_new(km);
        if state.is_null() { bail!("xkb_state_new failed"); }
        let xkb = Xkb {
            state,
            update: std::mem::transmute::<P, unsafe extern "C" fn(P, u32, c_int) -> c_int>(sym(c"xkb_state_update_key")?),
            mods: std::mem::transmute::<P, unsafe extern "C" fn(P, c_int) -> u32>(sym(c"xkb_state_serialize_mods")?),
            layout: std::mem::transmute::<P, unsafe extern "C" fn(P, c_int) -> u32>(sym(c"xkb_state_serialize_layout")?),
        };
        Ok((text, xkb))
    }
}

fn wayland_loop(display: &str, hub: Arc<Hub>, cmds: Receiver<Cmd>, wake: OwnedFd, opts: &Opts) -> Result<()> {
    let sock = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("no XDG_RUNTIME_DIR")?).join(display);
    let conn = Connection::from_socket(UnixStream::connect(&sock).with_context(|| format!("connecting to {}", sock.display()))?)?;
    let (globals, mut q) = registry_queue_init::<St>(&conn)?;
    let qh = q.handle();
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ())?;
    let kmgr: vkbd_mgr::ZwpVirtualKeyboardManagerV1 = globals.bind(&qh, 1..=1, ()).context("sway lacks virtual-keyboard")?;
    let kbd = kmgr.create_virtual_keyboard(&seat, &qh, ());
    // A pointer device that never moves (without one the seat has no pointer and apps get none),
    // and scrolls. The pointer itself is driven by sway's `seat cursor` commands (`Hub::pointer`).
    let pmgr: vptr_mgr::ZwlrVirtualPointerManagerV1 = globals.bind(&qh, 1..=2, ()).context("sway lacks wlr-virtual-pointer")?;
    let ptr = pmgr.create_virtual_pointer(Some(&seat), &qh, ());
    let (text, xkb) = keymap(&opts.layout, &opts.variant, &opts.options)?;
    let fd = rustix::fs::memfd_create("wsm-keymap", rustix::fs::MemfdFlags::CLOEXEC)?;
    rustix::io::write(&fd, text.as_bytes())?;
    rustix::io::write(&fd, &[0])?;
    kbd.keymap(1, fd.as_fd(), text.len() as u32 + 1);
    let mut st = St {
        hub: hub.clone(),
        shm: globals.bind(&qh, 1..=1, ())?,
        copy: globals.bind(&qh, 3..=3, ()).context("sway lacks wlr-screencopy v3")?,
        kbd,
        outputs: HashMap::new(), wins: HashMap::new(), t0: Instant::now(), keys: HashSet::new(),
        ptr, scroll: (0.0, 0.0), xkb,
    };
    for g in globals.contents().clone_list() {
        if g.interface == "wl_output" { st.outputs.insert(g.name, (globals.registry().bind(g.name, g.version.min(4), &qh, g.name), None)); }
    }
    log::info!("app host: on sway's display {display}, keymap {} ({} bytes)", opts.layout, text.len());
    loop {
        conn.flush()?;
        if let Some(guard) = q.prepare_read() {
            let wl = guard.connection_fd();
            let mut fds = [
                rustix::event::PollFd::new(&wl, rustix::event::PollFlags::IN),
                rustix::event::PollFd::new(&wake, rustix::event::PollFlags::IN),
            ];
            let _ = rustix::event::poll(&mut fds, Some(&rustix::event::Timespec { tv_sec: 0, tv_nsec: 50_000_000 }));
            if fds[0].revents().contains(rustix::event::PollFlags::IN) { guard.read()?; } else { drop(guard); }
        }
        q.dispatch_pending(&mut st)?;
        let mut b = [0u8; 64];
        while matches!(rustix::io::read(&wake, &mut b), Ok(n) if n > 0) {}
        while let Ok(c) = cmds.try_recv() {
            match c {
                Cmd::Add(id, output) => { st.wins.insert(id, Win { output, ..Default::default() }); }
                Cmd::Remove(id) => {
                    if let Some(w) = st.wins.remove(&id) {
                        if let Some(f) = w.frame { f.destroy(); }
                        if let Some(b) = w.buf { b.destroy(); }
                    }
                }
                Cmd::Capture(id) => { if let Some(w) = st.wins.get_mut(&id) { w.want = true; } }
                Cmd::Size(id, w, h) => { if let Some(x) = st.wins.get_mut(&id) { x.size = (w, h); x.plain_until = Some(Instant::now() + Duration::from_secs(1)); } }
                Cmd::Input(m) => st.input(m),
            }
        }
        // A wait for damage that began after the window last drew never ends: a full copy instead.
        for w in st.wins.values_mut() {
            if let (Some(f), Some((t, true))) = (&w.frame, w.started) && t.elapsed() > Duration::from_secs(1) {
                f.destroy();
                w.frame = None;
                w.started = None;
                if let Some(b) = w.buf.take() { b.destroy(); }
                w.plain_until = Some(Instant::now() + Duration::from_millis(100));
                w.want = true;
            }
        }
        st.start_captures(&qh);
    }
}

// ---------------------------------------------------------------- windows (sway's events)

fn watch_windows(hub: Arc<Hub>, sock: PathBuf) -> Result<()> {
    let mut ev = Ipc::connect(&sock)?;
    let r = ev.call(2, r#"["window"]"#)?;
    if r["success"] != json!(true) { bail!("sway refused the window subscription"); }
    let mut next_x = SPACING;
    loop {
        let (ty, e) = ev.recv()?;
        if ty != 0x8000_0003 { continue; }
        let c = &e["container"];
        let Some(id) = c["id"].as_u64().map(|i| i as u32) else { continue };
        let title = c["name"].as_str().unwrap_or("").to_string();
        let app_id = c["app_id"].as_str().or(c["window_properties"]["class"].as_str()).unwrap_or("").to_string();
        match e["change"].as_str().unwrap_or("") {
            "new" => {
                let floating = c["type"] == json!("floating_con");
                let (rw, rh) = (c["rect"]["width"].as_u64().unwrap_or(0) as u32, c["rect"]["height"].as_u64().unwrap_or(0) as u32);
                let (w, h) = if floating && rw >= 100 && rh >= 60 { (rw, rh) } else { FIRST_SIZE };
                let origin = next_x;
                match place(&hub, id, w, h, origin) {
                    Ok(output) => {
                        next_x += SPACING;
                        log::info!("app host: window {id} '{title}' ({app_id}) on {output} at {w}x{h}");
                        let info = WinInfo { title, app_id, output: output.clone(), origin, w, h, frame: None, seq: 0 };
                        let m = Hub::window_msg(id, &info);
                        hub.wins.lock().unwrap().insert(id, info);
                        hub.cmd(Cmd::Add(id, output));
                        hub.cmd(Cmd::Size(id, w, h));
                        hub.broadcast(m);
                    }
                    Err(e) => log::warn!("app host: placing window {id}: {e:#}"),
                }
            }
            "close" => {
                let Some(w) = hub.wins.lock().unwrap().remove(&id) else { continue };
                hub.cmd(Cmd::Remove(id));
                hub.broadcast(Msg::Gone { id });
                if *hub.focused.lock().unwrap() == Some(id) { *hub.focused.lock().unwrap() = None; }
                if let Err(e) = hub.ipc.lock().unwrap().run(&format!("output {} unplug", w.output)) { log::debug!("app host: {e:#}"); }
                log::info!("app host: window {id} closed");
            }
            "title" => {
                let m = {
                    let mut wins = hub.wins.lock().unwrap();
                    let Some(w) = wins.get_mut(&id) else { continue };
                    w.title = title;
                    Hub::window_msg(id, w)
                };
                hub.broadcast(m);
            }
            "focus" => *hub.focused.lock().unwrap() = Some(id),
            _ => {}
        }
    }
}

/// A new output for window `id`, `w`×`h`, and the window alone on it, tiled (so it fills it).
fn place(hub: &Hub, id: u32, w: u32, h: u32, x: i32) -> Result<String> {
    let mut ipc = hub.ipc.lock().unwrap();
    let before = ipc.outputs()?;
    ipc.run("create_output")?;
    let output = ipc.outputs()?.into_iter().find(|o| !before.contains(o)).context("sway made no new output")?;
    ipc.run(&format!("output {output} mode --custom {w}x{h}@{REFRESH_HZ}Hz position {x} 0"))?;
    // Onto the workspace the new output shows (a named one would stay hidden behind it).
    ipc.run(&format!("[con_id={id}] floating disable, move container to output {output}"))?;
    // Moving it took sway's focus away; the newest window has the keyboard, as it would anywhere.
    ipc.run(&format!("[con_id={id}] focus"))?;
    Ok(output)
}

fn resize(hub: &Hub, id: u32, w: u32, h: u32) {
    let Some(output) = hub.wins.lock().unwrap().get(&id).map(|w| w.output.clone()) else { return };
    let (w, h) = (w.clamp(64, 7680), h.clamp(48, 4320));
    if let Err(e) = hub.ipc.lock().unwrap().run(&format!("output {output} mode --custom {w}x{h}@{REFRESH_HZ}Hz")) { log::warn!("app host: {e:#}"); }
    hub.cmd(Cmd::Size(id, w, h));
}

// ---------------------------------------------------------------- viewers

static NEXT_CLIENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn serve_client<S: Read + Write + Send + 'static>(hub: Arc<Hub>, mut s: S, writer: S) -> Result<()> {
    let Msg::Hello { token, formats, quality } = appwire::read(&mut s)? else { bail!("a viewer that did not say hello") };
    if token != hub.token { bail!("a viewer with the wrong token"); }
    let (tx, rx) = mpsc::channel::<Out>();
    let cid = NEXT_CLIENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    {
        let wins = hub.wins.lock().unwrap();
        for (id, w) in wins.iter() { let _ = tx.send(Out::Msg(Hub::window_msg(*id, w))); }
        hub.clients.lock().unwrap().push(Client { id: cid, tx, wants: HashSet::new(), seen: HashMap::new() });
    }
    log::info!("app host: viewer {cid} connected (formats {formats:#x}, quality {quality})");
    std::thread::Builder::new().name("apphost-out".into()).spawn(move || {
        let mut w = std::io::BufWriter::with_capacity(1 << 20, writer);
        let raw = formats & FMT_BGRX != 0;
        let deltas = !raw && formats & appwire::FMT_DELTA != 0;
        // The last frame this viewer has of each window, for deltas.
        let mut has: HashMap<u32, Arc<Frame>> = HashMap::new();
        while let Ok(o) = rx.recv() {
            let m = match o {
                Out::Msg(m) => { if let Msg::Gone { id } = m { has.remove(&id); } m }
                Out::Frame(id, f) if raw => Msg::Frame { id, w: f.w, h: f.h, format: FMT_BGRX, data: f.px.clone() },
                Out::Frame(id, f) if deltas => {
                    let prev = has.get(&id).filter(|p| (p.w, p.h) == (f.w, f.h)).map(|p| p.px.as_slice());
                    let rects = appwire::changed(prev, &f.px, f.w as usize, f.h as usize);
                    let data = appwire::delta(&f.px, f.w as usize, &rects);
                    has.insert(id, f.clone());
                    Msg::Frame { id, w: f.w, h: f.h, format: appwire::FMT_DELTA, data }
                }
                Out::Frame(id, f) => match crate::export::encode(&f.px, f.w, f.h, f.w * 4, true, quality.clamp(10, 100)) {
                    Ok(j) => Msg::Frame { id, w: f.w, h: f.h, format: appwire::FMT_JPEG, data: j },
                    Err(e) => { log::warn!("app host: encoding: {e:#}"); continue; }
                },
            };
            if appwire::write(&mut w, &m).and_then(|_| Ok(w.flush()?)).is_err() { break; }
        }
    })?;
    let r = (|| -> Result<()> {
        loop {
            match appwire::read(&mut s)? {
                Msg::Next { id } => hub.want(cid, id),
                Msg::Resize { id, w, h } => resize(&hub, id, w, h),
                Msg::Close { id } => { let _ = hub.ipc.lock().unwrap().run(&format!("[con_id={id}] kill")); }
                Msg::Focus { id } => hub.focus(id),
                m @ Msg::Key { id, .. } => { hub.focus(id); hub.cmd(Cmd::Input(m)); }
                m @ Msg::Button { id, pressed: true, .. } => { hub.focus(id); hub.pointer(&m); }
                m @ Msg::Scroll { .. } => hub.cmd(Cmd::Input(m)),
                m @ (Msg::Pointer { .. } | Msg::Button { .. }) => hub.pointer(&m),
                m @ Msg::Release { .. } => { hub.pointer(&m); hub.cmd(Cmd::Input(m)); }
                m => log::debug!("app host: viewer {cid} sent {m:?}"),
            }
        }
    })();
    hub.clients.lock().unwrap().retain(|c| c.id != cid);
    hub.pointer(&Msg::Release { id: 0 });
    hub.cmd(Cmd::Input(Msg::Release { id: 0 }));
    log::info!("app host: viewer {cid} gone ({})", r.err().map(|e| format!("{e:#}")).unwrap_or_default());
    Ok(())
}

// ---------------------------------------------------------------- the whole

fn start_sway(dir: &Path, opts: &Opts) -> Result<(Child, String)> {
    let config = dir.join("sway.conf");
    let display_file = dir.join("display");
    let _ = std::fs::remove_file(&display_file);
    std::fs::write(&config, format!(
        "# Written by wsm-coherence --app-host: Linux apps contained in windows of the other side.\n\
         xwayland enable\n\
         default_border none\n\
         default_floating_border none\n\
         focus_follows_mouse no\n\
         mouse_warping none\n\
         focus_on_window_activation focus\n\
         output HEADLESS-1 mode --custom 1280x800@60Hz position 0 0\n\
         exec printf '%s %s' \"$WAYLAND_DISPLAY\" \"$DISPLAY\" > '{}'\n", display_file.display()))?;
    // sway ignores a parent-death signal (its file capability clears it at exec), so a watchdog
    // shell stops it when this process's end of its stdin closes, however this process ends.
    let mut c = Command::new("sh");
    c.args(["-c", r#"exec 3<&0; "$0" "$@" </dev/null 3<&- & s=$!; (read _ <&3; kill $s) & exec 3<&-; wait $s"#]).arg(&opts.sway).args(["--unsupported-gpu", "-c"]).arg(&config)
        .env("WLR_BACKENDS", "headless").env("WLR_LIBINPUT_NO_DEVICES", "1").env("SWAYSOCK", dir.join("sway.sock"))
        .env_remove("WAYLAND_DISPLAY").env_remove("WAYLAND_SOCKET").env_remove("DISPLAY").env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .stdin(Stdio::piped()).stdout(Stdio::null())
        .stderr(std::fs::File::create(dir.join("sway.log"))?);
    let mut child = c.spawn().with_context(|| format!("starting {} (sway is the app host's compositor)", opts.sway))?;
    let t = Instant::now();
    loop {
        // "WAYLAND_DISPLAY DISPLAY" (sway's X display for X11 apps, through Xwayland).
        if let Ok(d) = std::fs::read_to_string(&display_file) && !d.is_empty() { return Ok((child, d)); }
        if let Some(s) = child.try_wait()? { bail!("sway exited at start ({s}); see {}", dir.join("sway.log").display()); }
        if t.elapsed() > Duration::from_secs(15) { let _ = child.kill(); bail!("sway did not come up in 15 s"); }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn run(opts: Opts) -> Result<()> {
    let dir = dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let (mut sway, both) = start_sway(&dir, &opts)?;
    let (display, x_display) = both.split_once(' ').map(|(a, b)| (a.to_string(), b.trim().to_string())).unwrap_or((both.trim().to_string(), String::new()));
    let sock = dir.join("sway.sock");
    let t = Instant::now();
    while !sock.exists() && t.elapsed() < Duration::from_secs(5) { std::thread::sleep(Duration::from_millis(20)); }
    let (rd, wr) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)?;
    let (tx, rx) = mpsc::channel();
    let hub = Arc::new(Hub {
        wins: Mutex::new(BTreeMap::new()), clients: Mutex::new(Vec::new()), cmds: Mutex::new(tx), wake: wr,
        ipc: Mutex::new(Ipc::connect(&sock)?), focused: Mutex::new(None), pointer: Mutex::new(HashSet::new()), token: crate::export::token()?,
    });

    let unix_path = dir.join("apphost.sock");
    let _ = std::fs::remove_file(&unix_path);
    let unix = UnixListener::bind(&unix_path)?;
    let tcp = TcpListener::bind(("127.0.0.1", opts.port))?;
    let port = tcp.local_addr()?.port();
    let info = dir.join("apphost.json");
    std::fs::write(&info, json!({"pid": std::process::id(), "port": port, "token": hub.token, "socket": unix_path, "display": display, "x_display": x_display, "sway": sock}).to_string())?;
    log::info!("app host: sway pid {} on {display}; viewers on {} and 127.0.0.1:{port}", sway.id(), unix_path.display());
    { let h = hub.clone(); std::thread::Builder::new().name("apphost-unix".into()).spawn(move || {
        for s in unix.incoming().flatten() {
            let (h, w) = (h.clone(), s.try_clone());
            let _ = std::thread::Builder::new().name("apphost-viewer".into()).spawn(move || if let Ok(w) = w { let _ = serve_client(h, s, w); });
        }
    })?; }
    { let h = hub.clone(); std::thread::Builder::new().name("apphost-tcp".into()).spawn(move || {
        for s in tcp.incoming().flatten() {
            let _ = s.set_nodelay(true);
            let (h, w) = (h.clone(), s.try_clone());
            let _ = std::thread::Builder::new().name("apphost-viewer".into()).spawn(move || if let Ok(w) = w { let _ = serve_client::<TcpStream>(h, s, w); });
        }
    })?; }
    { let h = hub.clone(); let sock = sock.clone(); std::thread::Builder::new().name("apphost-windows".into()).spawn(move || {
        if let Err(e) = watch_windows(h, sock) { log::error!("app host: window events: {e:#}"); }
        std::process::exit(1);
    })?; }
    { std::thread::Builder::new().name("apphost-sway".into()).spawn(move || {
        // `wait` would close the child's stdin, the watchdog's lifeline: hold it apart.
        let _lifeline = sway.stdin.take();
        let s = sway.wait();
        log::warn!("app host: sway exited ({s:?})");
        std::process::exit(1);
    })?; }
    let r = wayland_loop(&display, hub, rx, rd, &opts);
    let _ = std::fs::remove_file(&info);
    r
}

/// `--app-run CMD...`: start an app inside the app host (detached, on sway's display).
pub fn launch(argv: &[String]) -> Result<()> {
    let info: Value = serde_json::from_str(&std::fs::read_to_string(dir().join("apphost.json")).context("no app host running (wsm-coherence --app-host)")?)?;
    let display = info["display"].as_str().context("apphost.json has no display")?;
    let (prog, args) = argv.split_first().context("--app-run needs a command")?;
    let mut c = Command::new(prog);
    c.args(args).env("WAYLAND_DISPLAY", display).env_remove("HYPRLAND_INSTANCE_SIGNATURE");
    match info["x_display"].as_str().filter(|d| !d.is_empty()) { Some(x) => { c.env("DISPLAY", x); } None => { c.env_remove("DISPLAY"); } }
    c
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe.
    unsafe { use std::os::unix::process::CommandExt; c.pre_exec(|| { let _ = rustix::process::setsid(); Ok(()) }); }
    c.spawn().with_context(|| format!("starting {prog}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_formats_become_bgrx() {
        // One red pixel (and a padding byte per row) in each format.
        assert_eq!(to_bgrx(&[0, 0, 255, 0], wl_shm::Format::Xrgb8888, 1, 1, 4), [0, 0, 255, 0]);
        assert_eq!(to_bgrx(&[255, 0, 0, 0], wl_shm::Format::Xbgr8888, 1, 1, 4), [0, 0, 255, 255]);
        assert_eq!(to_bgrx(&[255, 0, 0, 9], wl_shm::Format::Bgr888, 1, 1, 4), [0, 0, 255, 255]);
        assert_eq!(to_bgrx(&[0, 0, 255, 9], wl_shm::Format::Rgb888, 1, 1, 4), [0, 0, 255, 255]);
        assert!(rank(wl_shm::Format::Xrgb8888) < rank(wl_shm::Format::Bgr888));
    }

    #[test]
    fn scrolling_goes_by_whole_notches() {
        let mut acc = 0.0;
        assert_eq!(notches(&mut acc, 10.0), 0);
        assert_eq!(notches(&mut acc, 10.0), 1, "the rest is kept");
        assert_eq!(notches(&mut acc, 15.0), 1);
        assert_eq!(notches(&mut acc, -15.0), -1, "turning back drops what was left");
        assert_eq!(notches(&mut acc, -40.0), -2);
        assert_eq!(notches(&mut acc, 1000.0), 20, "at most 20 at once");
    }

    #[test]
    fn pointer_input_becomes_sway_cursor_commands() {
        let win = |id| (id == 5).then_some((10_000, 800, 600));
        let mut held = Default::default();
        let mut cmds = |m| pointer_cmds(&m, win, &mut held);
        assert_eq!(cmds(Msg::Pointer { id: 5, x: 100.7, y: 2000.0 }), ["seat seat0 cursor set 10100 599"]);
        assert!(cmds(Msg::Pointer { id: 9, x: 1.0, y: 1.0 }).is_empty(), "no such window");
        assert_eq!(cmds(Msg::Button { id: 5, button: 0x111, pressed: true }), ["seat seat0 cursor press button3"]);
        assert!(cmds(Msg::Button { id: 5, button: 0x110, pressed: false }).is_empty(), "never pressed");
        assert_eq!(cmds(Msg::Release { id: 0 }), ["seat seat0 cursor release button3"], "held buttons go up");
        assert!(cmds(Msg::Release { id: 0 }).is_empty());
    }
}
