//! `wsm logs` (read and follow any wsm log, filtered by level, time and text) and `wsm report` (a
//! diagnostics bundle for bug reports).
use anyhow::{Context, Result, bail};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use wsm_core::logging;
use wsm_core::paths::{self, InstanceDirs};

pub struct Opts {
    pub component: Option<String>,
    pub file: Option<String>,
    pub tail: usize,
    pub follow: bool,
    pub level: Option<String>,
    pub since: Option<String>,
    pub grep: Option<String>,
    pub list: bool,
}

/// Process logs (shared) and per-instance logs, by the names `wsm logs` accepts.
fn resolve(home: &Path, name: &str, component: &str) -> Result<PathBuf> {
    let d = InstanceDirs::new(home, name);
    Ok(match component {
        "wsm" | "wsmd" | "coherence" | "linux-window" => logging::log_path(home, component),
        "wsmd-stderr" => logging::log_dir(home).join("wsmd.stderr.log"),
        "qemu" => d.logs().join("qemu.err.log"),
        "serial" | "console" => d.logs().join("serial.log"),
        "boot" => d.logs().join("serial-timed.log"),
        "clip" => logging::log_path(home, "wsm"),
        other => bail!("unknown log '{other}': use wsm, wsmd, coherence, linux-window, qemu, serial or boot (or --file NAME; --list shows all)"),
    })
}

/// `30s`, `10m`, `2h`, `1d`.
fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num.parse().with_context(|| format!("bad duration '{s}' (examples: 30s, 10m, 2h, 1d)"))?;
    let secs = match unit { "" | "s" => n, "m" => n * 60, "h" => n * 3600, "d" => n * 86_400, _ => bail!("bad duration unit in '{s}' (s, m, h or d)") };
    Ok(Duration::from_secs(secs))
}

fn level_rank(l: &str) -> Option<u8> {
    Some(match l.trim().to_ascii_uppercase().as_str() {
        "ERROR" => 1, "WARN" | "WARNING" => 2, "INFO" => 3, "DEBUG" => 4, "TRACE" => 5, _ => return None,
    })
}

/// Line filter. Structured lines (`2026-...Z LEVEL ...`) are judged on their own; other lines (the
/// rest of a multi-line message, a backtrace) follow the decision for the line before them.
struct Filter {
    max_level: Option<u8>,
    since: Option<String>,
    grep: Option<String>,
    keep_prev: bool,
}

impl Filter {
    fn keep(&mut self, line: &str) -> bool {
        let structured = line.len() > 30 && line.as_bytes().get(10) == Some(&b'T') && line.as_bytes().get(23) == Some(&b'Z');
        let keep = if structured {
            let lvl_ok = self.max_level.is_none_or(|m| level_rank(&line[24..30]).is_some_and(|r| r <= m));
            let time_ok = self.since.as_ref().is_none_or(|c| &line[..24] >= c.as_str());
            lvl_ok && time_ok
        } else if self.max_level.is_some() || self.since.is_some() {
            self.keep_prev
        } else {
            true
        };
        self.keep_prev = keep;
        keep && self.grep.as_ref().is_none_or(|g| line.contains(g.as_str()))
    }
}

pub fn run(name: &str, o: Opts) -> Result<i32> {
    let home = paths::home()?;
    if o.list { return list(&home, name); }
    let path = match (&o.file, &o.component) {
        (Some(f), _) => InstanceDirs::new(&home, name).logs().join(f),
        (None, Some(c)) => resolve(&home, name, c)?,
        (None, None) => logging::log_path(&home, "wsmd"),
    };
    if !path.exists() {
        bail!("{} does not exist yet (`wsm logs --list` shows what there is)", path.display());
    }
    let mut f = Filter {
        max_level: o.level.as_deref().map(|l| level_rank(l).with_context(|| format!("unknown level '{l}': error, warn, info, debug, trace"))).transpose()?,
        since: o.since.as_deref().map(parse_duration).transpose()?.map(|d| logging::timestamp(SystemTime::now() - d)),
        grep: o.grep,
        keep_prev: true,
    };
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let kept: Vec<&str> = text.lines().filter(|l| f.keep(l)).collect();
    let mut out = std::io::stdout().lock();
    for l in &kept[kept.len().saturating_sub(o.tail)..] { writeln!(out, "{l}")?; }
    out.flush()?;
    if o.follow { follow(&path, text.len() as u64, &mut f)?; }
    Ok(0)
}

/// Print lines appended to `path` from `offset` on, until interrupted. A shrinking file (rotation)
/// starts over from the top of the new file.
fn follow(path: &Path, mut offset: u64, f: &mut Filter) -> Result<()> {
    let mut partial = String::new();
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let Ok(mut file) = std::fs::File::open(path) else { continue };
        let len = file.metadata()?.len();
        if len < offset { offset = 0; partial.clear(); }
        if len == offset { continue; }
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = String::new();
        file.read_to_string(&mut buf)?;
        offset = len;
        partial.push_str(&buf);
        let mut out = std::io::stdout().lock();
        while let Some(i) = partial.find('\n') {
            let line: String = partial.drain(..=i).collect();
            let line = line.trim_end_matches('\n');
            if f.keep(line) { writeln!(out, "{line}")?; }
        }
        out.flush()?;
    }
}

fn list(home: &Path, name: &str) -> Result<i32> {
    let show = |dir: &Path, label: &str| {
        let mut files: Vec<_> = std::fs::read_dir(dir).into_iter().flatten().flatten().collect();
        files.sort_by_key(|e| e.file_name());
        if files.is_empty() { return; }
        println!("{label} ({})", dir.display());
        for e in files {
            let Ok(m) = e.metadata() else { continue };
            let age = m.modified().ok().and_then(|t| t.elapsed().ok()).map(|d| format!("{} ago", logging::human(d))).unwrap_or_default();
            println!("  {:<28} {:>9}  {age}", e.file_name().to_string_lossy(), size(m.len()));
        }
    };
    show(&logging::log_dir(home), "wsm processes");
    show(&InstanceDirs::new(home, name).logs(), &format!("instance '{name}'"));
    Ok(0)
}

fn size(b: u64) -> String {
    if b >= 1 << 20 { format!("{:.1} MiB", b as f64 / (1 << 20) as f64) } else if b >= 1024 { format!("{} KiB", b >> 10) } else { format!("{b} B") }
}

// --------------------------------------------------------------------------------------- report

/// The last `max` bytes of a file (a whole log can be large; the end is what matters).
fn copy_tail(src: &Path, dst: &Path, max: u64) -> Result<()> {
    let mut f = std::fs::File::open(src)?;
    let len = f.metadata()?.len();
    if len > max { f.seek(SeekFrom::Start(len - max))?; }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    if let Some(dir) = dst.parent() { std::fs::create_dir_all(dir)?; }
    std::fs::write(dst, buf)?;
    Ok(())
}

/// Instance manifest without the Mac's identity (serial, board serial, UUID, MAC address).
fn redacted_manifest(src: &Path) -> String {
    std::fs::read_to_string(src).unwrap_or_default().lines().map(|l| {
        let key = l.split('=').next().unwrap_or("").trim();
        if matches!(key, "smbios_serial" | "smbios_uuid" | "smbios_mlb" | "mac") { format!("{key} = \"<redacted>\"") } else { l.to_string() }
    }).collect::<Vec<_>>().join("\n")
}

fn command_output(cmd: &str, args: &[&str]) -> String {
    match std::process::Command::new(cmd).args(args).output() {
        Ok(o) => format!("$ {cmd} {}\n{}{}\n", args.join(" "), String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)),
        Err(e) => format!("$ {cmd} {}\n({e})\n", args.join(" ")),
    }
}

pub fn report(out: Option<PathBuf>) -> Result<i32> {
    let home = paths::home()?;
    let stamp = logging::timestamp(SystemTime::now()).replace([':', '.'], "-");
    let name = format!("wsm-report-{}", &stamp[..19]);
    let out = match out { Some(p) => p, None => std::env::current_dir()?.join(format!("{name}.tar.gz")) };
    let tmp = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
    let root = tmp.join(&name);
    std::fs::create_dir_all(&root)?;
    eprintln!("wsm: running doctor ...");
    let doc = crate::doctor::collect(false)?;
    std::fs::write(root.join("doctor.txt"), doc.render(false))?;
    std::fs::write(root.join("doctor.json"), serde_json::to_string_pretty(&doc)?)?;
    // Process logs, newest generations only, last 4 MiB each.
    for e in std::fs::read_dir(logging::log_dir(&home)).into_iter().flatten().flatten() {
        let _ = copy_tail(&e.path(), &root.join("logs").join(e.file_name()), 4 << 20);
    }
    for e in std::fs::read_dir(home.join("instances")).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let d = InstanceDirs::new(&home, &n);
        let dst = root.join("instances").join(&n);
        std::fs::create_dir_all(&dst)?;
        std::fs::write(dst.join("manifest.toml"), redacted_manifest(&d.manifest()))?;
        let _ = std::fs::copy(d.state_meta(), dst.join("state.json"));
        for l in std::fs::read_dir(d.logs()).into_iter().flatten().flatten() {
            let _ = copy_tail(&l.path(), &dst.join("logs").join(l.file_name()), 2 << 20);
        }
    }
    let mut sys = String::new();
    #[cfg(not(windows))]
    for (c, a) in [("uname", &["-a"][..]), ("qemu-system-x86_64", &["--version"][..]), ("hyprctl", &["version"][..]),
                   ("lspci", &["-nnk", "-d", "::0300"][..]), ("free", &["-m"][..]), ("df", &["-h", "."][..])] {
        sys.push_str(&command_output(c, a));
    }
    #[cfg(windows)]
    sys.push_str(&command_output("cmd", &["/c", "ver"]));
    std::fs::write(root.join("system.txt"), sys)?;
    std::fs::write(root.join("README.txt"), "wsm diagnostics bundle: doctor output, wsm/wsmd/coherence logs, and per instance the \
        manifest (Mac serial numbers, UUID and MAC address redacted), saved-state metadata and QEMU/console logs (the last few MiB).\n\
        Not included: SSH keys, disk images, saved RAM, wsmd.json (it holds the daemon token).\n\
        Logs contain paths on your machine and what macOS printed on its console; read them before sharing.\n")?;
    let st = std::process::Command::new("tar").arg("-czf").arg(&out).arg("-C").arg(&tmp).arg(&name).status()
        .context("running tar")?;
    let _ = std::fs::remove_dir_all(&tmp);
    anyhow::ensure!(st.success(), "tar failed");
    log::info!("report written to {}", out.display());
    println!("wrote {} ({}); read it before sharing: logs include paths and macOS console output", out.display(),
        size(std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0)));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("1d").unwrap(), Duration::from_secs(86_400));
        assert!(parse_duration("5y").is_err());
    }

    #[test]
    fn filters_by_level_keeping_continuations() {
        let mut f = Filter { max_level: Some(2), since: None, grep: None, keep_prev: true };
        let lines = [
            "2026-12-20T10:00:00.000Z  INFO wsmd[1] - m: started",
            "2026-12-20T10:00:01.000Z  WARN wsmd[1] - m: slow thing",
            "2026-12-20T10:00:02.000Z ERROR wsmd[1] - panic: boom",
            "   0: backtrace frame",
            "2026-12-20T10:00:03.000Z DEBUG wsmd[1] - m: detail",
            "   continuation of debug",
        ];
        let kept: Vec<&str> = lines.iter().copied().filter(|l| f.keep(l)).collect();
        assert_eq!(kept, vec![lines[1], lines[2], lines[3]]);
    }

    #[test]
    fn redacts_identity() {
        let p = std::env::temp_dir().join(format!("wsm-manifest-test-{}.toml", std::process::id()));
        std::fs::write(&p, "name = \"mac\"\nsmbios_serial = \"C02XYZ\"\nmac = \"52:54:00:aa:bb:cc\"\nram_mib = 6144\n").unwrap();
        let r = redacted_manifest(&p);
        std::fs::remove_file(&p).unwrap();
        assert!(r.contains("name = \"mac\"") && r.contains("ram_mib = 6144"));
        assert!(!r.contains("C02XYZ") && !r.contains("aa:bb:cc"));
    }
}
