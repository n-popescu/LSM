//! wsmd: per-user background service. Owns VM lifecycle; the CLI uses an owner-only named pipe.
mod dav;
mod manager;
mod serial;
mod snapshot;
mod ssh_pool;

use anyhow::Result;
use log::{debug, error, info, warn};
use manager::Manager;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use wsm_core::ipc::{self, Listener, Stream};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wsm_core::paths;
use wsm_core::proto::{DaemonInfo, PROTOCOL_VERSION, Request, Response, info_path};
use wsm_core::provider::random_hex;

fn send(w: &mut Stream, r: &Response) {
    let _ = w.write_all(format!("{}\n", serde_json::to_string(r).unwrap()).as_bytes());
}

/// Requests in flight: id -> (command, instance, start). Read by the watchdog.
type Inflight = Arc<Mutex<HashMap<u64, (String, String, Instant)>>>;

/// Commands that stream for as long as the user keeps them open: never "stuck".
fn long_lived(cmd: &str) -> bool { matches!(cmd, "exec" | "serial") }

fn handle(mgr: &Arc<Manager>, token: &str, s: Stream, id: u64, inflight: &Inflight) -> Result<()> {
    let mut w = s.try_clone()?;
    let mut line = String::new();
    BufReader::new(s.try_clone()?).read_line(&mut line)?;
    let req: Request = serde_json::from_str(&line)?;
    if req.token != token {
        warn!("request {id}: rejected, bad token (a stale wsmd.json, or another program on the socket)");
        send(&mut w, &Response { ok: Some(false), msg: "bad token".into(), ..Default::default() });
        return Ok(());
    }
    let t0 = Instant::now();
    let quiet = matches!(req.cmd.as_str(), "ping" | "list" | "status" | "lease");
    if quiet { debug!("request {id}: {} '{}'", req.cmd, req.name); } else { info!("request {id}: {} '{}' {}", req.cmd, req.name, req.args); }
    inflight.lock().unwrap().insert(id, (req.cmd.clone(), req.name.clone(), t0));
    let r = dispatch(mgr, req.clone(), s, w);
    inflight.lock().unwrap().remove(&id);
    let el = t0.elapsed();
    match &r {
        Ok(ok) if *ok => if quiet { debug!("request {id}: {} done in {} ms", req.cmd, el.as_millis()) }
            else { info!("request {id}: {} '{}' done in {}", req.cmd, req.name, wsm_core::logging::human(el)) },
        Ok(_) => {}
        Err(e) => error!("request {id}: {} '{}' failed after {}: {e:#}", req.cmd, req.name, wsm_core::logging::human(el)),
    }
    r.map(|_| ())
}

/// Ok(true): succeeded; Ok(false): answered with an error that was already logged.
fn dispatch(mgr: &Arc<Manager>, req: Request, s: Stream, mut w: Stream) -> Result<bool> {
    if req.cmd == "exec" {
        send(&mut w, &Response { ok: Some(true), ..Default::default() });
        if let Err(e) = mgr.exec(&req.name, &req.args, s) {
            warn!("exec '{}': {e:#}", req.name);
            send(&mut w, &Response { ok: Some(false), msg: format!("{e:#}"), ..Default::default() });
            return Ok(false);
        }
        return Ok(true);
    }
    if req.cmd == "serial" {
        match mgr.is_running(&req.name).then_some(()) {
            Some(()) => {
                send(&mut w, &Response { ok: Some(true), ..Default::default() });
                return mgr.serial_attach(&req.name, s).map(|_| true);
            }
            None => {
                send(&mut w, &Response { ok: Some(false), msg: "instance is not running".into(), ..Default::default() });
                return Ok(false);
            }
        }
    }
    let mut prog = |m: &str| send(&mut w.try_clone().unwrap(), &Response { progress: Some(m.into()), ..Default::default() });
    let n = req.name.as_str();
    let a = &req.args;
    let result: Result<Value> = match req.cmd.as_str() {
        "ping" => Ok(json!({"protocol": PROTOCOL_VERSION})),
        "list" => Ok(json!(mgr.list())),
        "create" => mgr.create(n, a, &mut prog),
        "delete" => mgr.delete(n),
        "status" => mgr.status(n, a["probe"].as_bool().unwrap_or(true)),
        "start" => mgr.start(n, a["wait"].as_str().unwrap_or("none"), a["cold"].as_bool().unwrap_or(false), &mut prog),
        "suspend" => mgr.suspend(n, &mut prog),
        "shutdown" => mgr.shutdown(n, &mut prog),
        "kill" => mgr.kill(n),
        "snapshot" => mgr.snapshot(n, a["action"].as_str().unwrap_or("list"), a["tag"].as_str().unwrap_or_default()),
        "mount" => mgr.mount(n),
        "share" => mgr.share(a["folder"].as_str().unwrap_or_default()),
        "resolution" => mgr.set_resolution(n, a["resolution"].as_str().unwrap_or_default()),
        "identity" => mgr.new_identity(n),
        "gui" => mgr.gui(n, a["action"].as_str().unwrap_or("start")),
        "lease" => { mgr.lease(n, a["delta"].as_i64().unwrap_or(0) as i32); Ok(json!({})) }
        "quit" => {
            info!("quit requested; exiting (running VMs keep running)");
            if let Ok(h) = paths::home() { let _ = std::fs::remove_file(info_path(&h)); }
            log::logger().flush();
            std::process::exit(0)
        }
        other => Err(anyhow::anyhow!("unknown command {other}")),
    };
    let (ok, r) = match result {
        Ok(data) => (true, Response { ok: Some(true), data, ..Default::default() }),
        Err(e) => {
            // start and suspend log their own failures, with more context.
            if !matches!(req.cmd.as_str(), "start" | "suspend") { warn!("{} '{}' failed: {e:#}", req.cmd, req.name); }
            (false, Response { ok: Some(false), msg: format!("{e:#}"), ..Default::default() })
        }
    };
    send(&mut w, &r);
    Ok(ok)
}

/// Every 5 s: warn about requests that have been running unusually long (10 s, 30 s, 1 min, 2 min,
/// ...), naming the command and instance, so a stuck operation is visible in the log as it happens.
fn watchdog(inflight: Inflight) {
    let mut warned: HashMap<u64, u64> = HashMap::new();
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let now: Vec<(u64, String, String, Duration)> = inflight.lock().unwrap().iter()
            .map(|(id, (c, n, t))| (*id, c.clone(), n.clone(), t.elapsed())).collect();
        warned.retain(|id, _| now.iter().any(|x| x.0 == *id));
        for (id, cmd, name, el) in now {
            if long_lived(&cmd) { continue; }
            let secs = el.as_secs();
            let step = [10, 30, 60, 120, 300, 600, 1200].into_iter().rev().find(|&s| secs >= s).unwrap_or(0);
            if step > 0 && warned.get(&id) != Some(&step) {
                warn!("request {id}: {cmd} '{name}' still running after {}", wsm_core::logging::human(el));
                warned.insert(id, step);
            }
        }
    }
}

fn main() -> Result<()> {
    wsm_core::hostinfo::private_standard_handles();
    let home = paths::home()?;
    std::fs::create_dir_all(&home)?;
    wsm_core::ssh::restrict_to_owner(&home);
    wsm_core::logging::init(Some(&home), wsm_core::logging::Config {
        component: "wsmd", stderr_default: log::LevelFilter::Off, verbose: 0 });
    let r = run(home);
    if let Err(e) = &r { error!("wsmd exiting: {e:#}"); log::logger().flush(); }
    r
}

fn run(home: std::path::PathBuf) -> Result<()> {
    let pipe = ipc::name(&home);
    let listener = Listener::bind(&pipe)?;
    info!("listening on {pipe}, home {}", home.display());
    let token = random_hex(16);
    let info = DaemonInfo { pipe, token: token.clone(), pid: std::process::id(), protocol: PROTOCOL_VERSION };
    // The file holds the request token: owner-only, on every host.
    std::fs::write(info_path(&home), serde_json::to_string(&info)?)?;
    wsm_core::ssh::restrict_to_owner(&info_path(&home));
    let mgr = Arc::new(Manager::new(home));
    mgr.log_startup();
    mgr.background_start();
    {
        let m = mgr.clone();
        std::thread::Builder::new().name("idle-sweep".into()).spawn(move || loop {
            std::thread::sleep(Duration::from_secs(20));
            m.idle_sweep();
        })?;
    }
    #[cfg(target_os = "linux")]
    {
        let m = mgr.clone();
        std::thread::Builder::new().name("health".into()).spawn(move || m.health_loop())?;
    }
    let inflight: Inflight = Default::default();
    {
        let i = inflight.clone();
        std::thread::Builder::new().name("watchdog".into()).spawn(move || watchdog(i))?;
    }
    let mut next_id = 0u64;
    loop {
        let conn = match listener.accept() {
            Ok(c) => c,
            Err(e) => { error!("accept failed: {e:#}"); std::thread::sleep(Duration::from_millis(100)); continue; }
        };
        next_id += 1;
        let (m, t, i, id) = (mgr.clone(), token.clone(), inflight.clone(), next_id);
        let spawned = std::thread::Builder::new().name(format!("req-{id}")).spawn(move || {
            if let Err(e) = handle(&m, &t, conn, id, &i) {
                // The client went away mid-request, or sent something that isn't a request.
                debug!("request {id}: connection error: {e:#}");
            }
        });
        if let Err(e) = spawned { error!("cannot start a request thread: {e}"); }
    }
}
