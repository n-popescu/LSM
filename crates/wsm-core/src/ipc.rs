//! Per-user daemon IPC. Windows uses a local-only named pipe with owner + SYSTEM permissions;
//! Unix uses an AF_UNIX socket file (mode 0600) in `$XDG_RUNTIME_DIR` (or the runtime home).
use anyhow::Result;
#[cfg(windows)]
use interprocess::TryClone;
use std::{io::{self, Read, Write}, path::Path, time::Duration};
#[cfg(windows)]
use std::{time::Instant, sync::{Arc, atomic::{AtomicU64, Ordering}}};

#[cfg(windows)]
type RawStream = interprocess::os::windows::named_pipe::DuplexPipeStream<interprocess::os::windows::named_pipe::pipe_mode::Bytes>;
#[cfg(windows)]
type RawListener = interprocess::os::windows::named_pipe::PipeListener<interprocess::os::windows::named_pipe::pipe_mode::Bytes, interprocess::os::windows::named_pipe::pipe_mode::Bytes>;

#[cfg(windows)]
pub struct Stream { inner: RawStream, limits: Arc<Limits> }
#[cfg(windows)]
#[derive(Default)]
struct Limits { read_ms: AtomicU64, write_ms: AtomicU64 }
#[cfg(windows)]
pub struct Listener(RawListener);

/// Unix: the kernel enforces read/write deadlines (SO_RCVTIMEO/SO_SNDTIMEO), so no polling.
#[cfg(unix)]
pub struct Stream { inner: std::os::unix::net::UnixStream }
#[cfg(unix)]
pub struct Listener { inner: std::os::unix::net::UnixListener, path: std::path::PathBuf }

pub fn name(home: &Path) -> String {
    #[cfg(unix)]
    {
        // sun_path is 108 bytes: keep the socket short. XDG_RUNTIME_DIR is per-user, 0700, on tmpfs.
        let dir = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from)
            .filter(|d| d.is_dir()).unwrap_or_else(|| home.to_path_buf());
        dir.join(format!("{}.sock", hashed(home))).display().to_string()
    }
    #[cfg(windows)]
    hashed(home)
}

fn hashed(home: &Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    home.to_string_lossy().replace('\\', "/").to_lowercase().hash(&mut hash);
    std::env::var("USERDOMAIN").unwrap_or_default().hash(&mut hash);
    std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_default().hash(&mut hash);
    format!("wsm-{:016x}", hash.finish())
}

#[cfg(windows)]
impl Listener {
    pub fn bind(name: &str) -> Result<Self> {
        {
            use interprocess::os::windows::{named_pipe::PipeListenerOptions, security_descriptor::SecurityDescriptor};
            let sddl = widestring::U16CString::from_str("D:P(A;;GA;;;OW)(A;;GA;;;SY)")?;
            let mut options = PipeListenerOptions::new();
            options.path = std::borrow::Cow::Owned(pipe_path(name)?);
            options.security_descriptor = Some(SecurityDescriptor::deserialize(&sddl)?);
            // The generic local-socket wrapper uses 512-byte buffers. Exec frames can be 128 KiB;
            // a nonblocking write larger than the available pipe buffer cannot make progress.
            options.input_buffer_size_hint = 1 << 20;
            options.output_buffer_size_hint = 1 << 20;
            Ok(Self(options.create_duplex()?))
        }
    }

    pub fn accept(&self) -> io::Result<Stream> { Stream::wrap(self.0.accept()?) }
}

#[cfg(windows)]
impl Stream {
    fn wrap(inner: RawStream) -> io::Result<Self> {
        // Windows named pipes do not implement socket-style IO timeouts. Nonblocking pipe IO
        // lets this wrapper enforce deadlines without parking an unkillable reader thread.
        inner.set_nonblocking(true)?;
        Ok(Self { inner, limits: Default::default() })
    }
    pub fn connect(name: &str) -> Result<Self> {
        Ok(Self::wrap(RawStream::connect_by_path(pipe_path(name)?)?)?)
    }
    pub fn try_clone(&self) -> io::Result<Self> { Ok(Self { inner: self.inner.try_clone()?, limits: self.limits.clone() }) }
    pub fn set_read_timeout(&self, limit: Option<Duration>) -> io::Result<()> {
        self.limits.read_ms.store(timeout_ms(limit), Ordering::Relaxed); Ok(())
    }
    pub fn set_write_timeout(&self, limit: Option<Duration>) -> io::Result<()> {
        self.limits.write_ms.store(timeout_ms(limit), Ordering::Relaxed); Ok(())
    }
}
#[cfg(windows)]
fn timeout_ms(limit: Option<Duration>) -> u64 { limit.map(|t| u64::try_from(t.as_millis().max(1)).unwrap_or(u64::MAX)).unwrap_or(0) }
#[cfg(windows)]
fn retry<T>(limit: u64, mut io: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let start = Instant::now();
    loop {
        match io() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if limit != 0 && start.elapsed() >= Duration::from_millis(limit) {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "named-pipe IO deadline exceeded"));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            result => return result,
        }
    }
}
#[cfg(windows)]
impl Read for Stream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() { return Ok(0); }
        retry(self.limits.read_ms.load(Ordering::Relaxed), || {
            #[cfg(windows)]
            match pipe_readable(&self.inner) {
                Ok(false) => return Err(io::ErrorKind::WouldBlock.into()),
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(0),
                Err(error) => return Err(error),
                Ok(true) => {}
            }
            self.inner.read(bytes)
        })
    }
}
#[cfg(windows)]
impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        retry(self.limits.write_ms.load(Ordering::Relaxed), || {
            match self.inner.write(&bytes[..bytes.len().min(65536)]) {
                Ok(0) if !bytes.is_empty() => Err(io::ErrorKind::WouldBlock.into()),
                result => result,
            }
        })
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

#[cfg(windows)]
fn pipe_path(name: &str) -> Result<widestring::U16CString> { Ok(widestring::U16CString::from_str(format!(r"\\.\pipe\{name}"))?) }

#[cfg(windows)]
fn pipe_readable(pipe: &RawStream) -> io::Result<bool> {
    use std::{ffi::c_void, os::windows::io::{AsHandle, AsRawHandle}};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PeekNamedPipe(pipe: *mut c_void, buffer: *mut c_void, size: u32, read: *mut u32, available: *mut u32, left: *mut u32) -> i32;
    }
    let mut available = 0;
    let ok = unsafe { PeekNamedPipe(pipe.as_handle().as_raw_handle(), std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut available, std::ptr::null_mut()) };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(available > 0) }
}

#[cfg(unix)]
impl Listener {
    /// Exclusive: a live daemon on the same socket makes this fail; a stale file is replaced.
    pub fn bind(name: &str) -> Result<Self> {
        use std::os::unix::{fs::PermissionsExt, net::{UnixListener, UnixStream}};
        let path = std::path::PathBuf::from(name);
        if path.exists() {
            anyhow::ensure!(UnixStream::connect(&path).is_err(), "another wsmd is listening on {name}");
            log::info!("replacing stale socket {name} (a previous wsmd did not exit cleanly)");
            std::fs::remove_file(&path)?;
        }
        // umask-independent: create under a restrictive mode before anyone can connect.
        let inner = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self { inner, path })
    }

    pub fn accept(&self) -> io::Result<Stream> { Ok(Stream { inner: self.inner.accept()?.0 }) }
}

#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) { let _ = std::fs::remove_file(&self.path); }
}

#[cfg(unix)]
impl Stream {
    pub fn connect(name: &str) -> Result<Self> {
        Ok(Self { inner: std::os::unix::net::UnixStream::connect(name)? })
    }
    pub fn try_clone(&self) -> io::Result<Self> { Ok(Self { inner: self.inner.try_clone()? }) }
    pub fn set_read_timeout(&self, limit: Option<Duration>) -> io::Result<()> { self.inner.set_read_timeout(limit) }
    pub fn set_write_timeout(&self, limit: Option<Duration>) -> io::Result<()> { self.inner.set_write_timeout(limit) }
}

#[cfg(unix)]
impl Read for Stream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> { self.inner.read(bytes) }
}

#[cfg(unix)]
impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> { self.inner.write(bytes) }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplex_named_pipe_and_exclusive_listener() {
        let name = format!("wsm-test-{}", crate::provider::random_hex(8));
        #[cfg(unix)]
        let name = std::env::temp_dir().join(format!("{name}.sock")).display().to_string();
        let listener = Listener::bind(&name).unwrap();
        assert!(Listener::bind(&name).is_err(), "a second daemon must not bind the same pipe");
        let server = std::thread::spawn(move || {
            // Unix: the failed second bind probed liveness with a connection; it's queued first.
            #[cfg(unix)]
            drop(listener.accept().unwrap());
            let mut s = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut b = [0; 4]; s.read_exact(&mut b).unwrap(); assert_eq!(&b, b"ping");
            s.write_all(b"pong").unwrap();
        });
        let mut client = Stream::connect(&name).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        client.write_all(b"ping").unwrap();
        let mut b = [0; 4]; client.read_exact(&mut b).unwrap(); assert_eq!(&b, b"pong");
        server.join().unwrap();
    }
}
