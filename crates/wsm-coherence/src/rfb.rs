//! Minimal RFB 3.8 client for QEMU's VNC server on the instance's Unix socket: raw encoding (the
//! fastest over a local socket, no decoder CPU), DesktopSize, and QEMU's extended key events
//! (scancodes, so the host keyboard layout never matters).
use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect { pub x: i32, pub y: i32, pub w: i32, pub h: i32 }

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self { Rect { x, y, w, h } }
    pub fn is_empty(&self) -> bool { self.w <= 0 || self.h <= 0 }
    pub fn right(&self) -> i32 { self.x + self.w }
    pub fn bottom(&self) -> i32 { self.y + self.h }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        Rect::new(x, y, self.right().min(o.right()) - x, self.bottom().min(o.bottom()) - y)
    }
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() { return *o; }
        if o.is_empty() { return *self; }
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Rect::new(x, y, self.right().max(o.right()) - x, self.bottom().max(o.bottom()) - y)
    }
    pub fn contains(&self, px: i32, py: i32) -> bool { px >= self.x && py >= self.y && px < self.right() && py < self.bottom() }
}

/// The guest framebuffer, 32 bpp XRGB little-endian (= wl_shm XRGB8888 in memory).
#[derive(Default)]
pub struct Fb {
    pub w: i32,
    pub h: i32,
    pub px: Vec<u8>,
    /// Regions changed since the renderer last took them.
    pub damage: Vec<Rect>,
    pub updates: u64,
}

impl Fb {
    fn resize(&mut self, w: i32, h: i32) {
        self.w = w;
        self.h = h;
        self.px = vec![0; (w * h * 4) as usize];
        self.damage = vec![Rect::new(0, 0, w, h)];
    }
}

pub struct Client {
    w: Arc<Mutex<UnixStream>>,
    /// No new update requests while set (GPU frames come another way: `gpu`); `owed` notes the one
    /// held back.
    paused: Arc<std::sync::atomic::AtomicBool>,
    owed: Arc<std::sync::atomic::AtomicBool>,
    fb: Arc<Mutex<Fb>>,
}

fn read_u16(s: &mut impl Read) -> Result<u16> { let mut b = [0; 2]; s.read_exact(&mut b)?; Ok(u16::from_be_bytes(b)) }
fn read_u32(s: &mut impl Read) -> Result<u32> { let mut b = [0; 4]; s.read_exact(&mut b)?; Ok(u32::from_be_bytes(b)) }
fn skip(s: &mut impl Read, n: u64) -> Result<()> { std::io::copy(&mut s.take(n), &mut std::io::sink())?; Ok(()) }

const ENC_RAW: i32 = 0;
const ENC_DESKTOP_SIZE: i32 = -223;
const ENC_QEMU_EXT_KEY: i32 = -258;

fn update_request(s: &mut UnixStream, incremental: bool, w: i32, h: i32) -> std::io::Result<()> {
    let mut m = vec![3u8, incremental as u8, 0, 0, 0, 0];
    m.extend((w as u16).to_be_bytes());
    m.extend((h as u16).to_be_bytes());
    s.write_all(&m)
}

impl Client {
    /// Handshake, then a reader thread that keeps `fb` current and calls `wake` after each update.
    pub fn connect(path: &Path, fb: Arc<Mutex<Fb>>, wake: impl Fn() + Send + 'static) -> Result<Client> {
        let mut s = UnixStream::connect(path).with_context(|| format!("connecting to {}", path.display()))?;
        let mut ver = [0u8; 12];
        s.read_exact(&mut ver)?;
        anyhow::ensure!(ver.starts_with(b"RFB 003."), "not an RFB server");
        s.write_all(b"RFB 003.008\n")?;
        let mut n = [0u8; 1];
        s.read_exact(&mut n)?;
        let mut types = vec![0u8; n[0] as usize];
        s.read_exact(&mut types)?;
        anyhow::ensure!(types.contains(&1), "server requires authentication (types {types:?})");
        s.write_all(&[1])?;
        anyhow::ensure!(read_u32(&mut s)? == 0, "security handshake failed");
        s.write_all(&[1])?; // ClientInit: shared
        let (w, h) = (read_u16(&mut s)? as i32, read_u16(&mut s)? as i32);
        skip(&mut s, 16)?; // server pixel format: replaced below
        let name_len = read_u32(&mut s)?;
        skip(&mut s, name_len as u64)?;
        // SetPixelFormat: 32 bpp, depth 24, little-endian, true colour, R<<16 G<<8 B.
        let mut m = vec![0u8, 0, 0, 0, 32, 24, 0, 1];
        m.extend(255u16.to_be_bytes()); m.extend(255u16.to_be_bytes()); m.extend(255u16.to_be_bytes());
        m.extend([16, 8, 0, 0, 0, 0]);
        s.write_all(&m)?;
        let encs = [ENC_RAW, ENC_DESKTOP_SIZE, ENC_QEMU_EXT_KEY];
        let mut m = vec![2u8, 0];
        m.extend((encs.len() as u16).to_be_bytes());
        for e in encs { m.extend(e.to_be_bytes()); }
        s.write_all(&m)?;
        fb.lock().unwrap().resize(w, h);
        update_request(&mut s, false, w, h)?;
        let writer = Arc::new(Mutex::new(s.try_clone()?));
        let w2 = writer.clone();
        let (paused, owed) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let (p2, o2, fb2) = (paused.clone(), owed.clone(), fb.clone());
        std::thread::spawn(move || {
            if let Err(e) = reader(s, fb2, w2, &p2, &o2, wake) {
                log::error!("display stream from QEMU ended: {e:#} (the VM stopped or was suspended)");
                log::logger().flush();
                eprintln!("wsm-coherence: display stream ended: {e:#}");
                std::process::exit(2);
            }
        });
        Ok(Client { w: writer, paused, owed, fb })
    }

    fn send(&self, m: &[u8]) { let _ = self.w.lock().unwrap().write_all(m); }

    /// Stop asking for frames (the GPU's come another way), or ask again: for the whole screen,
    /// since nothing of it was read meanwhile.
    pub fn set_paused(&self, on: bool) {
        use std::sync::atomic::Ordering;
        self.paused.store(on, Ordering::SeqCst);
        // Asked whether or not one was owed: a request racing the reader's check is harmless,
        // a lost one would leave the screen still.
        if !on {
            self.owed.store(false, Ordering::SeqCst);
            let (w, h) = { let f = self.fb.lock().unwrap(); (f.w, f.h) };
            let _ = update_request(&mut self.w.lock().unwrap(), false, w, h);
        }
    }

    /// Absolute pointer (QEMU routes it to the USB tablet). Mask bits: 0 left, 1 middle, 2 right,
    /// 3/4 wheel up/down, 5/6 wheel left/right.
    pub fn pointer(&self, mask: u8, x: i32, y: i32) {
        let mut m = vec![5u8, mask];
        m.extend((x.max(0) as u16).to_be_bytes());
        m.extend((y.max(0) as u16).to_be_bytes());
        self.send(&m);
    }

    /// QEMU extended key event: `qnum` is the XT scancode (0x80 bit = E0 prefix).
    pub fn key(&self, down: bool, qnum: u32) {
        let mut m = vec![255u8, 0];
        m.extend((down as u16).to_be_bytes());
        m.extend(0u32.to_be_bytes());
        m.extend(qnum.to_be_bytes());
        self.send(&m);
    }
}

fn reader(mut s: UnixStream, fb: Arc<Mutex<Fb>>, w: Arc<Mutex<UnixStream>>, paused: &std::sync::atomic::AtomicBool,
          owed: &std::sync::atomic::AtomicBool, wake: impl Fn()) -> Result<()> {
    let mut row = Vec::new();
    loop {
        let mut t = [0u8; 1];
        s.read_exact(&mut t)?;
        match t[0] {
            0 => {
                skip(&mut s, 1)?;
                let n = read_u16(&mut s)?;
                for _ in 0..n {
                    let (x, y, rw, rh) = (read_u16(&mut s)? as i32, read_u16(&mut s)? as i32, read_u16(&mut s)? as i32, read_u16(&mut s)? as i32);
                    let enc = read_u32(&mut s)? as i32;
                    match enc {
                        ENC_RAW => {
                            // Read the whole rect outside the lock, then copy rows in: the renderer
                            // never waits on socket IO.
                            row.resize((rw * rh * 4) as usize, 0);
                            s.read_exact(&mut row)?;
                            let mut f = fb.lock().unwrap();
                            let r = Rect::new(x, y, rw, rh).intersect(&Rect::new(0, 0, f.w, f.h));
                            if r.is_empty() { continue; }
                            let stride = f.w as usize * 4;
                            for j in 0..r.h as usize {
                                let src = &row[(j * rw as usize + (r.x - x) as usize) * 4..][..r.w as usize * 4];
                                let off = (r.y as usize + j) * stride + r.x as usize * 4;
                                f.px[off..off + r.w as usize * 4].copy_from_slice(src);
                            }
                            f.damage.push(r);
                        }
                        ENC_DESKTOP_SIZE => fb.lock().unwrap().resize(rw, rh),
                        ENC_QEMU_EXT_KEY => {}
                        e => bail!("unexpected encoding {e}"),
                    }
                }
                let (fw, fh) = { let mut f = fb.lock().unwrap(); f.updates += 1; (f.w, f.h) };
                wake();
                // Pipelined: ask for the next incremental update right away, unless paused.
                use std::sync::atomic::Ordering;
                if paused.load(Ordering::SeqCst) { owed.store(true, Ordering::SeqCst); } else { update_request(&mut w.lock().unwrap(), true, fw, fh)?; }
            }
            1 => { skip(&mut s, 3)?; let n = read_u16(&mut s)?; skip(&mut s, n as u64 * 6)?; }
            2 => {}
            3 => { skip(&mut s, 3)?; let n = read_u32(&mut s)?; skip(&mut s, n as u64)?; }
            t => bail!("unexpected server message {t}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_math() {
        let a = Rect::new(0, 0, 10, 10);
        assert_eq!(a.intersect(&Rect::new(5, 5, 10, 10)), Rect::new(5, 5, 5, 5));
        assert!(a.intersect(&Rect::new(20, 0, 5, 5)).is_empty());
        assert_eq!(a.union(&Rect::new(5, 5, 10, 10)), Rect::new(0, 0, 15, 15));
        assert_eq!(Rect::default().union(&a), a);
    }
}
