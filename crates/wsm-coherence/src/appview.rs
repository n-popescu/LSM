//! `--app-view`: the app host's windows as Hyprland windows (Linux mode), the twin of
//! `wsmbridge apps` in macOS. One xdg_toplevel per contained window, filled with its frames (raw
//! BGRX over the host's Unix socket: no encoding on the same machine); the pointer, keys, the
//! size Hyprland gives it and its close go back to the app. Hyprland tiles, floats, moves and
//! focuses them like any other window.

use crate::appwire::{self, Msg, FMT_BGRX};
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// Writes to the app host (shared by the Wayland thread; the reader only reads).
type Out = Arc<Mutex<UnixStream>>;

fn send(out: &Out, m: &Msg) {
    let mut s = out.lock().unwrap();
    let _ = appwire::write(&mut *s, m).and_then(|_| Ok(s.flush()?));
}

/// One shm buffer the size of a frame.
struct Buf { buf: wl_buffer::WlBuffer, ptr: *mut u8, len: usize, busy: bool, _fd: OwnedFd, w: u32, h: u32 }

impl Drop for Buf {
    fn drop(&mut self) {
        self.buf.destroy();
        // SAFETY: mapped below with this length; the compositor has released or will not read it.
        unsafe { let _ = rustix::mm::munmap(self.ptr.cast(), self.len); }
    }
}

struct Win {
    surface: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    top: xdg_toplevel::XdgToplevel,
    configured: bool,
    /// The size Hyprland last asked for (0: the app's choice).
    asked: (i32, i32),
    /// The size sent to the app host last.
    sent: (u32, u32),
    bufs: Vec<Buf>,
    /// A frame that found both buffers busy: shown when one comes back.
    pending: Option<(u32, u32, Vec<u8>)>,
    /// Whether the host has a NEXT from us it has not answered.
    asking: bool,
}

struct St {
    out: Out,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    wm: xdg_wm_base::XdgWmBase,
    wins: HashMap<u32, Win>,
    by_surface: HashMap<wayland_client::backend::ObjectId, u32>,
    pointer_on: Option<u32>,
    keyboard_on: Option<u32>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
}

impl St {
    fn next(&mut self, id: u32) {
        if let Some(w) = self.wins.get_mut(&id) && !w.asking {
            w.asking = true;
            send(&self.out, &Msg::Next { id });
        }
    }

    fn window(&mut self, id: u32, w: u32, h: u32, title: &str, app_id: &str, qh: &QueueHandle<St>) {
        if let Some(win) = self.wins.get_mut(&id) {
            win.top.set_title(title.to_string());
            win.sent = (w, h);
            return;
        }
        let surface = self.compositor.create_surface(qh, ());
        let xdg = self.wm.get_xdg_surface(&surface, qh, id);
        let top = xdg.get_toplevel(qh, id);
        top.set_title(if title.is_empty() { app_id.to_string() } else { title.to_string() });
        top.set_app_id(app_id.to_string());
        surface.commit();
        self.by_surface.insert(surface.id(), id);
        self.wins.insert(id, Win { surface, xdg, top, configured: false, asked: (0, 0), sent: (w, h), bufs: Vec::new(), pending: None, asking: false });
        log::info!("app view: window {id} '{title}' ({app_id}) {w}x{h}");
    }

    fn gone(&mut self, id: u32) {
        if let Some(w) = self.wins.remove(&id) {
            self.by_surface.remove(&w.surface.id());
            drop(w.bufs);
            w.top.destroy();
            w.xdg.destroy();
            w.surface.destroy();
            if self.pointer_on == Some(id) { self.pointer_on = None; }
            if self.keyboard_on == Some(id) { self.keyboard_on = None; }
        }
    }

    fn frame(&mut self, id: u32, w: u32, h: u32, px: Vec<u8>, qh: &QueueHandle<St>) {
        let Some(win) = self.wins.get_mut(&id) else { return };
        win.asking = false;
        if !win.configured { win.pending = Some((w, h, px)); return; }
        win.bufs.retain(|b| b.busy || (b.w, b.h) == (w, h));
        let idx = match win.bufs.iter().position(|b| !b.busy && (b.w, b.h) == (w, h)) {
            Some(i) => i,
            None if win.bufs.len() < 3 => match new_buf(&self.shm, w, h, qh, id) {
                Ok(b) => { win.bufs.push(b); win.bufs.len() - 1 }
                Err(e) => { log::warn!("app view: {e:#}"); return; }
            },
            None => { win.pending = Some((w, h, px)); return; }
        };
        let b = &mut win.bufs[idx];
        // SAFETY: our own mapping of `len` bytes, not in use by the compositor (not busy).
        unsafe { std::ptr::copy_nonoverlapping(px.as_ptr(), b.ptr, px.len().min(b.len)); }
        b.busy = true;
        win.surface.attach(Some(&b.buf), 0, 0);
        win.surface.damage_buffer(0, 0, w as i32, h as i32);
        win.surface.commit();
        self.next(id);
    }

    fn input(&self, m: Msg) { send(&self.out, &m); }
}

fn new_buf(shm: &wl_shm::WlShm, w: u32, h: u32, qh: &QueueHandle<St>, id: u32) -> Result<Buf> {
    let len = (w * h * 4) as usize;
    let fd = rustix::fs::memfd_create("wsm-appview", rustix::fs::MemfdFlags::CLOEXEC)?;
    rustix::fs::ftruncate(&fd, len as u64)?;
    // SAFETY: a fresh shared mapping of a memfd of this length.
    let ptr = unsafe { rustix::mm::mmap(std::ptr::null_mut(), len, rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE, rustix::mm::MapFlags::SHARED, &fd, 0)? } as *mut u8;
    let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
    let buf = pool.create_buffer(0, w as i32, h as i32, (w * 4) as i32, wl_shm::Format::Xrgb8888, qh, id);
    pool.destroy();
    Ok(Buf { buf, ptr, len, busy: false, _fd: fd, w, h })
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for St {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
delegate_noop!(St: ignore wl_compositor::WlCompositor);
delegate_noop!(St: ignore wl_shm::WlShm);
delegate_noop!(St: ignore wl_shm_pool::WlShmPool);
delegate_noop!(St: ignore wl_surface::WlSurface);

impl Dispatch<wl_buffer::WlBuffer, u32> for St {
    fn event(s: &mut Self, b: &wl_buffer::WlBuffer, e: wl_buffer::Event, id: &u32, _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = e {
            let pending = {
                let Some(w) = s.wins.get_mut(id) else { return };
                if let Some(x) = w.bufs.iter_mut().find(|x| &x.buf == b) { x.busy = false; }
                w.pending.take()
            };
            if let Some((fw, fh, px)) = pending { s.frame(*id, fw, fh, px, qh); }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for St {
    fn event(_: &mut Self, wm: &xdg_wm_base::XdgWmBase, e: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = e { wm.pong(serial); }
    }
}

impl Dispatch<xdg_surface::XdgSurface, u32> for St {
    fn event(s: &mut Self, xs: &xdg_surface::XdgSurface, e: xdg_surface::Event, id: &u32, _: &Connection, qh: &QueueHandle<Self>) {
        let xdg_surface::Event::Configure { serial } = e else { return };
        xs.ack_configure(serial);
        let id = *id;
        let (first, pending) = {
            let Some(w) = s.wins.get_mut(&id) else { return };
            let first = !w.configured;
            w.configured = true;
            // Hyprland gave it a size (tiled, or resized by the person): the app takes it.
            let (aw, ah) = w.asked;
            if aw > 0 && ah > 0 && (aw as u32, ah as u32) != w.sent {
                w.sent = (aw as u32, ah as u32);
                send(&s.out, &Msg::Resize { id, w: aw as u32, h: ah as u32 });
            }
            (first, w.pending.take())
        };
        if let Some((fw, fh, px)) = pending { s.frame(id, fw, fh, px, qh); }
        if first { s.next(id); }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, u32> for St {
    fn event(s: &mut Self, _: &xdg_toplevel::XdgToplevel, e: xdg_toplevel::Event, id: &u32, _: &Connection, _: &QueueHandle<Self>) {
        match e {
            xdg_toplevel::Event::Configure { width, height, .. } => { if let Some(w) = s.wins.get_mut(id) { w.asked = (width, height); } }
            // The app decides (it may ask to save); its window going away closes this one.
            xdg_toplevel::Event::Close => s.input(Msg::Close { id: *id }),
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for St {
    fn event(s: &mut Self, seat: &wl_seat::WlSeat, e: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(c) } = e {
            if c.contains(wl_seat::Capability::Pointer) && s.pointer.is_none() { s.pointer = Some(seat.get_pointer(qh, ())); }
            if c.contains(wl_seat::Capability::Keyboard) && s.keyboard.is_none() { s.keyboard = Some(seat.get_keyboard(qh, ())); }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for St {
    fn event(s: &mut Self, _: &wl_pointer::WlPointer, e: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_pointer::Event as E;
        match e {
            E::Enter { surface, surface_x, surface_y, .. } => {
                s.pointer_on = s.by_surface.get(&surface.id()).copied();
                if let Some(id) = s.pointer_on { s.input(Msg::Pointer { id, x: surface_x as f32, y: surface_y as f32 }); }
            }
            E::Leave { .. } => s.pointer_on = None,
            E::Motion { surface_x, surface_y, .. } => {
                if let Some(id) = s.pointer_on { s.input(Msg::Pointer { id, x: surface_x as f32, y: surface_y as f32 }); }
            }
            E::Button { button, state, .. } => {
                if let Some(id) = s.pointer_on {
                    s.input(Msg::Button { id, button, pressed: matches!(state, WEnum::Value(wl_pointer::ButtonState::Pressed)) });
                }
            }
            E::Axis { axis, value, .. } => {
                let Some(id) = s.pointer_on else { return };
                let v = value as f32;
                match axis {
                    WEnum::Value(wl_pointer::Axis::VerticalScroll) => s.input(Msg::Scroll { id, dx: 0.0, dy: v, discrete: false }),
                    WEnum::Value(wl_pointer::Axis::HorizontalScroll) => s.input(Msg::Scroll { id, dx: v, dy: 0.0, discrete: false }),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for St {
    fn event(s: &mut Self, _: &wl_keyboard::WlKeyboard, e: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_keyboard::Event as E;
        match e {
            E::Enter { surface, .. } => {
                s.keyboard_on = s.by_surface.get(&surface.id()).copied();
                if let Some(id) = s.keyboard_on { s.input(Msg::Focus { id }); }
            }
            E::Leave { .. } => {
                if let Some(id) = s.keyboard_on.take() { s.input(Msg::Release { id }); }
            }
            // Hyprland's key codes are evdev's, as the wire's: the app host types them with the
            // same layout.
            E::Key { key, state, .. } => {
                if let Some(id) = s.keyboard_on {
                    s.input(Msg::Key { id, code: key, pressed: matches!(state, WEnum::Value(wl_keyboard::KeyState::Pressed)) });
                }
            }
            _ => {}
        }
    }
}

pub fn run() -> Result<()> {
    let info: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(crate::apphost::dir().join("apphost.json"))
        .context("no app host running (wsm-coherence --app-host)")?)?;
    let sock = info["socket"].as_str().context("apphost.json has no socket")?;
    let token = info["token"].as_str().context("apphost.json has no token")?.to_string();
    let stream = UnixStream::connect(sock).with_context(|| format!("connecting to the app host at {sock}"))?;
    let mut reader = stream.try_clone()?;
    let out: Out = Arc::new(Mutex::new(stream));
    send(&out, &Msg::Hello { token, formats: FMT_BGRX, quality: 0 });

    let conn = Connection::connect_to_env().context("no Wayland display")?;
    let (globals, mut q) = registry_queue_init::<St>(&conn)?;
    let qh = q.handle();
    let _seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ())?;
    let mut st = St {
        out: out.clone(),
        compositor: globals.bind(&qh, 4..=6, ())?,
        shm: globals.bind(&qh, 1..=1, ())?,
        wm: globals.bind(&qh, 1..=5, ())?,
        wins: HashMap::new(), by_surface: HashMap::new(), pointer_on: None, keyboard_on: None, pointer: None, keyboard: None,
    };

    // The host's messages come in on their own thread and wake the Wayland loop through a pipe.
    let (rd, wr) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)?;
    let (tx, rx) = mpsc::channel::<Msg>();
    std::thread::Builder::new().name("appview-in".into()).spawn(move || {
        loop {
            let m = match appwire::read(&mut reader) { Ok(m) => m, Err(e) => { log::info!("app view: the app host went away ({e:#})"); break; } };
            if tx.send(m).is_err() { break; }
            let _ = rustix::io::write(&wr, &[1]);
        }
        drop(tx);
        let _ = rustix::io::write(&wr, &[1]);
    })?;
    log::info!("app view: showing the app host's windows on this display");
    loop {
        conn.flush()?;
        if let Some(guard) = q.prepare_read() {
            let wl = guard.connection_fd();
            let mut fds = [rustix::event::PollFd::new(&wl, rustix::event::PollFlags::IN), rustix::event::PollFd::new(&rd, rustix::event::PollFlags::IN)];
            let _ = rustix::event::poll(&mut fds, None);
            if fds[0].revents().contains(rustix::event::PollFlags::IN) { guard.read()?; } else { drop(guard); }
        }
        q.dispatch_pending(&mut st)?;
        let mut b = [0u8; 256];
        while matches!(rustix::io::read(&rd, &mut b), Ok(n) if n > 0) {}
        loop {
            match rx.try_recv() {
                Ok(Msg::Window { id, w, h, title, app_id }) => st.window(id, w, h, &title, &app_id, &qh),
                Ok(Msg::Frame { id, w, h, format: FMT_BGRX, data }) if data.len() as u64 == w as u64 * h as u64 * 4 => st.frame(id, w, h, data, &qh),
                Ok(Msg::Gone { id }) => st.gone(id),
                Ok(m) => log::debug!("app view: unexpected {m:?}"),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => bail!("the app host went away"),
            }
        }
    }
}
