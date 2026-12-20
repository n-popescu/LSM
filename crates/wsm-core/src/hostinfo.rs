//! Host probing for `wsm doctor` and OpenCore variant selection. Nothing here needs admin.
use std::process::Command;

/// A detached daemon must not inherit the caller's capture pipes through its launcher.
/// Commands with Stdio::inherit still receive their own explicit duplicated standard handles.
pub fn private_standard_handles() {
    #[cfg(windows)]
    unsafe {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetStdHandle(which: u32) -> isize;
            fn SetHandleInformation(handle: isize, mask: u32, flags: u32) -> i32;
        }
        for which in [-10i32, -11, -12] {
            let handle = GetStdHandle(which as u32);
            if handle != 0 && handle != -1 { SetHandleInformation(handle, 1, 0); }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuVendor {
    Intel,
    Amd,
    Other,
}

impl CpuVendor {
    /// Name used for the OpenCore template file (`opencore-<name>.img`).
    ///
    /// The AMD template carries patches for WHPX/Hyper-V gaps on AMD hosts (CPUID leaves 2/4/5 not
    /// exiting to QEMU, Intel-only MSRs #GP'ing without reaching QEMU; docs/AMD-OPENCORE-PATCHES.md).
    /// KVM virtualises CPUID completely and, with kvm.ignore_msrs=1, absorbs those MSR accesses, so
    /// the Intel-vendor guest CPU needs no AMD patches there: Linux uses the Intel template on any
    /// x86 host. `WSM_OC_VARIANT=amd|intel` overrides the choice.
    pub fn oc_variant(self) -> &'static str {
        match std::env::var("WSM_OC_VARIANT").as_deref() {
            Ok("amd") => return "amd",
            Ok("intel") => return "intel",
            _ => {}
        }
        if !cfg!(windows) { return "intel"; }
        match self {
            CpuVendor::Intel => "intel",
            _ => "amd",
        }
    }
}

pub fn cpu_vendor() -> CpuVendor {
    #[cfg(windows)]
    let id = std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_default();
    #[cfg(not(windows))]
    let id = std::fs::read_to_string("/proc/cpuinfo").ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("vendor_id")).map(str::to_string))
        .unwrap_or_default();
    if id.contains("GenuineIntel") {
        CpuVendor::Intel
    } else if id.contains("AuthenticAMD") {
        CpuVendor::Amd
    } else {
        CpuVendor::Other
    }
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let mut c = Command::new(cmd);
    c.args(args);
    let o = crate::ssh::hidden(&mut c).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// First match for `name` on PATH (an executable regular file).
pub fn which(name: &str) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(name);
    if p.components().count() > 1 { return p.is_file().then(|| p.to_path_buf()); }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|c| {
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt; c.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) }
        #[cfg(not(unix))]
        { c.is_file() }
    })
}

#[cfg(not(windows))]
pub fn gpus() -> Vec<String> {
    // lspci (pciutils) when present; class 03xx is display. Fallback: DRM card vendors from sysfs.
    if let Some(out) = run("lspci", &["-mm"]) {
        let v: Vec<String> = out.lines().filter(|l| l.contains("VGA") || l.contains("3D controller") || l.contains("Display controller"))
            .map(|l| l.split('"').filter(|f| !f.trim().is_empty()).skip(2).take(2).collect::<Vec<_>>().join(" ")).collect();
        if !v.is_empty() { return v; }
    }
    std::fs::read_dir("/sys/class/drm").into_iter().flatten().flatten()
        .filter(|e| { let n = e.file_name(); let n = n.to_string_lossy(); n.starts_with("card") && !n.contains('-') })
        .filter_map(|e| std::fs::read_to_string(e.path().join("device/vendor")).ok())
        .map(|v| match v.trim() { "0x10de" => "NVIDIA".into(), "0x1002" => "AMD".into(), "0x8086" => "Intel".into(), o => format!("PCI vendor {o}") })
        .collect()
}

#[cfg(not(windows))]
pub fn free_disk_gb(path: &std::path::Path) -> Option<u64> {
    // Nearest existing ancestor: the runtime home may not exist yet.
    let p = path.ancestors().find(|p| p.exists())?;
    let out = run("df", &["-Pk", &p.display().to_string()])?;
    let kb: u64 = out.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()?;
    Some(kb / (1024 * 1024))
}

/// /dev/kvm exists and this user may open it read-write (member of the `kvm` group on Arch).
#[cfg(target_os = "linux")]
pub fn kvm_usable() -> Result<(), String> {
    match std::fs::OpenOptions::new().read(true).write(true).open("/dev/kvm") {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound =>
            Err("/dev/kvm missing: enable VT-x/AMD-V in firmware and load kvm_intel or kvm_amd".into()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied =>
            Err("no permission on /dev/kvm: `sudo usermod -aG kvm $USER`, then log in again".into()),
        Err(e) => Err(format!("/dev/kvm: {e}")),
    }
}

/// macOS touches MSRs KVM doesn't emulate; without kvm.ignore_msrs=1 the guest gets #GP and panics.
#[cfg(target_os = "linux")]
pub fn kvm_ignore_msrs() -> Option<bool> {
    std::fs::read_to_string("/sys/module/kvm/parameters/ignore_msrs").ok().map(|s| matches!(s.trim(), "Y" | "1"))
}

#[cfg(test)]
mod plan_tests {
    #[test]
    fn plan_uses_top_cores_first() {
        let cores: Vec<String> = (0..8).map(|i| format!("{i},{}", i + 8)).collect();
        let (pinned, rest) = super::vcpu_core_plan(&cores, 6).unwrap();
        assert_eq!(&pinned[..2], &["7,15".to_string(), "6,14".to_string()]);
        assert_eq!(pinned.len(), 6);
        assert_eq!(rest, "0,8,1,9");
        assert!(super::vcpu_core_plan(&cores, 8).is_none());
        assert!(super::vcpu_core_plan(&cores, 0).is_none());
    }
}

#[cfg(windows)]
pub fn gpus() -> Vec<String> {
    run("powershell.exe", &["-NoProfile", "-Command", "(Get-CimInstance Win32_VideoController).Name"])
        .map(|s| s.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
}

#[cfg(windows)]
pub fn free_disk_gb(path: &std::path::Path) -> Option<u64> {
    let drive = path.display().to_string().chars().next()?;
    let out = run(
        "powershell.exe",
        &["-NoProfile", "-Command", &format!("[math]::Floor((Get-PSDrive {drive}).Free/1GB)")],
    )?;
    out.parse().ok()
}

/// Accelerators the QEMU binary was built with (`-accel help`).
pub fn qemu_accels(qemu: &std::path::Path) -> String {
    run(&qemu.display().to_string(), &["-accel", "help"]).unwrap_or_default()
}

/// Does this QEMU build have device `name`? (The GPU profile needs reims-vgpu's `apple-gfx-pci`.)
pub fn qemu_has_device(qemu: &std::path::Path, name: &str) -> bool {
    run(&qemu.display().to_string(), &["-device", "help"]).is_some_and(|s| s.contains(&format!("\"{name}\"")))
}

/// Does device `dev` of this QEMU have property `prop`? (`qemu-xhci`'s `conditional-intr-mapping`,
/// which macOS' XHCI driver needs, arrived in QEMU 9.1.)
pub fn qemu_device_has_prop(qemu: &std::path::Path, dev: &str, prop: &str) -> bool {
    run(&qemu.display().to_string(), &["-device", &format!("{dev},help")]).is_some_and(|s| s.contains(prop))
}

/// WHPX usable? Asks the shipped QEMU, which is the only answer that matters.
pub fn whpx_available(qemu: &std::path::Path) -> bool {
    run(&qemu.display().to_string(), &["-accel", "help"]).map(|s| s.contains("whpx")).unwrap_or(false)
}

#[cfg(windows)]
const GPU_PREF_KEY: &str = r"HKCU\Software\Microsoft\DirectX\UserGpuPreferences";

#[cfg(windows)]
pub fn gpu_preference_set(exe: &std::path::Path) -> bool {
    run("reg", &["query", GPU_PREF_KEY, "/v", &exe.display().to_string()])
        .map(|s| s.contains("GpuPreference=2"))
        .unwrap_or(false)
}

/// Per-user "High performance" graphics preference (the Settings > Display > Graphics entry).
#[cfg(windows)]
pub fn set_gpu_preference(exe: &std::path::Path) -> bool {
    let mut c = Command::new("reg");
    c.args(["add", GPU_PREF_KEY, "/v", &exe.display().to_string(), "/t", "REG_SZ", "/d", "GpuPreference=2;", "/f"]);
    crate::ssh::hidden(&mut c).output().map(|o| o.status.success()).unwrap_or(false)
}

#[cfg(windows)]
pub fn remove_gpu_preference(exe: &std::path::Path) -> bool {
    let mut c = Command::new("reg");
    c.args(["delete", GPU_PREF_KEY, "/v", &exe.display().to_string(), "/f"]);
    crate::ssh::hidden(&mut c).output().map(|o| o.status.success()).unwrap_or(false)
}

/// The per-user DirectX GPU preference is a Windows concept; Linux picks the GPU via Vulkan/env.
#[cfg(not(windows))]
pub fn gpu_preference_set(_exe: &std::path::Path) -> bool { true }
#[cfg(not(windows))]
pub fn set_gpu_preference(_exe: &std::path::Path) -> bool { true }
#[cfg(not(windows))]
pub fn remove_gpu_preference(_exe: &std::path::Path) -> bool { true }

#[cfg(not(windows))]
pub fn winfsp_installed() -> bool { false }

#[cfg(windows)]
pub fn winfsp_installed() -> bool {
    std::path::Path::new(r"C:\Program Files (x86)\WinFsp\bin").exists()
        || std::path::Path::new(r"C:\Program Files\WinFsp\bin").exists()
}

/// Hide the native display while the guest pre-warms; expose it only for `wsm gui start`.
#[cfg(windows)]
pub fn set_vm_window_visible(pid: u32, visible: bool) -> bool {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(callback: unsafe extern "system" fn(isize, isize) -> i32, data: isize) -> i32;
        fn GetWindowThreadProcessId(window: isize, pid: *mut u32) -> u32;
        fn ShowWindow(window: isize, command: i32) -> i32;
        fn GetWindowTextLengthW(window: isize) -> i32;
    }
    struct Args { pid: u32, visible: bool, found: bool }
    unsafe extern "system" fn visit(window: isize, data: isize) -> i32 {
        unsafe {
            let a = &mut *(data as *mut Args);
            let mut owner = 0;
            GetWindowThreadProcessId(window, &mut owner);
            // Ignore the process's untitled helper/message windows.
            if owner == a.pid && GetWindowTextLengthW(window) > 0 {
                ShowWindow(window, if a.visible { 9 } else { 0 });
                a.found = true;
            }
        }
        1
    }
    let mut args = Args { pid, visible, found: false };
    unsafe { EnumWindows(visit, &mut args as *mut Args as isize); }
    args.found
}

#[cfg(not(windows))]
pub fn set_vm_window_visible(_pid: u32, _visible: bool) -> bool { false }

/// MemTotal from /proc/meminfo.
pub fn total_ram_mib() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb: u64 = s.lines().find(|l| l.starts_with("MemTotal:"))?.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024)
}

/// A PCI function from sysfs: (vendor, device, class, bound driver, IOMMU group).
#[derive(Debug, Clone)]
pub struct PciDev { pub addr: String, pub vendor: u16, pub device: u16, pub class: u32, pub driver: Option<String>, pub group: Option<String> }

pub fn pci_device(addr: &str) -> Option<PciDev> {
    let dir = std::path::Path::new("/sys/bus/pci/devices").join(addr);
    let hex = |f: &str| std::fs::read_to_string(dir.join(f)).ok().and_then(|s| u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok());
    let link = |f: &str| std::fs::read_link(dir.join(f)).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    Some(PciDev { addr: addr.into(), vendor: hex("vendor")? as u16, device: hex("device")? as u16, class: hex("class")?, driver: link("driver"), group: link("iommu_group") })
}

/// Display controllers (class 0x03xxxx) on this host.
pub fn pci_gpus() -> Vec<PciDev> {
    let mut v: Vec<PciDev> = std::fs::read_dir("/sys/bus/pci/devices").into_iter().flatten().flatten()
        .filter_map(|e| pci_device(&e.file_name().to_string_lossy())).filter(|d| d.class >> 16 == 0x03).collect();
    v.sort_by(|a, b| a.addr.cmp(&b.addr));
    v
}

/// Can macOS drive this GPU natively? Only AMD (vendor 0x1002) generations Apple shipped drivers for:
/// Polaris (RX 400/500), Vega, Navi 10/14 (RX 5000) and Navi 21/23 (RX 6000, not 6400/6500).
/// NVIDIA has no driver past High Sierra; Intel/AMD iGPUs of desktop Ryzen have none.
pub fn macos_gpu_support(d: &PciDev) -> &'static str {
    if d.vendor == 0x10de { return "no (NVIDIA: no macOS driver since 10.13)"; }
    if d.vendor != 0x1002 { return "no"; }
    match d.device {
        0x67c0..=0x67ff | 0x6fdf | 0x6980..=0x699f => "yes (Polaris)",
        0x6860..=0x687f | 0x69a0..=0x69af | 0x66a0..=0x66af => "yes (Vega)",
        0x7310..=0x731f | 0x7340..=0x734f => "yes (Navi 10/14, RX 5000)",
        0x73a0..=0x73bf | 0x73e0..=0x73ff => "yes (Navi 21/23, RX 6000)",
        0x73c0..=0x73df => "no (Navi 22, RX 6700/6750: no macOS driver)",
        0x7420..=0x743f => "no (Navi 24, RX 6400/6500)",
        0x7440..=0x74ff => "no (RDNA3, RX 7000)",
        0x1500..=0x15ff | 0x1600..=0x16ff | 0x1900..=0x19ff => "no (integrated Radeon)",
        _ => "unknown",
    }
}

/// Is `addr` ready for VFIO: present, bound to vfio-pci, with an accessible IOMMU group node?
pub fn check_vfio_device(addr: &str) -> Result<(), String> {
    let d = pci_device(addr).ok_or_else(|| format!("no PCI device {addr} (see `lspci -D`)"))?;
    let g = d.group.clone().ok_or_else(|| format!("{addr} has no IOMMU group: enable IOMMU (amd_iommu=on / intel_iommu=on, SVM/VT-d in firmware)"))?;
    if d.driver.as_deref() != Some("vfio-pci") {
        return Err(format!("{addr} is bound to {} instead of vfio-pci (add `vfio-pci.ids={:04x}:{:04x}` to the kernel command line)",
            d.driver.as_deref().unwrap_or("no driver"), d.vendor, d.device));
    }
    let node = format!("/dev/vfio/{g}");
    std::fs::OpenOptions::new().read(true).write(true).open(&node)
        .map_err(|e| format!("{node}: {e} (give your user access with a udev rule; see docs/HYPRLAND.md)"))?;
    Ok(())
}

/// RLIMIT_MEMLOCK in bytes (None = unlimited). VFIO pins all guest RAM.
pub fn memlock_limit() -> Option<Option<u64>> {
    let s = std::fs::read_to_string("/proc/self/limits").ok()?;
    let l = s.lines().find(|l| l.starts_with("Max locked memory"))?;
    let soft = l.split_whitespace().nth(3)?;
    Some(if soft == "unlimited" { None } else { soft.parse().ok() })
}

/// Physical cores as their SMT sibling lists (e.g. "3,11"), from sysfs, in core order.
pub fn physical_cores() -> Vec<String> {
    let mut seen = Vec::new();
    let mut cpus: Vec<u32> = std::fs::read_dir("/sys/devices/system/cpu").into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().to_string_lossy().strip_prefix("cpu").and_then(|n| n.parse().ok())).collect();
    cpus.sort_unstable();
    for c in cpus {
        if let Ok(s) = std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu{c}/topology/thread_siblings_list")) {
            let s = s.trim().to_string();
            if !seen.contains(&s) { seen.push(s); }
        }
    }
    seen
}

/// Which cores the vCPUs get: one physical core each, from the highest down, so core 0 (where
/// most interrupts and housekeeping land) stays free. Returns (per-vCPU cores, the rest), the rest
/// being for QEMU's own threads and the host. None unless at least one core is left over: pinning
/// every core would make QEMU's display and I/O threads fight the vCPUs.
pub fn vcpu_core_plan(cores: &[String], vcpus: usize) -> Option<(Vec<String>, String)> {
    if vcpus == 0 || vcpus >= cores.len() { return None; }
    let pinned = cores.iter().rev().take(vcpus).cloned().collect();
    let rest = cores[..cores.len() - vcpus].join(",");
    Some((pinned, rest))
}

/// Physical cores, counted; logical CPUs when sysfs has no topology.
pub fn physical_core_count() -> usize {
    match physical_cores().len() {
        0 => std::thread::available_parallelism().map_or(4, |n| n.get()),
        n => n,
    }
}

/// Whether this QEMU binary has the packaging/arch/qemu-wsm VNC patch (it then reads
/// `QEMU_VNC_REFRESH_MS`, so per-app windows aren't capped at ~33 fps).
pub fn qemu_vnc_refresh_patched(qemu: &std::path::Path) -> bool {
    const NEEDLE: &[u8] = b"QEMU_VNC_REFRESH_MS";
    std::fs::read(qemu).is_ok_and(|b| b.windows(NEEDLE.len()).any(|w| w == NEEDLE))
}
