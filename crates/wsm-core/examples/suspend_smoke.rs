//! Host smoke test without a macOS image: boots a blank VM (OVMF, empty disks) from WSM's own
//! command line, then suspends it to a file and resumes it, through the same QMP, socket and
//! migration code wsmd uses. Checks that the host's QEMU, firmware, accelerator and socket transport
//! work before a multi-GB base is involved.
//!
//!   cargo run --release -p wsm-core --example suspend_smoke -- [ACCEL]   # default: host's (kvm/whpx)
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::time::{Duration, Instant};
use wsm_core::{manifest::Manifest, paths::InstanceDirs, provider::{self, Runtime}, qmp::Qmp, suspend};

fn wait_status(d: &InstanceDirs, want: &[&str], limit: Duration) -> Result<Qmp> {
    let t = Instant::now();
    loop {
        if let Ok(mut q) = Qmp::connect(&d.qmp_sock(), Duration::from_secs(10)) {
            let s = q.status()?;
            if want.contains(&s.as_str()) { return Ok(q); }
        }
        if t.elapsed() > limit { bail!("QEMU never reached {want:?}"); }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `provider::spawn`, except under TCG (no hardware virtualisation, e.g. CI containers), which
/// cannot provide the enforced Haswell CPU model: there `-cpu max` replaces it.
fn launch(m: &Manifest, d: &InstanceDirs, rt: &Runtime, incoming: bool) -> Result<u32> {
    if !m.accel.starts_with("tcg") { return provider::spawn(m, d, rt, incoming); }
    let mut a = provider::build_argv(m, d, rt, incoming);
    if let Some(i) = a.iter().position(|x| x == "-cpu") { a[i + 1] = "max".into(); }
    // QEMU < 9.1 (CI images) lacks this macOS-only XHCI property; irrelevant for a blank VM.
    if !wsm_core::hostinfo::qemu_device_has_prop(&rt.qemu(), "qemu-xhci", "conditional-intr-mapping") {
        for x in a.iter_mut() { *x = x.replace(",conditional-intr-mapping=on", ""); }
    }
    let err = std::fs::File::create(d.logs().join("qemu.err.log"))?;
    let child = std::process::Command::new(rt.qemu()).args(a).stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null()).stderr(err).spawn()?;
    std::fs::write(d.pid(), child.id().to_string())?;
    std::mem::forget(child);
    Ok(std::fs::read_to_string(d.pid())?.trim().parse()?)
}

fn main() -> Result<()> {
    let accel = std::env::args().nth(1).unwrap_or_else(|| provider::default_accel().to_string());
    let home = std::env::temp_dir().join(format!("wsm-smoke-{}", std::process::id()));
    let rt = Runtime::new(home.join("runtime"));
    anyhow::ensure!(rt.missing().is_empty(), "runtime incomplete: {:?}", rt.missing());
    let d = InstanceDirs::new(&home, "smoke");
    std::fs::create_dir_all(d.logs())?;
    let mut m = Manifest::new("smoke", "none", false, suspend::free_port()?);
    m.accel = accel.clone();
    m.ram_mib = 1024;
    m.vcpus = 2;
    let oc = d.root.join("opencore.img");
    std::fs::write(&oc, vec![0u8; 1 << 20])?;
    m.oc_image = oc.display().to_string();
    std::fs::copy(rt.ovmf_vars(), d.vars())?;
    let st = std::process::Command::new(rt.qemu_img()).args(["create", "-q", "-f", "qcow2"]).arg(d.disk()).arg("1G").status()?;
    anyhow::ensure!(st.success(), "qemu-img create failed");

    println!("qemu {} accel {}", rt.qemu().display(), provider::host_accel(&m.accel));
    let t = Instant::now();
    let pid = launch(&m, &d, &rt, false)?;
    wait_status(&d, &["running"], Duration::from_secs(20)).context("cold start")?;
    println!("cold start: pid {pid}, running after {:.2}s", t.elapsed().as_secs_f64());
    assert!(provider::running_pid(&d) == Some(pid), "pid tracking");
    std::thread::sleep(Duration::from_secs(2)); // let firmware dirty some memory

    let stats = suspend::save(&d.qmp_sock(), &d.migrate_sock(), &d.state())?;
    println!("save: {} MB, migrate {:.2}s drain {:.2}s fsync {:.2}s", stats.bytes / 1_000_000, stats.migrate_s, stats.drain_s, stats.sync_s);
    if let Ok(mut q) = Qmp::connect(&d.qmp_sock(), Duration::from_secs(3)) { let _ = q.execute("quit", json!({})); }
    let t = Instant::now();
    while provider::pid_alive(pid) && t.elapsed() < Duration::from_secs(10) { std::thread::sleep(Duration::from_millis(50)); }
    anyhow::ensure!(!provider::pid_alive(pid), "QEMU did not quit");

    let t = Instant::now();
    let pid = launch(&m, &d, &rt, true)?;
    let stream = suspend::feed(&d.migrate_sock(), &d.state())?;
    let mut q = wait_status(&d, &["paused", "running"], Duration::from_secs(30)).context("restore")?;
    drop(stream);
    q.execute("cont", json!({}))?;
    if provider::audio_backend(&rt).is_some() {
        provider::plug_audio(&mut q);
        let devs = q.execute("qom-list", json!({"path": "/machine/peripheral"}))?;
        anyhow::ensure!(devs.as_array().is_some_and(|a| a.iter().any(|d| d["name"] == "audio")), "sound card missing after resume");
        println!("sound card plugged back in");
    }
    println!("resume: running after {:.2}s ({})", t.elapsed().as_secs_f64(), q.status()?);
    let _ = q.execute("quit", json!({}));
    std::thread::sleep(Duration::from_millis(300));
    if provider::pid_alive(pid) { provider::kill(pid); }
    let _ = std::fs::remove_dir_all(&home);
    println!("ok");
    Ok(())
}
