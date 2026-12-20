use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Runtime root: `WSM_HOME` (dev workspace and tests); else the directory of an installed package
/// (`package-manifest.json` next to wsm.exe/wsmd.exe), so a copy extracted anywhere is self-contained;
/// else `%LOCALAPPDATA%\wsm` on Windows, `$XDG_DATA_HOME/wsm` (default `~/.local/share/wsm`) on Unix.
pub fn home() -> Result<PathBuf> {
    if let Some(h) = std::env::var_os("WSM_HOME") {
        return Ok(PathBuf::from(h));
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf))
        && dir.join("package-manifest.json").is_file() {
        return Ok(dir);
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
        Ok(PathBuf::from(base).join("wsm"))
    }
    #[cfg(not(windows))]
    {
        let base = match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            Some(d) => PathBuf::from(d),
            None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".local").join("share"),
        };
        Ok(base.join("wsm"))
    }
}

pub struct InstanceDirs {
    pub root: PathBuf,
}

impl InstanceDirs {
    pub fn new(home: &Path, name: &str) -> Self {
        Self { root: home.join("instances").join(name) }
    }
    pub fn manifest(&self) -> PathBuf { self.root.join("manifest.toml") }
    pub fn disk(&self) -> PathBuf { self.root.join("disk.qcow2") }
    pub fn vars(&self) -> PathBuf { self.root.join("OVMF_VARS.fd") }
    pub fn state(&self) -> PathBuf { self.root.join("state.bin") }
    pub fn state_meta(&self) -> PathBuf { self.root.join("state.json") }
    pub fn keys(&self) -> PathBuf { self.root.join("keys") }
    pub fn logs(&self) -> PathBuf { self.root.join("logs") }
    pub fn pid(&self) -> PathBuf { self.root.join("qemu.pid") }
    pub fn data_disk(&self) -> PathBuf { self.root.join("data.qcow2") }
    pub fn config_disk(&self) -> PathBuf { self.root.join("config.img") }
    /// Owner-only socket files for QEMU's control channels (see `afunix`).
    pub fn qmp_sock(&self) -> PathBuf { self.root.join("qmp.sock") }
    pub fn serial_sock(&self) -> PathBuf { self.root.join("serial.sock") }
    pub fn migrate_sock(&self) -> PathBuf { self.root.join("migrate.sock") }
    /// Linux desktop display (QEMU's VNC server on an owner-only socket file, never TCP).
    pub fn vnc_sock(&self) -> PathBuf { self.root.join("vnc.sock") }
    /// GPU instances: reims-vgpu's dma-buf frames for wsm-coherence (packaging/arch/reims/gpu-export.patch).
    pub fn gpu_sock(&self) -> PathBuf { self.root.join("gpu.sock") }
    /// Present while the VM is paused in memory (GPU/passthrough instances, which can't be saved):
    /// holds the Unix time it was paused.
    pub fn paused(&self) -> PathBuf { self.root.join("paused") }
}

pub fn runtime_dir(home: &Path) -> PathBuf { home.join("runtime") }
pub fn bases_dir(home: &Path) -> PathBuf { home.join("bases") }
