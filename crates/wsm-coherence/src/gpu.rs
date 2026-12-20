//! GPU frames straight from reims-vgpu: its exporter (`REIMS_VGPU_EXPORT_SOCKET`, wsm's
//! `gpu-export.patch`) draws the macOS display into a few dma-bufs and says which one holds the
//! next frame. The desktop surface attaches them as they are (`zwp_linux_dmabuf_v1`), so a frame
//! never leaves the GPU: no read-back into QEMU, no VNC, no shared-memory copy, no upload by the
//! compositor. VNC then only carries the keyboard and the pointer.
//!
//! The wire (one message a `SOCK_SEQPACKET` packet, little-endian) is the exporter's module doc:
//! `BUFS` with the dma-buf fds at the start and at each mode change; then for each `u32` index
//! the client sends, a `FRAME` once that buffer holds a frame the client has not seen.

use anyhow::{Context, Result, bail};
use rustix::net::{AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendFlags, SocketAddrUnix, SocketFlags, SocketType};
use std::io::IoSliceMut;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::Path;

pub const MAGIC_BUFS: u32 = 0x5256_4742;
pub const MAGIC_FRAME: u32 = 0x5256_4746;
/// The most buffers a `BUFS` may carry.
const MAX_BUFFERS: usize = 4;

#[derive(Debug)]
pub struct Bufs {
    pub width: i32,
    pub height: i32,
    pub fourcc: u32,
    pub modifier: u64,
    pub stride: u32,
    pub offset: u32,
    pub fds: Vec<OwnedFd>,
}

#[derive(Debug)]
pub enum Msg {
    Bufs(Bufs),
    /// Buffer `index` holds a new frame; the device had taken `presents` presents; the draw took
    /// `micros`.
    Frame { index: usize, presents: u64, micros: u32 },
}

pub fn connect(path: &Path) -> Result<OwnedFd> {
    let fd = rustix::net::socket_with(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None)?;
    let addr = SocketAddrUnix::new(path)?;
    rustix::net::connect(&fd, &addr).with_context(|| format!("connecting to {}", path.display()))?;
    Ok(fd)
}

/// Ask for the next frame in buffer `index`.
pub fn ask(fd: &OwnedFd, index: usize) -> Result<()> {
    rustix::net::send(fd, &(index as u32).to_le_bytes(), SendFlags::NOSIGNAL)?;
    Ok(())
}

/// The next message, or `None` where none is waiting (`nonblocking`).
pub fn recv(fd: &OwnedFd, nonblocking: bool) -> Result<Option<Msg>> {
    let mut buf = [0u8; 64];
    let mut space = [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_BUFFERS))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let flags = if nonblocking { RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC } else { RecvFlags::CMSG_CLOEXEC };
    let got = match rustix::net::recvmsg(fd, &mut [IoSliceMut::new(&mut buf)], &mut control, flags) {
        Ok(m) => m,
        Err(rustix::io::Errno::AGAIN) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut fds = Vec::new();
    for m in control.drain() {
        if let RecvAncillaryMessage::ScmRights(r) = m { fds.extend(r); }
    }
    parse(&buf[..got.bytes], fds).map(Some)
}

fn parse(b: &[u8], fds: Vec<OwnedFd>) -> Result<Msg> {
    let u32_at = |i: usize| b.get(i..i + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()));
    let u64_at = |i: usize| b.get(i..i + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap()));
    if b.is_empty() { bail!("the exporter closed the connection"); }
    match u32_at(0) {
        Some(MAGIC_BUFS) => {
            let (Some(width), Some(height), Some(fourcc), Some(modifier), Some(stride), Some(offset), Some(count)) =
                (u32_at(4), u32_at(8), u32_at(12), u64_at(16), u32_at(24), u32_at(28), u32_at(32)) else { bail!("a short BUFS ({} bytes)", b.len()) };
            anyhow::ensure!(count as usize == fds.len() && (1..=MAX_BUFFERS).contains(&fds.len()), "BUFS names {count} buffers but carries {} fds", fds.len());
            anyhow::ensure!((1..=16384).contains(&width) && (1..=16384).contains(&height), "BUFS of {width}x{height}");
            Ok(Msg::Bufs(Bufs { width: width as i32, height: height as i32, fourcc, modifier, stride, offset, fds }))
        }
        Some(MAGIC_FRAME) => {
            let (Some(index), Some(presents), Some(micros)) = (u32_at(4), u64_at(8), u32_at(16)) else { bail!("a short FRAME") };
            Ok(Msg::Frame { index: index as usize, presents, micros })
        }
        m => bail!("unknown message {m:x?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frames_and_refuses_junk() {
        let mut f = MAGIC_FRAME.to_le_bytes().to_vec();
        f.extend(2u32.to_le_bytes()); f.extend(77u64.to_le_bytes()); f.extend(1500u32.to_le_bytes());
        match parse(&f, vec![]).unwrap() { Msg::Frame { index, presents, micros } => assert_eq!((index, presents, micros), (2, 77, 1500)), m => panic!("{m:?}") }
        assert!(parse(&f[..10], vec![]).is_err());
        assert!(parse(&[], vec![]).is_err());
        let mut b = MAGIC_BUFS.to_le_bytes().to_vec();
        for v in [2560u32, 1440, 0x3432_5258] { b.extend(v.to_le_bytes()); }
        b.extend(0u64.to_le_bytes());
        for v in [10240u32, 0, 3] { b.extend(v.to_le_bytes()); }
        // Three buffers named, none carried.
        assert!(parse(&b, vec![]).is_err());
    }

    /// The whole wire over a real socket pair: fds arrive as fds.
    #[test]
    fn bufs_carry_their_fds() {
        let (a, b) = rustix::net::socketpair(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None).unwrap();
        let files: Vec<OwnedFd> = (0..3).map(|_| rustix::fs::memfd_create("t", rustix::fs::MemfdFlags::CLOEXEC).unwrap()).collect();
        let mut m = MAGIC_BUFS.to_le_bytes().to_vec();
        for v in [2560u32, 1440, 0x3432_5258] { m.extend(v.to_le_bytes()); }
        m.extend(0u64.to_le_bytes());
        for v in [10240u32, 0, 3] { m.extend(v.to_le_bytes()); }
        let borrowed: Vec<_> = files.iter().map(std::os::fd::AsFd::as_fd).collect();
        let mut space = [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(3))];
        let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
        assert!(control.push(rustix::net::SendAncillaryMessage::ScmRights(&borrowed)));
        rustix::net::sendmsg(&a, &[std::io::IoSlice::new(&m)], &mut control, SendFlags::empty()).unwrap();
        match recv(&b, false).unwrap().unwrap() {
            Msg::Bufs(x) => { assert_eq!((x.width, x.height, x.stride, x.fds.len()), (2560, 1440, 10240, 3)); }
            m => panic!("{m:?}"),
        }
        ask(&b, 1).unwrap();
        let mut got = [0u8; 4];
        assert_eq!(rustix::net::recv(&a, &mut got, RecvFlags::empty()).unwrap().0, 4);
        assert_eq!(u32::from_le_bytes(got), 1);
        assert!(recv(&b, true).unwrap().is_none());
    }
}
