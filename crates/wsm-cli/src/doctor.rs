use anyhow::Result;
use wsm_core::hostinfo;
use wsm_core::paths;
use wsm_core::provider::Runtime;

fn line(ok: bool, what: &str, detail: &str) {
    println!("[{}] {what}: {detail}", if ok { " ok " } else { "FAIL" });
}

#[cfg(windows)]
pub fn run(fix: bool) -> Result<i32> {
    let home = paths::home()?;
    let rt = Runtime::new(paths::runtime_dir(&home));
    let mut bad = 0;
    let mut check = |ok: bool, what: &str, detail: &str| {
        if !ok { bad += 1; }
        line(ok, what, detail);
    };

    let missing = rt.missing();
    check(missing.is_empty(), "runtime", &if missing.is_empty() { rt.dir.display().to_string() } else { format!("missing {missing:?} (extract wsm-setup.zip)") });
    let whpx = hostinfo::whpx_available(&rt.qemu());
    check(whpx, "WHPX", if whpx { "available to QEMU" } else { "not available: enable 'Windows Hypervisor Platform' in Windows Features (needs admin + reboot)" });
    let v = hostinfo::cpu_vendor();
    check(v != hostinfo::CpuVendor::Other, "CPU", &format!("{v:?} -> OpenCore variant '{}'", v.oc_variant()));
    let gpus = hostinfo::gpus();
    check(!gpus.is_empty(), "GPUs", &gpus.join("; "));
    let pref = hostinfo::gpu_preference_set(&rt.qemu());
    if !pref && fix {
        let done = hostinfo::set_gpu_preference(&rt.qemu());
        check(done, "GPU preference", "set High performance for QEMU (per-user registry, no admin)");
    } else {
        // not fatal: only GPU instances need it
        line(pref, "GPU preference", if pref { "High performance set for QEMU" } else { "not set; run `wsm doctor --fix` to set it for QEMU" });
    }
    let free = hostinfo::free_disk_gb(&home);
    check(free.is_none_or(|g| g >= 30), "disk", &format!("{} GB free on the runtime drive (base 15-20 GB + instances)", free.map(|g| g.to_string()).unwrap_or("?".into())));
    // `wsm mount` uses Windows' WebDAV redirector; the WebClient service starts on demand for a normal user.
    let mut sc = std::process::Command::new("sc.exe");
    sc.args(["query", "WebClient"]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let webclient = wsm_core::ssh::hidden(&mut sc).status().is_ok_and(|s| s.success());
    line(webclient, "WebDAV client", if webclient { "WebClient service present (wsm mount available)" } else {
        "WebClient service missing: `wsm mount` unavailable (Windows optional feature 'WebDAV Redirector'); `wsm cp` still works" });
    if hostinfo::winfsp_installed() { line(true, "WinFsp/SSHFS-Win", "found (wsm mount --sshfs available)"); }
    let ssh = wsm_core::ssh::ssh_exe("ssh");
    check(ssh.exists(), "OpenSSH client", &ssh.display().to_string());
    println!("wsm {}", env!("CARGO_PKG_VERSION"));
    Ok(if bad == 0 { 0 } else { 1 })
}

/// Linux host checks. Package names are Arch's (`pacman -S ...`); the probes themselves are generic.
#[cfg(not(windows))]
pub fn run(fix: bool) -> Result<i32> {
    let home = paths::home()?;
    let rt = Runtime::new(paths::runtime_dir(&home));
    let mut bad = 0;
    let mut check = |ok: bool, what: &str, detail: &str| {
        if !ok { bad += 1; }
        line(ok, what, detail);
    };
    let found = |p: &std::path::Path| p.exists().then(|| p.display().to_string());

    let q = rt.qemu();
    check(q.exists(), "QEMU", &found(&q).unwrap_or("qemu-system-x86_64 not found: `sudo pacman -S qemu-base` (or qemu-full)".into()));
    let qi = rt.qemu_img();
    check(qi.exists(), "qemu-img", &found(&qi).unwrap_or("not found: `sudo pacman -S qemu-img`".into()));
    let (code, vars) = (rt.ovmf_code(), rt.ovmf_vars());
    check(code.exists() && vars.exists(), "OVMF firmware",
        &if code.exists() && vars.exists() { format!("{} + {}", code.display(), vars.display()) } else { "not found: `sudo pacman -S edk2-ovmf`".into() });
    let v = hostinfo::cpu_vendor();
    let tmpl = rt.oc_template(v.oc_variant());
    check(tmpl.exists(), "OpenCore template", &found(&tmpl).unwrap_or(format!("{} missing (copy it from the wsm release into {})", tmpl.display(), rt.dir.join("firmware").display())));
    check(v != hostinfo::CpuVendor::Other, "CPU", &format!("{v:?} -> OpenCore variant '{}'", v.oc_variant()));

    #[cfg(target_os = "linux")]
    {
        match hostinfo::kvm_usable() {
            Ok(()) => check(true, "KVM", "/dev/kvm is usable"),
            Err(e) => check(false, "KVM", &e),
        }
        if q.exists() {
            let accels = hostinfo::qemu_accels(&q);
            check(accels.contains("kvm"), "QEMU accel", if accels.contains("kvm") { "kvm built in" } else { "this QEMU has no KVM support" });
            let xhci = hostinfo::qemu_device_has_prop(&q, "qemu-xhci", "conditional-intr-mapping");
            check(xhci, "QEMU version", if xhci { "qemu-xhci has conditional-intr-mapping (>= 9.1)" } else { "too old: macOS USB input needs QEMU 9.1 or newer (`sudo pacman -Syu qemu-base`)" });
        }
        match hostinfo::kvm_ignore_msrs() {
            Some(true) => check(true, "kvm.ignore_msrs", "Y"),
            Some(false) => {
                let hint = "N: macOS panics on unhandled MSRs. Run once (as root):\n         \
                    echo 'options kvm ignore_msrs=1 report_ignored_msrs=0' > /etc/modprobe.d/wsm-kvm.conf\n         \
                    echo 1 > /sys/module/kvm/parameters/ignore_msrs   # takes effect now";
                if fix { eprintln!("wsm: `--fix` cannot change kernel parameters without root; run the commands below"); }
                check(false, "kvm.ignore_msrs", hint)
            }
            None => line(false, "kvm.ignore_msrs", "unknown (kvm module not loaded?)"),
        }
        // Transparent huge pages cut EPT misses for a multi-GB guest; not fatal.
        if let Ok(thp) = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled") {
            let on = !thp.contains("[never]");
            line(on, "transparent hugepages", if on { thp.trim() } else { "disabled; `always` or `madvise` makes guest RAM faster" });
        }
    }

    // Desktop: how the macOS screen will be shown.
    if q.exists() {
        let gtk = std::process::Command::new(&q).args(["-display", "help"]).output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.trim() == "gtk"));
        line(gtk, "desktop window", if gtk { "QEMU GTK UI present (redraws at the monitor refresh rate)" }
            else { "QEMU has no GTK UI: `sudo pacman -S qemu-ui-gtk` (else VNC, capped at ~33 Hz)" });
        let fast = hostinfo::qemu_vnc_refresh_patched(&q);
        line(fast, "per-app windows", if fast { "patched QEMU: follows the monitor refresh rate" }
            else { "stock QEMU caps `wsm gui apps` at ~33 fps; packaging/arch/qemu-wsm/build.sh lifts it (optional)" });
    }
    line(wsm_core::hypr::available(), "Hyprland", if wsm_core::hypr::available() { "hyprctl reachable (workspace placement on)" } else { "not detected (the desktop opens as a normal window)" });
    if let Some((w, h, hz)) = wsm_core::hypr::focused_monitor() {
        let (gw, gh) = wsm_core::hypr::guest_resolution(w, h);
        line(true, "monitor", &format!("{w}x{h}@{hz:.0} -> guest desktop {gw}x{gh}"));
    }
    let wl = hostinfo::which("wl-copy").is_some() && hostinfo::which("wl-paste").is_some();
    line(wl, "clipboard bridge", if wl { "wl-clipboard present" } else { "`sudo pacman -S wl-clipboard` for copy/paste with macOS" });
    if let Some(mib) = hostinfo::total_ram_mib() {
        line(mib >= 14 * 1024, "host RAM", &format!("{} GiB (desktop instances default to {} GiB)", mib / 1024, if mib >= 14 * 1024 { 6 } else { 4 }));
    }

    // GPUs: which could macOS drive natively (passthrough = real-machine graphics)?
    let pci = hostinfo::pci_gpus();
    if pci.is_empty() {
        let gpus = hostinfo::gpus();
        line(!gpus.is_empty(), "GPUs", &if gpus.is_empty() { "none found".into() } else { gpus.join("; ") });
    }
    let mut passthrough_ready = false;
    for g in &pci {
        let support = hostinfo::macos_gpu_support(g);
        let ok = support.starts_with("yes");
        let drv = g.driver.as_deref().unwrap_or("none");
        line(ok, &format!("GPU {}", g.addr), &format!("{:04x}:{:04x} driver {drv}, IOMMU group {}; macOS driver: {support}",
            g.vendor, g.device, g.group.as_deref().unwrap_or("-")));
        if ok && hostinfo::check_vfio_device(&g.addr).is_ok() { passthrough_ready = true; }
    }
    if !pci.iter().any(|g| hostinfo::macos_gpu_support(g).starts_with("yes")) {
        line(false, "graphics", "no macOS-capable GPU: the desktop is software-rendered (no Metal, choppy animations). \
            Native speed needs a second GPU macOS supports (RX 5000/6000 except 6400/6500/6700) passed through");
    } else {
        let iommu = std::fs::read_dir("/sys/kernel/iommu_groups").is_ok_and(|mut d| d.next().is_some());
        line(iommu, "IOMMU", if iommu { "enabled" } else { "off: enable SVM + IOMMU in firmware, add amd_iommu=on iommu=pt" });
        line(passthrough_ready, "passthrough", if passthrough_ready { "a supported GPU is on vfio-pci and accessible: `wsm create --passthrough ADDR`" }
            else { "supported GPU found but not ready (bind it to vfio-pci; see docs/HYPRLAND.md)" });
        if let Some(lim) = hostinfo::memlock_limit() {
            let ok = lim.is_none_or(|b| b >= 8 << 30);
            line(ok, "memlock limit", &if ok { "sufficient for VFIO".into() } else {
                format!("{} KiB: VFIO pins all guest RAM; raise it (docs/HYPRLAND.md)", lim.unwrap_or(0) / 1024) });
        }
    }

    let free = hostinfo::free_disk_gb(&home);
    check(free.is_none_or(|g| g >= 30), "disk", &format!("{} GB free under {} (base 15-20 GB + instances)", free.map(|g| g.to_string()).unwrap_or("?".into()), home.display()));
    let ssh = wsm_core::ssh::ssh_exe("ssh");
    check(ssh.exists(), "OpenSSH client", &found(&ssh).unwrap_or("not found: `sudo pacman -S openssh`".into()));
    let kg = wsm_core::ssh::ssh_exe("ssh-keygen");
    check(kg.exists(), "ssh-keygen", &found(&kg).unwrap_or("not found: `sudo pacman -S openssh`".into()));
    // Optional tools: only some commands need them.
    let opt = |name: &str, what: &str, pkg: &str| {
        let p = hostinfo::which(name);
        line(p.is_some(), what, &p.map(|p| p.display().to_string()).unwrap_or(format!("not found (`sudo pacman -S {pkg}`); only needed for that command")));
    };
    let z = rt.seven_zip();
    line(z.exists(), "7-Zip (wsm base build)", &found(&z).unwrap_or("not found (`sudo pacman -S 7zip`); only needed for base builds".into()));
    opt("sshfs", "sshfs (wsm mount)", "sshfs");
    opt("curl", "curl (wsm base import URL)", "curl");
    println!("home {}", home.display());
    println!("wsm {}", env!("CARGO_PKG_VERSION"));
    Ok(if bad == 0 { 0 } else { 1 })
}
