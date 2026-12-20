//! reims-vgpu on Linux hosts: the paravirtual GPU behind `wsm create --gpu`.
//!
//! reims-vgpu (github.com/tqmane/reims-vgpu) is a virtual PCI GPU, `reims-graphics-pci`, whose
//! guest kexts give macOS a Metal device; QEMU's side translates the guest's Metal work to Vulkan
//! on the host's GPU (NVIDIA, AMD or Intel). Nothing of NVIDIA's runs in macOS: macOS only ever
//! sees reims-vgpu's device.
//!
//! WSM doesn't ship it: `packaging/arch/reims/build.sh` builds the pinned commit's QEMU into
//! `<runtime>/reims` (or `WSM_REIMS_DIR`), laid out as:
//!
//! ```text
//! reims/bin/qemu-system-x86_64     QEMU with the device (and its Vulkan library linked in)
//! reims/bin/reims-vgpu-compile     the library's shader-stage helper, found beside QEMU
//! reims/share/qemu/                QEMU's firmware and option ROMs (`-L`)
//! reims/ReimsGraphics.rom          the device's option ROM (GOP), which it has no default for
//! reims/kexts/set.toml + *.kext    the guest kexts, injected into the instance's OpenCore image
//! reims/build.json                 what it was built from
//! ```
//!
//! Host requirements (upstream's, enforced by its QEMU too): Linux 7.2 or later (udmabuf over
//! large folios is malformed before it), `/dev/udmabuf` readable and writable, and on NVIDIA a
//! high `vm.max_map_count`. Guest: macOS 26.4 or later.
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::provider::Runtime;

/// Where the reims-vgpu build lives: `WSM_REIMS_DIR`, else `<runtime>/reims`.
pub fn dir(rt: &Runtime) -> PathBuf {
    std::env::var_os("WSM_REIMS_DIR").map(PathBuf::from).unwrap_or_else(|| rt.dir.join("reims"))
}

#[derive(Debug, Clone)]
pub struct Reims {
    pub dir: PathBuf,
}

impl Reims {
    pub fn new(rt: &Runtime) -> Self { Reims { dir: dir(rt) } }
    pub fn qemu(&self) -> PathBuf { self.dir.join("bin").join("qemu-system-x86_64") }
    pub fn compile_helper(&self) -> PathBuf { self.dir.join("bin").join("reims-vgpu-compile") }
    pub fn data_dir(&self) -> PathBuf { self.dir.join("share").join("qemu") }
    pub fn rom(&self) -> PathBuf { self.dir.join("ReimsGraphics.rom") }
    pub fn kexts(&self) -> PathBuf { self.dir.join("kexts") }
    /// The reims-vgpu commit it was built from (build.json's `reims`).
    pub fn commit(&self) -> Option<String> {
        let s = std::fs::read_to_string(self.dir.join("build.json")).ok()?;
        let v: serde_json::Value = serde_json::from_str(&s).ok()?;
        v["reims"].as_str().map(str::to_string)
    }
    /// Files a GPU instance can't start without.
    pub fn missing(&self) -> Vec<PathBuf> {
        [self.qemu(), self.compile_helper(), self.rom(), self.kexts().join("set.toml")]
            .into_iter().filter(|p| !p.exists()).collect()
    }
    pub fn installed(&self) -> bool { self.missing().is_empty() }
}

/// One guest kext of the set, as OpenCore's `Kernel > Add` loads it.
#[derive(Debug, Clone, PartialEq)]
pub struct Kext {
    pub bundle: String,
    pub executable: String,
    pub plist: String,
    pub min_kernel: String,
    pub max_kernel: String,
    pub comment: String,
}

/// `kexts/set.toml` (upstream's `guest/prebuilt/set.toml`): the kexts in load order.
pub fn kext_set(dir: &Path) -> Result<Vec<Kext>> {
    let p = dir.join("set.toml");
    let s = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
    parse_set(&s).with_context(|| format!("parsing {}", p.display()))
}

pub fn parse_set(s: &str) -> Result<Vec<Kext>> {
    let v: toml::Value = toml::from_str(s)?;
    let list = v.get("kext").and_then(|k| k.as_array()).context("no [[kext]] entries")?;
    let get = |t: &toml::Value, k: &str| t.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let kexts: Vec<Kext> = list.iter().map(|t| Kext {
        bundle: get(t, "BundlePath"),
        executable: get(t, "ExecutablePath"),
        plist: { let p = get(t, "PlistPath"); if p.is_empty() { "Contents/Info.plist".into() } else { p } },
        min_kernel: get(t, "MinKernel"),
        max_kernel: get(t, "MaxKernel"),
        comment: get(t, "Comment"),
    }).collect();
    for k in &kexts {
        anyhow::ensure!(!k.bundle.is_empty() && k.bundle.ends_with(".kext") && !k.bundle.contains(['/', '\\']),
            "bad BundlePath {:?}", k.bundle);
    }
    anyhow::ensure!(!kexts.is_empty(), "the kext set is empty");
    Ok(kexts)
}

/// The oldest Linux upstream runs its device on (its QEMU refuses older kernels at realize).
pub const MIN_LINUX: (u32, u32) = (7, 2);

/// Major and minor of a kernel release: (7, 1) for `7.1.9-arch1-1`.
pub fn kernel_version(release: &str) -> Option<(u32, u32)> {
    let mut v = release.trim().split(|c: char| !c.is_ascii_digit());
    Some((v.next()?.parse().ok()?, v.next()?.parse().ok()?))
}

pub fn host_kernel() -> Option<(u32, u32)> {
    kernel_version(&std::fs::read_to_string("/proc/sys/kernel/osrelease").ok()?)
}

/// Why this kernel can't run the GPU profile, if it can't.
pub fn kernel_problem(v: (u32, u32)) -> Option<String> {
    (v < MIN_LINUX).then(|| format!(
        "Linux {}.{} is too old for reims-vgpu: it needs {}.{} or later (before that, udmabuf over \
         huge pages hands the GPU the wrong guest pages). Update the kernel (Arch: pacman -Syu)",
        v.0, v.1, MIN_LINUX.0, MIN_LINUX.1))
}

/// What keeps this user from opening `/dev/udmabuf` (the guest's RAM reaches the GPU through it).
pub fn udmabuf_problem() -> Option<String> {
    const NODE: &str = "/dev/udmabuf";
    match std::fs::OpenOptions::new().read(true).write(true).open(NODE) {
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound =>
            Some(format!("{NODE} is missing: sudo modprobe udmabuf, and add udmabuf to /etc/modules-load.d/udmabuf.conf")),
        Err(e) => Some(format!("{NODE} cannot be opened ({e}): add a udev rule giving the kvm group access \
            (KERNEL==\"udmabuf\", GROUP=\"kvm\", MODE=\"0660\" in /etc/udev/rules.d/99-udmabuf.rules) and be in the kvm group")),
    }
}

pub fn host_max_map_count() -> Option<u64> {
    std::fs::read_to_string("/proc/sys/vm/max_map_count").ok()?.trim().parse().ok()
}

/// `vm.max_map_count` at which an NVIDIA GPU maps all of a `ram_mib` guest without copies (one
/// mapping per 4 KiB page plus headroom, upstream's rule), and the value to suggest.
pub fn max_map_count(ram_mib: u64) -> (u64, u64) {
    let want = ram_mib * 256 + 16_384 + 8_192;
    (want, want.next_power_of_two().max(1 << 20))
}

/// The host's Vulkan devices (`vulkaninfo --summary`), None if vulkaninfo isn't installed.
pub fn vulkan_devices() -> Option<Vec<String>> {
    let o = std::process::Command::new(crate::hostinfo::which("vulkaninfo")?).arg("--summary").output().ok()?;
    Some(parse_vulkan_summary(&String::from_utf8_lossy(&o.stdout)))
}

pub fn parse_vulkan_summary(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cpu = false;
    for l in s.lines().map(str::trim) {
        if let Some(t) = l.strip_prefix("deviceType") { cpu = t.contains("CPU"); }
        if let Some(n) = l.strip_prefix("deviceName").and_then(|r| r.trim_start().strip_prefix('=')) {
            // llvmpipe (a CPU rasterizer) is listed after deviceType; skip it once known.
            let n = n.trim().to_string();
            if !n.starts_with("llvmpipe") && !cpu { out.push(n); }
        }
    }
    out
}

/// Every reason the GPU profile can't run on this host right now (kernel, udmabuf, build).
pub fn host_problems(rt: &Runtime) -> Vec<String> {
    let mut v = Vec::new();
    let r = Reims::new(rt);
    if !r.installed() {
        v.push(format!("reims-vgpu is not built ({} missing): run /usr/share/wsm/reims/build.sh \
            (or packaging/arch/reims/build.sh from the source tree)",
            r.missing().iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")));
    }
    if let Some(p) = host_kernel().and_then(kernel_problem) { v.push(p); }
    if let Some(p) = udmabuf_problem() { v.push(p); }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const SET: &str = r#"
format = 1
MinKernel = "20.0.0"
MaxKernel = ""

[[kext]]
BundlePath = "Graft.kext"
ExecutablePath = "Contents/MacOS/Graft"
PlistPath = "Contents/Info.plist"
Arch = "x86_64"
MinKernel = "20.0.0"
MaxKernel = ""
Comment = "Binds and routes the owned guest kexts"

[[kext]]
BundlePath = "ReimsGraphics.kext"
ExecutablePath = "Contents/MacOS/ReimsGraphics"
MinKernel = "20.0.0"
MaxKernel = ""
"#;

    #[test]
    fn reads_the_kext_set_in_order() {
        let k = parse_set(SET).unwrap();
        assert_eq!(k.len(), 2);
        assert_eq!(k[0].bundle, "Graft.kext");
        assert_eq!(k[0].executable, "Contents/MacOS/Graft");
        assert_eq!(k[1].plist, "Contents/Info.plist");
        assert_eq!(k[1].min_kernel, "20.0.0");
        assert!(parse_set("[[kext]]\nBundlePath = \"../x.kext\"\n").is_err());
        assert!(parse_set("format = 1\n").is_err());
    }

    #[test]
    fn kernel_floor() {
        assert_eq!(kernel_version("7.1.9-arch1-1"), Some((7, 1)));
        assert_eq!(kernel_version("6.18.44-fc"), Some((6, 18)));
        assert!(kernel_problem((7, 1)).is_some());
        assert!(kernel_problem((6, 18)).is_some());
        assert!(kernel_problem((7, 2)).is_none());
        assert!(kernel_problem((8, 0)).is_none());
    }

    #[test]
    fn map_count_rule() {
        let (want, suggest) = max_map_count(6144);
        assert_eq!(want, 6144 * 256 + 24_576);
        assert!(suggest >= want && suggest.is_power_of_two());
    }

    #[test]
    fn vulkan_summary() {
        let s = "Devices:\n========\nGPU0:\n\tapiVersion = 1.4\n\tdeviceType = PHYSICAL_DEVICE_TYPE_DISCRETE_GPU\n\tdeviceName = NVIDIA GeForce RTX 4070 Ti SUPER\nGPU1:\n\tdeviceType = PHYSICAL_DEVICE_TYPE_CPU\n\tdeviceName = llvmpipe (LLVM 19, 256 bits)\n";
        assert_eq!(parse_vulkan_summary(s), vec!["NVIDIA GeForce RTX 4070 Ti SUPER".to_string()]);
    }
}
