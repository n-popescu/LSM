use anyhow::{Result, bail};
use std::path::Path;
use std::time::{Duration, Instant};
use wsm_core::proto::{self, DaemonInfo};

fn alive(info: &DaemonInfo) -> bool {
    if info.protocol != proto::PROTOCOL_VERSION {
        log::info!("wsmd (pid {}) speaks protocol {}, this wsm {}: starting a new one", info.pid, info.protocol, proto::PROTOCOL_VERSION);
        return false;
    }
    let t = Instant::now();
    let ok = proto::call(info, "ping", "", serde_json::json!({}), |_| {}).map(|r| r.ok == Some(true)).unwrap_or(false);
    let el = t.elapsed();
    if ok && el > Duration::from_millis(500) {
        log::warn!("slow: wsmd took {} ms to answer a ping (busy or swapping; see `wsm logs wsmd`)", el.as_millis());
    } else {
        log::trace!("wsmd ping: {} in {} ms", if ok { "ok" } else { "no answer" }, el.as_millis());
    }
    ok
}

/// Return a live wsmd, starting one detached if needed.
pub fn ensure(home: &Path) -> Result<DaemonInfo> {
    if let Ok(i) = proto::read_info(home)
        && alive(&i) {
            return Ok(i);
        }
    let exe = std::env::current_exe()?.with_file_name(format!("wsmd{}", std::env::consts::EXE_SUFFIX));
    if !exe.exists() {
        bail!("{} not found next to wsm", exe.display());
    }
    let _ = std::fs::remove_file(proto::info_path(home));
    log::info!("starting {}", exe.display());
    let mut cmd = std::process::Command::new(exe);
    std::fs::create_dir_all(wsm_core::logging::log_dir(home))?;
    // wsmd logs to logs/wsmd.log itself; stderr catches what happens before that (or a crash).
    let log = std::fs::OpenOptions::new().create(true).append(true).open(wsm_core::logging::log_dir(home).join("wsmd.stderr.log"))?;
    wsm_core::ssh::restrict_to_owner(&wsm_core::logging::log_dir(home).join("wsmd.stderr.log"));
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(log);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000 | 0x0000_0200 | 0x0000_0008); // no window, new group, detached
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach from the terminal's process group: Ctrl-C / job control in this shell must not
        // reach the long-lived daemon (or, through it, QEMU).
        cmd.process_group(0);
    }
    cmd.spawn()?;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(10) {
        if let Ok(i) = proto::read_info(home)
            && alive(&i) {
                let el = t.elapsed();
                if el > Duration::from_secs(2) { log::warn!("slow: wsmd took {} to start", wsm_core::logging::human(el)); }
                else { log::debug!("wsmd up in {} ms (pid {})", el.as_millis(), i.pid); }
                return Ok(i);
            }
        std::thread::sleep(Duration::from_millis(20));
    }
    log::error!("wsmd did not start within 10 s; see {}", wsm_core::logging::log_dir(home).join("wsmd.stderr.log").display());
    bail!("wsmd did not start (see {})", wsm_core::logging::log_dir(home).join("wsmd.stderr.log").display())
}
