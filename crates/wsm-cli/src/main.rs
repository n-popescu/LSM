//! `wsm`: macOS subsystem command line (Windows: WHPX; Linux: KVM).
mod console;
mod daemon;
#[cfg(unix)]
mod bridge;
#[cfg(unix)]
mod desktop;
mod doctor;
mod jobs;
#[cfg(unix)]
mod linuxapps;
#[cfg(unix)]
mod macapps;
mod logs;
#[cfg(unix)]
mod proxies;
#[cfg(unix)]
mod contained;
#[cfg(unix)]
mod session;
#[cfg(unix)]
mod settings;
#[cfg(unix)]
mod shared;
#[cfg(unix)]
mod tray;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wsm_core::paths::{self, InstanceDirs};
use wsm_core::manifest::Manifest;
use wsm_core::ssh::{self, Target};

#[derive(Parser)]
#[command(name = "wsm", version, about = "Run macOS in a suspendable VM: one command to a shell (WHPX on Windows, KVM on Linux)")]
struct Cli {
    /// Instance name
    #[arg(long, short = 'n', global = true, default_value = "default")]
    name: String,
    /// Show more on the terminal: -v info, -vv debug (everything is always in ~/.local/share/wsm/logs/wsm.log)
    #[arg(long, short = 'v', global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Attach a shell (serial console first, SSH once available)
    Shell {
        /// Stay on the serial console even when SSH is available
        #[arg(long)]
        serial: bool,
        /// Wait for SSH and use it only
        #[arg(long)]
        ssh: bool,
    },
    /// Run a command in the guest; returns its exit code
    Exec {
        /// Run as root (lite bases: key-only root login over SSH, in place of sudo)
        #[arg(long)]
        root: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        argv: Vec<String>,
    },
    /// Run a command in the guest; --detach keeps it running after the session ends (see `wsm jobs`)
    Run {
        #[arg(long)]
        detach: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        argv: Vec<String>,
    },
    /// List detached jobs (`wsm run --detach`)
    Jobs,
    /// Stop a detached job
    Kill { id: String },
    /// Start (resume if saved state exists, else cold boot)
    Start {
        /// Ignore saved state
        #[arg(long)]
        cold: bool,
        /// Return as soon as QEMU is up instead of waiting for SSH
        #[arg(long)]
        no_wait: bool,
    },
    /// Suspend to file (default), or --shutdown / --kill
    Stop {
        #[arg(long)]
        shutdown: bool,
        #[arg(long)]
        kill: bool,
    },
    /// Suspend to file
    Suspend,
    /// Resume a suspended instance (same as start)
    Resume,
    /// Show or hide the macOS desktop (Linux: any full-base instance; Windows: GPU instances)
    Gui {
        #[arg(default_value = "start", value_parser = ["start", "apps", "stop", "logout", "status", "prewarm"])]
        action: String,
        /// Linux/Hyprland: workspace to show the desktop on (default `name:macOS`, or $WSM_WORKSPACE)
        #[arg(long, short = 'w')]
        workspace: Option<String>,
        /// Linux: keep the desktop windowed instead of fullscreen
        #[arg(long)]
        windowed: bool,
        /// Linux: don't start the two-way clipboard bridge
        #[arg(long)]
        no_clipboard: bool,
    },
    /// Show a Linux window inside macOS (Hyprland): streamed live into a native macOS window (the WSM
    /// Bridge app), with keyboard input, resize and close going back to it. Match by class, title or address; --stop ends all.
    LinuxWindow {
        window: Option<String>,
        #[arg(long, default_value_t = 30)]
        fps: u32,
        #[arg(long)]
        stop: bool,
    },
    /// Speed up a software-rendered desktop: transparency, motion and animations off, no display
    /// sleep (applied automatically by the first `wsm gui start`); --undo reverts
    Tune {
        #[arg(long)]
        undo: bool,
    },
    /// Clipboard between the host (Wayland) and macOS: push, pull, or sync (two-way, until the VM stops)
    Clip {
        #[arg(value_parser = ["push", "pull", "sync"])]
        action: String,
    },
    Status,
    /// List instances and their state
    List,
    /// Show logs: wsm, wsmd, coherence, linux-window (in ~/.local/share/wsm/logs), or the instance's
    /// qemu (QEMU's stderr), serial (macOS console), boot (console with timestamps). Default: wsmd.
    Logs {
        component: Option<String>,
        /// A file in the instance's logs directory instead (e.g. qemu.err.log.1)
        #[arg(long)]
        file: Option<String>,
        /// Lines to show from the end
        #[arg(long, short = 't', default_value_t = 80)]
        tail: usize,
        /// Keep printing new lines as they are written
        #[arg(long, short = 'f')]
        follow: bool,
        /// Only this level and worse: error, warn, info, debug
        #[arg(long, short = 'l')]
        level: Option<String>,
        /// Only lines from the last DURATION: 30s, 10m, 2h, 1d
        #[arg(long)]
        since: Option<String>,
        /// Only lines containing this text
        #[arg(long, short = 'g')]
        grep: Option<String>,
        /// List the log files and their sizes
        #[arg(long)]
        list: bool,
    },
    /// Write a diagnostics bundle (doctor output, logs, manifests; no keys, no disks) for a bug report
    Report {
        /// Where to write it (default: ./wsm-report-<time>.tar.gz)
        #[arg(long, short = 'o')]
        out: Option<PathBuf>,
    },
    /// Create an instance from a base image
    Create {
        /// Paravirtual GPU (reims-vgpu): Metal in macOS on the host's GPU. Linux: build it first
        /// with /usr/share/wsm/reims/build.sh; needs Linux 7.2+ and macOS 26.4+ in the guest
        #[arg(long)]
        gpu: bool,
        #[arg(long)]
        base: Option<PathBuf>,
        #[arg(long)]
        ram: Option<u32>,
        #[arg(long)]
        vcpus: Option<u32>,
        /// Guest desktop size, WIDTHxHEIGHT (Linux default: from the focused Hyprland monitor)
        #[arg(long)]
        resolution: Option<String>,
        /// Hand a host PCI function to macOS with VFIO, e.g. a supported AMD GPU: 0000:03:00.0
        /// (repeat for its audio function). See `wsm doctor` and docs/HYPRLAND.md.
        #[arg(long)]
        passthrough: Vec<String>,
    },
    Delete,
    /// Switch the Hyprland session between Linux mode (your desktop, macOS apps as windows) and
    /// macOS mode (the macOS desktop, Linux apps as windows on it and in its Dock); default: toggle
    Mode {
        #[arg(default_value = "toggle", value_parser = ["toggle", "macos", "linux", "status"])]
        mode: String,
    },
    /// The two-mode desktop session: agent (run by `wsm mode` or exec-once), start (login manager
    /// entry), exit (log out safely), launcher (macOS app launcher)
    #[command(subcommand)]
    Session(SessionCmd),
    /// Start a Linux app the way wsm hosts them: in the app host, so it is a Hyprland window in
    /// Linux mode and a macOS window in macOS mode ([session] plain_apps stay plain Hyprland apps).
    /// What the launcher binds run: `wsm launch -- kitty`
    Launch {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },
    /// Open a macOS app by name, bundle id or path, optionally with files or URLs (what the macOS
    /// entries in Linux launchers and "Open With" menus run)
    OpenApp {
        app: String,
        /// Files or URLs to open with it (Linux paths)
        files: Vec<String>,
    },
    /// The shared app list: macOS apps in Linux launchers (rofi, wofi, fuzzel, menus) and Linux apps
    /// in macOS (Dock folder, Launchpad/Apps, Spotlight). `sync` refreshes both (the session agent
    /// does it when it starts); `list` shows the macOS apps Linux knows about.
    Apps {
        #[arg(default_value = "sync", value_parser = ["sync", "list"])]
        action: String,
    },
    /// Whether the VM runs in the background: always (resumed at login, never idle-suspended),
    /// on-demand (starts when used, suspends when idle; the default) or off (suspends as soon as
    /// nothing uses it). No argument: show the setting.
    Background {
        #[arg(value_parser = ["always", "on-demand", "off"])]
        mode: Option<String>,
    },
    /// The macOS desktop size: WxH, or `auto` (fit the focused monitor). Used from the next cold
    /// boot. No argument: show it and what the monitor would want.
    Resolution { size: Option<String> },
    /// The Mac identity Apple's services see (serial number, board number). `--new` gives a
    /// stopped instance a fresh valid one, from the next start (Apple Account signs in again).
    Identity {
        #[arg(long)]
        new: bool,
    },
    /// Disk snapshots of a stopped or suspended instance: save, list, restore, delete
    /// (`wsm snapshot save before-update`, `wsm snapshot restore before-update`)
    Snapshot {
        #[arg(value_parser = ["save", "list", "restore", "delete"], default_value = "list")]
        action: String,
        /// Snapshot name (default for save: the current date and time)
        tag: Option<String>,
    },
    /// Check the host, runtime, service and running VMs, and say how to fix what's wrong
    Doctor {
        /// Apply the fixes that need no root (Windows: the per-user GPU preference)
        #[arg(long)]
        fix: bool,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Copy files; prefix guest paths with ':' (wsm cp :/tmp/a.txt .)
    Cp {
        src: String,
        dst: String,
        #[arg(short, long)]
        recursive: bool,
    },
    /// Map the guest home: a drive letter on Windows (WebDAV), a directory on Linux (sshfs;
    /// default ~/wsm/<instance>)
    Mount {
        drive: Option<String>,
        /// Use SSHFS-Win/WinFsp instead, if installed
        #[arg(long)]
        sshfs: bool,
    },
    Unmount {
        drive: Option<String>,
    },
    /// Make a host folder available in the guest at ~/win/<label> (WebDAV over 10.0.2.2)
    Share {
        folder: PathBuf,
        /// Folder name in the guest (default: the Windows folder's name)
        #[arg(long = "as")]
        label: Option<String>,
    },
    /// Unmount ~/win/<label> in the guest
    Unshare { label: String },
    /// Base image management
    #[command(subcommand)]
    Base(BaseCmd),
    /// Remove the runtime home (all instances and bases) and, on Windows, the per-user GPU preference
    Uninstall {
        #[arg(long)]
        yes: bool,
        /// Remove only the portable runtime; leave Windows GPU preferences untouched
        #[arg(long)]
        portable: bool,
    },
    /// Stop the background service
    Quit,
    /// Print a shell completion script (bash, zsh, fish, elvish, powershell)
    Completions { shell: clap_complete::Shell },
}

#[derive(Subcommand)]
enum SessionCmd {
    /// Run the session agent in this Hyprland session (normally started by `wsm mode`, or
    /// `exec-once = wsm session agent` in hyprland.conf, or `hl.on("hyprland.start", ...)` in hyprland.lua)
    Agent {
        #[arg(long, value_parser = ["linux", "macos"])]
        mode: Option<String>,
    },
    /// Start Hyprland in macOS mode and suspend the VM on logout (the "macOS (wsm)" login session)
    Start,
    /// Log out of Hyprland. Linux apps close with it, so with any open it asks first (switching modes
    /// with `wsm mode toggle` keeps everything open); suspends a VM whose screen is a GTK window first
    Exit {
        /// Log out without asking
        #[arg(long)]
        force: bool,
    },
    /// Open the macOS app launcher (macOS mode)
    Launcher,
    /// Move a Linux app open in Hyprland into a contained window (a real macOS window in macOS
    /// mode): it quits and starts again inside wsm's app host. CLASS is its window class (`hyprctl clients`)
    Contain { class: String },
}

#[derive(Subcommand)]
enum BaseCmd {
    /// Build the light core base from the installer's BaseSystem (no macOS install, minutes)
    BuildLite {
        #[arg(long)]
        iso: PathBuf,
        /// Optional tools pack (tar.gz of bin/, libexec/, share/) unpacked into every instance's /usr/local
        #[arg(long)]
        extras: Option<PathBuf>,
    },
    /// Rebuild only the data-disk template of a lite base with a new tools pack (the base image is untouched)
    LiteData {
        base: PathBuf,
        #[arg(long)]
        extras: PathBuf,
    },
    /// Build a generic base from the Tahoe installer
    Build {
        #[arg(long)]
        iso: PathBuf,
        #[arg(long)]
        clt: bool,
        /// Restart at this stage (0 extract, 1 seed, 2 install, 3 inject, 4 compact); earlier
        /// stages' results in the work dir are reused
        #[arg(long, default_value_t = 0)]
        from_stage: u8,
        /// Continue interrupted installer phases on the existing target without erasing it
        #[arg(long, requires = "from_stage")]
        resume_install: bool,
    },
    Import {
        src: String,
        #[arg(long)]
        sha256: Option<String>,
    },
    Export {
        dest: PathBuf,
        #[arg(long)]
        base: Option<PathBuf>,
    },
    List,
}

fn main() {
    wsm_core::hostinfo::private_standard_handles();
    let code = match run() {
        Ok(c) => c,
        Err(e) => {
            log::debug!("command failed: {e:#}");
            eprintln!("wsm: {e:#}");
            1
        }
    };
    log::logger().flush();
    std::process::exit(code);
}

fn progress(m: &str) { log::debug!("progress: {m}"); eprintln!("wsm: {m}"); }

fn rpc(cmd: &str, name: &str, args: Value) -> Result<Value> {
    let home = paths::home()?;
    let info = daemon::ensure(&home)?;
    let t = Instant::now();
    let r = wsm_core::proto::call(&info, cmd, name, args, progress)?;
    log::debug!("rpc {cmd} '{name}': {} in {}", if r.ok == Some(true) { "ok" } else { "error" }, wsm_core::logging::human(t.elapsed()));
    if r.ok == Some(true) { Ok(r.data) } else {
        log::debug!("rpc {cmd} '{name}' failed: {}", r.msg);
        bail!("{}", r.msg)
    }
}

fn target_for(name: &str) -> Result<(Manifest, PathBuf)> {
    let home = paths::home()?;
    let d = InstanceDirs::new(&home, name);
    let m = Manifest::load(&d.manifest()).with_context(|| format!("instance '{name}' not found; run `wsm create`"))?;
    Ok((m, d.keys().join("id_ed25519")))
}

fn ensure_running(name: &str, wait_ssh: bool) -> Result<Value> {
    rpc("start", name, json!({"wait": if wait_ssh { "ssh" } else { "none" }}))
}

fn run() -> Result<i32> {
    let cli = Cli::parse();
    wsm_core::logging::init(paths::home().ok().as_deref(), wsm_core::logging::Config {
        component: "wsm", stderr_default: log::LevelFilter::Warn, verbose: cli.verbose });
    let name = cli.name.as_str();
    match cli.cmd.unwrap_or(Cmd::Shell { serial: false, ssh: false }) {
        Cmd::Shell { serial, ssh: ssh_only } => shell(name, serial, ssh_only),
        Cmd::Exec { root, argv } => {
            pooled_exec(name, argv, root)
        }
        Cmd::Run { detach, mut argv } => {
            if !detach {
                return pooled_exec(name, argv, false);
            }
            if let [one] = argv.as_slice() {
                argv = vec!["sh".into(), "-c".into(), one.clone()];
            }
            pooled_exec(name, vec![jobs::start_script(&argv)], false)
        }
        Cmd::Jobs => pooled_exec(name, vec![jobs::list_script()], false),
        Cmd::Kill { id } => pooled_exec(name, vec![jobs::kill_script(&id).map_err(anyhow::Error::msg)?], false),
        Cmd::Start { cold, no_wait } => {
            let t = Instant::now();
            let r = rpc("start", name, json!({"wait": if no_wait { "none" } else { "ssh" }, "cold": cold}))?;
            println!("{} in {:.1}s ({})", name, t.elapsed().as_secs_f64(), r["mode"].as_str().unwrap_or("?"));
            Ok(0)
        }
        Cmd::Resume => { rpc("start", name, json!({"wait": "ssh"}))?; Ok(0) }
        Cmd::Stop { shutdown, kill } => {
            if kill {
                rpc("kill", name, json!({}))?;
            } else if shutdown {
                let r = rpc("shutdown", name, json!({}))?;
                println!("shut down ({} s)", r["s"]);
            } else {
                print_suspend(&rpc("suspend", name, json!({}))?);
            }
            Ok(0)
        }
        Cmd::Suspend => {
            print_suspend(&rpc("suspend", name, json!({}))?);
            Ok(0)
        }
        #[cfg(unix)]
        Cmd::Gui { action, workspace, windowed, no_clipboard } => match action.as_str() {
            "start" | "prewarm" => desktop::start(name, desktop::Opts { workspace, fullscreen: !windowed, clipboard: !no_clipboard }),
            "apps" => desktop::apps(name, !no_clipboard),
            "stop" => desktop::stop(name),
            "status" => desktop::status(name),
            _ => bail!("`wsm gui {action}` is only for Windows GPU instances"),
        },
        #[cfg(unix)]
        Cmd::Clip { action } => desktop::clip(name, &action),
        #[cfg(unix)]
        Cmd::LinuxWindow { window, fps, stop } => desktop::linux_window(name, window, fps, stop),
        #[cfg(windows)]
        Cmd::LinuxWindow { .. } => bail!("`wsm linux-window` needs Linux with Hyprland"),
        #[cfg(windows)]
        Cmd::Clip { .. } => bail!("`wsm clip` is Linux-only for now"),
        #[cfg(windows)]
        Cmd::Gui { action, .. } => {
            ensure_running(name, true)?;
            let r = rpc("gui", name, json!({"action": action}))?;
            print!("{}", r["out"].as_str().unwrap_or(""));
            Ok(0)
        }
        Cmd::Status => {
            let r = rpc("status", name, json!({}))?;
            println!("{}", serde_json::to_string_pretty(&r)?);
            Ok(0)
        }
        Cmd::List => {
            let names = rpc("list", "", json!({}))?;
            for n in names.as_array().cloned().unwrap_or_default() {
                let n = n.as_str().unwrap_or_default();
                let st = rpc("status", n, json!({"probe": false}))?;
                println!("{n:<16} {:<10} {}{}", st["state"].as_str().unwrap_or("?"),
                    if st["gpu"] == true { "gpu " } else { "" }, format_args!("{} MiB, {} vCPU", st["ram_mib"], st["vcpus"]));
            }
            Ok(0)
        }
        Cmd::Logs { component, file, tail, follow, level, since, grep, list } =>
            logs::run(name, logs::Opts { component, file, tail, follow, level, since, grep, list }),
        Cmd::Report { out } => logs::report(out),
        Cmd::Create { gpu, base, ram, vcpus, resolution, passthrough } => {
            // Linux: render the guest at the monitor's size so the window maps 1:1 (or exactly 2:1).
            let resolution = resolution.or_else(|| {
                (!cfg!(windows) && wsm_core::hypr::available()).then(wsm_core::hypr::focused_monitor).flatten()
                    .map(|(w, h, _)| { let (w, h) = wsm_core::hypr::guest_resolution(w, h); format!("{w}x{h}") })
            });
            let r = rpc("create", name, json!({"gpu": gpu, "base": base.map(|b| b.display().to_string()), "ram": ram, "vcpus": vcpus,
                "resolution": resolution, "passthrough": passthrough}))?;
            println!("created '{name}' (ssh port {})", r["ssh_port"]);
            Ok(0)
        }
        Cmd::Delete => { rpc("delete", name, json!({}))?; Ok(0) }
        Cmd::Snapshot { action, tag } => snapshot(name, &action, tag),
        #[cfg(unix)]
        Cmd::Mode { mode } => session::mode(&session::instance(name), &mode),
        #[cfg(unix)]
        Cmd::Session(c) => {
            let name = session::instance(name);
            match c {
                SessionCmd::Agent { mode } => session::agent(&name, mode.as_deref()),
                SessionCmd::Start => session::start(&name),
                SessionCmd::Exit { force } => session::exit(&name, force),
                SessionCmd::Launcher => session::launcher(),
                SessionCmd::Contain { class } => session::contain(&class),
            }
        }
        #[cfg(unix)]
        Cmd::Launch { cmd } => session::launch(&cmd),
        #[cfg(unix)]
        Cmd::OpenApp { app, files } => macapps::open(&session::instance(name), &app, &files),
        #[cfg(unix)]
        Cmd::Apps { action } => macapps::command(&session::instance(name), &action),
        #[cfg(not(unix))]
        Cmd::Mode { .. } | Cmd::Session(_) | Cmd::Launch { .. } | Cmd::OpenApp { .. } | Cmd::Apps { .. } => bail!("the two-mode desktop session needs Linux with Hyprland"),
        Cmd::Background { mode } => background(mode),
        Cmd::Resolution { size } => resolution(name, size),
        Cmd::Identity { new } => identity(name, new),
        Cmd::Doctor { fix, json } => doctor::run(fix, json),
        Cmd::Cp { src, dst, recursive } => {
            ensure_running(name, true)?;
            let (m, key) = target_for(name)?;
            ssh::copy(&Target { user: &m.user, port: m.ssh_port, key: &key }, &src, &dst, recursive)
        }
        #[cfg(windows)]
        Cmd::Mount { drive, sshfs } => {
            let drive = drive.unwrap_or_else(|| "W:".into());
            if sshfs { mount_sshfs(name, &drive) } else { mount_dav(name, &drive) }
        }
        #[cfg(windows)]
        Cmd::Unmount { drive } => {
            let st = std::process::Command::new("net").args(["use", &drive.unwrap_or_else(|| "W:".into()), "/delete", "/y"]).status()?;
            Ok(st.code().unwrap_or(1))
        }
        #[cfg(not(windows))]
        Cmd::Mount { drive, sshfs: _ } => unix_mount(name, drive),
        #[cfg(not(windows))]
        Cmd::Unmount { drive } => unix_unmount(name, drive),
        Cmd::Share { folder, label } => share(name, &folder, label),
        Cmd::Unshare { label } => {
            let label = guest_label(&label);
            pooled_exec(name, vec![format!("umount \"$HOME/win/{label}\" && rmdir \"$HOME/win/{label}\"")], false)
        }
        Cmd::Base(b) => base(b),
        Cmd::Uninstall { yes, portable } => uninstall(yes, portable),
        Cmd::Completions { shell } => {
            use clap::CommandFactory;
            clap_complete::generate(shell, &mut Cli::command(), "wsm", &mut std::io::stdout());
            Ok(0)
        }
        Cmd::Tune { undo } => {
            let script = if undo { include_str!("untune.sh") } else { include_str!("tune.sh") };
            let rc = pooled_exec(name, vec![script.to_string()], false)?;
            let marker = InstanceDirs::new(&paths::home()?, name).root.join("tuned");
            if rc == 0 { if undo { let _ = std::fs::remove_file(marker); } else { std::fs::write(marker, "")?; } }
            Ok(rc)
        }
        Cmd::Quit => {
            let home = paths::home()?;
            if let Ok(info) = wsm_core::proto::read_info(&home) { let _ = wsm_core::proto::call(&info, "quit", "", json!({}), |_| {}); }
            Ok(0)
        }
    }
}

fn pooled_exec(name: &str, argv: Vec<String>, root: bool) -> Result<i32> {
    use std::io::{BufRead, BufReader, Read, Write};
    let home = paths::home()?;
    let info = daemon::ensure(&home)?;
    let stream = wsm_core::proto::open_request(&info, "exec", name, json!({"argv": argv, "root": root}))?;
    let mut input = stream.try_clone()?;
    std::thread::spawn(move || {
        let mut buf = [0u8; 32768];
        let mut stdin = std::io::stdin();
        loop {
            let Ok(n) = stdin.read(&mut buf) else { return; };
            let frame = json!({"data": &buf[..n], "eof": n == 0});
            if writeln!(input, "{frame}").is_err() || n == 0 { return; }
        }
    });
    for line in BufReader::new(stream).lines() {
        let r: wsm_core::proto::Response = serde_json::from_str(&line?)?;
        if let Some(p) = r.progress { progress(&p); }
        if let Some(bytes) = r.stdout { let mut out = std::io::stdout(); out.write_all(&bytes)?; out.flush()?; }
        if let Some(bytes) = r.stderr { let mut err = std::io::stderr(); err.write_all(&bytes)?; err.flush()?; }
        if r.ok == Some(false) { bail!("{}", r.msg); }
        if let Some(code) = r.exit_code { return Ok(code); }
    }
    bail!("wsmd disconnected before reporting the command exit code")
}

fn shell(name: &str, serial_only: bool, ssh_only: bool) -> Result<i32> {
    let t0 = Instant::now();
    // Like WSL's first launch: the default instance is created on first use when a base exists.
    let home = paths::home()?;
    if name == "default" && !InstanceDirs::new(&home, name).manifest().exists() {
        let base = newest(&home).context("no instance and no base image yet: run `wsm base import FILE` or `wsm base build --iso FILE`")?;
        progress(&format!("creating instance 'default' from {}", base.display()));
        rpc("create", name, json!({"base": base.display().to_string()}))?;
    }
    let st = rpc("status", name, json!({"probe": false}))?;
    if st["state"] != "running" {
        let word = if st["state"] == "suspended" { "resuming" } else { "booting" };
        progress(word);
        // Resume must finish before anything can be typed; cold boot returns when QEMU is up.
        let wait = if st["state"] == "suspended" || ssh_only { "ssh" } else { "none" };
        let r = rpc("start", name, json!({"wait": wait}))?;
        progress(&format!("{} in {:.1}s", r["mode"].as_str().unwrap_or("?"), t0.elapsed().as_secs_f64()));
    }
    let (m, key) = target_for(name)?;
    let _ = rpc("lease", name, json!({"delta": 1}));
    let tgt = Target { user: &m.user, port: m.ssh_port, key: &key };
    let rc = (|| -> Result<i32> {
        if !serial_only && (ssh_only || ssh::ready(&tgt)) {
            while !ssh::ready(&tgt) {
                if t0.elapsed() > Duration::from_secs(180) { bail!("SSH did not come up"); }
                std::thread::sleep(Duration::from_millis(300));
            }
            return ssh::exec_inherit(&tgt, &[], true);
        }
        progress("serial console (Ctrl-] to detach); switching to SSH when it is up");
        let info = daemon::ensure(&paths::home()?)?;
        let stream = wsm_core::proto::open_stream(&info, "serial", name)?;
        let switch = (!serial_only).then(|| (m.user.clone(), m.ssh_port, key.clone()));
        let switched = console::attach(stream, switch)?;
        if switched {
            progress("SSH is up, switching");
            return ssh::exec_inherit(&tgt, &[], true);
        }
        Ok(0)
    })();
    let _ = rpc("lease", name, json!({"delta": -1}));
    rc
}

#[cfg(windows)]
/// wsmd serves the guest home over WebDAV on loopback under a random token; Windows' own WebDAV
/// redirector (WebClient service, started on demand for a normal user) maps it. Files above
/// WebClient's download limit (50 MB by default) need `wsm cp`.
fn mount_dav(name: &str, drive: &str) -> Result<i32> {
    ensure_running(name, true)?;
    let r = rpc("mount", name, json!({}))?;
    let unc = r["unc"].as_str().context("wsmd returned no share path")?;
    let st = std::process::Command::new("net").args(["use", drive, unc, "/persistent:no"]).status()?;
    if st.success() {
        println!("{drive} -> {name}:~ (WebDAV via wsmd; `wsm unmount {drive}` to remove)");
    }
    Ok(st.code().unwrap_or(1))
}

/// Letters, digits, '.', '_' and '-' only: the label becomes a guest path inside a shell command.
fn guest_label(s: &str) -> String {
    let l: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect();
    let l = l.trim_matches('.').to_string();
    if l.is_empty() { "share".into() } else { l }
}

/// wsmd serves the folder on the host's loopback; QEMU's user network shows that as 10.0.2.2 in the
/// guest, where macOS' own mount_webdav mounts it (the base grants remote-login sessions network
/// volume access). mount_webdav's front end can linger after mounting, so it runs detached and the
/// mount table is polled.
fn share(name: &str, folder: &std::path::Path, label: Option<String>) -> Result<i32> {
    let folder = std::fs::canonicalize(folder).with_context(|| format!("{}", folder.display()))?;
    let label = guest_label(&label.unwrap_or_else(|| folder.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()));
    ensure_running(name, true)?;
    let r = rpc("share", name, json!({"folder": folder.display().to_string()}))?;
    let url = r["url"].as_str().context("wsmd returned no share URL")?;
    let script = format!(r#"d="$HOME/win/{label}"; mkdir -p "$d"
if ! mount | grep -qF " on $d ("; then
    nohup /sbin/mount_webdav -v {label} {url} "$d" >/dev/null 2>&1 </dev/null &
    i=0; while [ $i -lt 75 ] && ! mount | grep -qF " on $d ("; do sleep 0.2; i=$((i+1)); done
fi
mount | grep -qF " on $d (" || {{ echo "mount_webdav did not mount $d" >&2; exit 1; }}
ls "$d" >/dev/null || exit 1
echo "{} -> $d""#, folder.display().to_string().replace(['"', '$', '`', '\\'], "/"));
    pooled_exec(name, vec![script], false)
}

#[cfg(windows)]
fn mount_sshfs(name: &str, drive: &str) -> Result<i32> {
    if !wsm_core::hostinfo::winfsp_installed() {
        bail!("WinFsp/SSHFS-Win not found. Install WinFsp and SSHFS-Win (https://winfsp.dev, https://github.com/winfsp/sshfs-win), then retry. `wsm cp` works without them.");
    }
    ensure_running(name, true)?;
    let (m, key) = target_for(name)?;
    // SSHFS-Win's `\\sshfs.k\` form always authenticates with %USERPROFILE%\.ssh\id_rsa, not the
    // instance key: authorise that key's public half in the guest first.
    let home = std::env::var_os("USERPROFILE").context("USERPROFILE is not set")?;
    let pubkey = std::path::Path::new(&home).join(".ssh").join("id_rsa.pub");
    let pk = std::fs::read_to_string(&pubkey).with_context(|| {
        format!("SSHFS-Win's key mode needs {} (create it with `ssh-keygen -t rsa`)", pubkey.display())
    })?;
    let pk = pk.trim();
    anyhow::ensure!(pk.starts_with("ssh-") && !pk.contains('\''), "unexpected public key format in {}", pubkey.display());
    let add = format!("mkdir -p ~/.ssh && touch ~/.ssh/authorized_keys && (grep -qxF '{pk}' ~/.ssh/authorized_keys || echo '{pk}' >> ~/.ssh/authorized_keys)");
    let o = ssh::exec(&Target { user: &m.user, port: m.ssh_port, key: &key }, &[add])?;
    anyhow::ensure!(o.status.success(), "could not authorise {} in the guest", pubkey.display());
    let unc = format!(r"\\sshfs.k\{}@127.0.0.1!{}", m.user, m.ssh_port);
    let st = std::process::Command::new("net").args(["use", drive, &unc]).status()?;
    Ok(st.code().unwrap_or(1))
}

fn base(b: BaseCmd) -> Result<i32> {
    let home = paths::home()?;
    let rt = wsm_core::provider::Runtime::new(paths::runtime_dir(&home));
    match b {
        BaseCmd::Import { src, sha256 } => {
            let p = wsm_builder::import(&src, &paths::bases_dir(&home), sha256.as_deref(), &rt.qemu_img())?;
            println!("imported {}", p.display());
        }
        BaseCmd::Export { dest, base } => {
            let b = match base { Some(b) => b, None => newest(&home)? };
            let sum = wsm_builder::export(&b, &dest)?;
            println!("exported {} (sha256 {sum})", dest.display());
        }
        BaseCmd::List => {
            for e in std::fs::read_dir(paths::bases_dir(&home)).into_iter().flatten().flatten() {
                if e.path().extension().is_some_and(|x| x == "qcow2") {
                    println!("{}  {} MB", e.path().display(), e.metadata()?.len() / 1_000_000);
                }
            }
        }
        BaseCmd::BuildLite { iso, extras } => {
            let (b, d) = wsm_builder::build::run_lite(&home, &rt, &iso, extras.as_deref(), &mut |m| progress(m))?;
            println!("built {}
built {}", b.display(), d.display());
        }
        BaseCmd::LiteData { base, extras } => {
            let d = wsm_builder::build::run_lite_data(&home, &rt, &base, &extras, &mut |m| progress(m))?;
            println!("rebuilt {} (previous template kept as .old)", d.display());
        }
        BaseCmd::Build { iso, clt, from_stage, resume_install } => {
            anyhow::ensure!(!resume_install || from_stage == 2, "--resume-install requires --from-stage 2");
            let opts = wsm_builder::build::Opts { iso, clt, from_stage, resume_install };
            let p = wsm_builder::build::run(&home, &rt, &opts, &mut |m| progress(m))?;
            println!("built {}", p.display());
        }
    }
    Ok(0)
}

fn newest(home: &std::path::Path) -> Result<PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(paths::bases_dir(home))?.flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "qcow2") && !e.file_name().to_string_lossy().ends_with("-data.qcow2")).collect();
    v.sort_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
    v.last().map(|e| e.path()).context("no base image installed")
}

/// Linux: the guest home over sshfs (FUSE, no root), using the instance's own key.
#[cfg(not(windows))]
fn default_mountpoint(name: &str) -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join("wsm").join(name))
}

#[cfg(not(windows))]
fn unix_mount(name: &str, dir: Option<String>) -> Result<i32> {
    let dir = match dir { Some(d) => PathBuf::from(d), None => default_mountpoint(name)? };
    ensure_running(name, true)?;
    let st = sshfs_mount(name, &dir)?;
    if st.success() {
        println!("{} -> {name}:~ (sshfs; `wsm unmount` to remove)", dir.display());
    }
    Ok(st.code().unwrap_or(1))
}

/// Mount without starting the VM or printing (the session agent, which has the VM up already).
#[cfg(not(windows))]
fn unix_mount_quiet(name: &str, dir: &std::path::Path) -> Result<()> {
    let st = sshfs_mount(name, dir)?;
    anyhow::ensure!(st.success(), "sshfs exited with {st}");
    Ok(())
}

#[cfg(not(windows))]
fn sshfs_mount(name: &str, dir: &std::path::Path) -> Result<std::process::ExitStatus> {
    let sshfs = wsm_core::hostinfo::which("sshfs").context("sshfs not found: `sudo pacman -S sshfs` (`wsm cp` works without it)")?;
    std::fs::create_dir_all(dir)?;
    let (m, key) = target_for(name)?;
    Ok(std::process::Command::new(sshfs)
        .arg(format!("{}@127.0.0.1:", m.user)).arg(dir)
        .args(["-p", &m.ssh_port.to_string(), "-o", &format!("IdentityFile={}", key.display()),
            "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null", "-o", "LogLevel=ERROR",
            "-o", "BatchMode=yes", "-o", "reconnect,ServerAliveInterval=15,ServerAliveCountMax=3",
            // Kernel page cache + bigger requests: much faster sequential IO than the defaults.
            "-o", "kernel_cache,auto_cache,max_conns=4",
            "-o", &format!("fsname=wsm-{name}")])
        .status()?)
}

#[cfg(not(windows))]
fn unix_unmount(name: &str, dir: Option<String>) -> Result<i32> {
    let dir = match dir { Some(d) => PathBuf::from(d), None => default_mountpoint(name)? };
    let tool = ["fusermount3", "fusermount"].into_iter().find_map(wsm_core::hostinfo::which);
    let st = match tool {
        Some(t) => std::process::Command::new(t).arg("-u").arg(&dir).status()?,
        None => std::process::Command::new("umount").arg(&dir).status()?,
    };
    Ok(st.code().unwrap_or(1))
}

#[cfg(not(windows))]
fn uninstall(yes: bool, _portable: bool) -> Result<i32> {
    let home = paths::home()?;
    if !yes {
        bail!("this deletes {} including all instances and bases; re-run with --yes", home.display());
    }
    if let Ok(info) = wsm_core::proto::read_info(&home) {
        if let Ok(list) = wsm_core::proto::call(&info, "list", "", json!({}), |_| {}) {
            for n in list.data.as_array().cloned().unwrap_or_default() {
                let _ = wsm_core::proto::call(&info, "kill", n.as_str().unwrap_or(""), json!({}), |_| {});
            }
        }
        let _ = wsm_core::proto::call(&info, "quit", "", json!({}), |_| {});
        std::thread::sleep(Duration::from_millis(300));
    }
    // Bases are marked read-only; Unix unlink only needs the directory writable.
    std::fs::remove_dir_all(&home).with_context(|| format!("removing {}", home.display()))?;
    println!("removed {} (binaries installed by pacman stay; `sudo pacman -R wsm` removes them)", home.display());
    Ok(0)
}

#[cfg(windows)]
fn uninstall(yes: bool, portable: bool) -> Result<i32> {
    let home = paths::home()?;
    if !yes {
        bail!("this deletes {} including all instances and bases; re-run with --yes", home.display());
    }
    let marker = home.join("package-manifest.json");
    let marker: Value = serde_json::from_str(&std::fs::read_to_string(&marker)
        .context("automatic uninstall requires a packaged runtime with package-manifest.json")?)?;
    anyhow::ensure!(marker["files"]["wsm.exe"].is_object(), "runtime package marker is invalid");
    let rt = wsm_core::provider::Runtime::new(paths::runtime_dir(&home));
    if let Ok(info) = wsm_core::proto::read_info(&home) {
        if let Ok(list) = wsm_core::proto::call(&info, "list", "", json!({}), |_| {}) {
            for n in list.data.as_array().cloned().unwrap_or_default() {
                let n = n.as_str().unwrap_or("");
                let _ = wsm_core::proto::call(&info, "kill", n, json!({}), |_| {});
            }
        }
        let _ = wsm_core::proto::call(&info, "quit", "", json!({}), |_| {});
        std::thread::sleep(Duration::from_millis(500));
    }
    if !portable {
        wsm_core::hostinfo::remove_gpu_preference(&rt.qemu());
        remove_from_user_path(&home);
    }
    if std::env::current_exe()?.canonicalize()?.starts_with(home.canonicalize()?) {
        // Windows cannot unlink the running executable. A hidden helper waits for this CLI to exit.
        let temp = std::env::temp_dir();
        let helper = temp.join(format!("wsm-uninstall-{}.ps1", std::process::id()));
        std::fs::write(&helper, include_str!("../../../src/build/uninstall.ps1"))?;
        let mut command = std::process::Command::new("powershell.exe");
        command.args(["-NoProfile", "-WindowStyle", "Hidden", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&helper).arg("-Runtime").arg(&home).arg("-LauncherPid").arg(std::process::id().to_string())
            .current_dir(&temp).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        ssh::hidden(&mut command).spawn().context("starting deferred runtime cleanup")?;
        println!("removing {} after this command exits", home.display());
    } else {
        std::fs::remove_dir_all(&home).context("removing runtime dir")?;
        println!("removed {}", home.display());
    }
    Ok(0)
}

#[cfg(windows)]
/// Undo install.ps1's per-user PATH entry (the only PATH change it makes).
fn remove_from_user_path(dir: &std::path::Path) {
    let script = r"$d=[IO.Path]::GetFullPath($env:WSM_UNINSTALL_DIR).TrimEnd('\');
        $p=[Environment]::GetEnvironmentVariable('Path','User');
        if ($p) {
            $n=($p -split ';' | Where-Object { $_ -and ([IO.Path]::GetFullPath($_).TrimEnd('\') -ne $d) }) -join ';';
            if ($n -ne $p) { [Environment]::SetEnvironmentVariable('Path',$n,'User') }
        }";
    let mut c = std::process::Command::new("powershell.exe");
    c.args(["-NoProfile", "-Command", script]).env("WSM_UNINSTALL_DIR", dir);
    let _ = ssh::hidden(&mut c).status();
}

/// GPU instances can't be suspended; wsmd shuts them down instead and says so in `mode`.
fn print_suspend(r: &serde_json::Value) {
    let s = r["save_s"].as_f64().unwrap_or(0.0);
    if r["mode"] == "shutdown" {
        println!("shut down: {s:.1}s (gpu_suspend = \"shutdown\"; macOS reopens your apps at the next start)");
    } else if r["mode"] == "paused" {
        println!("paused in memory{} (this GPU can't be saved to disk; `wsm start` resumes instantly, `wsm stop --shutdown` frees the RAM)",
            if r["already"] == true { " already" } else { "" });
    } else {
        let st = &r["stats"];
        let f = |k: &str| st[k].as_f64().unwrap_or(0.0);
        println!(
            "suspended: {s:.1}s, {} MB (migrate {:.1}s, drain {:.1}s, fsync {:.1}s; QEMU exit {:.1}s)",
            r["bytes"].as_u64().unwrap_or(0) / 1_000_000, f("migrate_s"), f("drain_s"), f("sync_s"),
            r["quit_s"].as_f64().unwrap_or(0.0)
        );
    }
}

fn snapshot(name: &str, action: &str, tag: Option<String>) -> Result<i32> {
    let tag = match (action, tag) {
        (_, Some(t)) => t,
        ("save", None) => wsm_core::logging::timestamp(std::time::SystemTime::now())[..19].replace(':', "-"),
        ("list", None) => String::new(),
        (_, None) => bail!("which snapshot? (wsm snapshot list)"),
    };
    let r = rpc("snapshot", name, json!({"action": action, "tag": tag}))?;
    match action {
        "list" => {
            let list = r.as_array().cloned().unwrap_or_default();
            if list.is_empty() { println!("no snapshots of '{name}' (wsm snapshot save [NAME])"); }
            for s in list {
                let t = s["unix"].as_u64().unwrap_or(0);
                let when = wsm_core::logging::timestamp(std::time::UNIX_EPOCH + Duration::from_secs(t));
                println!("{:<32} {} UTC", s["tag"].as_str().unwrap_or_default(), when[..19].replace('T', " "));
            }
        }
        "save" => println!("saved snapshot '{tag}'{}", if r["kept_state"].as_bool() == Some(true) { " (the suspended state is kept)" } else { "" }),
        "restore" => println!("restored '{tag}'{}", if r["dropped_state"].as_bool() == Some(true) { "; the suspended state was discarded, next start is a cold boot" } else { "" }),
        _ => println!("deleted snapshot '{tag}'"),
    }
    Ok(0)
}

/// What the focused monitor wants for the guest desktop (Linux + Hyprland), as `WxH`.
pub(crate) fn monitor_resolution() -> Option<String> {
    if cfg!(windows) { return None; }
    let (w, h, _) = wsm_core::hypr::focused_monitor()?;
    let (w, h) = wsm_core::hypr::guest_resolution(w, h);
    Some(format!("{w}x{h}"))
}

fn resolution(name: &str, size: Option<String>) -> Result<i32> {
    let want = monitor_resolution();
    let Some(size) = size else {
        let st = rpc("status", name, json!({"probe": false}))?;
        println!("'{name}': {}", st["display"].as_str().unwrap_or("?"));
        if let Some(w) = want { println!("focused monitor wants {w} (`wsm resolution auto`)"); }
        return Ok(0);
    };
    let size = if size == "auto" { want.context("no monitor found (Hyprland not running?); give WxH")? } else { size };
    let r = rpc("resolution", name, json!({"resolution": size}))?;
    if r["changed"] == false { println!("'{name}' already uses {size}"); }
    else if r["suspended"] == true { println!("'{name}': {size} from the next cold boot (it is suspended: `wsm stop --shutdown` after resuming, then start)"); }
    else { println!("'{name}': {size} from the next start"); }
    Ok(0)
}

fn identity(name: &str, new: bool) -> Result<i32> {
    if !new {
        let d = wsm_core::paths::InstanceDirs::new(&wsm_core::paths::home()?, name);
        let m = wsm_core::manifest::Manifest::load(&d.manifest())?;
        println!("'{name}': serial {}, board {}", m.smbios_serial, m.smbios_mlb);
        println!("check it at https://checkcoverage.apple.com (\"not valid\" is what you want: a real Mac's serial would clash);");
        println!("`wsm identity --new` makes another (instance stopped)");
        return Ok(0);
    }
    let r = rpc("identity", name, json!({}))?;
    println!("'{name}': new identity, serial {}, from the next start", r["serial"].as_str().unwrap_or("?"));
    Ok(0)
}

fn background(mode: Option<String>) -> Result<i32> {
    let Some(mode) = mode else {
        let c = wsm_core::config::load();
        println!("background = {} ({})", c.background, match c.background.as_str() {
            "always" => "resumed when the service starts, never idle-suspended",
            "off" => "suspended as soon as nothing uses it",
            _ => "starts when used, suspends after the instance's idle time",
        });
        return Ok(0);
    };
    let p = wsm_core::config::set("background", &mode)?;
    println!("background = {mode} (in {})", p.display());
    #[cfg(target_os = "linux")]
    if mode == "always" && wsm_core::hostinfo::which("systemctl").is_some() {
        // The service has to start at login for "always" to mean anything.
        let st = std::process::Command::new("systemctl").args(["--user", "enable", "wsmd"]).status();
        if st.is_ok_and(|s| s.success()) { println!("enabled the wsmd user service (starts at login)"); }
        else { println!("enable the service yourself so it starts at login: systemctl --user enable wsmd"); }
    }
    // A running daemon reads the setting on its next sweep; restart it to resume now.
    if mode == "always" { println!("the VM is resumed the next time the service starts (or now: wsm start)"); }
    Ok(0)
}
