//! macOS applications in the Linux app launcher: a `.desktop` entry per app of the guest (with its
//! real icon) in `$XDG_DATA_HOME/applications/wsm-macos-<bundle id>.desktop`, so rofi, wofi,
//! fuzzel, GNOME/KDE menus and any other launcher list them next to Linux apps. Choosing one runs
//! `wsm open-app`, which resumes the VM if needed and opens the app; in Linux mode its windows appear
//! as Hyprland windows (wsm-coherence), whose app id matches the entry's `StartupWMClass`, so
//! Waybar's taskbar and window switchers show the right name and icon.
use crate::linuxapps::{self, sq};
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use wsm_core::ssh::Target;

#[derive(Debug, Clone, PartialEq)]
pub struct MacApp {
    pub id: String,
    pub name: String,
    pub path: String,
    /// Size of the guest's PNG icon (0: none), to know when to fetch it again.
    pub icon_size: u64,
    /// MIME types it opens (from `CFBundleDocumentTypes`), for Linux "Open With".
    pub mimes: Vec<String>,
}

/// The guest script: list apps (skipping agents, background-only apps and our Linux stand-ins)
/// and make a 256 px PNG of each one's icon in `~/.wsm/macicons/<id>.png` when missing or older
/// than the app: from its `.icns` with sips, else QuickLook (apps with only an asset catalog), given
/// 10 s: over SSH it can hang on an app for good.
pub const SCAN: &str = r#"[ -n "$ZSH_VERSION" ] && setopt null_glob  # zsh (the login shell) fails a glob that matches nothing
mkdir -p ~/.wsm/macicons && cd ~/.wsm/macicons || exit 1
T=$(mktemp -d)
PB=/usr/libexec/PlistBuddy
for A in /Applications/*.app /Applications/Utilities/*.app /System/Applications/*.app /System/Applications/Utilities/*.app "$HOME"/Applications/*.app; do
  [ -d "$A" ] || continue
  P="$A/Contents/Info.plist"
  id=$($PB -c "Print :CFBundleIdentifier" "$P" 2>/dev/null) || continue
  case "$id" in org.wsm.linux.*|"") continue;; esac
  [ "$($PB -c 'Print :LSUIElement' "$P" 2>/dev/null)" = true ] && continue
  [ "$($PB -c 'Print :LSBackgroundOnly' "$P" 2>/dev/null)" = true ] && continue
  f="$id.png"
  if [ ! -s "$f" ] || [ "$A" -nt "$f" ]; then
    icn=$($PB -c "Print :CFBundleIconFile" "$P" 2>/dev/null)
    case "$icn" in ""|*.icns) ;; *) icn="$icn.icns";; esac
    if [ -n "$icn" ] && [ -f "$A/Contents/Resources/$icn" ]; then sips -s format png -Z 256 "$A/Contents/Resources/$icn" --out "$f" >/dev/null 2>&1; fi
    if [ ! -s "$f" ] && perl -e 'alarm 10; exec @ARGV' qlmanage -t -s 256 -o "$T" "$A" >/dev/null 2>&1; then mv "$T/$(basename "$A").png" "$f" 2>/dev/null; fi
  fi
  s=$(stat -f %z "$f" 2>/dev/null || echo 0)
  dt=$(plutil -extract CFBundleDocumentTypes json -o - "$P" 2>/dev/null | tr -d '\n\t')
  printf '%s\t%s\t%s\t%s\t%s\n' "$id" "$(basename "$A" .app)" "$A" "$s" "$dt"
done
rm -rf "$T"
"#;

pub fn parse_scan(out: &str) -> Vec<MacApp> {
    let mut seen = HashSet::new();
    out.lines().filter_map(|l| {
        let mut p = l.split('\t');
        let (id, name, path, size, dt) = (p.next()?, p.next()?, p.next()?, p.next().unwrap_or("0"), p.next().unwrap_or(""));
        let mimes = serde_json::from_str::<serde_json::Value>(dt).map(|v| crate::shared::doc_mimes(&v, crate::shared::mime())).unwrap_or_default();
        let id = linuxapps::sanitize(id);
        (!id.is_empty() && !name.is_empty() && seen.insert(id.clone())).then(|| MacApp {
            id, name: name.to_string(), path: path.to_string(), icon_size: size.trim().parse().unwrap_or(0), mimes,
        })
    }).collect()
}

/// wsm-coherence's app id for windows of a process called `owner` (keep in step with app.rs).
pub fn window_class(owner: &str) -> String {
    let s: String = owner.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    format!("wsm.macos.{}", s.trim_matches('-'))
}

/// Quote one Exec argument (desktop entry spec): double quotes, `"` `` ` `` `$` `\` escaped, `%` doubled.
pub fn exec_arg(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '`' | '$' | '\\' => { o.push('\\'); o.push(c); }
            '%' => o.push_str("%%"),
            _ => o.push(c),
        }
    }
    o.push('"');
    o
}

pub fn desktop_entry(a: &MacApp, display_name: &str, icon: Option<&Path>, wsm: &str, instance: &str) -> String {
    let mut e = format!("[Desktop Entry]\nType=Application\nName={display_name}\nComment=macOS app ({instance})\n");
    let files = if a.mimes.is_empty() { "" } else { " %F" };
    e.push_str(&format!("Exec={} -n {} open-app {}{files}\n", exec_arg(wsm), exec_arg(instance), exec_arg(&a.path)));
    if !a.mimes.is_empty() { e.push_str(&format!("MimeType={};\n", a.mimes.join(";"))); }
    if let Some(i) = icon { e.push_str(&format!("Icon={}\n", i.display())); }
    e.push_str(&format!("StartupWMClass={}\nCategories=macOS;\nKeywords=mac;macOS;\nTerminal=false\nX-WSM-Instance={instance}\nX-WSM-Bundle={}\n", window_class(&a.name), a.id));
    e
}

fn data_home() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
}

/// Scan the guest, fetch new or changed icons (one tar over SSH), write the entries, and remove
/// entries of this instance whose app is gone. Returns the guest's apps (for name clashes).
pub fn sync(t: &Target, instance: &str, linux_names: &HashSet<String>) -> Result<Vec<MacApp>> {
    let t0 = std::time::Instant::now();
    let o = wsm_core::ssh::exec(t, &[SCAN.to_string()]).context("listing macOS apps")?;
    anyhow::ensure!(o.status.success(), "listing macOS apps: {}", String::from_utf8_lossy(&o.stderr).trim());
    let apps = parse_scan(&String::from_utf8_lossy(&o.stdout));
    let data = data_home().context("no XDG data directory")?;
    let (apps_dir, icon_dir) = (data.join("applications"), data.join("wsm").join("macicons").join(instance));
    std::fs::create_dir_all(&apps_dir)?;
    std::fs::create_dir_all(&icon_dir)?;
    let fetch: Vec<&MacApp> = apps.iter().filter(|a| a.icon_size > 0
        && std::fs::metadata(icon_dir.join(format!("{}.png", a.id))).map(|m| m.len()).ok() != Some(a.icon_size)).collect();
    if !fetch.is_empty() {
        let names: Vec<String> = fetch.iter().map(|a| sq(&format!("{}.png", a.id))).collect();
        for chunk in names.chunks(200) {
            let out = wsm_core::ssh::exec(t, &[format!("cd ~/.wsm/macicons && tar cf - {}", chunk.join(" "))])?;
            let mut tar = std::process::Command::new("tar").arg("xf").arg("-").arg("-C").arg(&icon_dir)
                .stdin(std::process::Stdio::piped()).spawn().context("tar")?;
            std::io::Write::write_all(tar.stdin.as_mut().unwrap(), &out.stdout)?;
            drop(tar.stdin.take());
            if !tar.wait()?.success() { log::warn!("mac apps: unpacking icons failed"); }
        }
    }
    let wsm = std::env::current_exe()?.display().to_string();
    let mut keep = HashSet::new();
    for a in &apps {
        let file = apps_dir.join(format!("wsm-macos-{}.desktop", a.id));
        let icon = Some(icon_dir.join(format!("{}.png", a.id))).filter(|p| p.exists());
        // Same name as a Linux app (Firefox on both): say which is which.
        let name = if linux_names.contains(&a.name.to_lowercase()) { format!("{} (macOS)", a.name) } else { a.name.clone() };
        let entry = desktop_entry(a, &name, icon.as_deref(), &wsm, instance);
        if std::fs::read_to_string(&file).ok().as_deref() != Some(entry.as_str()) { std::fs::write(&file, entry)?; }
        keep.insert(file);
    }
    let mut removed = 0;
    for e in std::fs::read_dir(&apps_dir)?.flatten() {
        let p = e.path();
        if !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("wsm-macos-")) || keep.contains(&p) { continue; }
        if std::fs::read_to_string(&p).is_ok_and(|s| s.lines().any(|l| l == format!("X-WSM-Instance={instance}"))) {
            let _ = std::fs::remove_file(&p);
            removed += 1;
        }
    }
    // "Open With" menus read the MIME cache.
    if wsm_core::hostinfo::which("update-desktop-database").is_some() {
        let _ = std::process::Command::new("update-desktop-database").arg(&apps_dir).stderr(std::process::Stdio::null()).status();
    }
    log::info!("mac apps: {} in the Linux launcher ({} icons fetched, {removed} removed) in {:.1}s",
        apps.len(), fetch.len(), t0.elapsed().as_secs_f64());
    Ok(apps)
}

/// `wsm open-app APP`: a name ("Safari"), bundle id or path, opened in the guest's GUI session.
pub fn open(name: &str, app: &str, files: &[String]) -> Result<i32> {
    // With Hyprland and no session agent, start one in Linux mode so the app's windows show up.
    if wsm_core::hypr::available() && crate::session::mode_quiet(name, "status").is_err()
        && let Err(e) = crate::session::mode_quiet(name, "linux") {
        log::warn!("open-app: no session agent: {e:#}");
    }
    crate::ensure_running(name, true)?;
    let (m, key) = crate::target_for(name)?;
    let t = Target { user: &m.user, port: m.ssh_port, key: &key };
    let mut how = if app.contains('/') { format!("-a {}", sq(app)) } else if app.contains('.') && !app.contains(' ') { format!("-b {}", sq(app)) } else { format!("-a {}", sq(app)) };
    if !files.is_empty() {
        let paths = crate::shared::Paths::load(name);
        for f in files { how.push(' '); how.push_str(&sq(&guest_path(&t, &paths, f)?)); }
    }
    let o = wsm_core::ssh::exec(&t, &[linuxapps::gui_open(&how)])?;
    log::info!("open-app '{name}': {app} -> {}", o.status);
    if !o.status.success() {
        anyhow::bail!("macOS could not open {app}: {}", String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(0)
}

/// Where macOS sees a Linux file: its place in a shared folder, else a copy in `~/.wsm/from-linux`
/// (changes made in macOS then stay in the copy) . URLs pass through.
fn guest_path(t: &Target, paths: &crate::shared::Paths, f: &str) -> Result<String> {
    if f.contains("://") && !f.starts_with("file://") { return Ok(f.to_string()); }
    let p = PathBuf::from(f.strip_prefix("file://").unwrap_or(f));
    let p = std::fs::canonicalize(&p).unwrap_or(p);
    if let Some(g) = paths.host_to_guest(&p) { return Ok(g); }
    let data = std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
    let name = p.file_name().context("not a file")?.to_string_lossy().to_string();
    let mut c = wsm_core::ssh::command(t, None);
    c.arg(format!("d=\"$HOME/.wsm/from-linux/$(date +%s%N)\" && mkdir -p \"$d\" && cat > \"$d\"/{} && printf %s \"$d\"/{}", sq(&name), sq(&name)));
    let mut ch = c.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn()?;
    std::io::Write::write_all(ch.stdin.as_mut().unwrap(), &data)?;
    drop(ch.stdin.take());
    let o = ch.wait_with_output()?;
    anyhow::ensure!(o.status.success(), "copying {} into macOS failed", p.display());
    log::info!("open-app: {} is outside the shared folders; macOS gets a copy", p.display());
    Ok(String::from_utf8_lossy(&o.stdout).to_string())
}

/// `wsm apps`: list or refresh the macOS apps in the Linux launcher (and the Linux stand-ins in macOS).
pub fn command(name: &str, action: &str) -> Result<i32> {
    let data = data_home().context("no XDG data directory")?.join("applications");
    match action {
        "list" => {
            let mut n = 0;
            for e in std::fs::read_dir(&data).into_iter().flatten().flatten() {
                let Ok(s) = std::fs::read_to_string(e.path()) else { continue };
                if !e.file_name().to_string_lossy().starts_with("wsm-macos-") || !s.contains(&format!("X-WSM-Instance={name}")) { continue; }
                if let Some(n2) = s.lines().find_map(|l| l.strip_prefix("Name=")) { println!("{n2}"); n += 1; }
            }
            if n == 0 { println!("no macOS apps in the launcher yet: `wsm apps sync`"); }
            Ok(0)
        }
        _ => {
            crate::ensure_running(name, true)?;
            let (m, key) = crate::target_for(name)?;
            let t = Target { user: &m.user, port: m.ssh_port, key: &key };
            let linux = linuxapps::catalog();
            let linux_names: HashSet<String> = linux.iter().map(|a| a.name.to_lowercase()).collect();
            let mac = sync(&t, name, &linux_names)?;
            println!("{} macOS apps in the Linux launcher", mac.len());
            let linux = linuxapps::with_clash_names(linux, &mac);
            linuxapps::sync(&t, &linux)?;
            let _ = wsm_core::ssh::exec(&t, &[linuxapps::spotlight_script()]);
            println!("{} Linux apps in macOS (~/Applications/Linux, the Dock's Linux folder, Spotlight)", linux.len());
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_output_and_entries() {
        let out = "com.apple.Safari\tSafari\t/Applications/Safari.app\t51234\ncom.apple.ActivityMonitor\tActivity Monitor\t/System/Applications/Utilities/Activity Monitor.app\t0\ncom.apple.Safari\tSafari\t/x\t1\nbad line\n";
        let a = parse_scan(out);
        assert_eq!(a.len(), 2);
        assert_eq!((a[1].name.as_str(), a[1].icon_size), ("Activity Monitor", 0));
        assert_eq!(window_class("System Settings"), "wsm.macos.system-settings");
        assert_eq!(exec_arg("/A $b \"c\" 50%"), "\"/A \\$b \\\"c\\\" 50%%\"");
        let e = desktop_entry(&a[1], "Activity Monitor", None, "/usr/bin/wsm", "default");
        assert!(e.contains("Exec=\"/usr/bin/wsm\" -n \"default\" open-app \"/System/Applications/Utilities/Activity Monitor.app\"\n"));
        assert!(e.contains("StartupWMClass=wsm.macos.activity-monitor\n") && !e.contains("Icon="));
        let mut p = a[0].clone();
        p.mimes = vec!["application/pdf".into()];
        let e = desktop_entry(&p, "Preview", None, "/usr/bin/wsm", "default");
        assert!(e.contains("open-app \"/Applications/Safari.app\" %F\n") && e.contains("MimeType=application/pdf;\n"));
    }

    #[test]
    fn scan_script_is_valid_sh() {
        assert!(std::process::Command::new("sh").args(["-n", "-c", SCAN]).status().unwrap().success());
    }
}
