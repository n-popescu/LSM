//! Logging for every wsm process. Each component (`wsm`, `wsmd`, `wsm-coherence`, ...) appends to
//! its own file under `<home>/logs/`, one line per event:
//!
//! ```text
//! 2026-12-20T10:20:31.123Z  WARN wsmd[4242] req-7 manager: slow: resume 'mac' took 6.20s (expected < 4.0s)
//! ```
//!
//! - `WSM_LOG` sets the file level (`error`, `warn`, `info`, `debug` (default), `trace`, `off`).
//! - `WSM_LOG_STDERR` sets what is echoed to stderr. The default depends on the process: warnings
//!   for the CLI, so anything slow or wrong shows up just by running a command; nothing for wsmd,
//!   whose stderr already goes to a file. `wsm -v` raises the CLI's echo to `info`, `-vv` to `debug`.
//! - [`Timer`] / [`timed!`] log how long an operation took and warn when it ran past its budget.
//! - A panic hook writes the panic, its location and a backtrace to the log before the process dies.
//!
//! Files rotate at 8 MiB (`x.log` -> `x.log.1` -> `x.log.2`; three generations kept).
use log::{Level, LevelFilter, Log, Metadata, Record};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ROTATE_BYTES: u64 = 8 << 20;
const KEEP: usize = 3;

/// Where a component's log goes.
pub fn log_dir(home: &Path) -> PathBuf { home.join("logs") }
pub fn log_path(home: &Path, component: &str) -> PathBuf { log_dir(home).join(format!("{component}.log")) }

struct Sink {
    file: Option<File>,
    path: Option<PathBuf>,
    size: u64,
}

struct Logger {
    component: &'static str,
    file_level: LevelFilter,
    stderr_level: LevelFilter,
    sink: Mutex<Sink>,
}

fn parse_level(v: &str) -> Option<LevelFilter> {
    Some(match v.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "0" => LevelFilter::Off,
        "error" => LevelFilter::Error,
        "warn" | "warning" => LevelFilter::Warn,
        "info" => LevelFilter::Info,
        "debug" => LevelFilter::Debug,
        "trace" | "all" => LevelFilter::Trace,
        _ => return None,
    })
}

/// Options for [`init`].
pub struct Config {
    pub component: &'static str,
    /// Echo to stderr at this level unless `WSM_LOG_STDERR` says otherwise.
    pub stderr_default: LevelFilter,
    /// Bump the stderr level by this many steps (`-v`, `-vv`).
    pub verbose: u8,
}

/// Set up logging for this process. Safe to call once; later calls are ignored. Never fails: with
/// no writable log directory, events still go to stderr at the chosen level.
pub fn init(home: Option<&Path>, cfg: Config) {
    let file_level = std::env::var("WSM_LOG").ok().and_then(|v| parse_level(&v)).unwrap_or(LevelFilter::Debug);
    let mut stderr_level = std::env::var("WSM_LOG_STDERR").ok().and_then(|v| parse_level(&v)).unwrap_or(cfg.stderr_default);
    for _ in 0..cfg.verbose { stderr_level = bump(stderr_level); }
    let mut sink = Sink { file: None, path: None, size: 0 };
    if let Some(home) = home {
        let path = log_path(home, cfg.component);
        if std::fs::create_dir_all(log_dir(home)).is_ok() {
            if let Ok(f) = OpenOptions::new().create(true).append(true).open(&path) {
                sink.size = f.metadata().map(|m| m.len()).unwrap_or(0);
                sink.file = Some(f);
                crate::ssh::restrict_to_owner(&path);
            }
            sink.path = Some(path);
        }
    }
    let logger = Logger { component: cfg.component, file_level, stderr_level, sink: Mutex::new(sink) };
    let max = file_level.max(stderr_level);
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(max);
        install_panic_hook();
        log::debug!(target: "logging", "{} {} started (pid {}, file level {file_level}, stderr level {stderr_level}, args {:?})",
            cfg.component, env!("CARGO_PKG_VERSION"), std::process::id(), std::env::args().skip(1).collect::<Vec<_>>());
    }
}

fn bump(l: LevelFilter) -> LevelFilter {
    match l {
        LevelFilter::Off => LevelFilter::Error,
        LevelFilter::Error => LevelFilter::Warn,
        LevelFilter::Warn => LevelFilter::Info,
        LevelFilter::Info => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    }
}

impl Log for Logger {
    fn enabled(&self, m: &Metadata) -> bool { m.level() <= self.file_level || m.level() <= self.stderr_level }

    fn log(&self, r: &Record) {
        if !self.enabled(r.metadata()) { return; }
        let target = short_target(r.target());
        if r.level() <= self.stderr_level {
            let tag = match r.level() { Level::Error => "error: ", Level::Warn => "warning: ", _ => "" };
            eprintln!("{}: {tag}{}", self.component, r.args());
        }
        if r.level() <= self.file_level {
            let thread = std::thread::current();
            let line = format!("{} {:>5} {}[{}] {} {target}: {}\n", timestamp(SystemTime::now()), r.level(), self.component,
                std::process::id(), thread.name().unwrap_or("-"), r.args());
            let mut s = self.sink.lock().unwrap_or_else(|p| p.into_inner());
            if s.size + line.len() as u64 > ROTATE_BYTES { rotate(&mut s); }
            if let Some(f) = s.file.as_mut() && f.write_all(line.as_bytes()).is_ok() {
                s.size += line.len() as u64;
            }
        }
    }

    fn flush(&self) {
        if let Some(f) = self.sink.lock().unwrap_or_else(|p| p.into_inner()).file.as_mut() { let _ = f.flush(); }
    }
}

fn rotate(s: &mut Sink) {
    let Some(path) = s.path.clone() else { return };
    s.file = None;
    let nth = |i: usize| PathBuf::from(format!("{}.{i}", path.display()));
    for i in (1..KEEP).rev() { let _ = std::fs::rename(nth(i), nth(i + 1)); }
    let _ = std::fs::rename(&path, nth(1));
    s.file = OpenOptions::new().create(true).append(true).open(&path).ok();
    s.size = 0;
    crate::ssh::restrict_to_owner(&path);
}

/// `wsm_core::provider` -> `provider`, `wsmd::manager` -> `manager`.
fn short_target(t: &str) -> &str { t.rsplit("::").next().unwrap_or(t) }

/// RFC 3339, UTC, milliseconds: `2026-12-20T10:20:31.123Z`.
pub fn timestamp(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3600, rem / 60 % 60, rem % 60, d.subsec_millis())
}

fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        let msg = info.payload().downcast_ref::<&str>().map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned()).unwrap_or_else(|| "(no message)".into());
        let bt = std::backtrace::Backtrace::force_capture();
        log::error!(target: "panic", "thread '{}' panicked at {loc}: {msg}\n{bt}", std::thread::current().name().unwrap_or("-"));
        log::logger().flush();
        prev(info);
    }));
}

/// Measures an operation. Dropped (or [`Timer::finish`]ed), it logs the duration at debug level,
/// or a warning when it took longer than `slow`, so anything running behind shows up in the log
/// and, for the CLI, on the terminal.
pub struct Timer {
    target: &'static str,
    what: String,
    slow: Duration,
    t0: Instant,
    armed: bool,
}

impl Timer {
    pub fn new(target: &'static str, what: String, slow: Duration) -> Self {
        log::trace!(target: target, "{what}: started");
        Self { target, what, slow, t0: Instant::now(), armed: true }
    }
    pub fn elapsed(&self) -> Duration { self.t0.elapsed() }
    /// Log now and return the elapsed time.
    pub fn finish(mut self) -> Duration { self.report(); self.t0.elapsed() }
    /// Don't log (the operation failed and the error is logged elsewhere).
    pub fn cancel(mut self) { self.armed = false; }

    fn report(&mut self) {
        if !std::mem::replace(&mut self.armed, false) { return; }
        let e = self.t0.elapsed();
        if e > self.slow {
            log::warn!(target: self.target, "slow: {} took {} (expected < {})", self.what, human(e), human(self.slow));
        } else {
            log::debug!(target: self.target, "{} took {}", self.what, human(e));
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) { self.report(); }
}

/// `850 ms`, `2.40 s`, `3m05s`.
pub fn human(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 { format!("{ms} ms") } else if ms < 120_000 { format!("{:.2} s", d.as_secs_f64()) } else { format!("{}m{:02}s", ms / 60_000, ms / 1000 % 60) }
}

/// `timed!(budget_ms, "resume {name}")`: a [`Timer`] for the current module, warning past the budget.
#[macro_export]
macro_rules! timed {
    ($slow_ms:expr, $($arg:tt)+) => {
        $crate::logging::Timer::new(module_path!(), format!($($arg)+), ::std::time::Duration::from_millis($slow_ms))
    };
}

/// Lines at WARN or ERROR in a log file written in the last `within`, newest last (for `wsm doctor`).
pub fn recent_problems(path: &Path, within: Duration, max: usize) -> Vec<String> {
    let Ok(s) = std::fs::read_to_string(path) else { return Vec::new() };
    let cutoff = timestamp(SystemTime::now() - within);
    let mut v: Vec<String> = s.lines()
        .filter(|l| l.get(..24).is_some_and(|ts| ts >= cutoff.as_str()))
        .filter(|l| l.get(24..30).is_some_and(|lv| lv.contains("WARN") || lv.contains("ERROR")))
        .map(str::to_string).collect();
    if v.len() > max { v.drain(..v.len() - max); }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        assert_eq!(timestamp(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        assert_eq!(timestamp(UNIX_EPOCH + Duration::from_millis(1_766_225_431_123)), "2025-12-20T10:10:31.123Z");
        assert_eq!(timestamp(UNIX_EPOCH + Duration::from_secs(951_782_400)), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn levels_and_targets() {
        assert_eq!(parse_level("WARN"), Some(LevelFilter::Warn));
        assert_eq!(parse_level("nope"), None);
        assert_eq!(bump(LevelFilter::Warn), LevelFilter::Info);
        assert_eq!(short_target("wsm_core::provider"), "provider");
        assert_eq!(human(Duration::from_millis(850)), "850 ms");
        assert_eq!(human(Duration::from_millis(2400)), "2.40 s");
        assert_eq!(human(Duration::from_secs(185)), "3m05s");
    }

    #[test]
    fn finds_recent_problems() {
        let p = std::env::temp_dir().join(format!("wsm-log-test-{}.log", std::process::id()));
        let now = timestamp(SystemTime::now());
        let old = timestamp(SystemTime::now() - Duration::from_secs(3 * 86_400));
        std::fs::write(&p, format!(
            "{old}  WARN wsmd[1] - manager: old\n{now}  INFO wsmd[1] - manager: fine\n{now}  WARN wsmd[1] - manager: slow thing\n{now} ERROR wsmd[1] - manager: broke\n")).unwrap();
        let v = recent_problems(&p, Duration::from_secs(86_400), 10);
        std::fs::remove_file(&p).unwrap();
        assert_eq!(v.len(), 2, "{v:?}");
        assert!(v[0].ends_with("slow thing") && v[1].ends_with("broke"));
    }
}
