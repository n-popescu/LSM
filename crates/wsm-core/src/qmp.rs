use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use crate::afunix::Sock;
use std::path::Path;
use std::time::Duration;

pub struct Qmp {
    r: BufReader<Sock>,
    w: Sock,
}

impl Qmp {
    /// Connect to the instance's QMP socket file (one attempt; `timeout` bounds each reply).
    pub fn connect(sock: &Path, timeout: Duration) -> Result<Self> {
        let s = crate::afunix::connect(sock)?;
        s.set_read_timeout(Some(timeout))?;
        s.set_write_timeout(Some(timeout))?;
        let mut q = Qmp { r: BufReader::new(s.try_clone()?), w: s };
        let mut greeting = String::new();
        q.r.read_line(&mut greeting).context("QMP greeting")?;
        q.execute("qmp_capabilities", json!({}))?;
        Ok(q)
    }

    pub fn execute(&mut self, cmd: &str, args: Value) -> Result<Value> {
        let t = std::time::Instant::now();
        let req = json!({"execute": cmd, "arguments": args});
        self.w.write_all(format!("{req}\n").as_bytes())?;
        loop {
            let mut line = String::new();
            if self.r.read_line(&mut line).with_context(|| format!("QMP read during {cmd}"))? == 0 {
                log::debug!("QMP closed during {cmd}");
                bail!("QMP closed during {cmd}");
            }
            let v: Value = serde_json::from_str(&line)?;
            if let Some(r) = v.get("return") {
                let el = t.elapsed();
                // query-* runs in QEMU's main loop: a slow answer means that loop is busy.
                if el > Duration::from_secs(1) && cmd != "migrate" { log::warn!("slow: QMP {cmd} took {} ms (QEMU's main loop is busy)", el.as_millis()); }
                else { log::trace!("QMP {cmd} -> {} ({} ms)", r.to_string().chars().take(200).collect::<String>(), el.as_millis()); }
                return Ok(r.clone());
            }
            if let Some(e) = v.get("error") {
                log::debug!("QMP {cmd} failed: {e}");
                bail!("QMP {cmd}: {e}");
            }
            if let Some(ev) = v.get("event") {
                log::debug!("QMP event {ev} {}", v.get("data").map(|d| d.to_string()).unwrap_or_default());
            }
        }
    }

    pub fn status(&mut self) -> Result<String> {
        Ok(self.execute("query-status", json!({}))?["status"].as_str().unwrap_or("?").to_string())
    }
}
