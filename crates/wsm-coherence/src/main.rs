//! wsm-coherence: macOS windows as individual Wayland windows (`wsm gui apps` starts it).
//!
//!   wsm-coherence --vnc SOCK --ssh-port N --user U --key KEY
//!   wsm-coherence --vnc SOCK --fake '1:0,0,800,600;2:100,100,640,480'   # test without macOS
//!   wsm-coherence --vnc SOCK --mode desktop [--control]                  # the whole screen as the desktop
//!   wsm-coherence --vnc SOCK --mode desktop --window                     # ... as one window (wsm gui start)
//!   (--gpu SOCK: take the desktop's frames from reims-vgpu's dma-buf exporter, VNC only for input)
//!   (--control: read `apps`, `desktop`, `focus` lines on stdin; `wsm session agent` drives it)
//!   wsm-coherence --export 0xADDR --title T [--fps 30] [--quality 80]    # Linux window -> macOS
//!   wsm-coherence --export-test                                          # synthetic frames
#[cfg(target_os = "linux")]
mod app;
#[cfg(target_os = "linux")]
mod export;
#[cfg(target_os = "linux")]
mod geom;
#[cfg(target_os = "linux")]
mod gpu;
#[cfg(target_os = "linux")]
mod keys;
#[cfg(target_os = "linux")]
mod rfb;
#[cfg(target_os = "linux")]
mod tile;
#[cfg(target_os = "linux")]
mod apphost;
#[cfg(target_os = "linux")]
mod appview;
#[cfg(target_os = "linux")]
mod appwire;

#[cfg(target_os = "linux")]
fn main() {
    let first = std::env::args().nth(1).unwrap_or_default();
    let export = first.starts_with("--export");
    wsm_core::logging::init(wsm_core::paths::home().ok().as_deref(), wsm_core::logging::Config {
        component: if export { "linux-window" } else if first.starts_with("--app-") { "apphost" } else { "coherence" }, stderr_default: log::LevelFilter::Warn, verbose: 0 });
    if let Err(e) = run() {
        log::error!("exiting: {e:#}");
        eprintln!("wsm-coherence: {e:#}");
        log::logger().flush();
        std::process::exit(1);
    }
}

#[cfg(target_os = "linux")]
fn run() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--export" || a == "--export-test") { return run_export(&args); }
    if args.first().is_some_and(|a| a == "--app-view") { return appview::run(); }
    if args.first().is_some_and(|a| a == "--app-run") { return apphost::launch(&args[1..]); }
    if args.first().is_some_and(|a| a == "--app-host") { return run_app_host(&args[1..]); }
    let mut a = args.into_iter();
    let (mut vnc, mut port, mut user, mut key, mut fake, mut dump, mut stats, mut exit_after) =
        (None, None, None, None, None, None, false, None);
    let (mut mode, mut control, mut window, mut swap, mut host_cursor, mut gpu) = (app::Mode::Apps, false, false, false, false, None);
    while let Some(k) = a.next() {
        let mut v = || a.next().ok_or_else(|| anyhow::anyhow!("{k} needs a value"));
        match k.as_str() {
            "--vnc" => vnc = Some(std::path::PathBuf::from(v()?)),
            "--ssh-port" => port = Some(v()?.parse::<u16>()?),
            "--user" => user = Some(v()?),
            "--key" => key = Some(std::path::PathBuf::from(v()?)),
            "--fake" => fake = Some(v()?),
            "--dump" => dump = Some(std::path::PathBuf::from(v()?)),
            "--stats" => stats = true,
            "--mode" => { let m = v()?; mode = app::Mode::parse(&m).ok_or_else(|| anyhow::anyhow!("--mode apps|desktop, not {m}"))?; }
            "--control" => control = true,
            "--window" => window = true,
            "--swap-ctrl-cmd" => swap = true,
            "--host-cursor" => host_cursor = true,
            "--gpu" => gpu = Some(std::path::PathBuf::from(v()?)),
            "--exit-after" => exit_after = Some(std::time::Duration::from_secs_f64(v()?.parse()?)),
            _ => anyhow::bail!("unknown argument {k}"),
        }
    }
    let vnc = vnc.ok_or_else(|| anyhow::anyhow!("--vnc SOCKET is required"))?;
    let ssh = match (port, user, key) {
        (Some(port), Some(user), Some(key)) => {
            let dir = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
            Some(geom::Ssh { user, port, key, control: dir.join(format!("wsm-coh-{port}-{}", std::process::id())) })
        }
        _ => None,
    };
    anyhow::ensure!(ssh.is_some() || fake.is_some() || (mode == app::Mode::Desktop && !control),
        "give --ssh-port/--user/--key (or --fake for tests)");
    log::info!("{:?} mode{}: display {}, geometry from {}", mode, if control { " (switchable)" } else { "" }, vnc.display(),
        ssh.as_ref().map(|s| format!("SSH port {}", s.port)).unwrap_or_else(|| "--fake".into()));
    app::run(app::Opts { vnc, ssh, fake, dump, stats, exit_after, mode, window, control, swap_ctrl_cmd: swap, host_cursor, gpu })
}

/// `--app-host [--port N] [--kb-layout L] [--kb-variant V] [--kb-options O] [--sway PATH]`.
#[cfg(target_os = "linux")]
fn run_app_host(args: &[String]) -> anyhow::Result<()> {
    let get = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    apphost::run(apphost::Opts {
        port: get("--port").map(|v| v.parse()).transpose()?.unwrap_or(0),
        layout: get("--kb-layout").unwrap_or_else(|| "us".into()),
        variant: get("--kb-variant").unwrap_or_default(),
        options: get("--kb-options").unwrap_or_default(),
        sway: get("--sway").unwrap_or_else(|| "sway".into()),
    })
}

/// Prints `PORT TOKEN` once serving, then captures until the window goes away.
#[cfg(target_os = "linux")]
fn run_export(args: &[String]) -> anyhow::Result<()> {
    use std::io::Write;
    let get = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let fps: u32 = get("--fps").map(|v| v.parse()).transpose()?.unwrap_or(30);
    let quality: u8 = get("--quality").map(|v| v.parse()).transpose()?.unwrap_or(80);
    let title = get("--title").unwrap_or_else(|| "Linux window".into());
    let shared: export::Shared = Default::default();
    let token = export::token()?;
    if args[0] == "--export-test" {
        let port = export::serve(token.clone(), title, "0x0".into(), shared.clone())?;
        println!("{port} {token}");
        std::io::stdout().flush()?;
        let (w, h) = (640u32, 360u32);
        for n in 0u32.. {
            let px: Vec<u8> = (0..w * h).flat_map(|i| { let x = i % w; [((x + n * 4) % 256) as u8, (i / w % 256) as u8, 80, 0] }).collect();
            export::publish(&shared, export::encode(&px, w, h, w * 4, true, quality)?, w, h);
            std::thread::sleep(std::time::Duration::from_secs_f64(1.0 / fps as f64));
        }
        unreachable!()
    }
    let addr = get("--export").ok_or_else(|| anyhow::anyhow!("--export needs a window address"))?;
    let full = u64::from_str_radix(addr.trim_start_matches("0x"), 16)?;
    let port = export::serve(token.clone(), title.clone(), addr.clone(), shared.clone())?;
    log::info!("exporting window {addr} ('{title}') on 127.0.0.1:{port} at {fps} fps, JPEG quality {quality}");
    println!("{port} {token}");
    std::io::stdout().flush()?;
    // The protocol's handle is the low 32 bits of Hyprland's window address.
    export::capture_loop((full & 0xffff_ffff) as u32, fps, quality, shared)
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("wsm-coherence runs on Linux (Wayland) only");
    std::process::exit(1);
}
