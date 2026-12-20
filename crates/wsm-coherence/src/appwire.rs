//! The app host's wire (`apphost.rs` serves it, `appview.rs` and `wsmbridge apps` speak it):
//! Linux windows living in wsm's headless app compositor, shown elsewhere as windows of their own
//! (macOS windows in macOS mode, Hyprland windows in Linux mode) with the input going back.
//!
//! One stream (TCP from the guest, a Unix socket on the host). Every message is a little-endian
//! `u32` length (of what follows), a `u8` kind, then the kind's fields; strings are a `u32` length
//! and UTF-8. The client speaks first: `HELLO` with the token and the frame formats it takes.
//!
//! Server to client:
//! - `WINDOW` (1): id `u32`, width, height (`u32`, pixels), title, app id. New, or changed.
//! - `FRAME` (2): id, width, height, format `u8` (`FMT_JPEG`, `FMT_BGRX`: rows of 4 bytes a pixel,
//!   no padding), then the bytes. Only once the client said `NEXT` for the window since the last.
//! - `GONE` (3): id. The window closed.
//!
//! Client to server:
//! - `HELLO` (64): token, formats `u8` (bit 0 JPEG, bit 1 BGRX), JPEG quality `u8`.
//! - `NEXT` (65): id. Ready for the window's next frame (flow control: one in flight a window).
//! - `POINTER` (66): id, x, y (`f32`, the window's pixels).
//! - `BUTTON` (67): id, button `u32` (Linux input code: 0x110 left, 0x111 right, 0x112 middle),
//!   pressed `u8`.
//! - `SCROLL` (68): id, dx, dy (`f32`, pixels; positive y scrolls down), discrete `u8`.
//! - `KEY` (69): id, Linux key code `u32` (evdev, `KEY_A` = 30), pressed `u8`.
//! - `RESIZE` (70): id, width, height. The person sized the window there.
//! - `CLOSE` (71): id. The window's close button.
//! - `FOCUS` (72): id. The window took the keyboard.
//! - `RELEASE` (73): id. Keys and buttons held go up (the window lost focus mid-press).

use anyhow::{bail, Context, Result};
use std::io::{Read, Write};

pub const FMT_JPEG: u8 = 1;
pub const FMT_BGRX: u8 = 2;

#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Window { id: u32, w: u32, h: u32, title: String, app_id: String },
    Frame { id: u32, w: u32, h: u32, format: u8, data: Vec<u8> },
    Gone { id: u32 },
    Hello { token: String, formats: u8, quality: u8 },
    Next { id: u32 },
    Pointer { id: u32, x: f32, y: f32 },
    Button { id: u32, button: u32, pressed: bool },
    Scroll { id: u32, dx: f32, dy: f32, discrete: bool },
    Key { id: u32, code: u32, pressed: bool },
    Resize { id: u32, w: u32, h: u32 },
    Close { id: u32 },
    Focus { id: u32 },
    Release { id: u32 },
}

/// Biggest message taken: a 8K BGRX frame and some.
const MAX: usize = 7680 * 4320 * 4 + 64;

struct W(Vec<u8>);
impl W {
    fn u8(&mut self, v: u8) -> &mut Self { self.0.push(v); self }
    fn u32(&mut self, v: u32) -> &mut Self { self.0.extend(v.to_le_bytes()); self }
    fn f32(&mut self, v: f32) -> &mut Self { self.0.extend(v.to_le_bytes()); self }
    fn s(&mut self, v: &str) -> &mut Self { self.u32(v.len() as u32); self.0.extend(v.as_bytes()); self }
}

struct R<'a>(&'a [u8]);
impl R<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        if self.0.len() < n { bail!("a message cut short"); }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8> { Ok(self.take(1)?[0]) }
    fn u32(&mut self) -> Result<u32> { Ok(u32::from_le_bytes(self.take(4)?.try_into()?)) }
    fn f32(&mut self) -> Result<f32> { Ok(f32::from_le_bytes(self.take(4)?.try_into()?)) }
    fn s(&mut self) -> Result<String> { let n = self.u32()? as usize; Ok(String::from_utf8_lossy(self.take(n)?).into_owned()) }
}

impl Msg {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = W(vec![0; 4]);
        match self {
            Msg::Window { id, w: ww, h, title, app_id } => { w.u8(1).u32(*id).u32(*ww).u32(*h).s(title).s(app_id); }
            Msg::Frame { id, w: ww, h, format, data } => { w.u8(2).u32(*id).u32(*ww).u32(*h).u8(*format); w.0.extend(data); }
            Msg::Gone { id } => { w.u8(3).u32(*id); }
            Msg::Hello { token, formats, quality } => { w.u8(64).s(token).u8(*formats).u8(*quality); }
            Msg::Next { id } => { w.u8(65).u32(*id); }
            Msg::Pointer { id, x, y } => { w.u8(66).u32(*id).f32(*x).f32(*y); }
            Msg::Button { id, button, pressed } => { w.u8(67).u32(*id).u32(*button).u8(*pressed as u8); }
            Msg::Scroll { id, dx, dy, discrete } => { w.u8(68).u32(*id).f32(*dx).f32(*dy).u8(*discrete as u8); }
            Msg::Key { id, code, pressed } => { w.u8(69).u32(*id).u32(*code).u8(*pressed as u8); }
            Msg::Resize { id, w: ww, h } => { w.u8(70).u32(*id).u32(*ww).u32(*h); }
            Msg::Close { id } => { w.u8(71).u32(*id); }
            Msg::Focus { id } => { w.u8(72).u32(*id); }
            Msg::Release { id } => { w.u8(73).u32(*id); }
        }
        let n = (w.0.len() - 4) as u32;
        w.0[..4].copy_from_slice(&n.to_le_bytes());
        w.0
    }

    pub fn decode(b: &[u8]) -> Result<Msg> {
        let mut r = R(b);
        Ok(match r.u8()? {
            1 => Msg::Window { id: r.u32()?, w: r.u32()?, h: r.u32()?, title: r.s()?, app_id: r.s()? },
            2 => { let (id, w, h, format) = (r.u32()?, r.u32()?, r.u32()?, r.u8()?); Msg::Frame { id, w, h, format, data: r.0.to_vec() } }
            3 => Msg::Gone { id: r.u32()? },
            64 => Msg::Hello { token: r.s()?, formats: r.u8()?, quality: r.u8()? },
            65 => Msg::Next { id: r.u32()? },
            66 => Msg::Pointer { id: r.u32()?, x: r.f32()?, y: r.f32()? },
            67 => Msg::Button { id: r.u32()?, button: r.u32()?, pressed: r.u8()? != 0 },
            68 => Msg::Scroll { id: r.u32()?, dx: r.f32()?, dy: r.f32()?, discrete: r.u8()? != 0 },
            69 => Msg::Key { id: r.u32()?, code: r.u32()?, pressed: r.u8()? != 0 },
            70 => Msg::Resize { id: r.u32()?, w: r.u32()?, h: r.u32()? },
            71 => Msg::Close { id: r.u32()? },
            72 => Msg::Focus { id: r.u32()? },
            73 => Msg::Release { id: r.u32()? },
            k => bail!("unknown message kind {k}"),
        })
    }
}

pub fn read(r: &mut impl Read) -> Result<Msg> {
    let mut n = [0u8; 4];
    r.read_exact(&mut n).context("the stream ended")?;
    let n = u32::from_le_bytes(n) as usize;
    if n == 0 || n > MAX { bail!("a message of {n} bytes"); }
    let mut b = vec![0; n];
    r.read_exact(&mut b)?;
    Msg::decode(&b)
}

pub fn write(w: &mut impl Write, m: &Msg) -> Result<()> {
    w.write_all(&m.encode())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_message_round_trips() {
        let all = vec![
            Msg::Window { id: 7, w: 800, h: 600, title: "kitty — ~".into(), app_id: "kitty".into() },
            Msg::Frame { id: 7, w: 2, h: 1, format: FMT_BGRX, data: vec![1, 2, 3, 4, 5, 6, 7, 8] },
            Msg::Gone { id: 7 },
            Msg::Hello { token: "abc".into(), formats: 3, quality: 85 },
            Msg::Next { id: 7 },
            Msg::Pointer { id: 7, x: 10.5, y: 20.25 },
            Msg::Button { id: 7, button: 0x110, pressed: true },
            Msg::Scroll { id: 7, dx: 0.0, dy: -15.0, discrete: false },
            Msg::Key { id: 7, code: 30, pressed: false },
            Msg::Resize { id: 7, w: 1024, h: 768 },
            Msg::Close { id: 7 },
            Msg::Focus { id: 7 },
            Msg::Release { id: 7 },
        ];
        let mut stream = Vec::new();
        for m in &all { write(&mut stream, m).unwrap(); }
        let mut r = &stream[..];
        for m in &all { assert_eq!(&read(&mut r).unwrap(), m); }
        assert!(read(&mut r).is_err(), "nothing after the last");
    }

    #[test]
    fn refuses_junk() {
        assert!(Msg::decode(&[200]).is_err());
        assert!(Msg::decode(&[1, 0, 0]).is_err());
        let mut r: &[u8] = &[0, 0, 0, 0];
        assert!(read(&mut r).is_err(), "an empty message");
        let mut r: &[u8] = &[0xff, 0xff, 0xff, 0x7f];
        assert!(read(&mut r).is_err(), "a giant one");
    }
}
