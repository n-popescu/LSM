//! QemuProvider: instance manifest -> QEMU argv + environment, and process lifecycle.
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::manifest::Manifest;
use crate::paths::InstanceDirs;

pub fn random_hex(bytes: usize) -> String {
    // 128-bit seed from the OS-randomised HashMap hasher; enough for MAC/serial identity, not a secret.
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    while out.len() < bytes * 2 {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out.truncate(bytes * 2);
    out
}

/// Files the installed runtime provides (see `wsm-setup.zip`).
#[derive(Debug, Clone)]
pub struct Runtime {
    pub dir: PathBuf,
    /// Another QEMU for one instance (Linux GPU instances: reims-vgpu's build), and its data dir.
    qemu_override: Option<(PathBuf, PathBuf)>,
}

impl Runtime {
    pub fn new(dir: PathBuf) -> Self { Self { dir, qemu_override: None } }
    /// The runtime one instance runs on: on Linux, a GPU instance runs reims-vgpu's QEMU.
    pub fn for_instance(&self, m: &Manifest) -> Runtime {
        if cfg!(windows) || !m.gpu { return self.clone(); }
        let r = crate::reims::Reims::new(self);
        Runtime { dir: self.dir.clone(), qemu_override: Some((r.qemu(), r.data_dir())) }
    }
    pub fn qemu(&self) -> PathBuf {
        if let Some((q, _)) = &self.qemu_override { return q.clone(); }
        self.tool("qemu", "qemu-system-x86_64")
    }
    pub fn qemu_img(&self) -> PathBuf { self.tool("qemu", "qemu-img") }
    pub fn bios_dir(&self) -> PathBuf {
        if let Some((_, d)) = &self.qemu_override { return d.clone(); }
        let own = self.dir.join("qemu").join("pc-bios");
        if cfg!(windows) || own.is_dir() { return own; }
        // Distribution QEMU: its data dir holds the option ROMs (efi-virtio.rom, ...).
        SYSTEM_QEMU_DATA.iter().map(PathBuf::from).find(|p| p.is_dir()).unwrap_or(own)
    }
    pub fn ovmf_code(&self) -> PathBuf { self.firmware(&["OVMF_CODE.fd"], SYSTEM_OVMF_CODE) }
    pub fn ovmf_vars(&self) -> PathBuf { self.firmware(&["OVMF_VARS.fd"], SYSTEM_OVMF_VARS) }
    pub fn rom(&self) -> PathBuf { self.dir.join("qemu").join("ReimsVgpu.rom") }
    /// 7-Zip (LGPL, shipped in the runtime): reads the installer ISO's HFS+ volume for the base builder.
    /// On Linux the distribution's `7z` (Arch: `7zip`) is used when none is bundled.
    pub fn seven_zip(&self) -> PathBuf { self.tool("tools", "7z") }
    pub fn oc_template(&self, vendor: &str) -> PathBuf {
        let name = format!("opencore-{vendor}.img");
        let own = self.dir.join("firmware").join(&name);
        if cfg!(windows) || own.exists() { return own; }
        // Packaged installs (PKGBUILD) put shared, read-only firmware under /usr/share/wsm.
        SYSTEM_WSM_DATA.iter().map(|d| Path::new(d).join("firmware").join(&name)).find(|p| p.exists()).unwrap_or(own)
    }
    pub fn missing(&self) -> Vec<PathBuf> {
        [self.qemu(), self.qemu_img(), self.ovmf_code(), self.ovmf_vars()]
            .into_iter()
            .filter(|p| !p.exists())
            .collect()
    }

    /// A runtime binary: `<runtime>/<sub>/<name>[.exe]` when bundled, else (Unix) the one on PATH.
    fn tool(&self, sub: &str, name: &str) -> PathBuf {
        let own = self.dir.join(sub).join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        if cfg!(windows) || own.exists() { return own; }
        crate::hostinfo::which(name).unwrap_or(own)
    }

    /// Bundled firmware first, then the distribution's edk2 build.
    fn firmware(&self, own: &[&str], system: &[&str]) -> PathBuf {
        let bundled = self.dir.join("firmware").join(own[0]);
        if cfg!(windows) || bundled.exists() { return bundled; }
        system.iter().map(PathBuf::from).find(|p| p.exists()).unwrap_or(bundled)
    }
}

/// Where distributions install QEMU's data files. Arch: /usr/share/qemu.
const SYSTEM_QEMU_DATA: &[&str] = &["/usr/share/qemu", "/usr/local/share/qemu"];
/// Non-secure-boot x64 OVMF. Arch `edk2-ovmf` ships the 4 MiB builds under /usr/share/edk2/x64;
/// Debian/Ubuntu and Fedora paths follow so the same binary works there.
const SYSTEM_OVMF_CODE: &[&str] = &[
    "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
    "/usr/share/edk2/x64/OVMF_CODE.fd",
    "/usr/share/OVMF/OVMF_CODE_4M.fd",
    "/usr/share/OVMF/OVMF_CODE.fd",
    "/usr/share/edk2/ovmf/OVMF_CODE.fd",
];
const SYSTEM_OVMF_VARS: &[&str] = &[
    "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
    "/usr/share/edk2/x64/OVMF_VARS.fd",
    "/usr/share/OVMF/OVMF_VARS_4M.fd",
    "/usr/share/OVMF/OVMF_VARS.fd",
    "/usr/share/edk2/ovmf/OVMF_VARS.fd",
];
const SYSTEM_WSM_DATA: &[&str] = &["/usr/share/wsm", "/usr/local/share/wsm"];

/// How a Linux desktop instance shows its screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Display {
    /// QEMU's own GTK window: redraws at the monitor's refresh rate, frames never leave the process.
    Gtk,
    /// Viewer over the VNC socket only: QEMU's VNC server refreshes at a fixed ~33 Hz.
    Vnc,
}

/// `WSM_DISPLAY` or `display` in config.toml: `gtk`, `viewer` (VNC socket + wsm-coherence/viewer),
/// or `auto`: the socket display when QEMU is the patched build, else GTK when this process can
/// reach a desktop session (Wayland or X) and QEMU has the GTK UI (Arch: `qemu-ui-gtk`), else VNC.
/// The QEMU probe runs once per process (wsmd is long-lived and spawns many VMs).
pub fn desktop_display(rt: &Runtime) -> Display {
    let configured = std::env::var("WSM_DISPLAY").ok().unwrap_or_else(|| crate::config::load().display);
    match configured.as_str() {
        "vnc" | "viewer" => return Display::Vnc,
        "gtk" => return Display::Gtk,
        _ => {}
    }
    // auto: with the patched QEMU the socket display keeps up with the monitor, and a VM whose screen
    // is not a GTK window survives the compositor exiting (logout, `wsm session`), so prefer it.
    if crate::hostinfo::qemu_vnc_refresh_patched(&rt.qemu()) { return Display::Vnc; }
    // Checked every start: wsmd may come up (systemd, at login) before the compositor does.
    let session = std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some()
        || crate::hypr::session_env().iter().any(|(k, _)| k == "WAYLAND_DISPLAY");
    if !session { return Display::Vnc; }
    static GTK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let gtk = *GTK.get_or_init(|| {
        let _t = crate::timed!(2_000, "probing QEMU for the GTK display");
        let o = Command::new(rt.qemu()).args(["-display", "help"]).output();
        o.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.trim() == "gtk"))
    });
    if gtk { Display::Gtk } else { Display::Vnc }
}

/// `DDDD:BB:DD.F` (lowercase hex), as in /sys/bus/pci/devices.
pub fn valid_pci_addr(a: &str) -> bool {
    let b = a.as_bytes();
    b.len() == 12 && b[4] == b':' && b[7] == b':' && b[10] == b'.'
        && a.chars().enumerate().all(|(i, c)| matches!(i, 4 | 7 | 10) || c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// The host's hypervisor: WHPX on Windows, KVM on Linux.
pub fn default_accel() -> &'static str {
    if cfg!(windows) { "whpx,hyperv=off" } else { "kvm" }
}

/// The accelerator to pass to QEMU. A manifest written on another host OS (an instance directory
/// copied from Windows) names an accelerator this host doesn't have: use the native one.
pub fn host_accel(configured: &str) -> String {
    let native_is_whpx = cfg!(windows);
    if configured.is_empty() || configured.starts_with("whpx") != native_is_whpx && !configured.starts_with("tcg") {
        default_accel().to_string()
    } else {
        configured.to_string()
    }
}

pub fn fwd(p: &Path) -> String { p.display().to_string().replace('\\', "/") }

/// One CPU model for every profile and the base builder: the aljus7 OpenCore + our AMD patches are
/// validated against it, and a base installed under one model must boot under the same one.
pub const CPU_MODEL: &str = "Haswell-noTSX,stepping=3,vendor=GenuineIntel,+ssse3,+sse4.2,+popcnt,+avx,+avx2,+aes,+xsave,+xsaveopt,-arat,-pcid,-tsc-deadline,enforce";

/// qcow2 metadata cache. Every guest read first maps the cluster through an L2 table; a miss costs an
/// extra host read. 16 MiB of L2 cache covers 128 GiB of 64 KiB clusters, so the whole 18 GB base plus
/// overlay stays cached. QEMU's default is only 1 MiB on Windows (8 GiB covered: random reads across a
/// full base thrash it). Linux defaults to up to 32 MiB but is given the same explicit value.
/// The memory is allocated lazily, and cache-clean-interval returns idle entries after 10 minutes.
pub const QCOW2_TUNING: &str = "l2-cache-size=16M,cache-clean-interval=600";

/// Host audio backend for the guest's USB sound card: `audio` in config.toml (`auto`, `off`, or a
/// QEMU audiodev driver such as `pipewire`, `pa`, `alsa`). `auto` takes the first of PipeWire,
/// PulseAudio (pipewire-pulse), ALSA that this QEMU was built with. Not on Windows hosts.
pub fn audio_backend(rt: &Runtime) -> Option<String> {
    if cfg!(windows) { return None; }
    let want = std::env::var("WSM_AUDIO").ok().unwrap_or_else(|| crate::config::load().audio);
    // Probed once per QEMU binary (GPU instances on Linux run reims-vgpu's build).
    static DRIVERS: std::sync::Mutex<Vec<(PathBuf, Vec<String>)>> = std::sync::Mutex::new(Vec::new());
    let q = rt.qemu();
    let known = DRIVERS.lock().unwrap().iter().find(|(p, _)| *p == q).map(|(_, d)| d.clone());
    let drivers = known.unwrap_or_else(|| {
        let o = Command::new(&q).args(["-audiodev", "help"]).output();
        let d: Vec<String> = o.map(|o| String::from_utf8_lossy(&o.stdout).lines().skip(1).map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()).unwrap_or_default();
        DRIVERS.lock().unwrap().push((q.clone(), d.clone()));
        d
    });
    match want.as_str() {
        "off" | "none" => None,
        // Only a backend whose server is there: QEMU refuses to start when its audiodev can't connect.
        "auto" | "" => ["pipewire", "pa", "alsa"].into_iter().find(|d| drivers.iter().any(|x| x == d) && audio_up(d)).map(str::to_string),
        d => Some(d.to_string()),
    }
}

/// Whether the sound server for a QEMU audiodev driver is there to connect to.
fn audio_up(driver: &str) -> bool {
    let rt_dir = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from);
    match driver {
        "pipewire" => rt_dir.as_ref().is_some_and(|r| r.join("pipewire-0").exists()),
        "pa" => rt_dir.as_ref().is_some_and(|r| r.join("pulse").join("native").exists()),
        "alsa" => Path::new("/dev/snd").exists(),
        _ => false,
    }
}

/// Some sound server is running, whether or not this QEMU has a driver for it.
pub fn audio_server_up() -> bool { ["pipewire", "pa"].into_iter().any(audio_up) }

const AUDIO_DEVICE: &str = "usb-audio,id=audio,bus=xhci.0,audiodev=snd0";

/// Unplug the sound card (before a save). True if there was one.
pub fn unplug_audio(q: &mut crate::qmp::Qmp) -> bool {
    if q.execute("device_del", serde_json::json!({"id": "audio"})).is_err() { return false; }
    // USB unplug needs no guest cooperation; wait for QEMU to finish it.
    let t = std::time::Instant::now();
    while t.elapsed() < std::time::Duration::from_secs(3) {
        let gone = q.execute("qom-list", serde_json::json!({"path": "/machine/peripheral"}))
            .map(|v| !v.as_array().is_some_and(|a| a.iter().any(|p| p["name"] == "audio"))).unwrap_or(true);
        if gone { log::debug!("sound card unplugged for the save in {} ms", t.elapsed().as_millis()); return true; }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    log::warn!("the sound card was still attached 3 s after unplugging it");
    true
}

/// Plug the sound card in (after a resume, or after a failed save). No-op without audio.
pub fn plug_audio(q: &mut crate::qmp::Qmp) {
    let mut args = serde_json::Map::new();
    for kv in AUDIO_DEVICE.split(',') {
        match kv.split_once('=') {
            Some((k, v)) => { args.insert(k.into(), v.into()); }
            None => { args.insert("driver".into(), kv.into()); }
        }
    }
    match q.execute("device_add", serde_json::Value::Object(args)) {
        Ok(_) => log::debug!("sound card plugged in"),
        Err(e) => if !format!("{e:#}").contains("snd0") { log::warn!("plugging the sound card back in: {e:#}"); },
    }
}

/// What the guest's virtual hardware looks like beyond the manifest: a saved state only resumes into
/// the same hardware, so a change (audio turned on, a new device) means a cold boot.
pub fn hw_signature(rt: &Runtime) -> String {
    format!("r2;audio={}", if audio_backend(rt).is_some() { "usb" } else { "none" })
}

/// The AppleSMC device macOS requires (QEMU's documented OSK string).
pub const APPLESMC: &str = "isa-applesmc,osk=ourhardworkbythesewordsguardedpleasedontsteal(c)AppleComputerInc";

/// QEMU command line. `incoming` adds `-incoming unix:<instance>/migrate.sock` for a resume.
pub fn build_argv(m: &Manifest, d: &InstanceDirs, rt: &Runtime, incoming: bool) -> Vec<String> {
    let rt = &rt.for_instance(m);
    // Linux GPU instance: reims-vgpu's reims-graphics-pci (Metal in the guest, Vulkan on the host).
    let reims = m.gpu && !cfg!(windows);
    let mut a: Vec<String> = Vec::new();
    let mut p = |s: &str| a.push(s.to_string());
    p("-L"); p(&fwd(&rt.bios_dir()));
    // debug-threads names QEMU's threads ("CPU 0/KVM", ...), so pinning, `wsm doctor` and the health
    // log can tell vCPUs from the display and I/O threads. Linux only.
    p("-name"); p(&if cfg!(windows) { format!("wsm-{}", m.name) } else { format!("wsm-{},debug-threads=on", m.name) });
    if reims {
        // The device's library imports guest RAM into Vulkan through udmabuf: RAM must be a shared
        // memfd, allocated whole at start (no huge-page faults stalling vCPUs later). Its 1 GiB
        // BAR 2 must fit below 4 GiB, which q35 only leaves room for with 1 GiB of RAM there.
        p("-machine"); p("q35,memory-backend=ram,dump-guest-core=off,max-ram-below-4g=1G");
        p("-object"); p(&format!("memory-backend-memfd,id=ram,size={}M,share=on,prealloc=on,prealloc-threads={}",
            m.ram_mib, m.vcpus.clamp(1, 8)));
    } else {
        p("-machine"); p("q35");
    }
    p("-accel"); p(&host_accel(&m.accel));
    // Invariant TSC gives macOS a stable, cheap clocksource (smoother timing), but QEMU refuses to
    // migrate a VM that has it: only for instances that can't be suspended anyway.
    // The CPUID hypervisor bit stays: Apple Account sign-in fails on a VM (Tahoe asks for Apple's
    // own virtual machine attestation, AppleVirtualPlatform), but hiding the bit makes XNU run
    // XCPM power management on the virtual CPU, which panics (xcpm_enable_pstate_ctrs, page fault).
    if reims {
        // vmware-cpuid-freq hands macOS the TSC frequency directly (upstream's measured setup).
        p("-cpu"); p(&format!("{CPU_MODEL},+invtsc,vmware-cpuid-freq=on"));
    } else if m.unsuspendable() && !cfg!(windows) {
        p("-cpu"); p(&format!("{CPU_MODEL},+invtsc"));
    } else {
        p("-cpu"); p(CPU_MODEL);
    }
    p("-smp"); p(&format!("{n},sockets=1,cores={n},threads=1", n = m.vcpus));
    p("-m"); p(&format!("{}M", m.ram_mib));
    // No S3/S4 for any guest: macOS idle-sleeps a VM nobody is "using", which takes the NIC (and every
    // SSH session) down until something wakes it (round 3: `ACPI SLEEP … acpi_sleep_kernel` on serial).
    for g in ["ICH9-LPC.disable_s3=1", "ICH9-LPC.disable_s4=1"] {
        p("-global"); p(g);
    }
    if m.gpu {
        p("-global"); p("ICH9-LPC.acpi-pci-hotplug-with-bridge-support=off");
        // reims-vgpu's QEMU is newer: the link properties lost their x- prefix there.
        p("-device"); p(if reims { "pcie-root-port,bus=pcie.0,addr=0x1,slot=1,speed=16,width=32" }
            else { "pcie-root-port,bus=pcie.0,addr=0x1,slot=1,x-speed=16,x-width=32" });
    }
    p("-device"); p(APPLESMC);
    p("-drive"); p(&format!("if=pflash,format=raw,readonly=on,file={}", fwd(&rt.ovmf_code())));
    p("-drive"); p(&format!("if=pflash,format=raw,file={}", fwd(&d.vars())));
    p("-smbios"); p(&format!("type=1,serial={},uuid={}", m.smbios_serial, m.smbios_uuid));
    p("-smbios"); p("type=2");
    p("-device"); p("ich9-ahci,id=sata,addr=0x2");
    // Read-only, as the builder has it: macOS (an installer, an update, whatever ran before a
    // panic) has emptied a writable OpenCore volume's EFI/ mid-run, and the restart inside the same
    // QEMU then found "no bootable device". ide-hd refuses read-only drives; virtio-blk takes them.
    p("-drive"); p(&format!("id=opencore,if=none,format=raw,readonly=on,file={}", m.oc_image.replace('\\', "/")));
    p("-device"); p("virtio-blk-pci,drive=opencore,addr=0x6,bootindex=1");
    p("-drive"); p(&format!("id=disk,if=none,format=qcow2,discard=unmap,detect-zeroes=unmap,{QCOW2_TUNING},file={}", fwd(&d.disk())));
    p("-device"); p("ide-hd,bus=sata.3,drive=disk,rotation_rate=1");
    if d.config_disk().exists() {
        p("-drive"); p(&format!("id=cfg,if=none,format=raw,snapshot=on,file={}", fwd(&d.config_disk())));
        p("-device"); p("ide-hd,bus=sata.4,drive=cfg");
    }
    if d.data_disk().exists() {
        p("-drive"); p(&format!("id=data,if=none,format=qcow2,discard=unmap,detect-zeroes=unmap,{QCOW2_TUNING},file={}", fwd(&d.data_disk())));
        p("-device"); p("ide-hd,bus=sata.5,drive=data,rotation_rate=1");
    }
    p("-netdev"); p(&format!("user,id=net0,ipv6=off,hostfwd=tcp:127.0.0.1:{}-:22", m.ssh_port));
    p("-device"); p(&format!("virtio-net-pci,netdev=net0,id=net0,mac={},addr=0x3", m.mac));
    if reims {
        p("-vga"); p("none");
        let r = crate::reims::Reims::new(rt);
        p("-device"); p(&format!("reims-graphics-pci,id=gfx,bus=pcie.0,addr=0x4,romfile={},resolution={}", fwd(&r.rom()), m.display));
    } else if m.gpu {
        p("-vga"); p("none");
        let dev = serde_json::json!({
            "driver": "apple-gfx-pci", "id": "gfx", "bus": "pcie.0", "addr": "0x4", "displays": 1,
            "resolution": m.display, "romfile": fwd(&rt.rom()),
            "display-modes": [format!("{}@60", m.display), "1280x720@60"]
        });
        p("-device"); p(&dev.to_string());
    } else if cfg!(windows) {
        p("-device"); p("VGA");
    } else {
        // Linux desktop: macOS has no driver for any QEMU GPU, so it draws into the firmware
        // framebuffer. 32 MiB of VRAM fits up to 3840x2160x32 (16 MiB stops short of 2560x1600).
        p("-device"); p("VGA,vgamem_mb=32");
    }
    p("-device"); p("qemu-xhci,id=xhci,addr=0x5,p2=8,p3=6,conditional-intr-mapping=on");
    p("-device"); p("usb-kbd,id=kbd,bus=xhci.0");
    p("-device"); p("usb-tablet,id=tablet,bus=xhci.0");
    // Sound: a USB Audio Class device, which macOS drives without any extra kext, played through the
    // host's PipeWire/PulseAudio/ALSA.
    // It cannot be migrated: suspend unplugs it, so a resumed VM starts without it and gets it
    // plugged back once running (`plug_audio`); macOS sees the sound card reconnect.
    if let Some(drv) = audio_backend(rt) {
        p("-audiodev"); p(&format!("{drv},id=snd0"));
        if !incoming { p("-device"); p(AUDIO_DEVICE); }
    }
    // VFIO: one PCIe root port per host slot, the slot's functions kept together (a GPU and its HDMI
    // audio must stay one multifunction device for the driver to bind).
    let mut slots: Vec<(&str, Vec<&str>)> = Vec::new();
    for a in &m.passthrough {
        let (slot, func) = a.rsplit_once('.').unwrap_or((a, "0"));
        match slots.iter_mut().find(|(s, _)| *s == slot) { Some((_, f)) => f.push(func), None => slots.push((slot, vec![func])) }
    }
    for (i, (slot, funcs)) in slots.iter().enumerate() {
        p("-device"); p(&format!("pcie-root-port,id=vfio{i},bus=pcie.0,chassis={},slot={}", 10 + i, 10 + i));
        for f in funcs {
            let mf = if *f == "0" && funcs.len() > 1 { ",multifunction=on" } else { "" };
            p("-device"); p(&format!("vfio-pci,host={slot}.{f},bus=vfio{i},addr=00.{f}{mf}"));
        }
    }
    if !cfg!(windows) && !m.gpu && desktop_display(rt) == Display::Gtk {
        // The desktop window: no menu or tabs, scaled to the window, grabs the keyboard while the
        // pointer is inside (so Cmd/Super shortcuts reach macOS), and closing it never kills the VM.
        let gl = if std::env::var("WSM_GTK_GL").as_deref() == Ok("1") { ",gl=on" } else { "" };
        p("-display"); p(&format!("gtk,show-menubar=off,show-tabs=off,zoom-to-fit=on,window-close=off,grab-on-hover=on{gl}"));
    } else {
        p("-display"); p("none");
    }
    if !cfg!(windows) {
        // Always-on, viewer-on-demand display (`wsm gui start`): like the hidden GPU window on Windows,
        // the desktop keeps running while no window shows it. A socket file, not a TCP port.
        p("-vnc"); p(&format!("unix:{}", fwd(&d.vnc_sock())));
    }
    p("-monitor"); p("none");
    p("-chardev"); p(&format!("socket,id=ser0,path={},server=on,wait=off", fwd(&d.serial_sock())));
    p("-serial"); p("chardev:ser0");
    p("-msg"); p("timestamp=on");
    p("-qmp"); p(&format!("unix:{},server=on,wait=off", fwd(&d.qmp_sock())));
    p("-no-shutdown");
    if incoming {
        p("-incoming"); p(&format!("unix:{}", fwd(&d.migrate_sock())));
    }
    a
}

/// Environment for the QEMU process (never leaks into the user's session).
pub fn build_env(m: &Manifest, rt: &Runtime, logs: &Path) -> Vec<(String, String)> {
    let sep = if cfg!(windows) { ';' } else { ':' };
    let mut e = vec![
        ("WSM_WHPX_ALLOW_MIGRATION".to_string(), "1".to_string()),
        ("PATH".to_string(), format!("{}{sep}{}", rt.dir.join("qemu").display(), std::env::var("PATH").unwrap_or_default())),
        ("TMP".to_string(), logs.display().to_string()),
        ("TEMP".to_string(), logs.display().to_string()),
    ];
    #[cfg(unix)]
    e.push(("TMPDIR".to_string(), logs.display().to_string()));
    // Stock QEMU's VNC server refreshes at most every 30 ms (~33 Hz). QEMU built with
    // packaging/arch/qemu-wsm reads this and keeps up with the monitor (7 ms at 144 Hz); stock
    // QEMU ignores it.
    #[cfg(target_os = "linux")]
    {
        e.push(("QEMU_VNC_REFRESH_MS".into(), vnc_refresh_ms(refresh_hz()).to_string()));
        e.extend(crate::hypr::session_env());
    }
    if m.gpu && !cfg!(windows) {
        // Headless unless asked: the device still feeds QEMU's console, so the VNC socket (coherence,
        // viewer) shows the accelerated desktop. With gpu_window the library also opens its window.
        if !crate::config::load().gpu_window { e.push(("REIMS_VGPU_WINDOW".into(), "0".into())); }
        // The window is the macOS desktop under Linux windows (wsm session): a click into it must
        // not capture the pointer or the keyboard away from them. The pointer goes in as the tablet.
        else { e.push(("REIMS_VGPU_WINDOW_CAPTURE".into(), "0".into())); }
        e.push(("REIMS_VGPU_LOG".into(), "info".into()));
        // Without its window the library offers macOS one fixed mode (1920x1080, 60 Hz);
        // packaging/arch/reims/headless-mode.patch makes it this one: the instance's size at the
        // guest monitor's refresh rate. An unpatched build ignores it.
        #[cfg(target_os = "linux")]
        e.push(("REIMS_VGPU_HEADLESS_MODE".into(), headless_mode(&m.display, refresh_hz())));
    } else if m.gpu {
        e.push(("REIMS_VGPU_WINDOW".into(), "1".into()));
        e.push(("REIMS_VGPU_LOG".into(), "info".into()));
        e.push(("REIMS_VGPU_STATS".into(), "1".into()));
        e.push(("REIMS_VGPU_LAB_LOG_DIR".into(), fwd(logs)));
    }
    e
}

/// Refresh rate to aim for: `WSM_REFRESH_HZ`, else the focused Hyprland monitor's, else 60.
#[cfg(target_os = "linux")]
fn refresh_hz() -> f64 {
    std::env::var("WSM_REFRESH_HZ").ok().and_then(|v| v.parse().ok())
        .or_else(|| crate::hypr::available().then(crate::hypr::focused_monitor).flatten().map(|m| m.2))
        .unwrap_or(60.0)
}

/// `REIMS_VGPU_HEADLESS_MODE` for a display of `size` (`2560x1440`) at `hz`, rounded to whole hertz
/// (a 179.96 Hz monitor offers 180).
pub fn headless_mode(size: &str, hz: f64) -> String {
    let hz = if hz.is_finite() && hz >= 1.0 { hz.round() as u32 } else { 60 };
    format!("{}@{hz}", size.trim())
}

/// One frame at `hz`, in whole milliseconds rounded down (so 144 Hz → 6 ms, never slower than
/// the monitor), within what the patched QEMU accepts (4..=30).
pub fn vnc_refresh_ms(hz: f64) -> u32 {
    if hz.is_nan() || hz <= 0.0 { return 30; }
    ((1000.0 / hz) as u32).clamp(4, 30)
}

/// Rotate `name.log` -> `name.log.1` .. keeping `keep` generations.
pub fn rotate_log(dir: &Path, name: &str, keep: usize) {
    for i in (1..keep).rev() {
        let _ = std::fs::rename(dir.join(format!("{name}.{i}")), dir.join(format!("{name}.{}", i + 1)));
    }
    let _ = std::fs::rename(dir.join(name), dir.join(format!("{name}.1")));
}

pub fn spawn(m: &Manifest, d: &InstanceDirs, rt: &Runtime, incoming: bool) -> Result<u32> {
    let rt = &rt.for_instance(m);
    std::fs::create_dir_all(d.logs())?;
    rotate_log(&d.logs(), "qemu.err.log", 5);
    rotate_log(&d.logs(), "serial.log", 5);
    rotate_log(&d.logs(), "serial-timed.log", 5);
    let err = std::fs::File::create(d.logs().join("qemu.err.log"))?;
    let out = std::fs::File::create(d.logs().join("qemu.out.log"))?;
    let mut cmd = Command::new(rt.qemu());
    cmd.args(build_argv(m, d, rt, incoming))
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    for (k, v) in build_env(m, rt, &d.logs()) {
        cmd.env(k, v);
    }
    // packaging/arch/reims/gpu-export.patch: display 0's frames as dma-bufs for wsm-coherence
    // (`--gpu`), with no read-back into QEMU and no VNC frames. An unpatched build ignores it.
    #[cfg(target_os = "linux")]
    // `WSM_GPU_EXPORT=0` in wsmd's environment leaves it off (VNC frames), to tell its faults apart.
    if m.gpu && !crate::config::load().gpu_window {
        let _ = std::fs::remove_file(d.gpu_sock());
    }
    #[cfg(target_os = "linux")]
    if m.gpu && !crate::config::load().gpu_window && std::env::var_os("WSM_GPU_EXPORT").is_none_or(|v| v != "0") {
        cmd.env("REIMS_VGPU_EXPORT_SOCKET", d.gpu_sock());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP: QEMU must outlive the CLI/service console.
        cmd.creation_flags(0x0800_0000 | 0x0000_0200);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group: a Ctrl-C in the terminal that started wsmd must not reach QEMU.
        cmd.process_group(0);
    }
    let argv = build_argv(m, d, rt, incoming);
    log::debug!("spawn '{}': {} {}", m.name, rt.qemu().display(), argv.join(" "));
    log::debug!("spawn '{}': env {:?}", m.name, build_env(m, rt, &d.logs()).iter()
        .filter(|(k, _)| k != "PATH").map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>());
    let t = crate::timed!(1_500, "spawn QEMU for '{}'", m.name);
    let mut child = cmd.spawn().with_context(|| format!("starting {}", rt.qemu().display()))?;
    let pid = child.id();
    drop(t);
    log::info!("QEMU for '{}' started: pid {pid}, {} display, {}", m.name,
        if m.gpu { (if cfg!(windows) { "apple-gfx" } else { "reims-graphics, VNC" }).to_string() } else { format!("{:?}", desktop_display(rt)) }, if incoming { "incoming migration" } else { "cold boot" });
    // Reap QEMU when it exits and say how: a crash otherwise only shows up as "not running" later.
    {
        let (name, err_log, t0) = (m.name.clone(), d.logs().join("qemu.err.log"), std::time::Instant::now());
        let _ = std::thread::Builder::new().name(format!("qemu-{}", m.name)).spawn(move || {
            let Ok(st) = child.wait() else { return };
            let up = crate::logging::human(t0.elapsed());
            if st.success() {
                log::info!("QEMU for '{name}' (pid {pid}) exited normally after {up}");
            } else {
                let tail = std::fs::read_to_string(&err_log).unwrap_or_default();
                let lines: Vec<&str> = tail.lines().collect();
                log::warn!("QEMU for '{name}' (pid {pid}) exited with {st} after {up}; qemu.err.log ends:\n{}",
                    lines[lines.len().saturating_sub(12)..].join("\n"));
            }
        });
    }
    std::fs::write(d.pid(), pid.to_string())?;
    if let Some(created) = process_identity(pid) {
        std::fs::write(d.pid().with_extension("identity"), created.to_string())?;
    }
    // Linux + Hyprland: park the desktop window on the hidden special workspace before returning, so
    // `wsm gui start` (which shows it) can't race with this.
    #[cfg(unix)]
    if !m.gpu && desktop_display(rt) == Display::Gtk && crate::hypr::available() {
        let t = crate::timed!(2_000, "'{}': QEMU window to appear in Hyprland", m.name);
        match crate::hypr::wait_window(pid, std::time::Duration::from_secs(5)) {
            Some(w) => { drop(t); crate::hypr::hide(&w); log::debug!("'{}': desktop window {} parked on {}", m.name, w.address, crate::hypr::HIDDEN) }
            None => { t.cancel(); log::warn!("'{}': QEMU's window did not appear in Hyprland within 5 s; it may show on the current workspace", m.name) }
        }
    }
    if m.gpu && cfg!(windows) {
        std::thread::spawn(move || {
            for _ in 0..300 {
                if !pid_alive(pid) || crate::hostinfo::set_vm_window_visible(pid, false) { break; }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });
    }
    Ok(pid)
}

pub fn pid_alive(pid: u32) -> bool {
    process_identity(pid).is_some()
}

/// Linux: `/proc/<pid>/stat` field 22 (start time in clock ticks since boot) identifies the process
/// across PID reuse; a zombie counts as gone. No subprocess per check.
#[cfg(unix)]
fn process_identity(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm (field 2) may contain spaces and parentheses: parse after the last ')'.
    let rest = &stat[stat.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    if matches!(f.first(), Some(&"Z") | Some(&"X")) { return None; }
    f.get(19)?.parse().ok()
}

/// Query the process directly instead of launching tasklist for every `exec`.
/// Creation time also distinguishes a stale PID from a newly reused one.
#[cfg(windows)]
fn process_identity(pid: u32) -> Option<u64> {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetExitCodeProcess(h: *mut c_void, code: *mut u32) -> i32;
        fn GetProcessTimes(h: *mut c_void, created: *mut u64, exited: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
        fn CloseHandle(h: *mut c_void) -> i32;
    }
    unsafe {
        let h = OpenProcess(0x1000, 0, pid);
        if h.is_null() { return None; }
        let (mut code, mut created, mut exited, mut kernel, mut user) = (0, 0, 0, 0, 0);
        let live = GetExitCodeProcess(h, &mut code) != 0 && code == 259;
        let times = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        CloseHandle(h);
        (live && times).then_some(created)
    }
}

/// PID recorded for this instance if (and only if) that process still exists.
pub fn running_pid(d: &InstanceDirs) -> Option<u32> {
    let pid: u32 = std::fs::read_to_string(d.pid()).ok()?.trim().parse().ok()?;
    if let Ok(recorded) = std::fs::read_to_string(d.pid().with_extension("identity"))
        && process_identity(pid) != recorded.trim().parse::<u64>().ok() {
            log::debug!("{}: pid {pid} is gone or reused by another process; removing the stale pid file", d.root.display());
            let _ = std::fs::remove_file(d.pid());
            return None;
    }
    if pid_alive(pid) { Some(pid) } else {
        log::debug!("{}: QEMU pid {pid} is no longer running; removing the stale pid file", d.root.display());
        let _ = std::fs::remove_file(d.pid());
        None
    }
}

pub fn kill(pid: u32) {
    log::warn!("killing QEMU pid {pid}");
    #[cfg(windows)]
    let mut c = { let mut c = Command::new("taskkill"); c.args(["/F", "/PID", &pid.to_string()]); c };
    #[cfg(not(windows))]
    let mut c = { let mut c = Command::new("kill"); c.args(["-KILL", &pid.to_string()]); c };
    let _ = crate::ssh::hidden(&mut c).output();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(gpu: bool) -> (Manifest, InstanceDirs, Runtime) {
        let mut m = Manifest::new("default", "b.qcow2", gpu, 2222);
        m.oc_image = "C:/oc.img".into();
        (m, InstanceDirs::new(Path::new("C:/w"), "default"), Runtime::new("C:/rt".into()))
    }

    #[test]
    fn headless_argv_has_serial_socket_and_no_gfx() {
        let (m, d, rt) = fixture(false);
        let a = build_argv(&m, &d, &rt, false);
        assert!(a.iter().any(|x| x.starts_with("socket,id=ser0,path=C:/w/instances/default/serial.sock,server=on")));
        assert!(a.iter().any(|x| x.starts_with("unix:C:/w/instances/default/qmp.sock,server=on")));
        assert!(!a.iter().any(|x| x.contains("127.0.0.1") && !x.contains("hostfwd")), "only SSH may use loopback TCP");
        assert!(!a.iter().any(|x| x.contains("apple-gfx-pci")));
        assert!(!a.contains(&"-incoming".to_string()));
        assert!(a.iter().any(|x| x == "ICH9-LPC.disable_s3=1"), "headless guests must not be able to sleep");
        assert!(a.iter().any(|x| x.starts_with("id=disk,") && x.contains("l2-cache-size=16M")), "qcow2 cache tuning");
    }

    #[test]
    fn gpu_argv_has_device_and_incoming() {
        let (m, d, rt) = fixture(true);
        let a = build_argv(&m, &d, &rt, true);
        assert!(a.iter().any(|x| x.contains(if cfg!(windows) { "apple-gfx-pci" } else { "reims-graphics-pci" })));
        assert!(a.windows(2).any(|w| w[0] == "-incoming" && w[1] == "unix:C:/w/instances/default/migrate.sock"));
        assert!(a.windows(2).any(|w| w[0] == "-m" && w[1] == "4096M"));
    }

    #[cfg(not(windows))]
    #[test]
    fn linux_gpu_argv_is_reims_vgpu_with_vnc() {
        let (m, d, rt) = fixture(true);
        let a = build_argv(&m, &d, &rt, false);
        let has = |w0: &str, w1: &str| a.windows(2).any(|w| w[0] == w0 && w[1] == w1);
        assert!(has("-machine", "q35,memory-backend=ram,dump-guest-core=off,max-ram-below-4g=1G"));
        assert!(a.iter().any(|x| x.starts_with("memory-backend-memfd,id=ram,size=4096M,share=on,prealloc=on")));
        assert!(a.iter().any(|x| x == "reims-graphics-pci,id=gfx,bus=pcie.0,addr=0x4,romfile=C:/rt/reims/ReimsGraphics.rom,resolution=1920x1080"));
        assert!(has("-vga", "none") && has("-display", "none"));
        assert!(has("-vnc", "unix:C:/w/instances/default/vnc.sock"), "coherence and the viewer read the VNC socket");
        assert!(has("-L", "C:/rt/reims/share/qemu"), "reims-vgpu's QEMU uses its own firmware dir");
        assert!(a.iter().any(|x| x.ends_with(",+invtsc,vmware-cpuid-freq=on")));
        assert!(a.iter().any(|x| x.ends_with("drive=opencore,addr=0x6,bootindex=1") && x.starts_with("virtio-blk-pci")), "OpenCore read-only on virtio");
        assert!(a.iter().any(|x| x.contains("speed=16,width=32") && !x.contains("x-speed")));
        assert!(!a.iter().any(|x| x.contains("VGA")));
        assert_eq!(rt.for_instance(&m).qemu(), Path::new("C:/rt/reims/bin/qemu-system-x86_64"));
        let (core, _, _) = fixture(false);
        assert_eq!(rt.for_instance(&core).qemu(), rt.qemu());
        let env = build_env(&m, &rt, Path::new("/tmp"));
        assert!(env.iter().any(|(k, v)| k == "REIMS_VGPU_WINDOW" && v == "0"), "headless by default");
        assert!(env.iter().any(|(k, v)| k == "REIMS_VGPU_HEADLESS_MODE" && v.starts_with(&format!("{}@", m.display))));
        assert_eq!(headless_mode("2560x1440", 179.96), "2560x1440@180");
        assert_eq!(headless_mode("1920x1080", f64::NAN), "1920x1080@60");
    }

    #[test]
    fn refresh_interval() {
        assert_eq!(vnc_refresh_ms(60.0), 16);
        assert_eq!(vnc_refresh_ms(143.98), 6);
        assert_eq!(vnc_refresh_ms(240.0), 4);
        assert_eq!(vnc_refresh_ms(500.0), 4);
        assert_eq!(vnc_refresh_ms(20.0), 30);
        assert_eq!(vnc_refresh_ms(0.0), 30);
    }

    #[test]
    fn passthrough_groups_functions_per_slot() {
        let (mut m, d, rt) = fixture(false);
        m.passthrough = vec!["0000:03:00.0".into(), "0000:03:00.1".into(), "0000:07:00.0".into()];
        let a = build_argv(&m, &d, &rt, false);
        assert!(a.iter().any(|x| x == "vfio-pci,host=0000:03:00.0,bus=vfio0,addr=00.0,multifunction=on"));
        assert!(a.iter().any(|x| x == "vfio-pci,host=0000:03:00.1,bus=vfio0,addr=00.1"));
        assert!(a.iter().any(|x| x == "vfio-pci,host=0000:07:00.0,bus=vfio1,addr=00.0"));
        assert!(valid_pci_addr("0000:0b:00.0") && !valid_pci_addr("0b:00.0") && !valid_pci_addr("0000:0B:00.0"));
    }

    #[test]
    fn accel_follows_host() {
        assert_eq!(host_accel("tcg"), "tcg");
        if cfg!(windows) {
            assert_eq!(host_accel("kvm"), "whpx,hyperv=off");
        } else {
            assert_eq!(host_accel("whpx,hyperv=off"), "kvm");
            assert_eq!(host_accel("kvm"), "kvm");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn own_process_is_alive_and_identified() {
        let me = std::process::id();
        assert!(pid_alive(me));
        assert!(process_identity(me).is_some());
        assert!(!pid_alive(u32::MAX - 1));
    }
}
