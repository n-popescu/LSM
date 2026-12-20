//! wsm-coherence: macOS windows as individual Wayland windows (`wsm gui apps` starts it).
//!
//!   wsm-coherence --vnc SOCK --ssh-port N --user U --key KEY
//!   wsm-coherence --vnc SOCK --fake '1:0,0,800,600;2:100,100,640,480'   # test without macOS
#[cfg(target_os = "linux")]
mod app;
#[cfg(target_os = "linux")]
mod geom;
#[cfg(target_os = "linux")]
mod keys;
#[cfg(target_os = "linux")]
mod rfb;

#[cfg(target_os = "linux")]
fn main() {
    if let Err(e) = run() {
        eprintln!("wsm-coherence: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "linux")]
fn run() -> anyhow::Result<()> {
    let mut a = std::env::args().skip(1);
    let (mut vnc, mut port, mut user, mut key, mut fake, mut dump, mut stats, mut exit_after) =
        (None, None, None, None, None, None, false, None);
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
            "--exit-after" => exit_after = Some(std::time::Duration::from_secs_f64(v()?.parse()?)),
            _ => anyhow::bail!("unknown argument {k}"),
        }
    }
    let vnc = vnc.ok_or_else(|| anyhow::anyhow!("--vnc SOCKET is required"))?;
    let ssh = match (port, user, key) {
        (Some(port), Some(user), Some(key)) => {
            let dir = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
            Some(geom::Ssh { user, port, key, control: dir.join(format!("wsm-coh-{port}")) })
        }
        _ => None,
    };
    anyhow::ensure!(ssh.is_some() || fake.is_some(), "give --ssh-port/--user/--key (or --fake for tests)");
    app::run(app::Opts { vnc, ssh, fake, dump, stats, exit_after })
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("wsm-coherence runs on Linux (Wayland) only");
    std::process::exit(1);
}
