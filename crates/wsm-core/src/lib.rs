//! wsm-core: instance manifest, QEMU provider, QMP, suspend/resume, SSH transport.
pub mod afunix;
#[cfg(target_os = "linux")]
pub mod health;
pub mod hostinfo;
pub mod hypr;
pub mod ipc;
pub mod config;
pub mod logging;
pub mod manifest;
pub mod opencore;
pub mod paths;
pub mod proto;
pub mod provider;
pub mod qmp;
pub mod seed;
pub mod ssh;
pub mod suspend;
