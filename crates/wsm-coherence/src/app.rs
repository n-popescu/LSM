//! The Wayland client: one xdg_toplevel per macOS window (see `geom::layout`), filled from the guest
//! framebuffer.
//!
//! Per update and window: only the damaged part is copied (framebuffer -> shadow, skipping pixels
//! another guest window covers, so a background window keeps its last real content), then into a
//! free shm buffer, committed with buffer damage limited to that part, and paced by frame callbacks
//! (at most one commit per window per compositor frame).
use crate::geom::{self, GWin, HostWin, Ssh};
use crate::keys;
use crate::rfb::{self, Fb, Rect};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, backend::ObjectId, delegate_noop, Proxy};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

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
    xdg: xdg_surface::XdgSurface,
    top: xdg_toplevel::XdgToplevel,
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
        self.top.destroy();
        self.xdg.destroy();
        self.surface.destroy();
    }
}

pub struct State {
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    wm: xdg_wm_base::XdgWmBase,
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
    ptr_xy: (i32, i32),
    buttons: u8,
    pressed: Vec<u32>,
    commits: u64,
    /// Longest `render` (framebuffer -> shm copies) since the last stats line.
    worst_render: Duration,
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
        let (sw, sh) = { let f = self.fb.lock().unwrap(); (f.w, f.h) };
        let layout = geom::layout(&self.guest, Rect::new(0, 0, sw, sh));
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
                        win.top.set_min_size(w, hh);
                        win.top.set_max_size(w, hh);
                        win.shm = None;
                        win.shadow = vec![0; (w * hh * 4) as usize];
                    }
                    if win.host.title != h.title { win.top.set_title(h.title.clone()); }
                    if resized || win.host.rect != h.rect || win.host.occluders != h.occluders {
                        win.dirty = Rect::new(0, 0, w, hh);
                    }
                    win.host = h;
                }
                None => {
                    log::debug!("window opened: {} ({}) {w}x{hh} at {},{}", h.title, h.app, h.rect.x, h.rect.y);
                    let surface = self.compositor.create_surface(qh, ());
                    let xdg = self.wm.get_xdg_surface(&surface, qh, h.key);
                    let top = xdg.get_toplevel(qh, h.key);
                    top.set_title(h.title.clone());
                    top.set_app_id(app_id(&h.app));
                    // min == max: Hyprland floats the window at the guest window's exact size.
                    top.set_min_size(w, hh);
                    top.set_max_size(w, hh);
                    surface.commit();
                    self.by_surface.insert(surface.id(), h.key);
                    self.wins.insert(h.key, Win {
                        surface, xdg, top, shadow: vec![0; (w * hh * 4) as usize], shm: None,
                        configured: false, frame_pending: false, dirty: Rect::new(0, 0, w, hh), host: h,
                    });
                }
            }
        }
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
        let keys: Vec<u64> = self.wins.keys().copied().collect();
        for k in keys {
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
        Some((w.host.rect.x + self.ptr_xy.0, w.host.rect.y + self.ptr_xy.1))
    }

    fn send_pointer(&self) {
        if let Some((x, y)) = self.pointer_to_guest() { self.rfb.pointer(self.buttons, x, y); }
    }
}

// ---------------------------------------------------------------- Wayland dispatch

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
            if w.host.key == geom::MENUBAR_KEY { return; }
            if let Some(ssh) = &s.ssh { ssh.activate(w.host.pid); }
            s.rfb.key(true, keys::LEFT_META);
            s.rfb.key(true, keys::KEY_W);
            s.rfb.key(false, keys::KEY_W);
            s.rfb.key(false, keys::LEFT_META);
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, (u64, usize)> for State {
    fn event(s: &mut Self, _: &wl_buffer::WlBuffer, e: wl_buffer::Event, d: &(u64, usize), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = e {
            if let Some(shm) = s.wins.get_mut(&d.0).and_then(|w| w.shm.as_mut()) { shm.busy[d.1] = false; }
            s.render(qh);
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
                s.ptr_xy = (surface_x as i32, surface_y as i32);
                // macOS draws its own cursor into the framebuffer: hide the host's.
                p.set_cursor(serial, None, 0, 0);
                s.send_pointer();
            }
            E::Leave { .. } => s.ptr_win = None,
            E::Motion { surface_x, surface_y, .. } => { s.ptr_xy = (surface_x as i32, surface_y as i32); s.send_pointer(); }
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
                let Some(q) = keys::qnum(key) else { return };
                let down = matches!(state, WEnum::Value(wl_keyboard::KeyState::Pressed));
                if down { if !s.pressed.contains(&q) { s.pressed.push(q); } } else { s.pressed.retain(|&p| p != q); }
                s.rfb.key(down, q);
            }
            // Focus left every macOS window: release what we pressed, or a modifier sticks in the guest.
            E::Leave { .. } => for q in std::mem::take(&mut s.pressed) { s.rfb.key(false, q); },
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
    let mut s = State {
        compositor: globals.bind(&qh, 4..=6, ())?,
        shm: globals.bind(&qh, 1..=1, ())?,
        wm: globals.bind(&qh, 1..=6, ())?,
        pointer: None, keyboard: None,
        wins: HashMap::new(), by_surface: HashMap::new(),
        fb: fb.clone(), rfb, ssh: o.ssh.clone(), geom, guest: Vec::new(),
        ptr_win: None, ptr_xy: (0, 0), buttons: 0, pressed: Vec::new(), commits: 0, worst_render: Duration::ZERO,
    };
    let _seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 1..=8, ()).ok();
    let (t0, mut tstat, mut last_updates, mut last_commits, mut dumped) = (Instant::now(), Instant::now(), 0u64, 0u64, false);
    loop {
        queue.dispatch_pending(&mut s)?;
        queue.flush()?;
        if let Some(guard) = queue.prepare_read() {
            use rustix::event::{PollFd, PollFlags, poll};
            let ts = rustix::event::Timespec { tv_sec: 0, tv_nsec: 250_000_000 };
            let (wl_ready, _) = {
                let wl_fd = guard.connection_fd();
                let mut fds = [PollFd::new(&wl_fd, PollFlags::IN), PollFd::new(&wake_rx, PollFlags::IN)];
                let _ = poll(&mut fds, Some(&ts));
                (fds[0].revents().contains(PollFlags::IN), fds[1].revents().contains(PollFlags::IN))
            };
            if wl_ready { guard.read()?; } else { drop(guard); }
        }
        let mut b = [0u8; 256];
        while std::io::Read::read(&mut &wake_rx, &mut b).is_ok_and(|n| n > 0) {}
        queue.dispatch_pending(&mut s)?;
        let update = s.geom.lock().unwrap().take();
        if let Some(g) = update { s.guest = g; s.apply_layout(&qh); }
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
            let line = format!("{} windows, {:.0} display updates/s, {:.0} commits/s, slowest frame copy {:.1} ms",
                s.wins.len(), (u - last_updates) as f64 / secs, (s.commits - last_commits) as f64 / secs, s.worst_render.as_secs_f64() * 1000.0);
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
