//! VM lifecycle: create / start (resume or cold boot) / suspend / stop / status, plus idle policy.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use log::{debug, error, info, trace, warn};
use wsm_core::hostinfo;
use wsm_core::timed;
use wsm_core::manifest::Manifest;
use wsm_core::paths::{self, InstanceDirs};
use wsm_core::provider::{self, Runtime};
use wsm_core::qmp::Qmp;
use wsm_core::seed;
use wsm_core::ssh::{self, Target};
use wsm_core::suspend;

use crate::serial::Hub;

pub type Progress<'a> = &'a mut dyn FnMut(&str);

pub struct Manager {
    pub home: PathBuf,
    pub rt: Runtime,
    /// Per-instance operation lock, so two CLI calls can't race a start against a suspend.
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Open leases (attached shells, running execs) per instance and last activity time.
    activity: Mutex<HashMap<String, (u32, Instant)>>,
    hubs: Mutex<HashMap<String, Arc<Hub>>>,
    ssh_ready: Mutex<HashMap<String, u32>>,
    pool: crate::ssh_pool::Pool,
    gpu_start: Mutex<()>,
    /// `wsm mount` WebDAV bridges: instance -> (port, token).
    mounts: Mutex<HashMap<String, (u16, String)>>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct StateMeta {
    pub(crate) disk_len: u64,
    pub(crate) disk_mtime_ns: u128,
    pub(crate) ram_mib: u32,
    pub(crate) vcpus: u32,
    pub(crate) gpu: bool,
    pub(crate) saved_unix: u64,
    pub(crate) bytes: u64,
    /// `provider::hw_signature` when saved ("" for states from before it existed).
    #[serde(default)]
    pub(crate) hw: String,
}

pub(crate) fn mtime_ns(p: &std::path::Path) -> u128 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

impl Manager {
    pub fn new(home: PathBuf) -> Self {
        let rt = Runtime::new(paths::runtime_dir(&home));
        Manager { home, rt, locks: Default::default(), activity: Default::default(), hubs: Default::default(), ssh_ready: Default::default(), pool: Default::default(), gpu_start: Default::default(), mounts: Default::default() }
    }

    pub(crate) fn lock(&self, name: &str) -> Arc<Mutex<()>> {
        self.locks.lock().unwrap().entry(name.to_string()).or_default().clone()
    }

    fn dirs(&self, name: &str) -> InstanceDirs { InstanceDirs::new(&self.home, name) }

    pub(crate) fn load(&self, name: &str) -> Result<(Manifest, InstanceDirs)> {
        let d = self.dirs(name);
        let m = Manifest::load(&d.manifest()).with_context(|| format!("instance '{name}' does not exist (wsm create)"))?;
        Ok((m, d))
    }

    pub fn list(&self) -> Vec<String> {
        std::fs::read_dir(self.home.join("instances"))
            .map(|rd| rd.flatten().filter(|e| e.path().join("manifest.toml").exists()).map(|e| e.file_name().to_string_lossy().into()).collect())
            .unwrap_or_default()
    }

    // ---------------------------------------------------------------- create
    pub fn create(&self, name: &str, args: &Value, progress: Progress) -> Result<Value> {
        let l = self.lock(name);
        let _g = acquire(&l, name, "create");
        anyhow::ensure!(
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "instance name must be [A-Za-z0-9_-]"
        );
        let d = self.dirs(name);
        anyhow::ensure!(!d.manifest().exists(), "instance '{name}' already exists");
        let gpu = args["gpu"].as_bool().unwrap_or(false);
        let base = match args["base"].as_str() {
            Some(b) => PathBuf::from(b),
            None => newest_base(&self.home, gpu).context("no base image: run `wsm base import <file>` or `wsm base build --iso <iso>`")?,
        };
        anyhow::ensure!(base.exists(), "base image {} not found", base.display());
        let base = std::path::absolute(base)?;
        let mut m = Manifest::new(name, &base.display().to_string(), gpu, suspend::free_port()?);
        // A lite base (BaseSystem-derived) ships a data-disk template next to it.
        let lite_data = base.file_name().and_then(|f| f.to_str()).filter(|f| f.starts_with("base-lite-")).map(|f| base.with_file_name(f.replace(".qcow2", "-data.qcow2")));
        if let Some(t) = &lite_data {
            anyhow::ensure!(!gpu, "a lite base has no GPU/GUI support; create the GPU instance from the full base");
            anyhow::ensure!(t.exists(), "data-disk template {} missing next to the lite base", t.display());
            m.kind = "lite".into();
            m.ram_mib = 4096;
        }
        if let Some(r) = args["ram"].as_u64() { m.ram_mib = r as u32; }
        if let Some(c) = args["vcpus"].as_u64() { m.vcpus = c as u32; }
        if let Some(r) = args["resolution"].as_str() { m.display = r.to_string(); }
        // Linux desktop (full base, software-rendered): WindowServer, Finder and apps need more than
        // the 2 GiB core default. 6 GiB on hosts with 14+ GiB, else 4 GiB.
        // A Linux GPU instance preallocates all of it (shared memfd, see provider): same sizing.
        if !cfg!(windows) && m.kind != "lite" && args["ram"].is_null() {
            m.ram_mib = if hostinfo::total_ram_mib().unwrap_or(0) >= 14 * 1024 { 6144 } else { 4096 };
        }
        // Software rendering scales with vCPUs; keep two physical cores for QEMU's own threads and
        // the host desktop, so the vCPUs can be pinned (8-core host: 6 vCPUs on cores 2-7).
        if !cfg!(windows) && m.kind != "lite" && args["vcpus"].is_null() {
            m.vcpus = (hostinfo::physical_core_count().saturating_sub(2) as u32).clamp(2, 8);
        }
        if let Some(list) = args["passthrough"].as_array() {
            m.passthrough = list.iter().filter_map(|v| v.as_str().map(|s| s.to_lowercase())).collect();
            for a in &m.passthrough {
                hostinfo::check_vfio_device(a).map_err(anyhow::Error::msg)?;
            }
        }
        m.validate()?;
        info!("create '{name}': base {}, {} MiB RAM, {} vCPUs, display {}, gpu {gpu}, kind {}, passthrough {:?}",
            base.display(), m.ram_mib, m.vcpus, m.display, m.kind, m.passthrough);
        if !self.rt.missing().is_empty() {
            error!("create '{name}': runtime incomplete, missing {:?}", self.rt.missing());
            bail!("runtime incomplete, missing: {:?}", self.rt.missing());
        }
        // The paravirtual GPU is reims-vgpu's device: built into WSM's Windows QEMU; on Linux, the
        // upstream build packaging/arch/reims/build.sh makes. Fail now rather than at first boot.
        if gpu && !cfg!(windows) {
            let r = wsm_core::reims::Reims::new(&self.rt);
            if !r.installed() {
                bail!("the GPU profile needs reims-vgpu's QEMU, which is not built yet (missing {:?}): run \
                    /usr/share/wsm/reims/build.sh (packaging/arch/reims/build.sh in the source tree), then create again", r.missing());
            }
            anyhow::ensure!(hostinfo::qemu_has_device(&r.qemu(), "reims-graphics-pci"),
                "{} has no reims-graphics-pci device: rebuild it with packaging/arch/reims/build.sh", r.qemu().display());
            wsm_core::reims::kext_set(&r.kexts())?;
            for p in wsm_core::reims::host_problems(&self.rt) {
                warn!("create '{name}': GPU instance will not start until this is fixed: {p}");
                progress(&format!("warning: {p}"));
            }
        }
        std::fs::create_dir_all(d.logs())?;
        ssh::restrict_to_owner(&d.root);
        progress("creating overlay disk");
        let t_create = timed!(60_000, "create '{name}'");
        let mut c = Command::new(self.rt.qemu_img());
        c.args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"]).arg(&base).arg(d.disk());
        let st = ssh::hidden(&mut c).status()?;
        anyhow::ensure!(st.success(), "qemu-img create failed");
        if let Some(t) = &lite_data {
            progress("creating data disk");
            let mut c = Command::new(self.rt.qemu_img());
            c.args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"]).arg(t).arg(d.data_disk());
            anyhow::ensure!(ssh::hidden(&mut c).status()?.success(), "qemu-img create (data disk) failed");
        }
        std::fs::copy(self.rt.ovmf_vars(), d.vars())?;
        let tmpl = self.rt.oc_template(hostinfo::cpu_vendor().oc_variant());
        anyhow::ensure!(tmpl.exists(), "OpenCore template {} missing", tmpl.display());
        let oc = d.root.join("opencore.img");
        m.oc_image = oc.display().to_string().replace('\\', "/");
        progress("generating this instance's OpenCore image");
        self.regen_opencore(&mut m)?;
        progress("generating SSH key and config disk");
        let key = ssh::ensure_key(&d.keys())?;
        let pubkey = std::fs::read_to_string(key.with_extension("pub"))?;
        let host_key = if lite_data.is_some() { Some(std::fs::read_to_string(ssh::ensure_host_key(&d.keys())?)?) } else { None };
        seed::write_config_disk(&d.config_disk(), &m.user, &format!("wsm-{}", name.replace('_', "-")), &pubkey, host_key.as_deref())?;
        m.save(&d.manifest())?;
        drop(t_create);
        info!("create '{name}': done (ssh port {})", m.ssh_port);
        Ok(json!({"name": name, "ssh_port": m.ssh_port, "gpu": gpu}))
    }

    /// Per-instance OpenCore: template for this host's CPU vendor + identity + vCPU topology patch.
    fn regen_opencore(&self, m: &mut Manifest) -> Result<()> {
        let _t = timed!(5_000, "OpenCore image for '{}' ({} vCPUs, display {})", m.name, m.vcpus, m.display);
        let tmpl = self.rt.oc_template(hostinfo::cpu_vendor().oc_variant());
        let id = wsm_core::opencore::Identity {
            serial: &m.smbios_serial, mlb: &m.smbios_mlb, uuid: &m.smbios_uuid, rom: m.rom(),
        };
        wsm_core::opencore::make_instance_image(&tmpl, std::path::Path::new(&m.oc_image), m.vcpus, &id)?;
        if m.gpu && !cfg!(windows) {
            // reims-vgpu's guest drivers, loaded by OpenCore before the kernel starts.
            let r = wsm_core::reims::Reims::new(&self.rt);
            let set = wsm_core::reims::kext_set(&r.kexts())?;
            wsm_core::opencore::add_kexts(std::path::Path::new(&m.oc_image), &r.kexts(), &set)?;
            debug!("OpenCore for '{}': added {} (reims-vgpu {})", m.name,
                set.iter().map(|k| k.bundle.as_str()).collect::<Vec<_>>().join(", "), r.commit().unwrap_or_else(|| "?".into()));
        }
        wsm_core::opencore::edit_config(std::path::Path::new(&m.oc_image), wsm_core::opencore::no_file_log)?;
        if m.kind == "lite" {
            wsm_core::opencore::edit_config(std::path::Path::new(&m.oc_image), |cfg| wsm_core::opencore::set_csr(cfg, 0x67))?;
        }
        if !cfg!(windows) && !m.gpu {
            // VGA profile: the firmware mode is the desktop size for the guest's whole life.
            let res = m.display.clone();
            wsm_core::opencore::edit_config(std::path::Path::new(&m.oc_image), |cfg| wsm_core::opencore::set_resolution(cfg, &res))?;
        }
        m.oc_vcpus = m.vcpus;
        Ok(())
    }

    /// `wsm identity --new`: a fresh Mac identity (serial, MLB, system UUID) Apple's services
    /// accept, in a new OpenCore image, from the next cold boot. macOS then sees another Mac:
    /// Apple Account and iCloud sign in again.
    pub fn new_identity(&self, name: &str) -> Result<Value> {
        let l = self.lock(name);
        let _g = acquire(&l, name, "identity");
        let (mut m, d) = self.load(name)?;
        anyhow::ensure!(provider::running_pid(&d).is_none(), "'{name}' is running; `wsm stop --shutdown` it first");
        anyhow::ensure!(!d.state().exists(), "'{name}' is suspended; `wsm start` then `wsm stop --shutdown` first");
        let (serial, mlb) = wsm_core::smbios::imac20_1();
        let id = wsm_core::provider::random_hex(16);
        info!("identity '{name}': new serial and MLB");
        m.smbios_serial = serial;
        m.smbios_mlb = mlb;
        m.smbios_uuid = format!("{}-{}-{}-{}-{}", &id[0..8], &id[8..12], &id[12..16], &id[16..20], &id[20..32]);
        self.regen_opencore(&mut m)?;
        m.save(&d.manifest())?;
        Ok(json!({"serial": m.smbios_serial}))
    }

    /// `wsm resolution WxH`: the macOS desktop size. VGA profile: the firmware mode, used from the
    /// next cold boot (a suspended VM resumes at its old size until it is shut down).
    pub fn set_resolution(&self, name: &str, res: &str) -> Result<Value> {
        let l = self.lock(name);
        let _g = acquire(&l, name, "resolution");
        let (mut m, d) = self.load(name)?;
        let ok = res.split_once('x').is_some_and(|(w, h)| w.parse::<u32>().is_ok_and(|w| (640..=7680).contains(&w)) && h.parse::<u32>().is_ok_and(|h| (480..=4320).contains(&h)));
        anyhow::ensure!(ok, "resolution must look like 2560x1440 (640x480 to 7680x4320)");
        if m.display == res { return Ok(json!({"display": res, "changed": false})); }
        anyhow::ensure!(provider::running_pid(&d).is_none(), "'{name}' is running; `wsm stop` it first (the size is fixed while macOS runs)");
        anyhow::ensure!(!(m.gpu && d.state().exists()), "'{name}' is suspended with the old size; `wsm start` then `wsm stop --shutdown` first");
        info!("resolution '{name}': {} -> {res}", m.display);
        m.display = res.to_string();
        self.regen_opencore(&mut m)?;
        m.save(&d.manifest())?;
        Ok(json!({"display": res, "changed": true, "suspended": d.state().exists()}))
    }

    pub fn delete(&self, name: &str) -> Result<Value> {
        let l = self.lock(name);
        let _g = acquire(&l, name, "delete");
        let (_, d) = self.load(name)?;
        if provider::running_pid(&d).is_some() {
            warn!("delete '{name}': refused, instance is running");
            bail!("instance is running; `wsm stop --kill` first");
        }
        info!("delete '{name}': removing {}", d.root.display());
        std::fs::remove_dir_all(&d.root)?;
        Ok(json!({}))
    }

    // ---------------------------------------------------------------- status
    /// Cheap check (no SSH probe) for paths that must answer quickly.
    pub fn is_running(&self, name: &str) -> bool {
        self.load(name).map(|(_, d)| provider::running_pid(&d).is_some()).unwrap_or(false)
    }

    pub fn status(&self, name: &str, probe: bool) -> Result<Value> {
        let (m, d) = self.load(name)?;
        let pid = provider::running_pid(&d);
        let key = d.keys().join("id_ed25519");
        let ssh_ready = pid.is_some() && if probe {
            ssh::ready(&Target { user: &m.user, port: m.ssh_port, key: &key })
        } else {
            self.ssh_ready.lock().unwrap().get(name).copied() == pid
        };
        let state = if pid.is_some() && d.paused().exists() { "paused" } else if pid.is_some() { "running" }
            else if d.state().exists() { "suspended" } else { "stopped" };
        Ok(json!({
            "name": name, "state": state, "pid": pid, "ssh_ready": ssh_ready, "ssh_port": m.ssh_port,
            "gpu": m.gpu, "ram_mib": m.ram_mib, "vcpus": m.vcpus, "display": m.display,
            "state_bytes": std::fs::metadata(d.state()).map(|x| x.len()).ok(),
            "disk_bytes": std::fs::metadata(d.disk()).map(|x| x.len()).ok(),
        }))
    }

    // ----------------------------------------------------------------- start
    fn other_gpu_running(&self, name: &str) -> Option<String> {
        for n in self.list() {
            if n == name { continue; }
            if let Ok((m, d)) = self.load(&n)
                && m.gpu && provider::running_pid(&d).is_some() { return Some(n); }
        }
        None
    }

    fn state_is_fresh(&self, m: &Manifest, d: &InstanceDirs) -> bool {
        let Ok(s) = std::fs::read_to_string(d.state_meta()) else { return false };
        let Ok(meta) = serde_json::from_str::<StateMeta>(&s) else {
            warn!("'{}': state.json is unreadable; the saved state will be discarded", m.name);
            return false;
        };
        let checks = [
            ("state file", d.state().exists()),
            ("disk size", meta.disk_len == std::fs::metadata(d.disk()).map(|x| x.len()).unwrap_or(0)),
            ("disk mtime", meta.disk_mtime_ns == mtime_ns(&d.disk())),
            ("RAM", meta.ram_mib == m.ram_mib),
            ("vCPUs", meta.vcpus == m.vcpus),
            ("GPU", meta.gpu == m.gpu),
            ("virtual hardware (wsm update or audio setting)", meta.hw == provider::hw_signature(&self.rt)),
        ];
        let stale: Vec<&str> = checks.iter().filter(|c| !c.1).map(|c| c.0).collect();
        if !stale.is_empty() { debug!("'{}': saved state is stale: {} changed since it was saved", m.name, stale.join(", ")); }
        stale.is_empty()
    }

    pub(crate) fn drop_state(&self, d: &InstanceDirs) {
        let _ = std::fs::remove_file(d.state());
        let _ = std::fs::remove_file(d.state_meta());
    }

    /// `wait`: "none" returns once QEMU is up (serial available), "ssh" waits for SSH.
    pub fn start(&self, name: &str, wait: &str, force_cold: bool, progress: Progress) -> Result<Value> {
        let r = self.start_inner(name, wait, force_cold, progress);
        if let Err(e) = &r { error!("start '{name}' failed: {e:#}"); }
        r
    }

    fn start_inner(&self, name: &str, wait: &str, force_cold: bool, progress: Progress) -> Result<Value> {
        let l = self.lock(name);
        let _g = acquire(&l, name, "start");
        let (mut m, d) = self.load(name)?;
        self.touch(name);
        if let Some(pid) = provider::running_pid(&d) {
            trace!("start '{name}': already running (pid {pid})");
            let unpaused = d.paused().exists();
            if unpaused {
                self.unpause(&m, &d, progress)?;
            }
            if wait == "ssh" && self.ssh_ready.lock().unwrap().get(name) != Some(&pid) {
                let key = d.keys().join("id_ed25519");
                let target = Target { user: &m.user, port: m.ssh_port, key: &key };
                let deadline = Instant::now();
                let t = timed!(10_000, "'{name}': SSH on a running instance (pid {pid})");
                let mut next_note = 10;
                while !ssh::ready(&target) {
                    if deadline.elapsed().as_secs() >= next_note {
                        warn!("'{name}': still waiting for SSH after {}s (QEMU pid {pid} is running; is the guest booted? see `wsm logs --file serial.log`)", next_note);
                        next_note *= 2;
                    }
                    anyhow::ensure!(deadline.elapsed() < Duration::from_secs(120), "SSH did not become ready");
                    anyhow::ensure!(provider::running_pid(&d).is_some(), "QEMU exited while waiting for SSH");
                    std::thread::sleep(Duration::from_millis(250));
                }
                drop(t);
                self.ssh_ready.lock().unwrap().insert(name.to_string(), pid);
            }
            return Ok(json!({"already_running": !unpaused, "pid": pid, "mode": if unpaused { "unpaused" } else { "running" }}));
        }
        // A marker left by a VM that died while paused (host reboot, kill).
        let _ = std::fs::remove_file(d.paused());
        info!("start '{name}': wait={wait} cold={force_cold} ({} MiB, {} vCPUs, accel {}, gpu {}, passthrough {:?})",
            m.ram_mib, m.vcpus, m.accel, m.gpu, m.passthrough);
        let _gpu_guard = if m.gpu { Some(self.gpu_start.lock().unwrap()) } else { None };
        if m.gpu
            && let Some(o) = self.other_gpu_running(name) {
                bail!("GPU instance '{o}' is already running; only one GPU instance can run at a time");
            }
        if !self.rt.missing().is_empty() {
            bail!("runtime incomplete, missing: {:?}", self.rt.missing());
        }
        if m.gpu && !cfg!(windows) {
            let problems = wsm_core::reims::host_problems(&self.rt);
            if !problems.is_empty() {
                warn!("start '{name}': GPU instance cannot start: {}", problems.join("; "));
                bail!("this GPU instance cannot start yet:\n  - {}\n(wsm doctor checks all of this)", problems.join("\n  - "));
            }
        }
        if std::net::TcpListener::bind(("127.0.0.1", m.ssh_port)).is_err() {
            let np = suspend::free_port()?;
            warn!("start '{name}': SSH port {} is in use by another program; moving to {np}", m.ssh_port);
            progress(&format!("ssh port {} is taken, using {np}", m.ssh_port));
            m.ssh_port = np;
            m.save(&d.manifest())?;
        }
        // The instance dir holds the serial console (a login shell), QMP and the migration socket:
        // only the owner may reach them, wherever WSM_HOME points.
        ssh::restrict_to_owner(&d.root);
        ssh::secure_key(&d.keys().join("id_ed25519"));
        if m.oc_vcpus != m.vcpus && !self.state_is_fresh(&m, &d) {
            progress("vCPU count changed: regenerating the OpenCore image");
            self.regen_opencore(&mut m)?;
            m.save(&d.manifest())?;
        }
        let t0 = Instant::now();
        self.ssh_ready.lock().unwrap().remove(name);
        self.pool.invalidate(name);
        let fresh = !force_cold && self.state_is_fresh(&m, &d);
        if !fresh && d.state().exists() {
            warn!("start '{name}': discarding saved state ({}): {}", if force_cold { "--cold" } else { "stale" },
                std::fs::metadata(d.state()).map(|x| format!("{} MB", x.len() >> 20)).unwrap_or_default());
            progress("saved state is stale, discarding it (cold boot)");
            self.drop_state(&d);
        }
        
        let mode = if fresh {
            progress("resuming from saved state");
            let t_resume = timed!(5_000, "resume '{name}' ({} MB of state)", std::fs::metadata(d.state()).map(|x| x.len() >> 20).unwrap_or(0));
            let pid = provider::spawn(&m, &d, &self.rt, true)?;
            self.hub_for(&m, &d);
            let feeder = {
                let (st, sock) = (d.state(), d.migrate_sock());
                std::thread::spawn(move || suspend::feed(&sock, &st))
            };
            let res = (|| -> Result<()> {
                // Keep the stream open until QEMU leaves "inmigrate": it never closes the socket itself.
                let tf = timed!(4_000, "resume '{name}': feeding the state stream");
                let _stream = feeder.join().map_err(|_| anyhow::anyhow!("feeder panicked"))??;
                drop(tf);
                let mut q = self.qmp_wait(&d, 30)?;
                let t = Instant::now();
                let mut last = String::new();
                loop {
                    let s = q.status()?;
                    if s != last { debug!("resume '{name}': VM state {s} after {} ms", t.elapsed().as_millis()); last = s.clone(); }
                    if s == "paused" || s == "running" { break; }
                    if s == "internal-error" || t.elapsed() > Duration::from_secs(30) { bail!("restore ended in state {s}"); }
                    std::thread::sleep(Duration::from_millis(50));
                }
                q.execute("cont", json!({}))?;
                if provider::audio_backend(&self.rt).is_some() { provider::plug_audio(&mut q); }
                Ok(())
            })();
            if let Err(e) = res {
                t_resume.cancel();
                error!("resume '{name}' failed: {e:#}; killing QEMU {pid}, keeping the state as state.bin.failed");
                provider::kill(pid);
                // The state file stays: a failed restore must not destroy the only copy.
                let _ = std::fs::rename(d.state(), d.root.join("state.bin.failed"));
                self.drop_state(&d);
                bail!("resume failed: {e:#}; see {}; falling back requires `wsm start --cold`", d.logs().join("qemu.err.log").display());
            }
            self.drop_state(&d); // the guest now diverges from the saved image
            drop(t_resume);
            sync_clock_when_ready(&m, &d);
            "resume"
        } else {
            progress("cold boot");
            let t = timed!(5_000, "cold boot '{name}': QEMU up");
            provider::spawn(&m, &d, &self.rt, false)?;
            self.hub_for(&m, &d);
            self.qmp_wait(&d, 30)?;
            drop(t);
            "cold"
        };
        #[cfg(target_os = "linux")]
        pin_vcpus(&d, m.vcpus as usize);
        let qemu_up = t0.elapsed().as_secs_f64();
        info!("start '{name}': {mode}, QEMU up in {qemu_up:.2}s (pid {:?})", provider::running_pid(&d));
        let mut ssh_s = None;
        if wait == "ssh" {
            progress("waiting for SSH");
            let key = d.keys().join("id_ed25519");
            let t = Target { user: &m.user, port: m.ssh_port, key: &key };
            let limit = Duration::from_secs(if mode == "resume" { 60 } else { 120 });
            // Typical: ~2 s after a resume, 25-40 s for a cold boot.
            let ts = timed!(if mode == "resume" { 8_000 } else { 60_000 }, "start '{name}': SSH ready after {mode}");
            let mut next_note = if mode == "resume" { 10 } else { 45 };
            while t0.elapsed() < limit {
                if ssh::ready(&t) { ssh_s = Some(t0.elapsed().as_secs_f64()); break; }
                if provider::running_pid(&d).is_none() {
                    ts.cancel();
                    error!("start '{name}': QEMU exited during boot; last lines of qemu.err.log:\n{}", tail_file(&d.logs().join("qemu.err.log"), 15));
                    bail!("QEMU exited during boot; see {}", d.logs().join("qemu.err.log").display());
                }
                if t0.elapsed().as_secs() >= next_note {
                    warn!("start '{name}': no SSH yet after {}s; last serial output: {}", next_note, tail_file(&d.logs().join("serial.log"), 1).trim());
                    next_note += 30;
                }
                // ssh::ready gates on a cheap banner read, so a short pause only trims the tail latency.
                std::thread::sleep(Duration::from_millis(100));
            }
            if ssh_s.is_none() {
                ts.cancel();
                error!("start '{name}': SSH did not come up within {limit:?}; last serial lines:\n{}", tail_file(&d.logs().join("serial.log"), 15));
                bail!("SSH did not come up within {limit:?}");
            }
            drop(ts);
            if let Some(pid) = provider::running_pid(&d) {
                self.ssh_ready.lock().unwrap().insert(name.to_string(), pid);
            }
        }
        Ok(json!({"mode": mode, "qemu_up_s": qemu_up, "ssh_s": ssh_s, "ssh_port": m.ssh_port}))
    }

    fn hub_for(&self, m: &Manifest, d: &InstanceDirs) -> Arc<Hub> {
        let mut h = self.hubs.lock().unwrap();
        h.insert(m.name.clone(), Hub::start(d.serial_sock(), d.logs().join("serial.log")));
        h[&m.name].clone()
    }

    /// Relay a CLI connection to the instance's serial console (blocks until the client leaves).
    pub fn serial_attach(&self, name: &str, client: wsm_core::ipc::Stream) -> Result<()> {
        let (m, d) = self.load(name)?;
        anyhow::ensure!(provider::running_pid(&d).is_some(), "instance is not running");
        let hub = { self.hubs.lock().unwrap().get(name).cloned() }.unwrap_or_else(|| self.hub_for(&m, &d));
        hub.attach(client);
        Ok(())
    }

    fn qmp_wait(&self, d: &InstanceDirs, secs: u64) -> Result<Qmp> {
        let t = Instant::now();
        let mut tries = 0u32;
        loop {
            tries += 1;
            match Qmp::connect(&d.qmp_sock(), Duration::from_secs(5)) {
                Ok(q) => {
                    let e = t.elapsed();
                    if e > Duration::from_secs(3) { warn!("slow: QMP took {} to answer ({tries} attempts)", wsm_core::logging::human(e)); }
                    else { debug!("QMP up after {} ms ({tries} attempts)", e.as_millis()); }
                    return Ok(q);
                }
                Err(e) if t.elapsed() > Duration::from_secs(secs) => {
                    error!("QMP never came up at {} after {secs}s: {e:#}", d.qmp_sock().display());
                    return Err(e).context("QMP never came up");
                }
                Err(e) => { trace!("QMP not up yet: {e:#}"); std::thread::sleep(Duration::from_millis(50)) }
            }
        }
    }

    // --------------------------------------------------------------- suspend
    pub fn suspend(&self, name: &str, progress: Progress) -> Result<Value> {
        let r = self.suspend_inner(name, progress);
        if let Err(e) = &r { error!("suspend '{name}' failed: {e:#}"); }
        r
    }

    fn suspend_inner(&self, name: &str, progress: Progress) -> Result<Value> {
        let l = self.lock(name);
        let _g = acquire(&l, name, "suspend");
        let (m, d) = self.load(name)?;
        self.pool.invalidate(name);
        let Some(pid) = provider::running_pid(&d) else { bail!("instance is not running") };
        info!("suspend '{name}': pid {pid}, {} MiB RAM", m.ram_mib);
        if m.unsuspendable() && wsm_core::config::load().gpu_suspend != "shutdown" {
            // The GPU device (reims-vgpu) and VFIO devices block migration: their state lives in the host's
            // GPU and driver, outside QEMU's state stream. Freezing the vCPUs keeps all of it, in RAM.
            if d.paused().exists() { return Ok(json!({"mode": "paused", "already": true, "bytes": 0})); }
            progress("pausing in memory (this instance's GPU can't be saved to disk)");
            let t = Instant::now();
            let mut q = Qmp::connect(&d.qmp_sock(), Duration::from_secs(5)).context("QMP for the pause")?;
            q.execute("stop", json!({})).context("pausing the VM")?;
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_secs();
            std::fs::write(d.paused(), now.to_string())?;
            // SSH can't answer until it runs again: the next start waits for it afresh.
            self.ssh_ready.lock().unwrap().remove(name);
            info!("suspend '{name}': paused in memory in {} ms ({} MiB of RAM stay allocated)", t.elapsed().as_millis(), m.ram_mib);
            return Ok(json!({"mode": "paused", "bytes": 0, "save_s": t.elapsed().as_secs_f64()}));
        }
        if m.unsuspendable() {
            // gpu_suspend = "shutdown": a clean shutdown; macOS reopens the apps at the next boot.
            drop(_g);
            progress(if m.gpu { "GPU instances cannot be suspended; shutting down cleanly" }
                else { "passthrough devices cannot be suspended; shutting down cleanly" });
            let r = self.shutdown(name, progress)?;
            return Ok(json!({"save_s": r["s"], "bytes": 0, "mode": "shutdown"}));
        }
        progress("saving VM state");
        let t = Instant::now();
        // About 1 s per GiB of guest RAM actually in use on an SSD.
        let t_save = timed!(2_000 + m.ram_mib as u64 * 1_000 / 1024, "suspend '{name}': saving state");
        let stats = match suspend::save(&d.qmp_sock(), &d.migrate_sock(), &d.state()) {
            Ok(s) => s,
            Err(e) => {
                t_save.cancel();
                error!("suspend '{name}': save failed after {:.1}s, resuming the VM: {e:#}", t.elapsed().as_secs_f64());
                // Leave the VM running and usable rather than half-suspended.
                if let Ok(mut q) = Qmp::connect(&d.qmp_sock(), Duration::from_secs(5)) { let _ = q.execute("cont", json!({})); }
                let _ = std::fs::remove_file(d.state().with_extension("part"));
                bail!("suspend failed, VM left running: {e:#}");
            }
        };
        drop(t_save);
        let save_s = t.elapsed().as_secs_f64();
        let bytes = stats.bytes;
        debug!("suspend '{name}': {stats:?}");
        let tq = Instant::now();
        self.quit_qemu(&d, pid);
        let quit_s = tq.elapsed().as_secs_f64();
        let meta = StateMeta {
            disk_len: std::fs::metadata(d.disk())?.len(), disk_mtime_ns: mtime_ns(&d.disk()),
            ram_mib: m.ram_mib, vcpus: m.vcpus, gpu: m.gpu,
            saved_unix: SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_secs(), bytes,
            hw: provider::hw_signature(&self.rt),
        };
        std::fs::write(d.state_meta(), serde_json::to_string(&meta)?)?;
        info!("suspend '{name}': saved {} MB in {save_s:.2}s ({:.0} MB/s), QEMU quit in {quit_s:.2}s",
            bytes >> 20, (bytes >> 20) as f64 / save_s.max(0.001));
        Ok(json!({"save_s": save_s, "bytes": bytes, "stats": stats, "quit_s": quit_s}))
    }

    /// Resume a VM paused in memory: the vCPUs run again where they stopped; the guest clock is set
    /// from the host once SSH answers (it fell behind by the pause).
    fn unpause(&self, m: &Manifest, d: &InstanceDirs, progress: Progress) -> Result<()> {
        let since = std::fs::read_to_string(d.paused()).ok().and_then(|s| s.trim().parse::<u64>().ok());
        progress("resuming from pause");
        let t = Instant::now();
        let mut q = Qmp::connect(&d.qmp_sock(), Duration::from_secs(5)).context("QMP for the resume")?;
        q.execute("cont", json!({})).context("resuming the VM")?;
        let _ = std::fs::remove_file(d.paused());
        let away = since.and_then(|s| SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).ok().map(|n| n.as_secs().saturating_sub(s)));
        info!("start '{}': unpaused in {} ms after {} paused", m.name, t.elapsed().as_millis(),
            away.map(|s| wsm_core::logging::human(Duration::from_secs(s))).unwrap_or_else(|| "?".into()));
        self.pool.invalidate(&m.name);
        sync_clock_when_ready(m, d);
        Ok(())
    }

    fn quit_qemu(&self, d: &InstanceDirs, pid: u32) {
        if let Ok(mut q) = Qmp::connect(&d.qmp_sock(), Duration::from_secs(3)) { let _ = q.execute("quit", json!({})); }
        let t = Instant::now();
        while provider::pid_alive(pid) && t.elapsed() < Duration::from_secs(8) {
            // pid_alive is a /proc read (Linux) or OpenProcess (Windows): cheap enough to poll tightly.
            std::thread::sleep(Duration::from_millis(20));
        }
        // `quit` can leave a GPU-rail QEMU alive (round 2); this is our own recorded PID, never a name match.
        if provider::pid_alive(pid) {
            warn!("QEMU {pid} ignored `quit` for {:.1}s; killing it", t.elapsed().as_secs_f64());
            provider::kill(pid);
        } else {
            debug!("QEMU {pid} exited {} ms after quit", t.elapsed().as_millis());
        }
    }

    // ------------------------------------------------------------------ stop
    pub fn shutdown(&self, name: &str, progress: Progress) -> Result<Value> {
        let l = self.lock(name);
        let _g = acquire(&l, name, "shutdown");
        let (m, d) = self.load(name)?;
        self.pool.invalidate(name);
        let Some(pid) = provider::running_pid(&d) else { self.drop_state(&d); return Ok(json!({"was_running": false})) };
        info!("shutdown '{name}': pid {pid}");
        if d.paused().exists() {
            // A paused guest can't see the power button.
            if let Ok(mut q) = Qmp::connect(&d.qmp_sock(), Duration::from_secs(3)) { let _ = q.execute("cont", json!({})); }
            let _ = std::fs::remove_file(d.paused());
        }
        progress("requesting guest shutdown");
        let key = d.keys().join("id_ed25519");
        let t = Target { user: &m.user, port: m.ssh_port, key: &key };
        let start = Instant::now();
        let powered_off = |secs: u64| {
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(secs) {
                match Qmp::connect(&d.qmp_sock(), Duration::from_secs(2)) {
                    Ok(mut q) => if q.status().map(|s| s == "shutdown").unwrap_or(false) { return true; },
                    Err(_) => if !provider::pid_alive(pid) { return true; },
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            false
        };
        // Full desktop: shut down the way the Apple menu does, through the login window, so macOS
        // saves which apps and windows were open and reopens them at the next boot. Apps get to quit
        // normally; one that blocks (an unsaved document) falls through to the forced shutdown below.
        let mut via_gui = false;
        if m.kind != "lite" {
            let gui = "if sudo -n true 2>/dev/null && pgrep -u \"$(id -u)\" -x Dock >/dev/null; then sudo -n launchctl asuser \"$(id -u)\" sudo -n -u \"$(id -un)\" \
                osascript -e 'tell application \"loginwindow\" to «event aevtrsdn»' && echo sent; fi";
            via_gui = ssh::exec(&t, &[gui.into()]).is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("sent"));
            if via_gui { debug!("shutdown '{name}': asked the login window to shut down (apps reopen at the next boot)"); }
        }
        let mut clean = via_gui && powered_off(30);
        if !clean {
            if via_gui { info!("shutdown '{name}': the desktop did not finish shutting down within 30s; forcing it"); }
            if let Err(e) = ssh::exec(&t, &["sudo".into(), "shutdown".into(), "-h".into(), "now".into()]) {
                debug!("shutdown '{name}': SSH shutdown request failed ({e:#}); relying on the ACPI power button");
            }
            if let Ok(mut q) = Qmp::connect(&d.qmp_sock(), Duration::from_secs(3)) { let _ = q.execute("system_powerdown", json!({})); }
        }
        // -no-shutdown keeps QEMU alive after the guest powers off.
        if !clean { clean = powered_off(60); }
        if clean { info!("shutdown '{name}': guest powered off in {:.1}s", start.elapsed().as_secs_f64()); }
        else { warn!("shutdown '{name}': guest did not power off within 60s; stopping QEMU anyway (unclean)"); }
        self.quit_qemu(&d, pid);
        self.drop_state(&d);
        let _ = std::fs::remove_file(d.pid());
        let _ = std::fs::remove_file(d.paused());
        Ok(json!({"was_running": true, "clean": clean, "s": start.elapsed().as_secs_f64()}))
    }

    pub fn kill(&self, name: &str) -> Result<Value> {
        let l = self.lock(name);
        let _g = acquire(&l, name, "kill");
        self.pool.invalidate(name);
        let (_, d) = self.load(name)?;
        if let Some(pid) = provider::running_pid(&d) {
            warn!("kill '{name}': killing QEMU {pid} (unsaved guest state is lost)");
            provider::kill(pid);
        }
        let _ = std::fs::remove_file(d.pid());
        let _ = std::fs::remove_file(d.paused());
        // A kill leaves a disk the saved state no longer matches.
        self.drop_state(&d);
        Ok(json!({}))
    }

    // ------------------------------------------------------------- activity
    pub fn exec(&self, name: &str, args: &Value, client: wsm_core::ipc::Stream) -> Result<()> {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::{mpsc, atomic::{AtomicBool, Ordering}};
        use wsm_core::proto::Response;
        let argv: Vec<String> = serde_json::from_value(args["argv"].clone())?;
        anyhow::ensure!(!argv.is_empty(), "exec needs a command");
        let mut out = client.try_clone()?;
        out.set_write_timeout(Some(Duration::from_secs(30)))?;
        let mut emit = |r: Response| -> Result<()> {
            writeln!(out, "{}", serde_json::to_string(&r)?)?;
            Ok(())
        };
        self.start(name, "ssh", false, &mut |p| { let _ = emit(Response { progress: Some(p.into()), ..Default::default() }); })?;
        let (m, d) = self.load(name)?;
        let key = d.keys().join("id_ed25519");
        let root = args["root"].as_bool().unwrap_or(false);
        let target = Target { user: if root { "root" } else { &m.user }, port: m.ssh_port, key: &key };
        let pool_key = if root { format!("{name}#root") } else { name.to_string() };
        let (tx, rx) = mpsc::sync_channel(8);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_reader = cancelled.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(client).lines() {
                let Ok(line) = line else { break; };
                let Ok(i) = serde_json::from_str::<crate::ssh_pool::Input>(&line) else { break; };
                if tx.send(i).is_err() { return; }
            }
            cancel_reader.store(true, Ordering::Relaxed);
        });
        self.lease(name, 1);
        // The program name only: arguments can hold anything the user typed.
        let te = timed!(u64::MAX / 2, "exec '{name}': {} ({} args)", argv[0].split_whitespace().next().unwrap_or(""), argv.len() - 1);
        let result = self.pool.exec(&pool_key, &target, &argv, rx, &cancelled, &mut emit);
        self.lease(name, -1);
        drop(te);
        if let Err(e) = &result { warn!("exec '{name}' failed: {e:#}"); }
        let code = result?;
        debug!("exec '{name}': exit code {code}");
        emit(Response { ok: Some(true), exit_code: Some(code), ..Default::default() })
    }

    pub fn touch(&self, name: &str) {
        let mut a = self.activity.lock().unwrap();
        a.entry(name.to_string()).or_insert((0, Instant::now())).1 = Instant::now();
    }

    pub fn lease(&self, name: &str, delta: i32) {
        let mut a = self.activity.lock().unwrap();
        let e = a.entry(name.to_string()).or_insert((0, Instant::now()));
        e.0 = (e.0 as i32 + delta).max(0) as u32;
        e.1 = Instant::now();
    }

    /// Suspend instances idle for `idle_minutes` with no leases. Called by the daemon's timer.
    pub fn idle_sweep(&self) {
        // `background` in config.toml: always = never idle-suspend; off = suspend a minute after the
        // last shell, command or desktop lets go; on-demand = the instance's own idle_minutes.
        let background = wsm_core::config::load().background;
        if background == "always" { return; }
        for n in self.list() {
            let Ok((m, d)) = self.load(&n) else { continue };
            // GPU/passthrough instances idle into a pause (cheap, instant back), never into a shutdown.
            let pausable = !m.unsuspendable() || wsm_core::config::load().gpu_suspend != "shutdown";
            if (m.idle_minutes == 0 && background != "off") || !pausable || d.paused().exists() || provider::running_pid(&d).is_none() { continue; }
            let limit = if background == "off" { Duration::from_secs(60) } else { Duration::from_secs(m.idle_minutes as u64 * 60) };
            let idle = {
                let a = self.activity.lock().unwrap();
                match a.get(&n) {
                    Some((0, t)) => t.elapsed() >= limit,
                    Some(_) => false,
                    None => { drop(a); self.touch(&n); false }
                }
            };
            if idle {
                info!("'{n}' idle for {} with no shells, commands or desktop attached: suspending (background = {background})", wsm_core::logging::human(limit));
                let _ = self.suspend(&n, &mut |_| {});
            }
        }
    }

    pub fn gui(&self, name: &str, action: &str) -> Result<Value> {
        info!("gui '{name}': {action}");
        let (m, d) = self.load(name)?;
        anyhow::ensure!(m.gpu, "instance '{name}' has no GPU profile (create with --gpu)");
        let key = d.keys().join("id_ed25519");
        let t = Target { user: &m.user, port: m.ssh_port, key: &key };
        let o = ssh::exec(&t, &["sudo".into(), "/usr/local/libexec/wsm-gui".into(), action.into()])?;
        let (out, err) = (String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        anyhow::ensure!(o.status.success(), "wsm-gui {action}: {}{}", err.trim(), out.trim());
        // The desktop session stays logged in and warm while hidden (see guest/wsm-gui.sh).
        if matches!(action, "start" | "stop" | "logout") && let Some(pid) = provider::running_pid(&d) {
            hostinfo::set_vm_window_visible(pid, action == "start");
        }
        Ok(json!({"out": format!("{out}{err}")}))
    }
}

impl Manager {
    /// What this daemon runs with, once at startup: the first thing to read in a bug report.
    /// `background = "always"`: resume (or boot) the session instance when the service starts, so
    /// switching to macOS is instant. In the background: the service answers requests meanwhile.
    pub fn background_start(self: &Arc<Self>) {
        let c = wsm_core::config::load();
        if c.background != "always" { return; }
        let name = c.session.instance;
        if !self.list().contains(&name) { warn!("background = always, but instance '{name}' does not exist ([session] instance)"); return; }
        let me = self.clone();
        std::thread::Builder::new().name("background".into()).spawn(move || {
            info!("background = always: starting '{name}'");
            if let Err(e) = me.start(&name, "none", false, &mut |_| {}) { warn!("background start of '{name}': {e:#}"); }
        }).ok();
    }

    pub fn log_startup(&self) {
        let q = self.rt.qemu();
        info!("wsmd {} on {} {}; QEMU {} ({}), accel {}", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH,
            q.display(), if q.exists() { "found" } else { "MISSING" }, provider::default_accel());
        let missing = self.rt.missing();
        if !missing.is_empty() { warn!("runtime incomplete: missing {missing:?} (wsm doctor)"); }
        #[cfg(target_os = "linux")]
        {
            info!("host: {} physical cores, {} MiB RAM, CPU {:?}", hostinfo::physical_core_count(),
                hostinfo::total_ram_mib().unwrap_or(0), hostinfo::cpu_vendor());
            match wsm_core::hypr::instance() {
                Some(i) => info!("Hyprland session {} (wayland {:?}, {})", i.signature, i.wl_socket, if i.discovered { "found on disk" } else { "inherited" }),
                None => debug!("no Hyprland session found"),
            }
            if let Err(e) = hostinfo::kvm_usable() { warn!("KVM not usable: {e}"); }
            if hostinfo::kvm_ignore_msrs() == Some(false) { warn!("kvm.ignore_msrs is off: macOS will panic at boot (wsm doctor)"); }
        }
        for n in self.list() {
            match self.load(&n) {
                Ok((m, d)) => info!("instance '{n}': {}, {} MiB, {} vCPUs, kind {}, gpu {}",
                    if let Some(pid) = provider::running_pid(&d) { format!("running (pid {pid})") } else if d.state().exists() { "suspended".into() } else { "stopped".into() },
                    m.ram_mib, m.vcpus, m.kind, m.gpu),
                Err(e) => warn!("instance '{n}': unreadable manifest: {e:#}"),
            }
        }
    }

    /// Every 15 s, for each running VM: is the host holding it back? Logs a one-line summary at
    /// debug level, and the problems (vCPUs starved, main thread saturated, guest RAM swapped,
    /// host memory/CPU/IO pressure) as warnings when they appear, change, or persist for 5 min.
    #[cfg(target_os = "linux")]
    pub fn health_loop(&self) {
        use wsm_core::health;
        let mut prev: HashMap<String, health::Sample> = HashMap::new();
        let mut reported: HashMap<String, (Vec<String>, Instant)> = HashMap::new();
        let mut clocks = (Instant::now(), SystemTime::now());
        loop {
            std::thread::sleep(Duration::from_secs(15));
            // The monotonic clock stops while the host sleeps; the wall clock doesn't. A gap means the
            // host was suspended (or its clock was stepped): running guests' clocks are now behind.
            let now_clocks = (Instant::now(), SystemTime::now());
            let gap = clock_gap(clocks, now_clocks);
            clocks = now_clocks;
            if gap.abs() >= 30.0 {
                info!("host clock jumped {gap:+.0}s against the monotonic clock (host sleep or clock change); resyncing running guests");
                for n in self.list() {
                    // A paused guest gets its clock set when it is unpaused.
                    if let Ok((m, d)) = self.load(&n) && provider::running_pid(&d).is_some() && !d.paused().exists() {
                        self.pool.invalidate(&n);
                        sync_clock_when_ready(&m, &d);
                    }
                }
            }
            for n in self.list() {
                let Ok((_, d)) = self.load(&n) else { continue };
                let Some(pid) = provider::running_pid(&d) else { prev.remove(&n); reported.remove(&n); continue };
                let Some(now) = health::sample(pid) else { continue };
                if let Some(p) = prev.get(&n).filter(|p| health::Sample::pid(p) == pid) {
                    let r = health::compare(p, &now);
                    debug!("health '{n}': {}", r.summary());
                    // Compare problems by their first words: the numbers move every sample.
                    let keys: Vec<String> = r.problems.iter().map(|p| p.split(':').next().unwrap_or(p).chars().filter(|c| !c.is_ascii_digit()).collect()).collect();
                    let due = match reported.get(&n) {
                        Some((k, t)) => *k != keys || (!keys.is_empty() && t.elapsed() >= Duration::from_secs(300)),
                        None => !keys.is_empty(),
                    };
                    if due {
                        if r.problems.is_empty() { info!("health '{n}': back to normal"); }
                        for p in &r.problems { warn!("health '{n}': {p}"); }
                        reported.insert(n.clone(), (keys, Instant::now()));
                    }
                }
                prev.insert(n, now);
            }
        }
    }
}

impl crate::dav::Backend for Manager {
    /// Resumes or starts a stopped instance when its drive is used.
    fn target(&self, name: &str) -> Result<(String, u16, PathBuf)> {
        self.start(name, "ssh", false, &mut |_| {})?;
        let (m, d) = self.load(name)?;
        Ok((m.user, m.ssh_port, d.keys().join("id_ed25519")))
    }
    /// Every file request counts as activity for the idle policy.
    fn touch(&self, name: &str) { Manager::touch(self, name); }
}

impl Manager {
    /// Start (once per daemon) the WebDAV bridge serving this instance's guest home to Windows.
    pub fn mount(self: &Arc<Self>, name: &str) -> Result<Value> {
        self.load(name)?;
        let mut mounts = self.mounts.lock().unwrap();
        let (port, token) = match mounts.get(name) {
            Some(m) => m.clone(),
            None => {
                let src = Arc::new(crate::dav::SftpSource { backend: self.clone(), name: name.to_string() });
                let m = crate::dav::serve(src, provider::random_hex(16))?;
                mounts.insert(name.to_string(), (m.port, m.token.clone()));
                (m.port, m.token)
            }
        };
        Ok(json!({"port": port, "token": token, "unc": format!(r"\\127.0.0.1@{port}\{token}")}))
    }

    /// Serve a Windows folder (once per daemon and folder) for guests to mount from 10.0.2.2.
    pub fn share(&self, folder: &str) -> Result<Value> {
        let dir = std::fs::canonicalize(folder).with_context(|| format!("shared folder {folder}"))?;
        anyhow::ensure!(dir.is_dir(), "{} is not a folder", dir.display());
        let key = dir.display().to_string();
        let mut mounts = self.mounts.lock().unwrap();
        let (port, token) = match mounts.get(&key) {
            Some(m) => m.clone(),
            None => {
                let m = crate::dav::serve(Arc::new(crate::dav::LocalSource(dir.clone())), provider::random_hex(16))?;
                mounts.insert(key, (m.port, m.token.clone()));
                (m.port, m.token)
            }
        };
        Ok(json!({"port": port, "token": token, "folder": dir.display().to_string(),
                  "url": format!("http://10.0.2.2:{port}/{token}")}))
    }
}

/// Seconds the wall clock moved beyond the monotonic clock between two readings.
#[cfg(target_os = "linux")]
fn clock_gap(a: (Instant, SystemTime), b: (Instant, SystemTime)) -> f64 {
    let mono = b.0.duration_since(a.0).as_secs_f64();
    let wall = match b.1.duration_since(a.1) { Ok(d) => d.as_secs_f64(), Err(e) => -e.duration().as_secs_f64() };
    wall - mono
}

/// Guest time stands still while suspended (partition time and TSC are restored as saved), so after a
/// resume the guest clock is behind by the suspend duration. Set it from the host once SSH answers,
/// the way a Mac re-reads its RTC on wake. Runs in the background so `wsm start --no-wait` stays fast.
fn sync_clock_when_ready(m: &Manifest, d: &InstanceDirs) {
    let (user, port, key) = (m.user.clone(), m.ssh_port, d.keys().join("id_ed25519"));
    std::thread::spawn(move || {
        let t = Target { user: &user, port, key: &key };
        let start = Instant::now();
        while !ssh::ready(&t) {
            if start.elapsed() > Duration::from_secs(90) {
                warn!("clock sync: SSH not ready 90s after resume; the guest clock may be behind");
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|x| x.as_secs()).unwrap_or(0);
        let cmd = format!("sudo -n /bin/date -u \"$(/bin/date -u -r {now} +%m%d%H%M%Y.%S)\" >/dev/null");
        match ssh::exec(&t, &[cmd]) {
            Ok(o) if o.status.success() => info!("clock sync: guest clock set {:.1}s after the request", start.elapsed().as_secs_f64()),
            Ok(o) => warn!("clock sync failed: {}", String::from_utf8_lossy(&o.stderr).trim()),
            Err(e) => warn!("clock sync failed: {e:#}"),
        }
    });
}

/// The newest `base-*.qcow2` under `<home>\bases`.
/// Newest base for a new instance: GPU instances need the full base; core instances prefer a lite base.
pub fn newest_base(home: &std::path::Path, gpu: bool) -> Option<PathBuf> {
    let all: Vec<_> = std::fs::read_dir(paths::bases_dir(home)).ok()?.flatten()
        .filter(|e| { let n = e.file_name().to_string_lossy().to_string(); n.ends_with(".qcow2") && !n.ends_with("-data.qcow2") }).collect();
    let lite = |e: &std::fs::DirEntry| e.file_name().to_string_lossy().starts_with("base-lite-");
    let mut v: Vec<_> = if gpu { all.into_iter().filter(|e| !lite(e)).collect() }
        else if all.iter().any(lite) { all.into_iter().filter(lite).collect() } else { all };
    v.sort_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
    v.last().map(|e| e.path())
}

/// Pin each vCPU thread to its own physical core (both SMT threads) and QEMU's other threads
/// (main loop: display refresh, VNC, block I/O) to the cores left over. Fewer migrations and no
/// emulator thread preempting the vCPU that runs WindowServer mean steadier frame times. Linux
/// only; `WSM_PIN=0` turns it off; skipped unless a core is left over for QEMU and the host.
#[cfg(target_os = "linux")]
fn pin_vcpus(d: &InstanceDirs, vcpus: usize) {
    if std::env::var("WSM_PIN").as_deref() == Ok("0") { debug!("vCPU pinning off (WSM_PIN=0)"); return; }
    let cores = hostinfo::physical_cores();
    let Some((plan, rest)) = hostinfo::vcpu_core_plan(&cores, vcpus) else {
        info!("vCPU pinning skipped: {vcpus} vCPUs on {} physical cores leaves none for QEMU and the host", cores.len());
        return;
    };
    let Ok(mut q) = Qmp::connect(&d.qmp_sock(), Duration::from_secs(5)) else { warn!("vCPU pinning: QMP unavailable"); return };
    let Ok(cpus) = q.execute("query-cpus-fast", json!({})) else { warn!("vCPU pinning: query-cpus-fast failed"); return };
    let failures = std::cell::Cell::new(0u32);
    let taskset = |cores: &str, tid: u64| {
        let mut c = Command::new("taskset");
        c.args(["-pc", cores, &tid.to_string()]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        if !c.status().is_ok_and(|s| s.success()) { failures.set(failures.get() + 1); }
    };
    let vcpu_tids: Vec<u64> = cpus.as_array().into_iter().flatten().filter_map(|c| c["thread-id"].as_u64()).collect();
    for (&tid, cores) in vcpu_tids.iter().zip(&plan) { taskset(cores, tid); }
    // The vCPUs' process: every other thread of it goes to the leftover cores.
    let Some(&first) = vcpu_tids.first() else { return };
    let Some(pid) = std::fs::read_to_string(format!("/proc/{first}/status")).ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("Tgid:").and_then(|v| v.trim().parse::<u64>().ok()))) else { return };
    let mut others = 0;
    for t in std::fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten() {
        if let Ok(tid) = t.file_name().to_string_lossy().parse::<u64>() && !vcpu_tids.contains(&tid) { taskset(&rest, tid); others += 1; }
    }
    if failures.get() > 0 {
        warn!("vCPU pinning: {} taskset calls failed (is util-linux installed?)", failures.get());
    } else {
        info!("pinned {} vCPU threads to cores {:?}; {others} QEMU threads to {rest}", vcpu_tids.len(), plan);
    }
}

/// Last `n` lines of a log file, for error messages.
fn tail_file(p: &std::path::Path, n: usize) -> String {
    let s = std::fs::read_to_string(p).unwrap_or_default();
    let v: Vec<&str> = s.lines().collect();
    v[v.len().saturating_sub(n)..].join("\n")
}

/// Take an instance's operation lock, logging when another operation holds it (a `wsm start` queued
/// behind a slow suspend looks like a hang otherwise).
pub(crate) fn acquire<'a>(l: &'a Mutex<()>, name: &str, op: &str) -> std::sync::MutexGuard<'a, ()> {
    if let Ok(g) = l.try_lock() { return g; }
    info!("{op} '{name}': waiting for another operation on this instance to finish");
    let t = timed!(5_000, "{op} '{name}': waiting for the instance lock");
    let g = l.lock().unwrap_or_else(|p| p.into_inner());
    drop(t);
    g
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn detects_host_sleep_as_clock_gap() {
        let (i, t) = (Instant::now(), SystemTime::now());
        let later = i + Duration::from_secs(15);
        assert!(clock_gap((i, t), (later, t + Duration::from_secs(15))).abs() < 0.001, "no gap when both clocks advance");
        assert!((clock_gap((i, t), (later, t + Duration::from_secs(615))) - 600.0).abs() < 0.001, "10 min of host sleep");
        assert!((clock_gap((i, t), (later, t - Duration::from_secs(45))) + 60.0).abs() < 0.001, "clock stepped back");
    }
}
