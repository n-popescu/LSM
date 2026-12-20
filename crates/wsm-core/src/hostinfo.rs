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
