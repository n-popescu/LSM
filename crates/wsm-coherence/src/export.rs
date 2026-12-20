//! Linux window -> macOS: capture one Hyprland window (even on a workspace you aren't looking at)
//! with hyprland-toplevel-export, JPEG-encode it, and serve it as an MJPEG page on loopback. macOS
//! shows it in a real macOS window with the WSM Bridge app (`wsmbridge view`; Safari opens the page
//! when the bridge isn't installed), at 10.0.2.2 (QEMU's user network maps that to the host's
//! 127.0.0.1). Resizing or closing that window resizes or closes the Linux one. Keys typed in it come back and go to the Linux window via `hyprctl sendshortcut`,
//! with Cmd mapped to Ctrl so Cmd+C / Cmd+V do what a Mac user expects.
use anyhow::{Context, Result, bail};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};

#[allow(dead_code, non_camel_case_types, non_upper_case_globals, unused_imports, clippy::all)]
pub mod proto {
    use wayland_client;
    use wayland_client::protocol::*;
    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/hyprland-toplevel-export-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/hyprland-toplevel-export-v1.xml");
}
use proto::hyprland_toplevel_export_frame_v1 as frame_v1;
use proto::hyprland_toplevel_export_manager_v1 as manager_v1;

/// The latest JPEG frame, with a sequence number HTTP streams wait on.
#[derive(Default)]
pub struct Latest { pub seq: u64, pub jpeg: Arc<Vec<u8>>, pub w: u32, pub h: u32 }
pub type Shared = Arc<(Mutex<Latest>, Condvar)>;

pub fn publish(shared: &Shared, jpeg: Vec<u8>, w: u32, h: u32) {
    let (m, cv) = &**shared;
    let mut l = m.lock().unwrap();
    l.seq += 1;
    l.jpeg = Arc::new(jpeg);
    (l.w, l.h) = (w, h);
    cv.notify_all();
}

/// 32-bit shm pixels to JPEG. `bgr_order`: memory is B,G,R,x (XRGB/ARGB8888) rather than R,G,B,x.
pub fn encode(px: &[u8], w: u32, h: u32, stride: u32, bgr_order: bool, quality: u8) -> Result<Vec<u8>> {
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h as usize {
        let row = &px[y * stride as usize..][..w as usize * 4];
        for p in row.as_chunks::<4>().0 {
            if bgr_order { rgb.extend([p[2], p[1], p[0]]); } else { rgb.extend([p[0], p[1], p[2]]); }
        }
    }
    let mut out = Vec::with_capacity(rgb.len() / 8);
    jpeg_encoder::Encoder::new(&mut out, quality).encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb)?;
    Ok(out)
}

// ---------------------------------------------------------------- capture

#[derive(Default)]
struct Frame { format: Option<wl_shm::Format>, w: u32, h: u32, stride: u32, buffer_done: bool, ready: bool, failed: bool }

struct Cap {
    shm: wl_shm::WlShm,
    mgr: manager_v1::HyprlandToplevelExportManagerV1,
    frame: Frame,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Cap {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
delegate_noop!(Cap: ignore wl_shm::WlShm);
delegate_noop!(Cap: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Cap: ignore wl_buffer::WlBuffer);
delegate_noop!(Cap: ignore manager_v1::HyprlandToplevelExportManagerV1);

impl Dispatch<frame_v1::HyprlandToplevelExportFrameV1, ()> for Cap {
    fn event(s: &mut Self, _: &frame_v1::HyprlandToplevelExportFrameV1, e: frame_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            frame_v1::Event::Buffer { format: WEnum::Value(f), width, height, stride } => {
                if s.frame.format.is_none() { s.frame.format = Some(f); s.frame.w = width; s.frame.h = height; s.frame.stride = stride; }
            }
            frame_v1::Event::BufferDone => s.frame.buffer_done = true,
            frame_v1::Event::Ready { .. } => s.frame.ready = true,
            frame_v1::Event::Failed => s.frame.failed = true,
            _ => {}
        }
    }
}

struct Pool { fd: OwnedFd, ptr: *mut u8, len: usize, pool: wl_shm_pool::WlShmPool }

impl Drop for Pool {
    fn drop(&mut self) {
        self.pool.destroy();
        unsafe { let _ = rustix::mm::munmap(self.ptr.cast(), self.len); }
        let _ = &self.fd;
    }
}

/// Capture `handle` (window address & 0xffffffff) repeatedly at up to `fps`, publishing JPEGs.
pub fn capture_loop(handle: u32, fps: u32, quality: u8, shared: Shared) -> Result<()> {
    let conn = Connection::connect_to_env().context("no Wayland display")?;
    let (globals, mut q) = registry_queue_init::<Cap>(&conn)?;
    let qh = q.handle();
    let mut cap = Cap {
        shm: globals.bind(&qh, 1..=1, ())?,
        mgr: globals.bind(&qh, 1..=1, ()).context("compositor lacks hyprland_toplevel_export_manager_v1 (Hyprland only)")?,
        frame: Frame::default(),
    };
    let period = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
    let mut pool: Option<Pool> = None;
    let mut failures = 0;
    loop {
        let t = Instant::now();
        cap.frame = Frame::default();
        let fr = cap.mgr.capture_toplevel(0, handle, &qh, ());
        while !(cap.frame.buffer_done || cap.frame.failed) { q.blocking_dispatch(&mut cap)?; }
        if cap.frame.failed || cap.frame.format.is_none() {
            fr.destroy();
            failures += 1;
            if failures == 5 { log::warn!("window capture failing ({failures} in a row)"); }
            if failures > 50 { bail!("window capture keeps failing (window closed?)"); }
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let (w, h, stride, fmt) = (cap.frame.w, cap.frame.h, cap.frame.stride, cap.frame.format.unwrap());
        let len = (stride * h) as usize;
        if pool.as_ref().is_none_or(|p| p.len != len) {
            drop(pool.take());
            let fd = rustix::fs::memfd_create("wsm-export", rustix::fs::MemfdFlags::CLOEXEC)?;
            rustix::fs::ftruncate(&fd, len as u64)?;
            let ptr = unsafe { rustix::mm::mmap(std::ptr::null_mut(), len, rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE, rustix::mm::MapFlags::SHARED, &fd, 0)? } as *mut u8;
            let p = cap.shm.create_pool(fd.as_fd(), len as i32, &qh, ());
            pool = Some(Pool { fd, ptr, len, pool: p });
        }
        let p = pool.as_ref().unwrap();
        let buf = p.pool.create_buffer(0, w as i32, h as i32, stride as i32, fmt, &qh, ());
        fr.copy(&buf, 1);
        while !(cap.frame.ready || cap.frame.failed) { q.blocking_dispatch(&mut cap)?; }
        if cap.frame.ready {
            failures = 0;
            let px = unsafe { std::slice::from_raw_parts(p.ptr, len) };
            let bgr = matches!(fmt, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888);
            publish(&shared, encode(px, w, h, stride, bgr, quality)?, w, h);
        }
        buf.destroy();
        fr.destroy();
        if let Some(rest) = period.checked_sub(t.elapsed()) { std::thread::sleep(rest); }
    }
}

// ---------------------------------------------------------------- HTTP (loopback only)

const PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>TITLE</title>
<style>html,body{margin:0;height:100%;background:#000}img{width:100%;height:100%;object-fit:contain;display:block}</style></head>
<body><img src="stream" alt="">
<script>
document.addEventListener('keydown', function (e) {
  e.preventDefault();
  fetch('key', {method: 'POST', body: JSON.stringify({key: e.key, code: e.code, ctrl: e.ctrlKey, alt: e.altKey, shift: e.shiftKey, meta: e.metaKey})});
});
</script></body></html>"#;

/// Browser key -> (xkb keysym name, needs shift). Mac Cmd becomes Ctrl (see module docs).
pub fn keysym(key: &str) -> Option<(String, bool)> {
    let named = match key {
        "Enter" => "Return", "Backspace" => "BackSpace", "Tab" => "Tab", "Escape" => "Escape", " " => "space",
        "ArrowLeft" => "Left", "ArrowRight" => "Right", "ArrowUp" => "Up", "ArrowDown" => "Down",
        "Delete" => "Delete", "Home" => "Home", "End" => "End", "PageUp" => "Prior", "PageDown" => "Next",
        "." => "period", "," => "comma", "/" => "slash", "-" => "minus", "=" => "equal", ";" => "semicolon",
        "'" => "apostrophe", "[" => "bracketleft", "]" => "bracketright", "\\" => "backslash", "`" => "grave",
        "!" => "exclam", "@" => "at", "#" => "numbersign", "$" => "dollar", "%" => "percent", "^" => "asciicircum",
        "&" => "ampersand", "*" => "asterisk", "(" => "parenleft", ")" => "parenright", "_" => "underscore",
        "+" => "plus", ":" => "colon", "\"" => "quotedbl", "<" => "less", ">" => "greater", "?" => "question",
        "{" => "braceleft", "}" => "braceright", "|" => "bar", "~" => "asciitilde",
        k if k.len() > 1 && k.starts_with('F') && k[1..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n)) => k,
        _ => "",
    };
    if !named.is_empty() { return Some((named.to_string(), false)); }
    let mut c = key.chars();
    let (Some(ch), None) = (c.next(), c.next()) else { return None };
    if ch.is_ascii_uppercase() { return Some((ch.to_ascii_lowercase().to_string(), true)); }
    ch.is_ascii_alphanumeric().then(|| (ch.to_string(), false))
}

/// The Hyprland side of a viewer's resize or close.
fn window_op(addr: &str, op: &str, body: &str) {
    let Some(args) = window_op_args(addr, op, body) else { return };
    log::info!("viewer: hyprctl {}", args.join(" "));
    let _ = std::process::Command::new("hyprctl").args(&args).output();
}

pub fn window_op_args(addr: &str, op: &str, body: &str) -> Option<Vec<String>> {
    match op {
        "/close" => Some(vec!["dispatch".into(), "closewindow".into(), format!("address:{addr}")]),
        "/resize" => {
            let v: serde_json::Value = serde_json::from_str(body).ok()?;
            let (w, h) = (v["w"].as_u64()?.clamp(50, 16384), v["h"].as_u64()?.clamp(50, 16384));
            Some(vec!["dispatch".into(), "resizewindowpixel".into(), format!("exact {w} {h},address:{addr}")])
        }
        _ => None,
    }
}

fn send_key(addr: &str, body: &str) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else { return };
    let key = v["key"].as_str().unwrap_or("");
    if matches!(key, "Shift" | "Control" | "Alt" | "Meta" | "CapsLock") { return; }
    let Some((sym, shift)) = keysym(key) else { return };
    let mut mods = Vec::new();
    if v["ctrl"].as_bool() == Some(true) || v["meta"].as_bool() == Some(true) { mods.push("CTRL"); }
    if v["alt"].as_bool() == Some(true) { mods.push("ALT"); }
    // Hyprland maps the keysym to its physical key, so a shifted character ("exclam", "A") needs SHIFT
    // held exactly when the browser saw Shift.
    if shift || v["shift"].as_bool() == Some(true) { mods.push("SHIFT"); }
    let arg = format!("{},{},address:{addr}", mods.join(" "), sym);
    let _ = std::process::Command::new("hyprctl").args(["dispatch", "sendshortcut", &arg]).output();
}

fn handle(mut s: TcpStream, token: &str, title: &str, addr: &str, shared: Shared) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut r = BufReader::new(s.try_clone()?);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 || h == "\r\n" { break; }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") { len = v.trim().parse().unwrap_or(0); }
    }
    let Some(rest) = path.strip_prefix('/').and_then(|p| p.strip_prefix(token)) else {
        s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Ok(());
    };
    match (method, rest) {
        ("GET", "/") => {
            let t = title.replace(['<', '>', '&'], "");
            let body = PAGE.replace("TITLE", &t);
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
        }
        ("GET", "/stream") => {
            s.set_nodelay(true)?;
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=wsmframe\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
            let (m, cv) = &*shared;
            let mut seen = 0;
            loop {
                let jpeg = {
                    let mut l = m.lock().unwrap();
                    while l.seq == seen { l = cv.wait_timeout(l, Duration::from_secs(5)).unwrap().0; }
                    seen = l.seq;
                    l.jpeg.clone()
                };
                write!(s, "--wsmframe\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len())?;
                s.write_all(&jpeg)?;
                s.write_all(b"\r\n")?;
            }
        }
        ("POST", "/key") => {
            let mut body = vec![0u8; len.min(4096)];
            r.read_exact(&mut body)?;
            send_key(addr, &String::from_utf8_lossy(&body));
            s.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
        }
        // From the native viewer (WSM Bridge): the macOS window was resized or closed.
        ("POST", "/resize") | ("POST", "/close") => {
            let mut body = vec![0u8; len.min(4096)];
            r.read_exact(&mut body)?;
            window_op(addr, rest, &String::from_utf8_lossy(&body));
            s.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
        }
        _ => s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?,
    }
    Ok(())
}

/// Serve on 127.0.0.1 (random port). Returns the port; serves forever on a thread.
pub fn serve(token: String, title: String, addr: String, shared: Shared) -> Result<u16> {
    let l = TcpListener::bind("127.0.0.1:0")?;
    let port = l.local_addr()?.port();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let (t, ti, a, sh) = (token.clone(), title.clone(), addr.clone(), shared.clone());
            std::thread::spawn(move || { let _ = handle(c, &t, &ti, &a, sh); });
        }
    });
    Ok(port)
}

/// 128 random bits from the kernel, hex.
pub fn token() -> Result<String> {
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_resize_and_close() {
        assert_eq!(window_op_args("0xab", "/close", "{}").unwrap(), ["dispatch", "closewindow", "address:0xab"]);
        assert_eq!(window_op_args("0xab", "/resize", r#"{"w":800,"h":600}"#).unwrap()[2], "exact 800 600,address:0xab");
        assert_eq!(window_op_args("0xab", "/resize", r#"{"w":1,"h":99999}"#).unwrap()[2], "exact 50 16384,address:0xab");
        assert!(window_op_args("0xab", "/resize", "nope").is_none());
    }

    #[test]
    fn keys_map_to_keysyms() {
        assert_eq!(keysym("a"), Some(("a".into(), false)));
        assert_eq!(keysym("A"), Some(("a".into(), true)));
        assert_eq!(keysym("Enter"), Some(("Return".into(), false)));
        assert_eq!(keysym("!"), Some(("exclam".into(), false)));
        assert_eq!(keysym("F5"), Some(("F5".into(), false)));
        assert_eq!(keysym("Dead"), None);
    }

    #[test]
    fn encodes_a_valid_jpeg() {
        let (w, h) = (64u32, 32u32);
        let px: Vec<u8> = (0..w * h).flat_map(|i| [(i % 256) as u8, 128, 255, 0]).collect();
        let j = encode(&px, w, h, w * 4, true, 80).unwrap();
        assert_eq!(&j[..2], &[0xFF, 0xD8]);
        assert_eq!(&j[j.len() - 2..], &[0xFF, 0xD9]);
    }
}
