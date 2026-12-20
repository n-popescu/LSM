//! Is the VM being held back by the host? Samples a running QEMU and the host twice and reports
//! what would make macOS stutter: vCPUs waiting for a host CPU, a saturated QEMU main thread
//! (display refresh, VNC, block I/O), guest RAM swapped out, host memory, CPU or I/O pressure.
//! wsmd logs this every 30 s for each running VM; `wsm doctor` takes a one-second sample.
//! Linux only (reads /proc).
use std::time::{Duration, Instant};

/// Per-thread counters from /proc/<pid>/task/<tid>.
#[derive(Debug, Clone)]
struct Thread {
    tid: u32,
    name: String,
    /// Time on a CPU and time runnable but waiting for one (ns), from schedstat.
    run_ns: u64,
    wait_ns: u64,
}

#[derive(Debug, Clone)]
pub struct Sample {
    at: Instant,
    pid: u32,
    threads: Vec<Thread>,
    pub rss_mib: u64,
    pub swap_mib: u64,
}

fn read(p: &str) -> Option<String> { std::fs::read_to_string(p).ok() }

/// `VmRSS:  123456 kB` -> MiB.
fn status_mib(status: &str, key: &str) -> u64 {
    status.lines().find_map(|l| l.strip_prefix(key)).and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0) / 1024
}

impl Sample {
    pub fn pid(&self) -> u32 { self.pid }
}

pub fn sample(pid: u32) -> Option<Sample> {
    let status = read(&format!("/proc/{pid}/status"))?;
    let mut threads = Vec::new();
    for e in std::fs::read_dir(format!("/proc/{pid}/task")).ok()?.flatten() {
        let Ok(tid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let name = read(&format!("/proc/{pid}/task/{tid}/comm")).unwrap_or_default().trim().to_string();
        let ss = read(&format!("/proc/{pid}/task/{tid}/schedstat")).unwrap_or_default();
        let mut f = ss.split_whitespace().map(|v| v.parse::<u64>().unwrap_or(0));
        let (run_ns, wait_ns) = (f.next().unwrap_or(0), f.next().unwrap_or(0));
        threads.push(Thread { tid, name, run_ns, wait_ns });
    }
    Some(Sample { at: Instant::now(), pid, threads, rss_mib: status_mib(&status, "VmRSS:"), swap_mib: status_mib(&status, "VmSwap:") })
}

/// One thread's share of the interval between two samples.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ThreadLoad {
    pub name: String,
    pub tid: u32,
    /// Percent of the interval on a CPU / waiting for one.
    pub busy_pct: f64,
    pub wait_pct: f64,
}

/// Host-wide pressure (PSI `some avg10`, percent) and memory.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Host {
    pub mem_available_mib: Option<u64>,
    pub swap_used_mib: Option<u64>,
    pub psi_cpu: Option<f64>,
    pub psi_memory: Option<f64>,
    pub psi_io: Option<f64>,
}

pub fn host() -> Host {
    let mem = read("/proc/meminfo").unwrap_or_default();
    let kib = |k: &str| mem.lines().find_map(|l| l.strip_prefix(k)).and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok());
    let psi = |r: &str| read(&format!("/proc/pressure/{r}"))
        .and_then(|s| s.lines().find(|l| l.starts_with("some"))?.split_whitespace().find_map(|f| f.strip_prefix("avg10=")?.parse().ok()));
    Host {
        mem_available_mib: kib("MemAvailable:").map(|k| k / 1024),
        swap_used_mib: kib("SwapTotal:").zip(kib("SwapFree:")).map(|(t, f)| t.saturating_sub(f) / 1024),
        psi_cpu: psi("cpu"),
        psi_memory: psi("memory"),
        psi_io: psi("io"),
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Report {
    pub interval_ms: u64,
    pub rss_mib: u64,
    pub swap_mib: u64,
    /// The QEMU process as a whole, in CPUs (1.0 = one core busy).
    pub cpus_busy: f64,
    pub vcpus: Vec<ThreadLoad>,
    /// The main loop thread (display refresh, VNC, QMP, most device emulation).
    pub main: Option<ThreadLoad>,
    pub host: Host,
    /// Human-readable problems; empty when nothing is holding the VM back.
    pub problems: Vec<String>,
}

/// "CPU 3/KVM" (or "/TCG" without KVM): QEMU's vCPU thread names with debug-threads=on.
pub fn is_vcpu(name: &str) -> bool { name.starts_with("CPU ") && name.contains('/') }

pub fn compare(a: &Sample, b: &Sample) -> Report {
    let dt = b.at.duration_since(a.at).max(Duration::from_millis(1));
    let dt_ns = dt.as_nanos() as f64;
    let mut loads = Vec::new();
    let mut busy_total = 0.0;
    for t in &b.threads {
        let Some(p) = a.threads.iter().find(|x| x.tid == t.tid) else { continue };
        let busy = t.run_ns.saturating_sub(p.run_ns) as f64 / dt_ns * 100.0;
        let wait = t.wait_ns.saturating_sub(p.wait_ns) as f64 / dt_ns * 100.0;
        busy_total += busy;
        loads.push(ThreadLoad { name: t.name.clone(), tid: t.tid, busy_pct: busy, wait_pct: wait });
    }
    let main = loads.iter().find(|l| l.tid == b.pid).cloned();
    let mut vcpus: Vec<ThreadLoad> = loads.into_iter().filter(|l| is_vcpu(&l.name)).collect();
    vcpus.sort_by_key(|l| l.name.trim_start_matches("CPU ").split('/').next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0));
    let host = host();
    let problems = problems(&vcpus, main.as_ref(), b.swap_mib, &host);
    Report { interval_ms: dt.as_millis() as u64, rss_mib: b.rss_mib, swap_mib: b.swap_mib, cpus_busy: busy_total / 100.0, vcpus, main, host, problems }
}

/// The thresholds: each is a point past which macOS visibly stutters.
fn problems(vcpus: &[ThreadLoad], main: Option<&ThreadLoad>, swap_mib: u64, h: &Host) -> Vec<String> {
    let mut p = Vec::new();
    if let Some(worst) = vcpus.iter().max_by(|a, b| a.wait_pct.total_cmp(&b.wait_pct)) && worst.wait_pct >= 10.0 {
        p.push(format!("vCPUs are waiting for host CPUs ({} waited {:.0}% of the time): other host programs compete for the cores; \
            close them, lower --vcpus, or check pinning", worst.name, worst.wait_pct));
    }
    if let Some(m) = main {
        if m.busy_pct >= 90.0 {
            p.push(format!("QEMU's main thread is saturated ({:.0}% of a core): display refresh, VNC and disk I/O queue up behind it; \
                a smaller --resolution helps", m.busy_pct));
        } else if m.wait_pct >= 15.0 {
            p.push(format!("QEMU's main thread waited for a CPU {:.0}% of the time: frames and input are delayed", m.wait_pct));
        }
    }
    if swap_mib >= 64 {
        p.push(format!("{swap_mib} MiB of guest RAM is swapped out on the host: expect multi-second stalls; lower --ram or free host memory"));
    }
    if h.mem_available_mib.is_some_and(|m| m < 512) {
        p.push(format!("host is nearly out of memory ({} MiB available)", h.mem_available_mib.unwrap_or(0)));
    }
    if h.psi_memory.is_some_and(|v| v >= 10.0) {
        p.push(format!("host memory pressure: tasks stalled on memory {:.0}% of the last 10 s", h.psi_memory.unwrap_or(0.0)));
    }
    if h.psi_cpu.is_some_and(|v| v >= 40.0) {
        p.push(format!("host CPU pressure: runnable tasks waited {:.0}% of the last 10 s", h.psi_cpu.unwrap_or(0.0)));
    }
    if h.psi_io.is_some_and(|v| v >= 20.0) {
        p.push(format!("host I/O pressure: tasks stalled on disk {:.0}% of the last 10 s", h.psi_io.unwrap_or(0.0)));
    }
    p
}

/// Sample, wait `interval`, sample again.
pub fn measure(pid: u32, interval: Duration) -> Option<Report> {
    let a = sample(pid)?;
    std::thread::sleep(interval);
    Some(compare(&a, &sample(pid)?))
}

impl Report {
    /// One line for the log.
    pub fn summary(&self) -> String {
        let vc: Vec<String> = self.vcpus.iter().map(|v| format!("{:.0}/{:.0}", v.busy_pct, v.wait_pct)).collect();
        format!("QEMU {:.2} CPUs, main {:.0}% (wait {:.0}%), vCPU busy/wait% [{}], RSS {} MiB, swapped {} MiB; host avail {} MiB, PSI cpu/mem/io {}/{}/{}",
            self.cpus_busy, self.main.as_ref().map_or(0.0, |m| m.busy_pct), self.main.as_ref().map_or(0.0, |m| m.wait_pct), vc.join(" "),
            self.rss_mib, self.swap_mib, self.host.mem_available_mib.map_or("?".into(), |m| m.to_string()),
            fmt_opt(self.host.psi_cpu), fmt_opt(self.host.psi_memory), fmt_opt(self.host.psi_io))
    }
}

fn fmt_opt(v: Option<f64>) -> String { v.map_or("?".into(), |v| format!("{v:.0}")) }

/// CPU affinity of a thread as the kernel reports it (`Cpus_allowed_list`), e.g. "6,14".
pub fn affinity(pid: u32, tid: u32) -> Option<String> {
    read(&format!("/proc/{pid}/task/{tid}/status"))?.lines().find_map(|l| l.strip_prefix("Cpus_allowed_list:")).map(|v| v.trim().to_string())
}

/// (tid, thread name) of a process.
pub fn threads(pid: u32) -> Vec<(u32, String)> {
    std::fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten().filter_map(|e| {
        let tid = e.file_name().to_string_lossy().parse::<u32>().ok()?;
        Some((tid, read(&format!("/proc/{pid}/task/{tid}/comm")).unwrap_or_default().trim().to_string()))
    }).collect()
}

/// A variable from a process's environment (for checking what QEMU was started with).
pub fn env_of(pid: u32, key: &str) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    raw.split(|&b| b == 0).find_map(|kv| {
        let kv = String::from_utf8_lossy(kv);
        kv.strip_prefix(&format!("{key}=")).map(str::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(tid: u32, name: &str, run_ms: u64, wait_ms: u64) -> Thread {
        Thread { tid, name: name.into(), run_ns: run_ms * 1_000_000, wait_ns: wait_ms * 1_000_000 }
    }

    #[test]
    fn flags_waiting_vcpus_and_busy_main_thread() {
        let now = Instant::now();
        let a = Sample { at: now, pid: 10, threads: vec![t(10, "qemu-system-x86", 0, 0), t(11, "CPU 0/KVM", 0, 0), t(12, "CPU 1/KVM", 0, 0)], rss_mib: 0, swap_mib: 0 };
        let b = Sample { at: now + Duration::from_secs(1), pid: 10,
            threads: vec![t(10, "qemu-system-x86", 950, 0), t(11, "CPU 0/KVM", 500, 20), t(12, "CPU 1/KVM", 400, 300)], rss_mib: 6000, swap_mib: 200 };
        let r = compare(&a, &b);
        assert_eq!(r.vcpus.len(), 2);
        assert!((r.cpus_busy - 1.85).abs() < 0.01, "{}", r.cpus_busy);
        let all = r.problems.join("\n");
        assert!(all.contains("CPU 1/KVM waited 30%"), "{all}");
        assert!(all.contains("main thread is saturated"), "{all}");
        assert!(all.contains("200 MiB of guest RAM is swapped"), "{all}");
    }

    #[test]
    fn quiet_vm_has_no_problems() {
        let p = problems(&[ThreadLoad { name: "CPU 0/KVM".into(), tid: 2, busy_pct: 50.0, wait_pct: 1.0 }], None, 0,
            &Host { mem_available_mib: Some(8000), swap_used_mib: Some(0), psi_cpu: Some(1.0), psi_memory: Some(0.0), psi_io: Some(0.0) });
        assert!(p.is_empty(), "{p:?}");
    }

    #[test]
    fn samples_this_process() {
        let s = sample(std::process::id()).unwrap();
        assert!(!s.threads.is_empty());
        assert!(threads(std::process::id()).iter().any(|(tid, _)| *tid == std::process::id()));
        assert!(affinity(std::process::id(), std::process::id()).is_some());
    }
}
