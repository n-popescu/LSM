//! Hyprland integration through `hyprctl` (JSON output): find a process's window, move it between
//! workspaces, fullscreen it. The macOS desktop is a QEMU GTK window; while "hidden" it lives on a
//! special (scratchpad) workspace so the guest keeps rendering, like the hidden GPU window on Windows.
use serde_json::Value;
use std::process::Command;
use std::time::{Duration, Instant};

/// The special workspace that parks hidden desktops.
pub const HIDDEN: &str = "special:wsm";

/// A running Hyprland session.
#[derive(Debug, Clone, PartialEq)]
pub struct Instance {
    pub signature: String,
    /// Its Wayland socket (e.g. `wayland-1`), when known.
    pub wl_socket: Option<String>,
    /// Found on disk rather than inherited: commands must be pointed at it explicitly.
    pub discovered: bool,
}

/// The Hyprland session to talk to: this process's own, else the newest live one of this user.
/// wsmd started by systemd at login has no `HYPRLAND_INSTANCE_SIGNATURE`, but still has to hide
/// the QEMU window and read the monitor's refresh rate.
pub fn instance() -> Option<Instance> {
    if let Some(sig) = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE") {
        return Some(Instance { signature: sig.to_string_lossy().into_owned(), wl_socket: std::env::var("WAYLAND_DISPLAY").ok(), discovered: false });
    }
    instance_in(&std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("hypr"))
}

fn instance_in(base: &std::path::Path) -> Option<Instance> {
    let mut best: Option<(std::time::SystemTime, Instance)> = None;
    for e in std::fs::read_dir(base).ok()?.flatten() {
        // hyprland.lock: the compositor's pid, then its Wayland socket name.
        let Ok(lock) = std::fs::read_to_string(e.path().join("hyprland.lock")) else { continue };
        let mut lines = lock.lines();
        let Some(pid) = lines.next().and_then(|l| l.trim().parse::<u32>().ok()) else { continue };
        if !std::path::Path::new(&format!("/proc/{pid}")).exists() { continue; }
        let t = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        let inst = Instance {
            signature: e.file_name().to_string_lossy().into_owned(),
            wl_socket: lines.next().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()),
            discovered: true,
        };
        if best.as_ref().is_none_or(|(bt, _)| t > *bt) { best = Some((t, inst)); }
    }
    best.map(|b| b.1)
}

/// Running inside (or next to) a Hyprland session, with hyprctl on PATH?
pub fn available() -> bool {
    crate::hostinfo::which("hyprctl").is_some() && instance().is_some()
}

/// Environment that puts a child process (QEMU's GTK window) into the Hyprland session when this
/// process wasn't started inside it. Empty when it was, or when there is none.
pub fn session_env() -> Vec<(String, String)> {
    match instance() {
        Some(i) if i.discovered => {
            let mut e = vec![("HYPRLAND_INSTANCE_SIGNATURE".to_string(), i.signature)];
            if std::env::var_os("WAYLAND_DISPLAY").is_none() && let Some(w) = i.wl_socket {
                e.push(("WAYLAND_DISPLAY".into(), w));
            }
            e
        }
        _ => Vec::new(),
    }
}

fn hyprctl(args: &[&str]) -> Option<String> { hyprctl_as(args, false) }

/// `quiet`: log only the request name, not its arguments or hyprctl's answer (which quotes them).
fn hyprctl_as(args: &[&str], quiet: bool) -> Option<String> {
    let mut c = Command::new("hyprctl");
    if let Some(i) = instance().filter(|i| i.discovered) { c.args(["--instance", &i.signature]); }
    let t = std::time::Instant::now();
    let o = match c.args(args).output() {
        Ok(o) => o,
        Err(e) => { log::debug!("hyprctl {}: {e}", args.first().unwrap_or(&"")); return None; }
    };
    if t.elapsed() > Duration::from_millis(500) { log::warn!("slow: hyprctl {} took {} ms", args.first().unwrap_or(&""), t.elapsed().as_millis()); }
    if !o.status.success() {
        if quiet { log::debug!("hyprctl {} exited {:?}", args.first().unwrap_or(&""), o.status.code()); }
        else {
            // A Lua error comes on stdout.
            let msg = format!("{} {}", String::from_utf8_lossy(&o.stderr).trim(), String::from_utf8_lossy(&o.stdout).trim());
            log::debug!("hyprctl {args:?} exited {:?}: {}", o.status.code(), msg.trim().chars().take(500).collect::<String>());
        }
    }
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

fn json(args: &[&str]) -> Option<Value> {
    // A read-only query (`clients -j`) goes straight to Hyprland's request socket: no hyprctl
    // process each time, which the proxies' sync loop and the session agent ask many times a second.
    if let [what, "-j"] = args && let Some(v) = socket_query(&format!("j/{what}")).and_then(|t| serde_json::from_str(&t).ok()) {
        return Some(v);
    }
    serde_json::from_str(&hyprctl(args)?).ok()
}

/// One request on Hyprland's socket (`$XDG_RUNTIME_DIR/hypr/<signature>/.socket.sock`): what
/// `hyprctl` sends, answered until the socket closes.
#[cfg(not(unix))]
fn socket_query(_req: &str) -> Option<String> { None }

#[cfg(unix)]
fn socket_query(req: &str) -> Option<String> {
    use std::io::{Read, Write};
    let sig = instance()?.signature;
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from)?;
    let mut s = std::os::unix::net::UnixStream::connect(dir.join("hypr").join(sig).join(".socket.sock")).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    s.write_all(req.as_bytes()).ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    (!out.is_empty()).then_some(out)
}

/// How the compositor takes dispatchers and binds. Hyprland 0.57 with a Lua config (`hyprland.lua`)
/// refuses the old `dispatch name args` strings and has no `keyword`: everything goes through
/// `hyprctl eval '<lua>'` with `hl.dsp.*` dispatchers and `hl.bind`. A hyprlang config still takes
/// the old syntax. The rest of wsm speaks the old syntax; [`lua_dispatch`] and [`lua_binds`]
/// translate it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect { Legacy, Lua }

/// A setting (`section:key`, as `getoption` names it) as config text: "true", "2", ...
pub fn get_option(key: &str) -> Option<String> {
    let v = socket_query(&format!("j/getoption {key}")).and_then(|t| serde_json::from_str::<Value>(&t).ok()).or_else(|| json(&["getoption", key, "-j"]))?;
    ["bool", "int", "float", "str"].iter().find_map(|t| match &v[*t] {
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        _ => None,
    })
}

/// Settings for the running session (`section:key`, value as config text), not written anywhere:
/// a config reload gives the file's back.
pub fn set_options(opts: &[(String, String)]) -> bool {
    if opts.is_empty() { return true; }
    match dialect() {
        Dialect::Lua => {
            let mut sections: Vec<(String, Vec<String>)> = Vec::new();
            for (k, v) in opts {
                let Some((sec, key)) = k.split_once(':') else { continue };
                let val = if v == "true" || v == "false" || v.parse::<f64>().is_ok() { v.clone() } else { lua_str(v) };
                match sections.iter_mut().find(|(s, _)| s == sec) {
                    Some((_, f)) => f.push(format!("{key}={val}")),
                    None => sections.push((sec.to_string(), vec![format!("{key}={val}")])),
                }
            }
            let body: Vec<String> = sections.iter().map(|(s, f)| format!("{s}={{{}}}", f.join(", "))).collect();
            hyprctl(&["eval", &format!("hl.config({{{}}})", body.join(", "))]).is_some()
        }
        Dialect::Legacy => {
            let b: Vec<String> = opts.iter().map(|(k, v)| format!("keyword {k} {v}")).collect();
            hyprctl(&["--batch", &b.join(" ; ")]).is_some()
        }
    }
}

/// No gaps on workspace `name` for this session (a config reload drops the rule).
pub fn workspace_without_gaps(name: &str) -> bool {
    match dialect() {
        Dialect::Lua => hyprctl(&["eval", &format!("hl.workspace_rule({{workspace={}, gaps_out=0, gaps_in=0}})", lua_str(&format!("name:{name}")))]).is_some(),
        Dialect::Legacy => hyprctl(&["keyword", "workspace", &format!("name:{name}, gapsin:0, gapsout:0")]).is_some(),
    }
}

/// The session's dialect, asked once per Hyprland instance: only a Lua config answers `eval`.
pub fn dialect() -> Dialect {
    static CACHE: std::sync::Mutex<Option<(String, Dialect)>> = std::sync::Mutex::new(None);
    let sig = instance().map(|i| i.signature).unwrap_or_default();
    if let Some((s, d)) = CACHE.lock().unwrap().as_ref() && *s == sig { return *d; }
    // Only a definite answer is kept: a hyprctl that timed out or failed to start is asked again
    // next time, so one hiccup doesn't pin a long-running agent to the wrong syntax.
    let mut c = Command::new("hyprctl");
    if let Some(i) = instance().filter(|i| i.discovered) { c.args(["--instance", &i.signature]); }
    let out = c.args(["eval", "return 1"]).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let (d, sure) = match out.as_deref() {
        Some("ok") => (Dialect::Lua, true),
        Some(o) if o.contains("unknown request") => (Dialect::Legacy, true),
        _ => (Dialect::Legacy, false),
    };
    log::debug!("hyprctl: {d:?} config{}", if sure { "" } else { " (unsure, will ask again)" });
    if sure { *CACHE.lock().unwrap() = Some((sig, d)); }
    d
}

/// A Lua string literal.
pub fn lua_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '"' => o.push_str("\\\""),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => o.push_str(&format!("\\{:03}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// `ARGS,address:0x..` → (ARGS, Some(selector)); `address:0x..` alone → ("", Some(selector)).
fn split_window(args: &str) -> (&str, Option<&str>) {
    if args.starts_with("address:") { return ("", Some(args)); }
    match args.rfind(",address:") {
        Some(i) => (&args[..i], Some(&args[i + 1..])),
        None => (args, None),
    }
}

fn win_field(sel: Option<&str>) -> String {
    sel.map(|s| format!(", window={}", lua_str(s.trim()))).unwrap_or_default()
}

/// One old-style dispatcher (`movetoworkspacesilent special:wsm,address:0x1`) as a Lua dispatcher
/// expression (`hl.dsp.window.move({...})`). None for a dispatcher wsm doesn't use.
pub fn lua_dispatch(cmd: &str) -> Option<String> {
    let cmd = cmd.trim();
    let (name, args) = cmd.split_once(char::is_whitespace).map(|(n, a)| (n, a.trim())).unwrap_or((cmd, ""));
    let (rest, sel) = split_window(args);
    let w = win_field(sel);
    let num = |s: &str| s.trim().parse::<i64>().ok();
    Some(match name {
        "exit" => "hl.dsp.exit()".into(),
        "exec" => format!("hl.dsp.exec_cmd({})", lua_str(args)),
        "workspace" => format!("hl.dsp.focus({{workspace={}}})", lua_str(args)),
        "movetoworkspace" | "movetoworkspacesilent" => {
            let follow = name == "movetoworkspace";
            format!("hl.dsp.window.move({{workspace={}, follow={follow}{w}}})", lua_str(rest.trim()))
        }
        "focuswindow" => format!("hl.dsp.focus({{window={}}})", lua_str(args)),
        "focuscurrentorlast" => "hl.dsp.focus({last=true})".into(),
        "focusmonitor" => format!("hl.dsp.focus({{monitor={}}})", lua_str(args)),
        "fullscreen" => {
            let mode = if rest.trim() == "1" { "maximized" } else { "fullscreen" };
            format!("hl.dsp.window.fullscreen({{mode=\"{mode}\", action=\"toggle\"{w}}})")
        }
        "submap" => format!("hl.dsp.submap({})", lua_str(args)),
        "setfloating" => format!("hl.dsp.window.float({{action=\"enable\"{w}}})"),
        "settiled" => format!("hl.dsp.window.float({{action=\"disable\"{w}}})"),
        "togglefloating" => format!("hl.dsp.window.float({{action=\"toggle\"{w}}})"),
        "centerwindow" => format!("hl.dsp.window.center({{{}}})", w.trim_start_matches(", ")),
        "closewindow" => format!("hl.dsp.window.close({{{}}})", w.trim_start_matches(", ")),
        "alterzorder" => format!("hl.dsp.window.alter_zorder({{mode={}{w}}})", lua_str(rest.trim())),
        "movewindowpixel" | "resizewindowpixel" => {
            let (exact, xy) = match rest.trim().strip_prefix("exact") { Some(r) => (true, r), None => (false, rest) };
            let mut it = xy.split_whitespace();
            let (x, y) = (num(it.next()?)?, num(it.next()?)?);
            let f = if name == "movewindowpixel" { "move" } else { "resize" };
            format!("hl.dsp.window.{f}({{x={x}, y={y}, relative={}{w}}})", !exact)
        }
        // `setprop address:0x... border_size 0` ("unset" gives the config's value back).
        "setprop" => {
            let mut it = args.split_whitespace();
            let (win, prop, value) = (it.next()?, it.next()?, it.next()?);
            format!("hl.dsp.window.set_prop({{window={}, prop={}, value={}}})", lua_str(win), lua_str(prop), lua_str(value))
        }
        "sendshortcut" => {
            let (mods, key) = rest.split_once(',')?;
            format!("hl.dsp.send_shortcut({{mods={}, key={}{w}}})", lua_str(mods.trim()), lua_str(key.trim()))
        }
        _ => return None,
    })
}

/// Dispatchers as one Lua chunk for `hyprctl eval`. Each runs on its own (like `--batch`, one
/// failure doesn't stop the rest), and the chunk fails if any did. None if one can't be translated.
pub fn lua_batch(cmds: &[String]) -> Option<String> {
    let mut o = String::from("local errs = {}\n");
    for c in cmds {
        let Some(d) = lua_dispatch(c) else { log::warn!("hyprctl: no Lua form for dispatcher '{}'", c.split_whitespace().next().unwrap_or("")); return None };
        o.push_str(&format!("do local ok, e = pcall(function() return hl.dispatch({d}) end) if not ok then errs[#errs + 1] = tostring(e) end end\n"));
    }
    o.push_str("if #errs > 0 then error(table.concat(errs, \"; \")) end");
    Some(o)
}

/// `SUPER CTRL, M` (hyprlang bind keys) → `SUPER + CTRL + M`.
pub fn lua_keys(keys: &str) -> String {
    let (mods, key) = keys.split_once(',').unwrap_or(("", keys));
    mods.split_whitespace().chain(std::iter::once(key.trim())).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" + ")
}

/// The `keyword` lines wsm sets (`bind K, exec, CMD`, `bindm MODS, mouse:272, movewindow`,
/// `submap NAME` ... `submap reset`) as one Lua chunk. Binds are kept in a global table and removed
/// before being added again, so a restarted agent doesn't stack copies.
pub fn lua_binds(lines: &[String]) -> Option<String> {
    let mut o = String::from(
        "WSM_BINDS = WSM_BINDS or {}\n\
         for _, b in ipairs(WSM_BINDS) do pcall(function() b:remove() end) end\n\
         WSM_BINDS = {}\n\
         local function add(b) WSM_BINDS[#WSM_BINDS + 1] = b end\n");
    let mut in_submap = false;
    for l in lines {
        let l = l.trim();
        let (kw, rest) = l.split_once(char::is_whitespace).map(|(k, r)| (k, r.trim())).unwrap_or((l, ""));
        match kw {
            "submap" if rest == "reset" => { if in_submap { o.push_str("end)\n"); in_submap = false; } }
            "submap" => {
                if in_submap { o.push_str("end)\n"); }
                // Two arguments: binds stay in the submap until it is left on purpose.
                o.push_str(&format!("hl.define_submap({}, function()\n", lua_str(rest)));
                in_submap = true;
            }
            "bind" => {
                let mut p = rest.splitn(4, ',');
                let (mods, key, disp, arg) = (p.next()?, p.next()?, p.next()?.trim(), p.next().unwrap_or("").trim());
                let d = lua_dispatch(&format!("{disp} {arg}"))?;
                o.push_str(&format!("add(hl.bind({}, {d}, {{description = \"wsm\"}}))\n", lua_str(&lua_keys(&format!("{mods},{key}")))));
            }
            "bindm" => {
                let mut p = rest.splitn(3, ',');
                let (mods, key, disp) = (p.next()?, p.next()?, p.next()?.trim());
                let d = match disp { "movewindow" => "hl.dsp.window.drag()", "resizewindow" => "hl.dsp.window.resize()", _ => return None };
                o.push_str(&format!("add(hl.bind({}, {d}, {{mouse = true, description = \"wsm\"}}))\n", lua_str(&lua_keys(&format!("{mods},{key}")))));
            }
            _ => { log::warn!("hyprctl: no Lua form for keyword '{l}'"); return None; }
        }
    }
    if in_submap { o.push_str("end)\n"); }
    Some(o)
}

#[derive(Debug, Clone)]
pub struct Window {
    pub address: String,
    pub workspace: String,
    pub fullscreen: bool,
}

/// The first mapped window owned by `pid`.
pub fn window_of(pid: u32) -> Option<Window> {
    let clients = json(&["clients", "-j"])?;
    clients.as_array()?.iter().find(|c| c["pid"].as_u64() == Some(pid as u64) && c["mapped"].as_bool() != Some(false)).map(|c| Window {
        address: c["address"].as_str().unwrap_or_default().to_string(),
        workspace: c["workspace"]["name"].as_str().unwrap_or_default().to_string(),
        // Older Hyprland: bool; newer: 0 (none) / 1 (maximised) / 2 (fullscreen) ...
        fullscreen: match &c["fullscreen"] { Value::Bool(b) => *b, Value::Number(n) => n.as_u64().unwrap_or(0) >= 2, _ => false },
    })
}

/// A window whose class or title contains `sel` (case-insensitive), or whose address is `sel`:
/// (address, title, class).
pub fn find_window(sel: &str) -> Option<(String, String, String)> {
    let clients = json(&["clients", "-j"])?;
    let s = sel.to_lowercase();
    clients.as_array()?.iter().find(|c| {
        let f = |k: &str| c[k].as_str().unwrap_or_default().to_lowercase();
        f("address") == s || f("class").contains(&s) || f("title").contains(&s)
    }).map(|c| (
        c["address"].as_str().unwrap_or_default().to_string(),
        c["title"].as_str().unwrap_or_default().to_string(),
        c["class"].as_str().unwrap_or_default().to_string(),
    ))
}

/// Wait for `pid` to map a window (QEMU's GTK window appears ~100 ms after start).
pub fn wait_window(pid: u32, limit: Duration) -> Option<Window> {
    let t = Instant::now();
    loop {
        if let Some(w) = window_of(pid) { return Some(w); }
        if t.elapsed() > limit { return None; }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Run dispatchers in one hyprctl call (one IPC round trip, applied atomically from our side).
/// True when hyprctl accepted them; like `--batch`, a dispatcher that found no window still counts.
pub fn batch(cmds: &[String]) -> bool {
    let ok = run_batch(cmds, false);
    if ok { log::debug!("hyprctl: {}", cmds.join(" ; ")); } else { log::warn!("hyprctl failed: {}", cmds.join(" ; ")); }
    ok
}

/// [`batch`] without logging the commands: for keystrokes sent to a window (`sendshortcut`), which
/// may be a password and must not end up in the logs or in `wsm report`.
pub fn batch_quiet(cmds: &[String]) -> bool {
    let ok = run_batch(cmds, true);
    if !ok { log::warn!("hyprctl failed: {} quiet dispatcher(s)", cmds.len()); }
    ok
}

fn run_batch(cmds: &[String], quiet: bool) -> bool {
    if cmds.is_empty() { return true; }
    match dialect() {
        Dialect::Lua => lua_batch(cmds).and_then(|chunk| hyprctl_as(&["eval", &chunk], quiet)).is_some(),
        Dialect::Legacy => hyprctl_as(&["--batch", &cmds.iter().map(|c| format!("dispatch {c}")).collect::<Vec<_>>().join(" ; ")], quiet).is_some(),
    }
}

/// Park the window on the hidden special workspace without switching the user's view.
pub fn hide(w: &Window) -> bool {
    batch(&[format!("movetoworkspacesilent {HIDDEN},address:{}", w.address)])
}

/// Bring the window to `workspace`, switch there, focus it and (optionally) make it fullscreen.
pub fn show(w: &Window, workspace: &str, fullscreen: bool) -> bool {
    let mut cmds = vec![
        format!("movetoworkspace {workspace},address:{}", w.address),
        format!("focuswindow address:{}", w.address),
    ];
    if fullscreen && !w.fullscreen { cmds.push("fullscreen 0".into()); }
    batch(&cmds)
}

/// A client window as `hyprctl clients -j` reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct Client {
    pub address: String,
    pub class: String,
    pub title: String,
    pub workspace: String,
    pub floating: bool,
    pub pid: i64,
    /// Logical size.
    pub size: (i32, i32),
    /// Top-left corner, in the layout's logical pixels.
    pub at: (i32, i32),
    /// Fullscreen (not merely maximised).
    pub fullscreen: bool,
}

pub fn clients() -> Vec<Client> {
    let Some(v) = json(&["clients", "-j"]) else { return Vec::new() };
    v.as_array().map(|a| a.iter().filter(|c| c["mapped"].as_bool() != Some(false)).map(|c| Client {
        address: c["address"].as_str().unwrap_or_default().to_string(),
        class: c["class"].as_str().unwrap_or_default().to_string(),
        title: c["title"].as_str().unwrap_or_default().to_string(),
        workspace: c["workspace"]["name"].as_str().unwrap_or_default().to_string(),
        floating: c["floating"].as_bool().unwrap_or(false),
        pid: c["pid"].as_i64().unwrap_or(0),
        size: (c["size"][0].as_i64().unwrap_or(0) as i32, c["size"][1].as_i64().unwrap_or(0) as i32),
        at: (c["at"][0].as_i64().unwrap_or(0) as i32, c["at"][1].as_i64().unwrap_or(0) as i32),
        fullscreen: match &c["fullscreen"] { Value::Bool(b) => *b, Value::Number(n) => n.as_u64().unwrap_or(0) >= 2, _ => false },
    }).collect()).unwrap_or_default()
}

/// Every monitor: (name, its active workspace's name).
pub fn monitors() -> Vec<(String, String)> {
    json(&["monitors", "-j"]).and_then(|v| v.as_array().cloned()).unwrap_or_default().iter()
        .filter_map(|m| Some((m["name"].as_str()?.to_string(), m["activeWorkspace"]["name"].as_str()?.to_string())))
        .collect()
}

/// Name of the focused workspace (`name:` prefix not included, as Hyprland reports it).
pub fn active_workspace() -> Option<String> {
    json(&["activeworkspace", "-j"])?["name"].as_str().map(str::to_string)
}

/// Address of the focused window.
pub fn active_window() -> Option<String> {
    json(&["activewindow", "-j"])?["address"].as_str().map(str::to_string).filter(|a| !a.is_empty())
}

/// `hyprctl keyword ...` lines in one call (binds, submaps).
pub fn keywords(lines: &[String]) -> bool {
    let ok = match dialect() {
        Dialect::Lua => lua_binds(lines).and_then(|chunk| hyprctl(&["eval", &chunk])).is_some(),
        Dialect::Legacy => hyprctl(&["--batch", &lines.iter().map(|l| format!("keyword {l}")).collect::<Vec<_>>().join(" ; ")]).is_some(),
    };
    if !ok { log::warn!("hyprctl keyword failed: {}", lines.join(" ; ")); }
    ok
}

/// The event socket (`openwindow>>...` lines) of the session.
pub fn socket2() -> Option<std::path::PathBuf> {
    let sig = instance()?.signature;
    let rt = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from);
    rt.map(|r| r.join("hypr").join(&sig).join(".socket2.sock")).filter(|p| p.exists())
        .or_else(|| Some(std::path::PathBuf::from(format!("/tmp/hypr/{sig}/.socket2.sock"))).filter(|p| p.exists()))
}

/// One event line: (`openwindow`, `ADDR,WS,CLASS,TITLE`). Addresses come without `0x`.
pub fn parse_event(line: &str) -> Option<(&str, &str)> {
    line.split_once(">>")
}

/// The focused monitor's usable area in layout coordinates (x, y, w, h): bars' reserved space excluded.
pub fn focused_area() -> Option<(i32, i32, i32, i32)> {
    let mons = json(&["monitors", "-j"])?;
    let m = mons.as_array()?.iter().find(|m| m["focused"].as_bool() == Some(true)).or(mons.as_array()?.first())?;
    let scale = m["scale"].as_f64().filter(|s| *s > 0.0).unwrap_or(1.0);
    let (w, h) = ((m["width"].as_f64()? / scale) as i32, (m["height"].as_f64()? / scale) as i32);
    let r = |i: usize| m["reserved"][i].as_i64().unwrap_or(0) as i32; // left, top, right, bottom
    Some((m["x"].as_i64()? as i32 + r(0), m["y"].as_i64()? as i32 + r(1), w - r(0) - r(2), h - r(1) - r(3)))
}

/// Physical size and refresh rate of the monitor the guest desktop is for: `monitor` in
/// config.toml when that output exists, else the focused one.
pub fn focused_monitor() -> Option<(u32, u32, f64)> {
    let m = guest_monitor()?;
    Some((m["width"].as_u64()? as u32, m["height"].as_u64()? as u32, m["refreshRate"].as_f64().unwrap_or(60.0)))
}

/// Output name (`DP-1`) of the monitor `focused_monitor` describes: where the macOS desktop goes.
/// A monitor's name, top-left and logical size.
pub type MonitorGeometry = (String, (i32, i32), (f64, f64));

/// The guest's monitor in the layout: name, top-left and size in logical pixels (its size over its
/// scale), as windows' `at` and `size` count them.
pub fn guest_monitor_geometry() -> Option<MonitorGeometry> {
    let m = guest_monitor()?;
    let scale = m["scale"].as_f64().filter(|s| *s > 0.0).unwrap_or(1.0);
    let (w, h) = (m["width"].as_f64()?, m["height"].as_f64()?);
    // A monitor turned a quarter shows its height across.
    let (w, h) = if m["transform"].as_u64().is_some_and(|t| t % 2 == 1) { (h, w) } else { (w, h) };
    Some((m["name"].as_str()?.to_string(), (m["x"].as_i64()? as i32, m["y"].as_i64()? as i32), (w / scale, h / scale)))
}

pub fn guest_monitor_name() -> Option<String> {
    guest_monitor()?["name"].as_str().map(str::to_string)
}

fn guest_monitor() -> Option<serde_json::Value> {
    let mons = json(&["monitors", "-j"])?;
    let want = crate::config::load().monitor;
    let a = mons.as_array()?;
    a.iter().find(|m| !want.is_empty() && m["name"].as_str() == Some(want.as_str()))
        .or_else(|| a.iter().find(|m| m["focused"].as_bool() == Some(true)))
        .or(a.first()).cloned()
}

/// Guest desktop size for a monitor: native up to ~6 MP (3440x1440 ultrawides included); bigger (4K,
/// 5K, super-ultrawide) get exactly half in each direction, which keeps the aspect ratio and scales
/// crisply 2:1. The guest renders in software, so its per-frame cost grows with the pixel count.
pub fn guest_resolution(w: u32, h: u32) -> (u32, u32) {
    let (w, h) = if w as u64 * h as u64 > 3840 * 1600 { (w / 2, h / 2) } else { (w, h) };
    (w.clamp(640, 3840) & !7, h.clamp(480, 2160) & !1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events() {
        assert_eq!(parse_event("openwindow>>55d1a,2,firefox,Mozilla Firefox"), Some(("openwindow", "55d1a,2,firefox,Mozilla Firefox")));
        assert_eq!(parse_event("garbage"), None);
    }

    #[test]
    #[cfg(target_os = "linux")] // liveness is checked through /proc
    fn finds_live_instance_on_disk() {
        let dir = std::env::temp_dir().join(format!("wsm-hypr-test-{}", std::process::id()));
        let live = dir.join("hypr").join("live_sig");
        let dead = dir.join("hypr").join("dead_sig");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::write(live.join("hyprland.lock"), format!("{}\nwayland-1\n", std::process::id())).unwrap();
        std::fs::write(dead.join("hyprland.lock"), "4000000000\nwayland-2\n").unwrap();
        let i = instance_in(&dir.join("hypr")).unwrap();
        assert_eq!((i.signature.as_str(), i.wl_socket.as_deref(), i.discovered), ("live_sig", Some("wayland-1"), true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lua_dispatchers() {
        assert_eq!(lua_dispatch("setprop address:0x1 rounding 0").unwrap(), r#"hl.dsp.window.set_prop({window="address:0x1", prop="rounding", value="0"})"#);
        let t = |c: &str| lua_dispatch(c).unwrap();
        assert_eq!(t("movetoworkspacesilent special:wsm,address:0x1"), r#"hl.dsp.window.move({workspace="special:wsm", follow=false, window="address:0x1"})"#);
        assert_eq!(t("movetoworkspace 2,address:0x1"), r#"hl.dsp.window.move({workspace="2", follow=true, window="address:0x1"})"#);
        assert_eq!(t("movetoworkspacesilent name:macOS,address:0x1"), r#"hl.dsp.window.move({workspace="name:macOS", follow=false, window="address:0x1"})"#);
        assert_eq!(t("focuswindow address:0x1"), r#"hl.dsp.focus({window="address:0x1"})"#);
        assert_eq!(t("workspace name:macOS"), r#"hl.dsp.focus({workspace="name:macOS"})"#);
        assert_eq!(t("focusmonitor DP-1"), r#"hl.dsp.focus({monitor="DP-1"})"#);
        assert_eq!(t("fullscreen 0"), r#"hl.dsp.window.fullscreen({mode="fullscreen", action="toggle"})"#);
        assert_eq!(t("submap wsm-macos"), r#"hl.dsp.submap("wsm-macos")"#);
        assert_eq!(t("submap reset"), r#"hl.dsp.submap("reset")"#);
        assert_eq!(t("setfloating address:0x1"), r#"hl.dsp.window.float({action="enable", window="address:0x1"})"#);
        assert_eq!(t("settiled address:0x1"), r#"hl.dsp.window.float({action="disable", window="address:0x1"})"#);
        assert_eq!(t("centerwindow address:0x1"), r#"hl.dsp.window.center({window="address:0x1"})"#);
        assert_eq!(t("closewindow address:0x1"), r#"hl.dsp.window.close({window="address:0x1"})"#);
        assert_eq!(t("alterzorder top,address:0x1"), r#"hl.dsp.window.alter_zorder({mode="top", window="address:0x1"})"#);
        assert_eq!(t("movewindowpixel exact 1900 12,address:0x1"), r#"hl.dsp.window.move({x=1900, y=12, relative=false, window="address:0x1"})"#);
        assert_eq!(t("resizewindowpixel exact 800 600,address:0x1"), r#"hl.dsp.window.resize({x=800, y=600, relative=false, window="address:0x1"})"#);
        assert_eq!(t("focuscurrentorlast"), "hl.dsp.focus({last=true})");
        assert_eq!(t("exit"), "hl.dsp.exit()");
        assert_eq!(t("sendshortcut CTRL SHIFT,c,address:0x1"), r#"hl.dsp.send_shortcut({mods="CTRL SHIFT", key="c", window="address:0x1"})"#);
        assert_eq!(t("sendshortcut ,Return,address:0x1"), r#"hl.dsp.send_shortcut({mods="", key="Return", window="address:0x1"})"#);
        // Commands keep commas, semicolons and quotes.
        assert_eq!(t(r#"exec /usr/bin/wsm open "a b"; x,y"#), r#"hl.dsp.exec_cmd("/usr/bin/wsm open \"a b\"; x,y")"#);
        assert!(lua_dispatch("bogusdispatcher x").is_none());
        assert!(lua_dispatch("movewindowpixel exact a b,address:0x1").is_none());
    }

    #[test]
    fn lua_strings() {
        assert_eq!(lua_str(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(lua_str("x\ny\u{1}2"), "\"x\\ny\\0012\"");
    }

    #[test]
    fn lua_batches() {
        let b = lua_batch(&["focuswindow address:0x1".into(), "exec a; b".into()]).unwrap();
        assert!(b.contains(r#"hl.dispatch(hl.dsp.focus({window="address:0x1"}))"#));
        assert!(b.contains(r#"hl.dispatch(hl.dsp.exec_cmd("a; b"))"#));
        assert_eq!(b.matches("pcall").count(), 2);
        assert!(lua_batch(&["nope".into()]).is_none());
    }

    #[test]
    fn lua_bind_chunk() {
        assert_eq!(lua_keys("SUPER CTRL, M"), "SUPER + CTRL + M");
        assert_eq!(lua_keys("SUPER, A"), "SUPER + A");
        assert_eq!(lua_keys(", F12"), "F12");
        let c = lua_binds(&[
            "bind SUPER CTRL, M, exec, /usr/bin/wsm mode toggle".into(),
            "submap wsm-macos".into(),
            "bind SUPER CTRL, M, exec, /usr/bin/wsm mode toggle".into(),
            "bindm SUPER CTRL, mouse:272, movewindow".into(),
            "bindm SUPER CTRL, mouse:273, resizewindow".into(),
            "submap reset".into(),
        ]).unwrap();
        assert!(c.starts_with("WSM_BINDS = WSM_BINDS or {}"));
        assert!(c.contains(r#"add(hl.bind("SUPER + CTRL + M", hl.dsp.exec_cmd("/usr/bin/wsm mode toggle"), {description = "wsm"}))"#));
        assert!(c.contains(r#"hl.define_submap("wsm-macos", function()"#));
        assert!(c.contains(r#"add(hl.bind("SUPER + CTRL + mouse:272", hl.dsp.window.drag(), {mouse = true, description = "wsm"}))"#));
        assert!(c.contains(r#"hl.dsp.window.resize(), {mouse = true"#));
        assert_eq!(c.matches("define_submap").count(), 1);
        assert_eq!(c.matches("end)\n").count(), 1);
        assert!(lua_binds(&["windowrulev2 float, class:x".into()]).is_none());
    }

    #[test]
    fn resolution_policy() {
        assert_eq!(guest_resolution(2560, 1440), (2560, 1440));
        assert_eq!(guest_resolution(3840, 2160), (1920, 1080));
        assert_eq!(guest_resolution(1920, 1080), (1920, 1080));
        assert_eq!(guest_resolution(5120, 1440), (2560, 720));
        assert_eq!(guest_resolution(3440, 1440), (3440, 1440));
    }
}
