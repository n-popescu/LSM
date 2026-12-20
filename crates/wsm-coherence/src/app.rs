//! The Wayland client: one xdg_toplevel per macOS window (see `geom::layout`), filled from the guest
//! framebuffer ("apps" mode), or the whole macOS screen as one surface on the compositor's bottom
//! layer (wlr-layer-shell), under every normal window ("desktop" mode: macOS is the desktop and Linux
//! windows sit on top of it). The agent switches modes live by writing `apps`, `desktop` or `focus`
//! lines to stdin.
//!
//! Per update and window: only the damaged part is copied (framebuffer -> shadow, skipping pixels
//! another guest window covers, so a background window keeps its last real content), then into a
//! free shm buffer, committed with buffer damage limited to that part, and paced by frame callbacks
//! (at most one commit per window per compositor frame).
use crate::geom::{self, GWin, HostWin, Ssh};
use crate::gpu;
use crate::keys;
use crate::rfb::{self, Fb, Rect};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, backend::ObjectId, delegate_noop, Proxy};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

/// The desktop-mode surface's key (guest window ids are 32-bit).
const DESKTOP_KEY: u64 = u64::MAX;
/// The GPU frames' wl_buffers (`gpu`): the key in their user data.
const GPU_KEY: u64 = u64::MAX - 1;

/// reims-vgpu's dma-buf frames for the desktop surface (`gpu`): no read-back, no VNC frames.
struct Gpu {
    sock: OwnedFd,
    size: (i32, i32),
    /// One per exported buffer, once the compositor made it (`Created`).
    bufs: Vec<Option<wl_buffer::WlBuffer>>,
    /// Held by the compositor (attached and not yet released).
    busy: Vec<bool>,
    /// A drawn frame not attached yet.
    ready: Option<usize>,
    /// The buffer the exporter is drawing into.
    asked: Option<usize>,
    frames: u64,
    presents: u64,
    worst_draw_us: u32,
    /// The slowest GPU copy (`tiler`) since the last stats line.
    worst_copy_us: u32,
    /// The surface the buffers were last attached to: a new desktop surface (a mode switch, an
    /// output gone) gets no release for buffers its predecessor held, so they are free again.
    attached_to: Option<ObjectId>,
    /// Since when no frame could be shown (a frame callback or every buffer still out), logged once.
    stalled: Option<Instant>,
    /// When the compositor cannot show the exporter's layout: the GPU copy into buffers it can,
    /// which `bufs` and `busy` are then; `ready` and `asked` stay the exporter's buffers.
    tiler: Option<crate::tile::Tiler>,
    sources: usize,
    next_source: usize,
}

impl Gpu {
    fn live(&self) -> bool { !self.bufs.is_empty() && self.bufs.iter().all(Option::is_some) }

    /// Ask the exporter for the next frame in a buffer nobody holds.
    fn ask(&mut self) -> Result<()> {
        if !self.live() || self.asked.is_some() || self.ready.is_some() { return Ok(()); }
        if self.tiler.is_some() {
            // Each frame is copied out as it is attached: every exporter buffer is free.
            let i = self.next_source % self.sources.max(1);
            self.next_source = i + 1;
            gpu::ask(&self.sock, i)?;
            self.asked = Some(i);
        } else if let Some(i) = (0..self.bufs.len()).find(|&i| !self.busy[i]) {
            gpu::ask(&self.sock, i)?;
            self.asked = Some(i);
        }
        Ok(())
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        for b in self.bufs.iter().flatten() { b.destroy(); }
        self.tiler = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode { Apps, Desktop }

impl Mode {
    pub fn parse(s: &str) -> Option<Mode> {
        match s { "apps" => Some(Mode::Apps), "desktop" => Some(Mode::Desktop), _ => None }
    }
}

enum Role {
    Top { xdg: xdg_surface::XdgSurface, top: xdg_toplevel::XdgToplevel },
    Layer(zwlr_layer_surface_v1::ZwlrLayerSurfaceV1),
}

struct Shm {
    ptr: *mut u8,
    len: usize,
    _fd: OwnedFd,
    pool: wl_shm_pool::WlShmPool,
    bufs: [wl_buffer::WlBuffer; 2],
    busy: [bool; 2],
    /// What each buffer is missing relative to the shadow (it was last drawn frames ago).
    stale: [Rect; 2],
}

impl Drop for Shm {
    fn drop(&mut self) {
        for b in &self.bufs { b.destroy(); }
        self.pool.destroy();
        unsafe { let _ = rustix::mm::munmap(self.ptr.cast(), self.len); }
    }
}

struct Win {
    surface: wl_surface::WlSurface,
    role: Role,
    /// Scales the buffer to the surface size the compositor gave a desktop surface.
    viewport: Option<wp_viewport::WpViewport>,
    /// Surface size in compositor units (the buffer size unless a viewport scales it).
    size: (i32, i32),
    host: HostWin,
    shm: Option<Shm>,
    shadow: Vec<u8>,
    configured: bool,
    frame_pending: bool,
    /// Window-local region waiting to be drawn.
    dirty: Rect,
}

impl Drop for Win {
    fn drop(&mut self) {
        self.shm = None;
        if let Some(v) = &self.viewport { v.destroy(); }
        match &self.role {
            Role::Top { xdg, top } => { top.destroy(); xdg.destroy(); }
            Role::Layer(l) => l.destroy(),
        }
        self.surface.destroy();
    }
}

pub struct State {
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    wm: xdg_wm_base::XdgWmBase,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    /// What the compositor takes as dma-bufs: (fourcc, modifier).
    dmabuf_mods: Vec<(u32, u64)>,
    gpu: Option<Gpu>,
    /// Every output and its name (wl_output v4 `name`), to put the desktop layer on the right one.
    outputs: Vec<(wl_output::WlOutput, String)>,
    /// The monitor the guest desktop is sized for (`monitor` in config.toml, else the focused one).
    desktop_output: Option<String>,
    /// Running under Hyprland (not `--fake`): windows are placed with hyprctl.
    in_hypr: bool,
    mode: Mode,
    as_window: bool,
    /// Apps mode: Ctrl acts as Command (Ctrl+C copies in macOS apps, as in Linux ones).
    swap_ctrl_cmd: bool,
    /// Keep the host's cursor over macOS surfaces (`--host-cursor`).
    host_cursor: bool,
    /// The desktop surface asked for the keyboard (`focus`); hand it back once it has it.
    exclusive: bool,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    wins: HashMap<u64, Win>,
    by_surface: HashMap<ObjectId, u64>,
    fb: Arc<Mutex<Fb>>,
    rfb: rfb::Client,
    ssh: Option<Ssh>,
    geom: Arc<Mutex<Option<Vec<GWin>>>>,
    guest: Vec<GWin>,
    ptr_win: Option<u64>,
    ptr_xy: (f64, f64),
    buttons: u8,
    pressed: Vec<u32>,
    commits: u64,
    /// Longest `render` (framebuffer -> shm copies) since the last stats line.
    worst_render: Duration,
}

/// Guest pixels per surface unit for a window shown at `size`.
/// Hyprland re-centres a floating window whose size changes; macOS keeps the edges the person did
/// not drag (a window that grows grows down and right, under a still pointer). So once the new size
/// is applied, our window (found by pid, title and its old size) moves to where its old top-left
/// was, shifted as the guest window's own top-left moved (`moved`).
fn anchor_resize(title: String, old_size: (i32, i32), moved: (i32, i32)) {
    let pid = i64::from(std::process::id());
    let ours = |c: &&wsm_core::hypr::Client| c.pid == pid && c.title == title;
    let clients = wsm_core::hypr::clients();
    let Some(c) = clients.iter().filter(ours).find(|c| c.size == old_size).or_else(|| clients.iter().find(ours)) else { return };
    let (addr, x, y) = (c.address.clone(), c.at.0 + moved.0, c.at.1 + moved.1);
    std::thread::spawn(move || {
        // After the commit with the new size, which is when Hyprland re-centres.
        std::thread::sleep(std::time::Duration::from_millis(60));
        wsm_core::hypr::batch_quiet(&[format!("movewindowpixel exact {x} {y},address:{addr}")]);
    });
}

fn scale(rect: Rect, size: (i32, i32)) -> (f64, f64) {
    if size.0 <= 0 || size.1 <= 0 { return (1.0, 1.0); }
    (rect.w as f64 / size.0 as f64, rect.h as f64 / size.1 as f64)
}

fn app_id(app: &str) -> String {
    let s: String = app.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    format!("wsm.macos.{}", s.trim_matches('-'))
}

impl State {
    fn new_shm(&self, qh: &QueueHandle<Self>, key: u64, w: i32, h: i32) -> Result<Shm> {
        let one = (w * h * 4) as usize;
        let len = one * 2;
        let fd = rustix::fs::memfd_create("wsm-coherence", rustix::fs::MemfdFlags::CLOEXEC)?;
        rustix::fs::ftruncate(&fd, len as u64)?;
        let ptr = unsafe { rustix::mm::mmap(std::ptr::null_mut(), len, rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE, rustix::mm::MapFlags::SHARED, &fd, 0)? } as *mut u8;
        let pool = self.shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let mk = |i: usize| pool.create_buffer((i * one) as i32, w, h, w * 4, wl_shm::Format::Xrgb8888, qh, (key, i));
        let bufs = [mk(0), mk(1)];
        Ok(Shm { ptr, len, _fd: fd, pool, bufs, busy: [false; 2], stale: [Rect::new(0, 0, w, h); 2] })
    }

    /// Reconcile host windows with the guest's current layout.
    fn apply_layout(&mut self, qh: &QueueHandle<Self>) {
        let (sw, sh) = self.desktop_size();
        let layout = match self.mode {
            Mode::Apps => geom::layout(&self.guest, Rect::new(0, 0, sw, sh)),
            Mode::Desktop if sw > 0 && sh > 0 => vec![HostWin {
                key: DESKTOP_KEY, pid: 0, app: "desktop".into(), title: "macOS".into(), rect: Rect::new(0, 0, sw, sh), occluders: vec![],
            }],
            Mode::Desktop => Vec::new(),
        };
        let keep: Vec<u64> = layout.iter().map(|h| h.key).collect();
        let gone: Vec<u64> = self.wins.keys().filter(|k| !keep.contains(k)).copied().collect();
        for k in gone {
            if let Some(w) = self.wins.remove(&k) {
                log::debug!("window closed: {} ({}x{})", w.host.title, w.host.rect.w, w.host.rect.h);
                self.by_surface.remove(&w.surface.id());
            }
            if self.ptr_win == Some(k) { self.ptr_win = None; }
        }
        for h in layout {
            let (w, hh) = (h.rect.w, h.rect.h);
            match self.wins.get_mut(&h.key) {
                Some(win) => {
                    let resized = win.host.rect.w != w || win.host.rect.h != hh;
                    if resized {
                        log::debug!("window resized: {} -> {w}x{hh}", h.title);
                        if self.in_hypr && h.key != DESKTOP_KEY && matches!(win.role, Role::Top { .. }) {
                            let old = &win.host;
                            anchor_resize(old.title.clone(), (old.rect.w, old.rect.h), (h.rect.x - old.rect.x, h.rect.y - old.rect.y));
                        }
                        match &win.role {
                            Role::Top { top, .. } if h.key != DESKTOP_KEY => { top.set_min_size(w, hh); top.set_max_size(w, hh); win.size = (w, hh); }
                            _ => {}
                        }
                        win.shm = None;
                        win.shadow = vec![0; (w * hh * 4) as usize];
                    }
                    if win.host.title != h.title && let Role::Top { top, .. } = &win.role { top.set_title(h.title.clone()); }
                    if resized || win.host.rect != h.rect || win.host.occluders != h.occluders {
                        win.dirty = Rect::new(0, 0, w, hh);
                    }
                    win.host = h;
                }
                None => {
                    log::debug!("window opened: {} ({}) {w}x{hh} at {},{}", h.title, h.app, h.rect.x, h.rect.y);
                    let surface = self.compositor.create_surface(qh, ());
                    let desktop = h.key == DESKTOP_KEY;
                    let role = match (&self.layer_shell, desktop) {
                        (Some(ls), true) if !self.as_window => {
                            // Bottom, not background: above wallpaper daemons, below every window.
                            // On the guest's monitor; without an output the compositor picks one
                            // (the pointer's), which put a 2560x1440 desktop on a 1080p screen.
                            let out = self.desktop_output.as_ref()
                                .and_then(|n| self.outputs.iter().find(|(_, name)| name == n)).map(|(o, _)| o);
                            let l = ls.get_layer_surface(&surface, out, zwlr_layer_shell_v1::Layer::Bottom, "wsm-macos".into(), qh, h.key);
                            l.set_anchor(zwlr_layer_surface_v1::Anchor::all());
                            l.set_exclusive_zone(-1);
                            l.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand);
                            l.set_size(0, 0);
                            Role::Layer(l)
                        }
                        _ => {
                            let xdg = self.wm.get_xdg_surface(&surface, qh, h.key);
                            let top = xdg.get_toplevel(qh, h.key);
                            top.set_title(h.title.clone());
                            top.set_app_id(app_id(&h.app));
                            if desktop {
                                // A window by request, or no layer shell (not a wlroots-style compositor).
                                if !self.as_window { log::warn!("the compositor has no wlr-layer-shell: showing the macOS desktop as a fullscreen window"); }
                                if self.as_window { top.set_min_size(w, hh); top.set_max_size(w, hh); } else { top.set_fullscreen(None); }
                            } else {
                                // min == max: Hyprland floats the window at the guest window's exact size.
                                top.set_min_size(w, hh);
                                top.set_max_size(w, hh);
                            }
                            Role::Top { xdg, top }
                        }
                    };
                    let viewport = if desktop { self.viewporter.as_ref().map(|v| v.get_viewport(&surface, qh, ())) } else { None };
                    surface.commit();
                    self.by_surface.insert(surface.id(), h.key);
                    self.wins.insert(h.key, Win {
                        surface, role, viewport, size: (w, hh), shadow: vec![0; (w * hh * 4) as usize], shm: None,
                        configured: false, frame_pending: false, dirty: Rect::new(0, 0, w, hh), host: h,
                    });
                }
            }
        }
    }

    /// The macOS screen's size: the GPU frames' while they come, else the VNC framebuffer's.
    fn desktop_size(&self) -> (i32, i32) {
        match &self.gpu {
            Some(g) if g.live() => g.size,
            _ => { let f = self.fb.lock().unwrap(); (f.w, f.h) }
        }
    }

    /// The exporter's new buffers: each becomes a wl_buffer of the compositor's (`Created`).
    fn gpu_bufs(&mut self, b: gpu::Bufs, qh: &QueueHandle<Self>) -> Result<()> {
        let dm = self.dmabuf.as_ref().context("the compositor has no zwp_linux_dmabuf_v1")?;
        let g = self.gpu.as_mut().context("no exporter")?;
        for old in g.bufs.drain(..).flatten() { old.destroy(); }
        log::info!("GPU frames: {} dma-bufs of {}x{} (fourcc {:#x}, modifier {:#x}, stride {})", b.fds.len(), b.width, b.height, b.fourcc, b.modifier, b.stride);
        g.size = (b.width, b.height);
        (g.ready, g.asked) = (None, None);
        g.tiler = None;
        g.sources = b.fds.len();
        let shown: Vec<u64> = self.dmabuf_mods.iter().filter(|m| m.0 == b.fourcc).map(|m| m.1).collect();
        let planes: Vec<(OwnedFd, u32, u32, u64)> = if shown.contains(&b.modifier) {
            b.fds.into_iter().map(|fd| (fd, b.stride, b.offset, b.modifier)).collect()
        } else {
            let node = std::env::var_os("WSM_RENDER_NODE").map(std::path::PathBuf::from).unwrap_or_else(|| "/dev/dri/renderD128".into());
            let sources: Vec<crate::tile::Plane> = b.fds.iter().map(|fd| crate::tile::Plane { fd, stride: b.stride, offset: b.offset, modifier: b.modifier }).collect();
            let (tiler, targets) = crate::tile::Tiler::new(&node, (b.width, b.height), b.fourcc, &sources, 3, &shown)
                .context("the compositor does not take the exporter's layout, and the GPU copy into one it takes failed")?;
            log::info!("GPU frames: the compositor takes no modifier {:#x}: each frame is copied on the GPU into modifier {:#x}", b.modifier, targets[0].modifier);
            g.tiler = Some(tiler);
            targets.into_iter().map(|t| (t.fd, t.stride, t.offset, t.modifier)).collect()
        };
        g.bufs = vec![None; planes.len()];
        g.busy = vec![false; planes.len()];
        for (i, (fd, stride, offset, modifier)) in planes.iter().enumerate() {
            let p = dm.create_params(qh, i);
            p.add(fd.as_fd(), 0, *offset, *stride, (modifier >> 32) as u32, *modifier as u32);
            p.create(b.width, b.height, b.fourcc, zwp_linux_buffer_params_v1::Flags::empty());
        }
        Ok(())
    }

    /// What the exporter said, until nothing waits; the exporter dropped (VNC frames again) on
    /// any error.
    fn gpu_read(&mut self, qh: &QueueHandle<Self>) {
        loop {
            let Some(g) = self.gpu.as_mut() else { return };
            let msg = match gpu::recv(&g.sock, true) {
                Ok(Some(m)) => m,
                Ok(None) => return,
                Err(e) => { self.gpu_lost(&format!("{e:#}")); return; }
            };
            match msg {
                gpu::Msg::Bufs(b) => if let Err(e) = self.gpu_bufs(b, qh) { self.gpu_lost(&format!("{e:#}")); return; },
                gpu::Msg::Frame { index, presents, micros } => {
                    if g.asked != Some(index) { let why = format!("a frame in buffer {index}, not the one asked ({:?})", g.asked); self.gpu_lost(&why); return; }
                    g.asked = None;
                    g.ready = Some(index);
                    g.frames += 1;
                    g.presents = presents;
                    g.worst_draw_us = g.worst_draw_us.max(micros);
                    if let Some(w) = self.wins.get_mut(&DESKTOP_KEY) { w.dirty = Rect::new(0, 0, w.host.rect.w, w.host.rect.h); }
                }
            }
        }
    }

    /// Back to VNC frames.
    fn gpu_lost(&mut self, why: &str) {
        if self.gpu.take().is_some() {
            log::warn!("GPU frames stopped ({why}); the desktop takes VNC frames again");
            self.rfb.set_paused(false);
            if let Some(w) = self.wins.get_mut(&DESKTOP_KEY) { w.shm = None; w.dirty = Rect::new(0, 0, w.host.rect.w, w.host.rect.h); }
        }
    }

    /// The desktop surface shows the next GPU frame: true where GPU frames drive it (the shm path
    /// then stays out of it).
    fn render_gpu(&mut self, qh: &QueueHandle<Self>) -> bool {
        let Some(g) = self.gpu.as_mut() else { return false };
        if !g.live() || self.mode != Mode::Desktop { return false; }
        let Some(win) = self.wins.get_mut(&DESKTOP_KEY) else { return true };
        if (win.host.rect.w, win.host.rect.h) != g.size { return true; }
        if g.attached_to.as_ref() != Some(&win.surface.id()) {
            if g.attached_to.is_some() { g.busy.iter_mut().for_each(|b| *b = false); }
            g.attached_to = Some(win.surface.id());
        }
        let blocked = win.frame_pending || (g.ready.is_none() && g.asked.is_none() && g.busy.iter().all(|b| *b));
        match (&g.stalled, blocked && win.configured) {
            (None, true) => g.stalled = Some(Instant::now()),
            (Some(t), true) if t.elapsed() > Duration::from_secs(1) => {
                log::info!("GPU frames: none shown for 1 s ({}): the desktop is covered, or the compositor holds the buffers",
                    if win.frame_pending { "no frame callback" } else { "every buffer still out" });
                g.stalled = Some(Instant::now() + Duration::from_secs(3600));
            }
            (Some(_), false) => g.stalled = None,
            _ => {}
        }
        if win.configured && !win.frame_pending && let Some(src) = g.ready {
            let i = match &g.tiler {
                None => src,
                Some(t) => {
                    // No free buffer: the frame waits for a release.
                    let Some(i) = (0..g.bufs.len()).find(|&i| !g.busy[i]) else { return true };
                    let started = Instant::now();
                    if let Err(e) = t.copy(src, i) { self.gpu_lost(&format!("{e:#}")); return true; }
                    g.worst_copy_us = g.worst_copy_us.max(started.elapsed().as_micros() as u32);
                    i
                }
            };
            g.ready = None;
            let Some(buf) = g.bufs[i].as_ref() else { return true };
            win.surface.attach(Some(buf), 0, 0);
            win.surface.damage_buffer(0, 0, g.size.0, g.size.1);
            win.surface.frame(qh, DESKTOP_KEY);
            win.surface.commit();
            win.frame_pending = true;
            win.dirty = Rect::default();
            win.shm = None;
            g.busy[i] = true;
            self.commits += 1;
        }
        if let Err(e) = g.ask() { self.gpu_lost(&format!("{e:#}")); }
        true
    }

    fn take_damage(&mut self) {
        let damage: Vec<Rect> = std::mem::take(&mut self.fb.lock().unwrap().damage);
        if damage.is_empty() { return; }
        for win in self.wins.values_mut() {
            let r = win.host.rect;
            for d in &damage {
                let i = d.intersect(&r);
                if !i.is_empty() { win.dirty = win.dirty.union(&Rect::new(i.x - r.x, i.y - r.y, i.w, i.h)); }
            }
        }
    }

    fn render(&mut self, qh: &QueueHandle<Self>) {
        let gpu = self.render_gpu(qh);
        let keys: Vec<u64> = self.wins.keys().copied().collect();
        for k in keys {
            if gpu && k == DESKTOP_KEY { continue; }
            let ready = self.wins.get(&k).is_some_and(|w| w.configured && !w.frame_pending && !w.dirty.is_empty());
            if !ready { continue; }
            if self.wins[&k].shm.is_none() {
                let (w, h) = (self.wins[&k].host.rect.w, self.wins[&k].host.rect.h);
                match self.new_shm(qh, k, w, h) { Ok(s) => self.wins.get_mut(&k).unwrap().shm = Some(s), Err(e) => { log::error!("shared memory buffer for a {w}x{h} window: {e:#}"); continue; } }
            }
            let fb = self.fb.lock().unwrap();
            let win = self.wins.get_mut(&k).unwrap();
            let shm = win.shm.as_mut().unwrap();
            let Some(idx) = (0..2).find(|&i| !shm.busy[i]) else { continue };
            let r = win.host.rect;
            let d = win.dirty.intersect(&Rect::new(0, 0, r.w, r.h));
            let (stride, fstride) = (r.w as usize * 4, fb.w as usize * 4);
            let mut spans = Vec::new();
            // framebuffer -> shadow: damaged rows, visible spans only.
            for y in d.y..d.bottom() {
                let gy = r.y + y;
                if gy < 0 || gy >= fb.h { continue; }
                geom::visible_spans(gy, r.x + d.x, r.x + d.right(), &win.host.occluders, &mut spans);
                for &(a, b) in &spans {
                    let (a, b) = (a.max(0), b.min(fb.w));
                    if a >= b { continue; }
                    let src = gy as usize * fstride + a as usize * 4;
                    let dst = y as usize * stride + (a - r.x) as usize * 4;
                    let n = (b - a) as usize * 4;
                    win.shadow[dst..dst + n].copy_from_slice(&fb.px[src..src + n]);
                }
            }
            drop(fb);
            // shadow -> shm buffer: this frame's damage plus whatever changed since this buffer was
            // last drawn, rather than the whole window every frame.
            let one = r.w as usize * r.h as usize * 4;
            let c = d.union(&shm.stale[idx]).intersect(&Rect::new(0, 0, r.w, r.h));
            for y in c.y..c.bottom() {
                let off = y as usize * stride + c.x as usize * 4;
                let n = c.w as usize * 4;
                unsafe { std::ptr::copy_nonoverlapping(win.shadow.as_ptr().add(off), shm.ptr.add(idx * one + off), n); }
            }
            shm.stale[idx] = Rect::default();
            shm.stale[1 - idx] = shm.stale[1 - idx].union(&d);
            shm.busy[idx] = true;
            win.surface.attach(Some(&shm.bufs[idx]), 0, 0);
            win.surface.damage_buffer(d.x, d.y, d.w, d.h);
            win.surface.frame(qh, k);
            win.surface.commit();
            win.frame_pending = true;
            win.dirty = Rect::default();
            self.commits += 1;
        }
    }

    fn pointer_to_guest(&self) -> Option<(i32, i32)> {
        let w = self.wins.get(&self.ptr_win?)?;
        let (sx, sy) = scale(w.host.rect, w.size);
        Some((w.host.rect.x + (self.ptr_xy.0 * sx) as i32, w.host.rect.y + (self.ptr_xy.1 * sy) as i32))
    }

    /// Switch between per-app windows and the desktop surface: every host surface is replaced.
    fn set_mode(&mut self, mode: Mode, qh: &QueueHandle<Self>) {
        if mode == self.mode { return; }
        log::info!("mode: {:?} -> {mode:?}", self.mode);
        self.wins.clear();
        self.by_surface.clear();
        self.ptr_win = None;
        for q in std::mem::take(&mut self.pressed) { self.rfb.key(false, q); }
        self.mode = mode;
        // Per-app windows crop the VNC framebuffer; the desktop takes the GPU's frames where it can.
        if self.gpu.as_ref().is_some_and(Gpu::live) { self.rfb.set_paused(mode == Mode::Desktop); }
        self.apply_layout(qh);
    }

    /// Give the desktop surface the keyboard now (the launcher key opened something in macOS).
    fn focus_desktop(&mut self) {
        if let Some(w) = self.wins.get(&DESKTOP_KEY) && let Role::Layer(l) = &w.role {
            l.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
            w.surface.commit();
            self.exclusive = true;
        }
    }

    fn send_pointer(&self) {
        if let Some((x, y)) = self.pointer_to_guest() { self.rfb.pointer(self.buttons, x, y); }
    }
}

// ---------------------------------------------------------------- Wayland dispatch

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(s: &mut Self, _: &wl_output::WlOutput, e: wl_output::Event, i: &usize, _: &Connection, _: &QueueHandle<Self>) {
        if let (wl_output::Event::Name { name }, Some(o)) = (e, s.outputs.get_mut(*i)) { o.1 = name; }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_surface::WlSurface);

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(_: &mut Self, wm: &xdg_wm_base::XdgWmBase, e: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = e { wm.pong(serial); }
    }
}

impl Dispatch<xdg_surface::XdgSurface, u64> for State {
    fn event(s: &mut Self, xs: &xdg_surface::XdgSurface, e: xdg_surface::Event, key: &u64, _: &Connection, qh: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = e {
            xs.ack_configure(serial);
            if let Some(w) = s.wins.get_mut(key) {
                if !w.configured { w.dirty = Rect::new(0, 0, w.host.rect.w, w.host.rect.h); }
                w.configured = true;
            }
            s.render(qh);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, u64> for State {
    fn event(s: &mut Self, _: &xdg_toplevel::XdgToplevel, e: xdg_toplevel::Event, key: &u64, _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_toplevel::Event::Close = e {
            // Closing the host window closes the macOS window: bring its app forward, then Cmd+W.
            log::info!("host window closed by the user: sending Cmd+W to macOS");
            let Some(w) = s.wins.get(key) else { return };
            if w.host.key == geom::MENUBAR_KEY || w.host.key == DESKTOP_KEY { return; }
            if let Some(ssh) = &s.ssh { ssh.activate(w.host.pid); }
            s.rfb.key(true, keys::LEFT_META);
            s.rfb.key(true, keys::KEY_W);
            s.rfb.key(false, keys::KEY_W);
            s.rfb.key(false, keys::LEFT_META);
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, u64> for State {
    fn event(s: &mut Self, l: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, e: zwlr_layer_surface_v1::Event, key: &u64, _: &Connection, qh: &QueueHandle<Self>) {
        match e {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                l.ack_configure(serial);
                if let Some(w) = s.wins.get_mut(key) {
                    let size = if width > 0 && height > 0 { (width as i32, height as i32) } else { (w.host.rect.w, w.host.rect.h) };
                    if size != w.size || !w.configured {
                        log::info!("desktop surface: {}x{} on screen for a {}x{} macOS display{}", size.0, size.1, w.host.rect.w, w.host.rect.h,
                            if w.viewport.is_none() && size != (w.host.rect.w, w.host.rect.h) { " (no wp_viewporter: not scaled)" } else { "" });
                    }
                    w.size = size;
                    if let Some(v) = &w.viewport { v.set_destination(size.0, size.1); }
                    w.configured = true;
                    w.dirty = Rect::new(0, 0, w.host.rect.w, w.host.rect.h);
                }
                s.render(qh);
            }
            zwlr_layer_surface_v1::Event::Closed => {
                // The output went away: drop it; the next layout pass makes a new one.
                log::info!("desktop surface closed by the compositor");
                if let Some(w) = s.wins.remove(key) { s.by_surface.remove(&w.surface.id()); }
                s.apply_layout(qh);
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(State: ignore wp_viewporter::WpViewporter);
delegate_noop!(State: ignore wp_viewport::WpViewport);

impl Dispatch<wl_buffer::WlBuffer, (u64, usize)> for State {
    fn event(s: &mut Self, buf: &wl_buffer::WlBuffer, e: wl_buffer::Event, d: &(u64, usize), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = e {
            if d.0 == GPU_KEY {
                if let Some(g) = s.gpu.as_mut() && let Some(i) = g.bufs.iter().position(|b| b.as_ref() == Some(buf)) { g.busy[i] = false; }
            } else if let Some(shm) = s.wins.get_mut(&d.0).and_then(|w| w.shm.as_mut()) { shm.busy[d.1] = false; }
            s.render(qh);
        }
    }
}

impl Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, usize> for State {
    fn event(s: &mut Self, p: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, e: zwp_linux_buffer_params_v1::Event, i: &usize, _: &Connection, qh: &QueueHandle<Self>) {
        match e {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => {
                p.destroy();
                match s.gpu.as_mut() {
                    Some(g) if *i < g.bufs.len() => {
                        g.bufs[*i] = Some(buffer);
                        if g.live() {
                            log::info!("GPU frames: the compositor took the {} dma-bufs; in desktop mode VNC carries input only", g.bufs.len());
                            s.rfb.set_paused(s.mode == Mode::Desktop);
                            s.apply_layout(qh);
                            s.render(qh);
                        }
                    }
                    _ => buffer.destroy(),
                }
            }
            zwp_linux_buffer_params_v1::Event::Failed => { p.destroy(); s.gpu_lost("the compositor refused a dma-buf"); }
            _ => {}
        }
    }
    wayland_client::event_created_child!(State, zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (wl_buffer::WlBuffer, (GPU_KEY, 0)),
    ]);
}

impl Dispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for State {
    fn event(s: &mut Self, _: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, e: zwp_linux_dmabuf_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let zwp_linux_dmabuf_v1::Event::Modifier { format, modifier_hi, modifier_lo } = e {
            s.dmabuf_mods.push((format, (u64::from(modifier_hi) << 32) | u64::from(modifier_lo)));
        }
    }
}

impl Dispatch<wl_callback::WlCallback, u64> for State {
    fn event(s: &mut Self, _: &wl_callback::WlCallback, e: wl_callback::Event, key: &u64, _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = e {
            if let Some(w) = s.wins.get_mut(key) { w.frame_pending = false; }
            s.render(qh);
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(s: &mut Self, seat: &wl_seat::WlSeat, e: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = e {
            if c.contains(wl_seat::Capability::Pointer) && s.pointer.is_none() { s.pointer = Some(seat.get_pointer(qh, ())); }
            if c.contains(wl_seat::Capability::Keyboard) && s.keyboard.is_none() { s.keyboard = Some(seat.get_keyboard(qh, ())); }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(s: &mut Self, p: &wl_pointer::WlPointer, e: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_pointer::Event as E;
        match e {
            E::Enter { serial, surface, surface_x, surface_y } => {
                s.ptr_win = s.by_surface.get(&surface.id()).copied();
                s.ptr_xy = (surface_x, surface_y);
                // macOS draws its own cursor into the framebuffer: hide the host's. Not on reims-vgpu,
                // whose hardware cursor isn't in the framebuffer (`--host-cursor`).
                if !s.host_cursor { p.set_cursor(serial, None, 0, 0); }
                s.send_pointer();
            }
            E::Leave { .. } => s.ptr_win = None,
            E::Motion { surface_x, surface_y, .. } => { s.ptr_xy = (surface_x, surface_y); s.send_pointer(); }
            E::Button { button, state, .. } => {
                let bit = match button { 0x110 => 1, 0x112 => 2, 0x111 => 4, _ => return };
                let down = matches!(state, WEnum::Value(wl_pointer::ButtonState::Pressed));
                if down {
                    // The click lands where macOS sees it: if another guest window covers this
                    // point, bring this window's app forward first.
                    if let (Some(k), Some((x, y)), Some(ssh)) = (s.ptr_win, s.pointer_to_guest(), &s.ssh)
                        && let Some(w) = s.wins.get(&k)
                        && w.host.occluders.iter().any(|r| r.contains(x, y)) {
                        ssh.activate(w.host.pid);
                    }
                    s.buttons |= bit;
                } else {
                    s.buttons &= !bit;
                }
                s.send_pointer();
            }
            E::Axis { axis, value, .. } => {
                let (neg, pos) = match axis { WEnum::Value(wl_pointer::Axis::VerticalScroll) => (8, 16), WEnum::Value(wl_pointer::Axis::HorizontalScroll) => (32, 64), _ => return };
                let bit = if value < 0.0 { neg } else { pos };
                let clicks = ((value.abs() / 10.0).round() as i32).max(1);
                if let Some((x, y)) = s.pointer_to_guest() {
                    for _ in 0..clicks {
                        s.rfb.pointer(s.buttons | bit, x, y);
                        s.rfb.pointer(s.buttons, x, y);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(s: &mut Self, _: &wl_keyboard::WlKeyboard, e: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_keyboard::Event as E;
        match e {
            E::Key { key, state, .. } => {
                let Some(mut q) = keys::qnum(key) else { return };
                if s.swap_ctrl_cmd && s.mode == Mode::Apps { q = keys::swap_ctrl_cmd(q); }
                let down = matches!(state, WEnum::Value(wl_keyboard::KeyState::Pressed));
                if down { if !s.pressed.contains(&q) { s.pressed.push(q); } } else { s.pressed.retain(|&p| p != q); }
                s.rfb.key(down, q);
            }
            // Focus left every macOS window: release what we pressed, or a modifier sticks in the guest.
            E::Leave { .. } => for q in std::mem::take(&mut s.pressed) { s.rfb.key(false, q); },
            // The desktop got the keyboard it asked for: let clicks elsewhere take it away again.
            E::Enter { .. } if s.exclusive => {
                s.exclusive = false;
                if let Some(w) = s.wins.get(&DESKTOP_KEY) && let Role::Layer(l) = &w.role {
                    l.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::OnDemand);
                    w.surface.commit();
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------- main loop

pub struct Opts {
    pub vnc: std::path::PathBuf,
    pub ssh: Option<Ssh>,
    pub fake: Option<String>,
    pub dump: Option<std::path::PathBuf>,
    pub stats: bool,
    pub exit_after: Option<Duration>,
    pub mode: Mode,
    /// Desktop mode as an ordinary (fullscreen) window instead of the bottom layer (`wsm gui start`).
    pub window: bool,
    /// Read `apps` / `desktop` / `focus` commands from stdin.
    pub control: bool,
    /// In apps mode, Ctrl and Command (Super) trade places.
    pub swap_ctrl_cmd: bool,
    /// Keep the host's cursor over macOS surfaces: macOS on reims-vgpu uses a hardware cursor, which
    /// never reaches the VNC framebuffer, so hiding the host's left no cursor at all.
    pub host_cursor: bool,
    /// reims-vgpu's dma-buf exporter (`gpu`): the desktop's frames from there, VNC for input only.
    pub gpu: Option<std::path::PathBuf>,
}

pub fn run(o: Opts) -> Result<()> {
    let conn = Connection::connect_to_env().context("no Wayland display (WAYLAND_DISPLAY)")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let (wake_rx, wake_tx) = std::os::unix::net::UnixStream::pair()?;
    wake_rx.set_nonblocking(true)?;
    let wake_tx = Arc::new(wake_tx);
    let waker = move |t: &Arc<std::os::unix::net::UnixStream>| { let _ = std::io::Write::write(&mut &**t, &[1]); };
    let fb = Arc::new(Mutex::new(Fb::default()));
    let rfb = { let t = wake_tx.clone(); rfb::Client::connect(&o.vnc, fb.clone(), move || waker(&t))? };
    let geom = Arc::new(Mutex::new(o.fake.as_deref().map(geom::fake)));
    if let (Some(ssh), None) = (&o.ssh, &o.fake) {
        let t = wake_tx.clone();
        geom::watch(ssh.clone(), geom.clone(), move || waker(&t));
    }
    let commands: Arc<Mutex<Vec<String>>> = Arc::default();
    if o.control {
        let (c, t) = (commands.clone(), wake_tx.clone());
        std::thread::Builder::new().name("control".into()).spawn(move || {
            use std::io::BufRead;
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                c.lock().unwrap().push(line.trim().to_string());
                let _ = std::io::Write::write(&mut &*t, &[1]);
            }
            // The agent is gone: so is the reason to show anything.
            log::info!("control channel closed; exiting");
            log::logger().flush();
            std::process::exit(0);
        })?;
    }
    let mut s = State {
        compositor: globals.bind(&qh, 4..=6, ())?,
        shm: globals.bind(&qh, 1..=1, ())?,
        wm: globals.bind(&qh, 1..=6, ())?,
        layer_shell: globals.bind(&qh, 1..=4, ()).ok(),
        viewporter: globals.bind(&qh, 1..=1, ()).ok(),
        dmabuf: globals.bind(&qh, 3..=3, ()).ok(),
        dmabuf_mods: Vec::new(),
        gpu: None,
        outputs: Vec::new(),
        desktop_output: if o.fake.is_some() { None } else { wsm_core::hypr::guest_monitor_name() },
        in_hypr: o.fake.is_none() && wsm_core::hypr::available(),
        mode: o.mode, as_window: o.window, swap_ctrl_cmd: o.swap_ctrl_cmd, host_cursor: o.host_cursor, exclusive: false,
        pointer: None, keyboard: None,
        wins: HashMap::new(), by_surface: HashMap::new(),
        fb: fb.clone(), rfb, ssh: o.ssh.clone(), geom, guest: Vec::new(),
        ptr_win: None, ptr_xy: (0.0, 0.0), buttons: 0, pressed: Vec::new(), commits: 0, worst_render: Duration::ZERO,
    };
    let _seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 1..=8, ()).ok();
    // Outputs announce their names (wl_output v4) right after binding: one roundtrip collects them.
    for g in globals.contents().clone_list().into_iter().filter(|g| g.interface == "wl_output" && g.version >= 4) {
        let o = globals.registry().bind::<wl_output::WlOutput, _, _>(g.name, 4, &qh, s.outputs.len());
        s.outputs.push((o, String::new()));
    }
    if !s.outputs.is_empty() { queue.roundtrip(&mut s)?; }
    log::debug!("outputs: {:?}; desktop on {:?}", s.outputs.iter().map(|o| &o.1).collect::<Vec<_>>(), s.desktop_output);
    if let Some(path) = &o.gpu {
        match gpu::connect(path) {
            Ok(sock) if s.dmabuf.is_some() => {
                log::info!("GPU frames from {}", path.display());
                s.gpu = Some(Gpu { sock, size: (0, 0), bufs: Vec::new(), busy: Vec::new(), ready: None, asked: None, frames: 0, presents: 0, worst_draw_us: 0, worst_copy_us: 0, attached_to: None, stalled: None, tiler: None, sources: 0, next_source: 0 });
            }
            Ok(_) => log::warn!("the compositor has no zwp_linux_dmabuf_v1: VNC frames"),
            Err(e) => log::info!("no GPU frames ({e:#}): VNC frames"),
        }
    }
    let (t0, mut tstat, mut last_updates, mut last_commits, mut dumped) = (Instant::now(), Instant::now(), 0u64, 0u64, false);
    let (mut last_frames, mut last_presents) = (0u64, 0u64);
    loop {
        queue.dispatch_pending(&mut s)?;
        // A full socket (a burst of frames while the compositor is busy) is WouldBlock: what is
        // left goes out at the next turn, it is no reason to exit.
        match queue.flush() {
            Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            r => r?,
        }
        if let Some(guard) = queue.prepare_read() {
            use rustix::event::{PollFd, PollFlags, poll};
            let ts = rustix::event::Timespec { tv_sec: 0, tv_nsec: 250_000_000 };
            let (wl_ready, _) = {
                let wl_fd = guard.connection_fd();
                let mut fds = vec![PollFd::new(&wl_fd, PollFlags::IN), PollFd::new(&wake_rx, PollFlags::IN)];
                if let Some(g) = &s.gpu { fds.push(PollFd::new(&g.sock, PollFlags::IN)); }
                let _ = poll(&mut fds, Some(&ts));
                (fds[0].revents().contains(PollFlags::IN), fds[1].revents().contains(PollFlags::IN))
            };
            if wl_ready {
                match guard.read() {
                    Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    r => { r?; }
                }
            } else { drop(guard); }
        }
        let mut b = [0u8; 256];
        while std::io::Read::read(&mut &wake_rx, &mut b).is_ok_and(|n| n > 0) {}
        queue.dispatch_pending(&mut s)?;
        s.gpu_read(&qh);
        let cmds: Vec<String> = std::mem::take(&mut *commands.lock().unwrap());
        for c in cmds {
            match c.as_str() {
                "focus" => s.focus_desktop(),
                m => match Mode::parse(m) { Some(m) => s.set_mode(m, &qh), None => log::warn!("unknown control command {m:?}") },
            }
        }
        let update = s.geom.lock().unwrap().take();
        if let Some(g) = update { s.guest = g; s.apply_layout(&qh); }
        // Desktop mode follows the framebuffer: created on the first frame, resized with the guest.
        if s.mode == Mode::Desktop {
            let (w, h) = s.desktop_size();
            if s.wins.get(&DESKTOP_KEY).is_none_or(|d| (d.host.rect.w, d.host.rect.h) != (w, h)) && w > 0 { s.apply_layout(&qh); }
        }
        s.take_damage();
        let tr = Instant::now();
        s.render(&qh);
        s.worst_render = s.worst_render.max(tr.elapsed());
        if let Some(path) = &o.dump && !dumped && fb.lock().unwrap().updates >= 1 && t0.elapsed() >= Duration::from_secs(2) {
            let f = fb.lock().unwrap();
            let mut ppm = format!("P6\n{} {}\n255\n", f.w, f.h).into_bytes();
            for p in f.px.as_chunks::<4>().0 { ppm.extend([p[2], p[1], p[0]]); }
            std::fs::write(path, ppm)?;
            dumped = true;
        }
        let period = if o.stats { Duration::from_secs(2) } else { Duration::from_secs(10) };
        if tstat.elapsed() >= period {
            let u = fb.lock().unwrap().updates;
            let secs = tstat.elapsed().as_secs_f64();
            let mut line = format!("{} windows, {:.0} display updates/s, {:.0} commits/s, slowest frame copy {:.1} ms",
                s.wins.len(), (u - last_updates) as f64 / secs, (s.commits - last_commits) as f64 / secs, s.worst_render.as_secs_f64() * 1000.0);
            if let Some(g) = s.gpu.as_mut() {
                line += &format!("; GPU: {:.0} frames/s, guest {:.0} presents/s, slowest draw {:.2} ms",
                    (g.frames - last_frames) as f64 / secs, g.presents.saturating_sub(last_presents) as f64 / secs, g.worst_draw_us as f64 / 1000.0);
                if g.tiler.is_some() { line += &format!(", slowest copy {:.2} ms", g.worst_copy_us as f64 / 1000.0); }
                (last_frames, last_presents, g.worst_draw_us, g.worst_copy_us) = (g.frames, g.presents, 0, 0);
            }
            if o.stats { eprintln!("wsm-coherence: {line}"); }
            log::debug!("{line}");
            if s.worst_render > Duration::from_millis(12) {
                log::warn!("slow: copying a frame into the windows took {:.1} ms (busy host CPU or very large windows)", s.worst_render.as_secs_f64() * 1000.0);
            }
            s.worst_render = Duration::ZERO;
            (last_updates, last_commits, tstat) = (u, s.commits, Instant::now());
        }
        if o.exit_after.is_some_and(|d| t0.elapsed() >= d) { return Ok(()); }
    }
}
