//! `wsm doctor`: everything that decides whether macOS runs, and runs well, on this host. Every check
//! has a status (ok / info / warn / FAIL), a one-line finding and, when something is wrong, the fix.
//! Problems are repeated at the end as a numbered to-do list; `--json` prints the same for scripts
//! and bug reports. The exit code is 1 when anything FAILs (warnings don't).
//!
//! Besides the host and runtime, it looks at the live system: whether wsmd answers, warnings and
//! errors the logs recorded in the last 24 hours, and for each running VM whether QMP answers
//! quickly, the vCPUs are pinned, and a one-second sample shows anything holding it back.
use anyhow::Result;
use serde::Serialize;
use std::io::IsTerminal;
use std::path::Path;
use std::time::{Duration, Instant};
use wsm_core::hostinfo;
use wsm_core::paths;
use wsm_core::provider::Runtime;

#[derive(Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status { Ok, Info, Warn, Fail }

#[derive(Serialize, Debug)]
pub struct Check {
    pub section: &'static str,
    pub name: String,
    pub status: Status,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

#[derive(Default, Serialize)]
pub struct Report {
    pub version: &'static str,
    pub checks: Vec<Check>,
    #[serde(skip)]
    section: &'static str,
}

impl Report {
    fn section(&mut self, s: &'static str) { self.section = s; }
    fn add(&mut self, status: Status, name: impl Into<String>, detail: impl Into<String>, fix: Option<String>) {
        let c = Check { section: self.section, name: name.into(), status, detail: detail.into(), fix };
        log::trace!("doctor: [{:?}] {}: {}", c.status, c.name, c.detail);
        self.checks.push(c);
    }
    fn ok(&mut self, name: impl Into<String>, detail: impl Into<String>) { self.add(Status::Ok, name, detail, None) }
    fn info(&mut self, name: impl Into<String>, detail: impl Into<String>) { self.add(Status::Info, name, detail, None) }
    fn warn(&mut self, name: impl Into<String>, detail: impl Into<String>, fix: impl Into<String>) { self.add(Status::Warn, name, detail, Some(fix.into())) }
    fn fail(&mut self, name: impl Into<String>, detail: impl Into<String>, fix: impl Into<String>) { self.add(Status::Fail, name, detail, Some(fix.into())) }
    /// ok when `good`, else the given status with its fix.
    fn check(&mut self, good: bool, bad: Status, name: &str, ok_detail: impl Into<String>, bad_detail: impl Into<String>, fix: impl Into<String>) {
        if good { self.ok(name, ok_detail) } else { self.add(bad, name, bad_detail, Some(fix.into())) }
    }
    fn count(&self, s: Status) -> usize { self.checks.iter().filter(|c| c.status == s).count() }

    fn print(&self) {
        let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        print!("{}", self.render(color));
    }

    /// The human-readable report (`color`: ANSI escapes for a terminal).
    pub fn render(&self, color: bool) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        macro_rules! println { () => { out.push('\n') }; ($($a:tt)*) => {{ let _ = writeln!(out, $($a)*); }} }
        let paint = |code: &str, t: &str| if color { format!("\x1b[{code}m{t}\x1b[0m") } else { t.to_string() };
        let mut last = "";
        for c in &self.checks {
            if c.section != last {
                println!("\n{}", paint("1", c.section));
                last = c.section;
            }
            let tag = match c.status {
                Status::Ok => paint("32", "[ ok ]"),
                Status::Info => paint("36", "[info]"),
                Status::Warn => paint("33", "[warn]"),
                Status::Fail => paint("1;31", "[FAIL]"),
            };
            let mut lines = c.detail.lines();
            println!("  {tag} {}: {}", c.name, lines.next().unwrap_or(""));
            for l in lines { println!("         {l}"); }
        }
        let (fails, warns) = (self.count(Status::Fail), self.count(Status::Warn));
        println!();
        if fails + warns == 0 {
            println!("{}", paint("32", "Everything checks out."));
        } else {
            println!("{}", paint("1", &format!("{fails} problem{} and {warns} warning{} to look at:", if fails == 1 { "" } else { "s" }, if warns == 1 { "" } else { "s" })));
            let mut n = 0;
            for status in [Status::Fail, Status::Warn] {
                for c in self.checks.iter().filter(|c| c.status == status) {
                    n += 1;
                    let fix = c.fix.as_deref().unwrap_or("");
                    let mut fl = fix.lines();
                    println!("  {n:>2}. {} {}: {}", if status == Status::Fail { paint("1;31", "FAIL") } else { paint("33", "warn") }, c.name, fl.next().unwrap_or(""));
                    for l in fl { println!("         {l}"); }
                }
            }
        }
        println!("\nwsm {} | logs: {} | `wsm report` bundles this output and the logs for a bug report",
            env!("CARGO_PKG_VERSION"), paths::home().map(|h| wsm_core::logging::log_dir(&h).display().to_string()).unwrap_or_default());
        out
    }
}

/// `wsm doctor [--fix] [--json]`.
pub fn run(fix: bool, json: bool) -> Result<i32> {
    let t = Instant::now();
    let r = collect(fix)?;
    log::info!("doctor: {} checks, {} fail, {} warn, in {}", r.checks.len(), r.count(Status::Fail), r.count(Status::Warn), wsm_core::logging::human(t.elapsed()));
    if json { println!("{}", serde_json::to_string_pretty(&r)?); } else { r.print(); }
    Ok(if r.count(Status::Fail) > 0 { 1 } else { 0 })
}

/// The report as text (for `wsm report`).
pub fn collect(fix: bool) -> Result<Report> {
    let home = paths::home()?;
    let rt = Runtime::new(paths::runtime_dir(&home));
    let mut r = Report { version: env!("CARGO_PKG_VERSION"), ..Default::default() };
    host_checks(&mut r, &home, &rt, fix);
    daemon_checks(&mut r, &home);
    instance_checks(&mut r, &home, &rt);
    Ok(r)
}

// ------------------------------------------------------------------------------------------ Windows

#[cfg(windows)]
fn host_checks(r: &mut Report, home: &Path, rt: &Runtime, fix: bool) {
    r.section("Host and runtime");
    let missing = rt.missing();
    r.check(missing.is_empty(), Status::Fail, "runtime", rt.dir.display().to_string(), format!("missing {missing:?}"), "extract wsm-setup.zip into the runtime folder");
    let whpx = hostinfo::whpx_available(&rt.qemu());
    r.check(whpx, Status::Fail, "WHPX", "available to QEMU", "not available",
        "enable 'Windows Hypervisor Platform' in Windows Features (admin, then reboot)");
    let v = hostinfo::cpu_vendor();
    r.check(v != hostinfo::CpuVendor::Other, Status::Warn, "CPU", format!("{v:?} -> OpenCore variant '{}'", v.oc_variant()), "unrecognised vendor", "report your CPU model");
    let gpus = hostinfo::gpus();
    r.check(!gpus.is_empty(), Status::Info, "GPUs", gpus.join("; "), "none found", "only GPU instances need one");
    let pref = hostinfo::gpu_preference_set(&rt.qemu());
    if !pref && fix {
        let done = hostinfo::set_gpu_preference(&rt.qemu());
        r.check(done, Status::Warn, "GPU preference", "set High performance for QEMU", "could not set it", "set it in Settings > Display > Graphics");
    } else {
        r.check(pref, Status::Info, "GPU preference", "High performance set for QEMU", "not set (only GPU instances need it)", "`wsm doctor --fix`");
    }
    let free = hostinfo::free_disk_gb(home);
    r.check(free.is_none_or(|g| g >= 30), Status::Warn, "disk", format!("{} GB free", free.unwrap_or(0)),
        format!("only {} GB free on the runtime drive", free.unwrap_or(0)), "a base needs 15-20 GB plus instances; free space");
    let mut sc = std::process::Command::new("sc.exe");
    sc.args(["query", "WebClient"]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let webclient = wsm_core::ssh::hidden(&mut sc).status().is_ok_and(|s| s.success());
    r.check(webclient, Status::Info, "WebDAV client", "WebClient present (wsm mount available)", "WebClient service missing: `wsm mount` unavailable",
        "enable the optional feature 'WebDAV Redirector'; `wsm cp` works without it");
    if hostinfo::winfsp_installed() { r.ok("WinFsp/SSHFS-Win", "found (wsm mount --sshfs available)"); }
    let ssh = wsm_core::ssh::ssh_exe("ssh");
    r.check(ssh.exists(), Status::Fail, "OpenSSH client", ssh.display().to_string(), "not found", "install the OpenSSH Client optional feature");
}

// ------------------------------------------------------------------------------------------- Linux

#[cfg(not(windows))]
fn host_checks(r: &mut Report, home: &Path, rt: &Runtime, fix: bool) {
    let found = |p: &Path| p.exists().then(|| p.display().to_string());
    let v = hostinfo::cpu_vendor();

    r.section("Host");
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let model = std::fs::read_to_string("/proc/cpuinfo").ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("model name").map(|v| v.trim_start_matches([' ', '\t', ':']).to_string())))
        .unwrap_or_else(|| format!("{v:?}"));
    r.info("system", format!("Linux {}, {model}, {} physical cores", kernel.trim(), hostinfo::physical_core_count()));
    r.check(v != hostinfo::CpuVendor::Other, Status::Warn, "CPU vendor", format!("{v:?} -> OpenCore variant '{}'", v.oc_variant()),
        "unrecognised CPU vendor", "macOS needs an Intel or AMD x86-64 CPU");
    if let Some(mib) = hostinfo::total_ram_mib() {
        r.check(mib >= 12 * 1024, Status::Warn, "RAM", format!("{} GiB (desktop instances default to {} GiB)", mib / 1024, if mib >= 14 * 1024 { 6 } else { 4 }),
            format!("{} GiB: tight for macOS plus a Linux desktop", mib / 1024), "use `wsm create --ram 4096` and close heavy host apps");
    }
    governor_check(r);
    #[cfg(target_os = "linux")]
    {
        if let Ok(thp) = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled") {
            r.check(!thp.contains("[never]"), Status::Warn, "transparent hugepages", thp.trim(), "disabled",
                "echo madvise | sudo tee /sys/kernel/mm/transparent_hugepage/enabled  (fewer TLB misses for guest RAM)");
        }
        let h = wsm_core::health::host();
        if let Some(avail) = h.mem_available_mib {
            r.check(avail >= 2048, Status::Warn, "free memory", format!("{avail} MiB available now"),
                format!("only {avail} MiB available"), "close programs before starting a VM, or lower its --ram");
        }
        if let Some(cpu) = h.psi_cpu && cpu >= 20.0 {
            r.warn("CPU pressure", format!("runnable tasks waited {cpu:.0}% of the last 10 s"), "something else is keeping the CPU busy; check `top`");
        }
    }

    r.section("Virtualization");
    #[cfg(target_os = "linux")]
    {
        match hostinfo::kvm_usable() {
            Ok(()) => r.ok("KVM", "/dev/kvm is usable"),
            Err(e) => r.fail("KVM", e, "enable SVM/VT-x in firmware; `sudo modprobe kvm_amd` (or kvm_intel); add yourself to the kvm group and log in again"),
        }
        match hostinfo::kvm_ignore_msrs() {
            Some(true) => r.ok("kvm.ignore_msrs", "Y"),
            Some(false) => {
                if fix { eprintln!("wsm: `--fix` cannot change kernel parameters without root; run the commands below"); }
                r.fail("kvm.ignore_msrs", "N: macOS panics on MSRs KVM doesn't implement",
                    "echo 'options kvm ignore_msrs=1 report_ignored_msrs=0' | sudo tee /etc/modprobe.d/wsm-kvm.conf\necho 1 | sudo tee /sys/module/kvm/parameters/ignore_msrs   # takes effect now")
            }
            None => r.warn("kvm.ignore_msrs", "unknown (kvm module not loaded?)", "load kvm first: `sudo modprobe kvm_amd` or `kvm_intel`"),
        }
    }

    r.section("QEMU and firmware");
    let q = rt.qemu();
    match found(&q) {
        Some(p) => {
            let ver = qemu_version(&q);
            r.ok("QEMU", format!("{p} ({})", ver.as_deref().unwrap_or("version unknown")));
            #[cfg(target_os = "linux")]
            {
                let accels = hostinfo::qemu_accels(&q);
                r.check(accels.contains("kvm"), Status::Fail, "QEMU accelerator", "kvm built in", "this QEMU has no KVM support", "install Arch's qemu-base or qemu-desktop");
                let xhci = hostinfo::qemu_device_has_prop(&q, "qemu-xhci", "conditional-intr-mapping");
                r.check(xhci, Status::Fail, "QEMU version", "9.1 or newer (qemu-xhci has conditional-intr-mapping)",
                    "too old: macOS USB input needs QEMU 9.1+", "sudo pacman -Syu qemu-base");
            }
            let gtk = std::process::Command::new(&q).args(["-display", "help"]).output()
                .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.trim() == "gtk"));
            r.check(gtk, Status::Warn, "desktop window", "GTK UI present (redraws at the monitor refresh rate)",
                "QEMU has no GTK UI: the desktop falls back to VNC at ~33 fps", "sudo pacman -S qemu-ui-gtk");
            let fast = hostinfo::qemu_vnc_refresh_patched(&q);
            if fast {
                r.ok("per-app windows", "patched QEMU: follows the monitor refresh rate");
                // A patched build in the runtime dir must match the distribution's ROMs and firmware.
                if let Some(sys) = hostinfo::which("qemu-system-x86_64").filter(|s| *s != q) {
                    let (mine, theirs) = (ver.clone().unwrap_or_default(), qemu_version(&sys).unwrap_or_default());
                    r.check(mine == theirs, Status::Warn, "patched QEMU version", format!("{mine}, same as the system's"),
                        format!("patched {mine} but the system QEMU is {theirs}: its option ROMs may not match"),
                        "rebuild after QEMU upgrades: /usr/share/wsm/qemu-wsm/build.sh");
                }
            } else {
                r.info("per-app windows", "stock QEMU caps `wsm gui apps` at ~33 fps (optional fix: /usr/share/wsm/qemu-wsm/build.sh)");
            }
        }
        None => r.fail("QEMU", "qemu-system-x86_64 not found", "sudo pacman -S qemu-base qemu-ui-gtk"),
    }
    let qi = rt.qemu_img();
    r.check(qi.exists(), Status::Fail, "qemu-img", found(&qi).unwrap_or_default(), "not found", "sudo pacman -S qemu-img");
    // `wsm base build` converts the installer's BaseSystem.dmg. A modular distribution QEMU (Arch)
    // lists dmg as supported but ships its bzip2 decompressor as a separate module.
    if !cfg!(windows) && qi.starts_with("/usr/bin") && Path::new("/usr/lib/qemu").is_dir() {
        let bz2 = Path::new("/usr/lib/qemu/block-dmg-bz2.so").exists();
        r.check(bz2, Status::Warn, "qemu-img dmg", "bzip2 .dmg module present (wsm base build)",
            "no bzip2 .dmg module: wsm base build may fail to convert the installer's BaseSystem.dmg", "sudo pacman -S qemu-block-dmg");
    }
    let (code, vars) = (rt.ovmf_code(), rt.ovmf_vars());
    r.check(code.exists() && vars.exists(), Status::Fail, "OVMF firmware", format!("{}", code.display()), "not found", "sudo pacman -S edk2-ovmf");
    let tmpl = rt.oc_template(v.oc_variant());
    r.check(tmpl.exists(), Status::Fail, "OpenCore template", found(&tmpl).unwrap_or_default(), format!("{} missing", tmpl.display()),
        format!("copy opencore-{}.img from the wsm release into {}", v.oc_variant(), rt.dir.join("firmware").display()));

    r.section("Desktop");
    let hypr = wsm_core::hypr::instance();
    match &hypr {
        Some(i) => r.ok("Hyprland", format!("session {} ({})", i.signature.chars().take(16).collect::<String>(), if i.discovered { "found on disk" } else { "this terminal's" })),
        None => r.info("Hyprland", "not detected: the desktop opens as a normal window"),
    }
    if hypr.is_some() && hostinfo::which("hyprctl").is_none() {
        r.warn("hyprctl", "not on PATH", "install hyprland's hyprctl (comes with the hyprland package)");
    }
    if let Some((w, h, hz)) = wsm_core::hypr::focused_monitor() {
        let (gw, gh) = wsm_core::hypr::guest_resolution(w, h);
        r.ok("monitor", format!("{w}x{h}@{hz:.0} -> guest desktop {gw}x{gh}"));
        let inst = wsm_core::config::load().session.instance;
        if let Ok(home) = paths::home()
            && let Ok(m) = wsm_core::manifest::Manifest::load(&paths::InstanceDirs::new(&home, &inst).manifest())
            && m.display != format!("{gw}x{gh}") {
            r.warn("desktop size", format!("'{inst}' draws {} but this monitor wants {gw}x{gh}: macOS is scaled, so blurrier or wasting CPU", m.display),
                format!("wsm -n {inst} resolution auto (applies at the next cold boot)"));
        }
    }
    let wl = hostinfo::which("wl-copy").is_some() && hostinfo::which("wl-paste").is_some();
    r.check(wl, Status::Warn, "clipboard bridge", "wl-clipboard present", "wl-clipboard missing: no copy/paste with macOS", "sudo pacman -S wl-clipboard");
    let coh = std::env::current_exe().map(|e| e.with_file_name("wsm-coherence")).ok();
    r.check(coh.as_ref().is_some_and(|c| c.exists()), Status::Warn, "wsm-coherence", "present (gui apps, linux-window)",
        "not found next to wsm: `wsm gui apps` and `wsm linux-window` won't work", "reinstall the wsm package");
    // Display backend: a GTK window dies with the compositor, taking the VM with it.
    let cfg = wsm_core::config::load();
    match wsm_core::provider::desktop_display(rt) {
        wsm_core::provider::Display::Gtk => r.warn("display", format!("GTK window (display = {:?}): logging out of Hyprland kills running VMs", cfg.display),
            format!("set display = \"viewer\" in {} (better with the patched QEMU), or log out with `wsm session exit`",
                wsm_core::config::path().map(|p| p.display().to_string()).unwrap_or_else(|| "config.toml".into()))),
        wsm_core::provider::Display::Vnc => r.ok("display", format!("viewer over the VNC socket (display = {:?}): VMs survive logging out", cfg.display)),
    }
    match (cfg.audio.as_str(), wsm_core::provider::audio_backend(rt)) {
        ("off", _) => r.info("sound", "off (audio = \"off\")"),
        (_, Some(b)) => r.ok("sound", format!("macOS plays through {b} (USB audio device)")),
        (_, None) if wsm_core::provider::audio_server_up() => r.warn("sound", "QEMU has no audio driver for the running sound server: macOS will be silent",
            "sudo pacman -S qemu-audio-pipewire   # or qemu-audio-pa / qemu-audio-alsa"),
        (_, None) => r.warn("sound", "no sound server QEMU can use: macOS will be silent",
            "start PipeWire (systemctl --user start pipewire pipewire-pulse) or set audio in config.toml"),
    }
    if hypr.is_some() {
        let ws = wsm_core::hypr::instance().map(|i| std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from).unwrap_or_default().join(format!("wsm-session-{}.sock", i.signature)));
        let agent = ws.as_ref().is_some_and(|p| std::os::unix::net::UnixStream::connect(p).is_ok());
        if agent { r.ok("session agent", format!("running (toggle: {})", cfg.session.toggle_key)); }
        else { r.info("session agent", format!("not running: `wsm mode macos` (or start `wsm session agent` at login: hyprland.conf `exec-once`, or hyprland.lua `hl.on(\"hyprland.start\", ...)`); toggle key {}", cfg.session.toggle_key)); }
    }
    let sessions = ["/usr/share/wayland-sessions/wsm-macos.desktop", "/usr/local/share/wayland-sessions/wsm-macos.desktop"];
    if sessions.iter().any(|p| Path::new(p).exists()) { r.ok("login session", "\"macOS (wsm)\" is offered by the login manager"); }
    if let Some(p) = wsm_core::config::path() && let Ok(t) = std::fs::read_to_string(&p) && let Err(e) = wsm_core::config::parse(&t) {
        r.fail("config.toml", format!("{}: {e}", p.display()), "fix the file (every setting falls back to its default meanwhile)");
    }

    r.section("Graphics");
    reims_checks(r, rt);
    gpu_checks(r);

    r.section("Storage");
    let free = hostinfo::free_disk_gb(home);
    r.check(free.is_none_or(|g| g >= 30), Status::Warn, "disk space", format!("{} GB free under {}", free.unwrap_or(0), home.display()),
        format!("only {} GB free under {}", free.unwrap_or(0), home.display()), "a full base needs 15-20 GB plus a few GB per instance; free space or set WSM_HOME");
    fs_check(r, home);

    r.section("Tools");
    let ssh = wsm_core::ssh::ssh_exe("ssh");
    r.check(ssh.exists(), Status::Fail, "OpenSSH client", found(&ssh).unwrap_or_default(), "not found", "sudo pacman -S openssh");
    let kg = wsm_core::ssh::ssh_exe("ssh-keygen");
    r.check(kg.exists(), Status::Fail, "ssh-keygen", found(&kg).unwrap_or_default(), "not found", "sudo pacman -S openssh");
    let opt = |r: &mut Report, bin: &str, what: &str, pkg: &str| match hostinfo::which(bin) {
        Some(p) => r.ok(what, p.display().to_string()),
        None => r.info(what, format!("not installed (`sudo pacman -S {pkg}`); only needed for that feature")),
    };
    opt(r, "taskset", "taskset (vCPU pinning)", "util-linux");
    let z = rt.seven_zip();
    match found(&z) { Some(p) => r.ok("7-Zip (wsm base build)", p), None => r.info("7-Zip (wsm base build)", "not installed (`sudo pacman -S 7zip`)") }
    opt(r, "sshfs", "sshfs (wsm mount)", "sshfs");
    opt(r, "curl", "curl (wsm base import URL)", "curl");
}

#[cfg(not(windows))]
fn qemu_version(q: &Path) -> Option<String> {
    let o = std::process::Command::new(q).arg("--version").output().ok()?;
    String::from_utf8_lossy(&o.stdout).lines().next()?.strip_prefix("QEMU emulator version ").map(|v| v.split_whitespace().next().unwrap_or(v).to_string())
}

/// A CPU stuck at low clocks halves software rendering. acpi-cpufreq's `powersave` pins the lowest
/// frequency; with amd-pstate/intel_pstate, `powersave` is normal and the energy preference matters.
#[cfg(not(windows))]
fn governor_check(r: &mut Report) {
    let rd = |f: &str| std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu0/cpufreq/{f}")).ok().map(|s| s.trim().to_string());
    let (Some(gov), driver) = (rd("scaling_governor"), rd("scaling_driver").unwrap_or_default()) else { return };
    let epp = rd("energy_performance_preference");
    let detail = format!("{driver}, governor {gov}{}", epp.as_deref().map(|e| format!(", energy preference {e}")).unwrap_or_default());
    if driver == "acpi-cpufreq" && gov == "powersave" {
        r.warn("CPU frequency", format!("{detail}: the CPU stays at its lowest clock"), "sudo cpupower frequency-set -g schedutil  (or performance)");
    } else if epp.as_deref() == Some("power") {
        r.warn("CPU frequency", format!("{detail}: favours battery over speed"), "powerprofilesctl set balanced  (or performance)");
    } else {
        r.ok("CPU frequency", detail);
    }
}

/// The paravirtual GPU (reims-vgpu, `wsm create --gpu`): Metal in macOS on the host's Vulkan GPU.
#[cfg(not(windows))]
fn reims_checks(r: &mut Report, rt: &wsm_core::provider::Runtime) {
    use wsm_core::reims;
    let b = reims::Reims::new(rt);
    let missing = b.missing();
    if missing.is_empty() {
        let dev = hostinfo::qemu_has_device(&b.qemu(), "reims-graphics-pci");
        r.check(dev, Status::Fail, "reims-vgpu", format!("built at {} (commit {})", b.dir.display(), b.commit().unwrap_or_else(|| "?".into())),
            format!("{} has no reims-graphics-pci device", b.qemu().display()), "rebuild: /usr/share/wsm/reims/build.sh");
    } else {
        r.info("reims-vgpu", format!("not built ({} missing): GPU instances (Metal) need it", missing[0].display()));
    }
    let gpu_instances = paths::home().ok().map(|h| {
        std::fs::read_dir(h.join("instances")).into_iter().flatten().flatten()
            .filter_map(|e| wsm_core::manifest::Manifest::load(&e.path().join("manifest.toml")).ok()).filter(|m| m.gpu).collect::<Vec<_>>()
    }).unwrap_or_default();
    // Hard requirements only matter once there is (or will be) a GPU instance.
    let need = if missing.is_empty() || !gpu_instances.is_empty() { Status::Fail } else { Status::Info };
    match reims::host_kernel() {
        Some(v) => r.check(reims::kernel_problem(v).is_none(), need, "kernel for reims-vgpu", format!("Linux {}.{}", v.0, v.1),
            reims::kernel_problem(v).unwrap_or_default(), "pacman -Syu (linux 7.2+), then reboot"),
        None => r.info("kernel for reims-vgpu", "version unreadable"),
    }
    let udma = reims::udmabuf_problem();
    r.check(udma.is_none(), need, "/dev/udmabuf", "usable", udma.clone().unwrap_or_default(),
        "see docs/HYPRLAND.md, 'Paravirtual GPU'");
    match reims::vulkan_devices() {
        Some(d) if !d.is_empty() => r.ok("Vulkan", d.join("; ")),
        Some(_) => r.check(false, need, "Vulkan", "", "no hardware Vulkan device (only llvmpipe or none)",
            "install your GPU's Vulkan driver: nvidia-utils, vulkan-radeon or vulkan-intel"),
        None => r.info("Vulkan", "vulkaninfo not installed (pacman -S vulkan-tools) to check the GPU's Vulkan driver"),
    }
    let nvidia = hostinfo::pci_gpus().iter().any(|g| g.vendor == 0x10de);
    if nvidia && let Some(have) = reims::host_max_map_count() {
        let ram = gpu_instances.iter().map(|m| m.ram_mib as u64).max().unwrap_or(8192);
        let (want, suggest) = reims::max_map_count(ram);
        r.check(have >= want, Status::Warn, "vm.max_map_count", format!("{have} (enough for {ram} MiB on NVIDIA)"),
            format!("{have}: below {want}, NVIDIA copies guest buffers instead of mapping them (slower)"),
            format!("echo vm.max_map_count={suggest} | sudo tee /etc/sysctl.d/90-wsm-gpu.conf && sudo sysctl --system"));
    }
}

#[cfg(not(windows))]
fn gpu_checks(r: &mut Report) {
    let pci = hostinfo::pci_gpus();
    if pci.is_empty() {
        let gpus = hostinfo::gpus();
        r.info("GPUs", if gpus.is_empty() { "none found".into() } else { gpus.join("; ") });
    }
    let mut ready = false;
    for g in &pci {
        let support = hostinfo::macos_gpu_support(g);
        let drv = g.driver.as_deref().unwrap_or("none");
        r.info(format!("GPU {}", g.addr), format!("{:04x}:{:04x}, driver {drv}, IOMMU group {}; macOS driver: {support}",
            g.vendor, g.device, g.group.as_deref().unwrap_or("-")));
        if support.starts_with("yes") && hostinfo::check_vfio_device(&g.addr).is_ok() { ready = true; }
    }
    if !pci.iter().any(|g| hostinfo::macos_gpu_support(g).starts_with("yes")) {
        r.info("passthrough", "no GPU macOS has a driver for (only RX 5000/6000 except 6400/6500/6700 can be passed through); \
            use the paravirtual GPU above (`wsm create --gpu`) for Metal");
        return;
    }
    let iommu = std::fs::read_dir("/sys/kernel/iommu_groups").is_ok_and(|mut d| d.next().is_some());
    r.check(iommu, Status::Warn, "IOMMU", "enabled", "off", "enable SVM and IOMMU in firmware; add amd_iommu=on iommu=pt to the kernel command line");
    r.check(ready, Status::Info, "passthrough", "a supported GPU is on vfio-pci and accessible: `wsm create --passthrough ADDR`",
        "a supported GPU is present but not bound to vfio-pci", "see docs/HYPRLAND.md, 'Native graphics'");
    if let Some(lim) = hostinfo::memlock_limit() {
        let ok = lim.is_none_or(|b| b >= 8 << 30);
        r.check(ok, Status::Warn, "memlock limit", "sufficient for VFIO", format!("{} MiB: VFIO pins all guest RAM", lim.unwrap_or(0) >> 20),
            "raise it in /etc/security/limits.d (docs/HYPRLAND.md)");
    }
}

/// qcow2 on a copy-on-write btrfs directory fragments badly; tmpfs loses everything at reboot;
/// network filesystems are slow and break O_DIRECT/locking.
#[cfg(not(windows))]
fn fs_check(r: &mut Report, home: &Path) {
    let dir = home.ancestors().find(|p| p.exists()).unwrap_or(home);
    let Ok(o) = std::process::Command::new("stat").args(["-f", "-c", "%T"]).arg(dir).output() else { return };
    let fs = String::from_utf8_lossy(&o.stdout).trim().to_string();
    match fs.as_str() {
        "btrfs" => {
            let inst = home.join("instances");
            let nocow = std::process::Command::new("lsattr").arg("-d").arg(&inst).output().ok()
                .is_some_and(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().next().is_some_and(|a| a.contains('C')));
            r.check(nocow || !inst.exists(), Status::Warn, "filesystem", "btrfs, instances directory is No_COW",
                "btrfs with copy-on-write on the instances directory: VM disks fragment and slow down",
                format!("chattr +C {}  (applies to files created afterwards; recreate or copy existing disks)", inst.display()));
        }
        "tmpfs" | "ramfs" => r.warn("filesystem", format!("{fs}: everything under {} is lost at reboot", home.display()), "set WSM_HOME to a disk-backed directory"),
        "nfs" | "cifs" | "smb2" | "fuseblk" | "fuse" => r.warn("filesystem", format!("{fs}: slow for VM disks"), "set WSM_HOME to a local SSD filesystem"),
        "" => {}
        other => r.ok("filesystem", other.to_string()),
    }
}

/// `qemu-img check` of a stopped instance's overlays: corruption after a host crash or a full disk
/// shows up here before macOS trips over it. Leaked clusters are harmless (wasted space).
fn disk_check(r: &mut Report, n: &str, d: &paths::InstanceDirs, rt: &Runtime) {
    for disk in [d.disk(), d.data_disk()] {
        if !disk.exists() { continue; }
        let label = format!("'{n}' {}", disk.file_name().unwrap_or_default().to_string_lossy());
        let Ok(o) = wsm_core::ssh::hidden(&mut std::process::Command::new(rt.qemu_img()))
            .args(["check", "--output=json", "-U"]).arg(&disk).output() else { continue };
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap_or_default();
        let (bad, leaks, errs) = (v["corruptions"].as_u64().unwrap_or(0), v["leaks"].as_u64().unwrap_or(0), v["check-errors"].as_u64().unwrap_or(0));
        let repair = |what: &str| format!("with the instance stopped: cp {0} {0}.bak; qemu-img check -r {what} {0}", disk.display());
        if bad > 0 || errs > 0 || (v.is_null() && !o.status.success()) {
            let why = if v.is_null() { String::from_utf8_lossy(&o.stderr).trim().to_string() } else { format!("{bad} corruptions, {errs} check errors") };
            r.fail(label, format!("qcow2 check failed: {why}"), repair("all"));
        } else if leaks > 0 {
            r.info(label, format!("{leaks} leaked clusters (harmless, wasted space; `qemu-img check -r leaks {}` reclaims it)", disk.display()));
        } else {
            let frag = v["fragmented-clusters"].as_u64().zip(v["allocated-clusters"].as_u64()).filter(|(_, a)| *a > 0).map(|(f, a)| f * 100 / a);
            r.ok(label, format!("qcow2 consistent{}", frag.map(|p| format!(", {p}% fragmented")).unwrap_or_default()));
        }
    }
}

// ------------------------------------------------------------------------------------ live system

fn daemon_checks(r: &mut Report, home: &Path) {
    r.section("wsm service");
    match wsm_core::proto::read_info(home) {
        Ok(info) if !wsm_core::provider::pid_alive(info.pid) => r.info("wsmd", "not running (it starts on demand)"),
        Ok(info) => {
            let t = Instant::now();
            let ok = wsm_core::proto::call(&info, "ping", "", serde_json::json!({}), |_| {}).is_ok_and(|x| x.ok == Some(true));
            let ms = t.elapsed().as_millis();
            if !ok {
                r.warn("wsmd", format!("not answering (pid {} in wsmd.json)", info.pid), "it restarts on the next wsm command; if it keeps failing see `wsm logs wsmd`");
            } else if info.protocol != wsm_core::proto::PROTOCOL_VERSION {
                r.warn("wsmd", format!("pid {} speaks protocol {} (this wsm: {})", info.pid, info.protocol, wsm_core::proto::PROTOCOL_VERSION), "`wsm quit`; the next command starts the matching one");
            } else {
                r.check(ms < 300, Status::Warn, "wsmd", format!("running (pid {}), answered in {ms} ms", info.pid),
                    format!("running (pid {}) but took {ms} ms to answer", info.pid), "it is busy or the host is swapping: see `wsm logs wsmd`");
            }
        }
        Err(_) => r.info("wsmd", "not running (it starts on demand)"),
    }
    // What the logs recorded recently: the quickest way to see what went wrong last time.
    let dir = wsm_core::logging::log_dir(home);
    let mut problems = 0;
    for comp in ["wsmd", "wsm", "coherence", "linux-window"] {
        let lines = wsm_core::logging::recent_problems(&dir.join(format!("{comp}.log")), Duration::from_secs(86_400), 400);
        if lines.is_empty() { continue; }
        problems += lines.len();
        let errors = lines.iter().filter(|l| l.get(24..30).is_some_and(|v| v.contains("ERROR"))).count();
        let panics = lines.iter().any(|l| l.contains(" panic: "));
        let shown: Vec<String> = lines.iter().rev().take(5).rev().map(|l| shorten(l)).collect();
        let detail = format!("{} warnings, {errors} errors in the last 24 h; latest:\n{}", lines.len() - errors, shown.join("\n"));
        let fix = format!("full log: `wsm logs {comp} --level warn`");
        if panics { r.fail(format!("{comp} log"), format!("a crash (panic) was recorded. {detail}"), fix) }
        else if errors > 0 { r.warn(format!("{comp} log"), detail, fix) }
        else { r.info(format!("{comp} log"), detail) }
    }
    if problems == 0 { r.ok("logs", format!("no warnings or errors in the last 24 h ({})", dir.display())); }
    let size: u64 = std::fs::read_dir(&dir).into_iter().flatten().flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum();
    if size > 200 << 20 { r.warn("log size", format!("{} MiB in {}", size >> 20, dir.display()), "old rotations can be deleted safely"); }
}

/// `2026-12-20T10:20:31.123Z  WARN wsmd[42] req-7 manager: text` -> `10:20:31 WARN manager: text`.
fn shorten(l: &str) -> String {
    let time = l.get(11..19).unwrap_or("");
    let level = l.get(24..30).unwrap_or("").trim();
    let rest = l.splitn(5, ' ').nth(4).unwrap_or(l);
    let rest = rest.split_once(' ').map(|(_, r)| r).unwrap_or(rest);
    let mut s = format!("{time} {level} {rest}");
    if s.len() > 220 { s.truncate(s.char_indices().nth(217).map(|(i, _)| i).unwrap_or(217)); s.push_str("..."); }
    s
}

fn instance_checks(r: &mut Report, home: &Path, rt: &Runtime) {
    let names: Vec<String> = std::fs::read_dir(home.join("instances")).into_iter().flatten().flatten()
        .filter(|e| e.path().join("manifest.toml").exists()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let bases = std::fs::read_dir(paths::bases_dir(home)).into_iter().flatten().flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".qcow2")).count();
    r.section("Instances");
    if bases == 0 && names.is_empty() {
        r.info("bases", "none yet: `wsm base build --iso <macOS installer>` or `wsm base import <file>`");
    }
    if names.is_empty() { r.info("instances", "none yet: `wsm create`"); return; }
    for n in names {
        let d = paths::InstanceDirs::new(home, &n);
        let m = match wsm_core::manifest::Manifest::load(&d.manifest()) {
            Ok(m) => m,
            Err(e) => { r.fail(format!("'{n}'"), format!("manifest unreadable: {e:#}"), format!("fix or delete {}", d.manifest().display())); continue; }
        };
        let base = Path::new(&m.base);
        if !base.exists() {
            r.fail(format!("'{n}' base"), format!("backing image {} is missing: the instance cannot start", m.base), "restore the base image to that path (instances are overlays on it)");
        }
        let pid = wsm_core::provider::running_pid(&d);
        let state = if pid.is_some() && d.paused().exists() {
            format!("paused in memory ({} MiB held; `wsm -n {n} stop --shutdown` frees it)", m.ram_mib)
        } else if pid.is_some() { "running".to_string() } else if d.state().exists() {
            format!("suspended ({} MB saved)", std::fs::metadata(d.state()).map(|x| x.len() >> 20).unwrap_or(0))
        } else { "stopped".into() };
        let disk = std::fs::metadata(d.disk()).map(|x| x.len() >> 30).unwrap_or(0);
        r.info(format!("'{n}'"), format!("{state}; {} MiB RAM, {} vCPUs, {}, overlay {disk} GiB, ssh port {}{}", m.ram_mib, m.vcpus,
            if m.gpu { format!("GPU, display {}", m.display) } else { format!("display {}", m.display) }, m.ssh_port,
            if m.passthrough.is_empty() { String::new() } else { format!(", passthrough {:?}", m.passthrough) }));
        if let Some(host) = hostinfo::total_ram_mib() && m.ram_mib as u64 > host * 6 / 10 {
            r.warn(format!("'{n}' RAM"), format!("{} MiB is over 60% of the host's {} MiB", m.ram_mib, host),
                "the host will swap under load; recreate with a smaller --ram");
        }
        #[cfg(target_os = "linux")]
        {
            let cores = hostinfo::physical_core_count();
            if m.vcpus as usize >= cores {
                r.warn(format!("'{n}' vCPUs"), format!("{} vCPUs on {cores} physical cores: none left for QEMU's display thread and the host, so no pinning", m.vcpus),
                    format!("recreate with --vcpus {}", cores.saturating_sub(2).max(2)));
            }
            if let Some(pid) = pid && !d.paused().exists() { running_checks(r, &n, &m, &d, pid); }
        }
        if pid.is_none() { disk_check(r, &n, &d, rt); }
        let serial = std::fs::read_to_string(d.logs().join("serial.log")).unwrap_or_default();
        if let Some(l) = serial.lines().rev().find(|l| l.contains("panic(cpu")) {
            r.warn(format!("'{n}' guest"), format!("macOS kernel panic in the last boot's console log: {}", l.trim().chars().take(160).collect::<String>()),
                format!("see {}", d.logs().join("serial.log").display()));
        }
    }
}

/// A running VM, inspected live.
/// A running GPU instance: macOS new enough for reims-vgpu's drivers (26.4+), and are they loaded?
#[cfg(target_os = "linux")]
fn guest_gpu_check(r: &mut Report, n: &str, m: &wsm_core::manifest::Manifest, d: &paths::InstanceDirs) {
    let key = d.keys().join("id_ed25519");
    let t = wsm_core::ssh::Target { user: &m.user, port: m.ssh_port, key: &key };
    let cmd = "sw_vers -productVersion; kextstat 2>/dev/null | grep -ci reims; system_profiler SPDisplaysDataType 2>/dev/null | grep -i -m1 metal";
    let Ok(o) = wsm_core::ssh::exec(&t, &["sh".into(), "-c".into(), cmd.into()]) else { return };
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    let mut lines = out.lines();
    let ver = lines.next().unwrap_or("").trim().to_string();
    let loaded = lines.next().and_then(|l| l.trim().parse::<u32>().ok()).unwrap_or(0);
    let metal = lines.next().unwrap_or("").trim().to_string();
    let new_enough = macos_at_least(&ver, (26, 4));
    r.check(new_enough, Status::Fail, &format!("'{n}' macOS"), format!("{ver} (reims-vgpu needs 26.4+)"),
        format!("{ver}: reims-vgpu's drivers need macOS 26.4 or later"),
        format!("update macOS: System Settings > General > Software Update, or `sudo softwareupdate -i -a -R` in `wsm -n {n} shell` (or build the base from a 26.4+ installer)"));
    r.check(loaded > 0, Status::Warn, &format!("'{n}' GPU driver"), format!("{loaded} reims-vgpu kexts loaded{}", if metal.is_empty() { String::new() } else { format!("; {metal}") }),
        "no reims-vgpu kext loaded: macOS is using the firmware framebuffer",
        "`wsm logs qemu` and serial.log; the OpenCore image is regenerated at create/resolution (reims-vgpu kexts in EFI/OC/Kexts)");
}

/// The native helper app in the guest: present and the version this wsm ships?
#[cfg(target_os = "linux")]
fn bridge_check(r: &mut Report, n: &str, m: &wsm_core::manifest::Manifest, d: &paths::InstanceDirs) {
    let key = d.keys().join("id_ed25519");
    let t = wsm_core::ssh::Target { user: &m.user, port: m.ssh_port, key: &key };
    let cmd = format!("cat {}/Contents/Resources/version 2>/dev/null", crate::bridge::APP);
    let Ok(o) = wsm_core::ssh::exec(&t, &[cmd]) else { return };
    let have = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let want = crate::bridge::version();
    r.check(have == want, Status::Warn, &format!("'{n}' WSM Bridge"), format!("installed ({want}): native window list and Linux windows"),
        if have.is_empty() { "not installed: coherence uses the slower JXA window list and Linux windows open in Safari".to_string() }
        else { format!("version {have}, this wsm ships {want}") },
        "the session agent installs it at startup (`wsm mode linux`), as does `wsm linux-window`");
}

/// "26.4.1" >= (26, 4)?
#[cfg(target_os = "linux")]
fn macos_at_least(ver: &str, min: (u32, u32)) -> bool {
    let mut it = ver.trim().split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0)) >= min
}

#[cfg(target_os = "linux")]
fn running_checks(r: &mut Report, n: &str, m: &wsm_core::manifest::Manifest, d: &paths::InstanceDirs, pid: u32) {
    use wsm_core::health;
    // QMP answers from QEMU's main loop: slow here means display and I/O are slow too.
    let t = Instant::now();
    match wsm_core::qmp::Qmp::connect(&d.qmp_sock(), Duration::from_secs(3)).and_then(|mut q| q.status()) {
        Ok(s) => {
            let ms = t.elapsed().as_millis();
            r.check(ms < 200 && s == "running", Status::Warn, &format!("'{n}' QEMU"), format!("pid {pid}, {s}, QMP answered in {ms} ms"),
                format!("pid {pid}, {s}, QMP took {ms} ms"), if s == "running" { "QEMU's main loop is busy: see the health line below" } else { "the VM is not running guest code; `wsm start` resumes it" });
        }
        Err(e) => r.warn(format!("'{n}' QEMU"), format!("pid {pid} but QMP does not answer: {e:#}"), "`wsm stop --kill` and start it again if it is stuck"),
    }
    let threads = health::threads(pid);
    let vcpus: Vec<&(u32, String)> = threads.iter().filter(|(_, name)| health::is_vcpu(name)).collect();
    if vcpus.is_empty() {
        r.info(format!("'{n}' pinning"), "can't tell: QEMU was started without named threads (restart the VM to update)");
    } else {
        let aff: Vec<String> = vcpus.iter().filter_map(|(tid, _)| health::affinity(pid, *tid)).collect();
        let all = health::affinity(pid, pid).unwrap_or_default();
        let pinned = aff.iter().all(|a| a.len() < 6 && !a.contains('-'));
        if pinned { r.ok(format!("'{n}' pinning"), format!("vCPUs on cores {}; QEMU's other threads on {all}", aff.join(" | "))); }
        else if std::env::var("WSM_PIN").as_deref() == Ok("0") { r.info(format!("'{n}' pinning"), "off (WSM_PIN=0)"); }
        else {
            let some = aff.iter().any(|a| a.len() < 6 && !a.contains('-'));
            r.info(format!("'{n}' pinning"), format!("{} (vCPU cores: {})", if some { "partly pinned" } else { "not pinned" }, aff.join(" | ")));
        }
    }
    match health::env_of(pid, "QEMU_VNC_REFRESH_MS") {
        Some(ms) => r.ok(format!("'{n}' refresh"), format!("QEMU_VNC_REFRESH_MS={ms} (~{} Hz for per-app windows with the patched QEMU)", 1000 / ms.parse::<u32>().unwrap_or(30).max(1))),
        None => r.info(format!("'{n}' refresh"), "started by an older wsm: restart the VM to pick up the refresh setting"),
    }
    let banner = wsm_core::ssh::banner(m.ssh_port);
    if banner && m.gpu {
        guest_gpu_check(r, n, m, d);
    }
    if banner { bridge_check(r, n, m, d); }
    r.check(banner, Status::Warn, &format!("'{n}' SSH"), format!("port {} answers", m.ssh_port), format!("port {} does not answer yet", m.ssh_port),
        "still booting, or sshd is down: `wsm shell --serial`");
    match health::measure(pid, Duration::from_secs(1)) {
        Some(h) => {
            if h.problems.is_empty() { r.ok(format!("'{n}' health"), h.summary()); }
            else { r.warn(format!("'{n}' health"), format!("{}\n{}", h.problems.join("\n"), h.summary()), "see each line above; `wsm logs wsmd` shows how long it has been going on"); }
        }
        None => r.info(format!("'{n}' health"), "could not sample QEMU"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortens_log_lines() {
        let l = "2026-12-20T10:20:31.123Z  WARN wsmd[42] req-7 manager: slow: resume 'mac' took 6.20 s";
        assert_eq!(shorten(l), "10:20:31 WARN manager: slow: resume 'mac' took 6.20 s");
    }

    #[test]
    fn summary_orders_and_counts() {
        let mut r = Report::default();
        r.section("A");
        r.ok("x", "fine");
        r.warn("y", "meh", "do y");
        r.fail("z", "broken", "do z");
        assert_eq!((r.count(Status::Ok), r.count(Status::Warn), r.count(Status::Fail)), (1, 1, 1));
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j["checks"][2]["status"], "fail");
        assert_eq!(j["checks"][1]["fix"], "do y");
        assert!(j["checks"][0].get("fix").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn macos_version_floor() {
        assert!(macos_at_least("26.4", (26, 4)));
        assert!(macos_at_least("26.7.2", (26, 4)));
        assert!(macos_at_least("27.0", (26, 4)));
        assert!(!macos_at_least("26.3", (26, 4)));
        assert!(!macos_at_least("", (26, 4)));
    }
}
