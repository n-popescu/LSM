//! The WSM Bridge: a small native macOS app (macos/bridge, built and tested on a macOS CI runner,
//! committed as packaging/macos/WSM-Bridge.zip) that wsm installs in the guest at
//! `~/Applications/WSM Bridge.app`. It lists macOS's windows for coherence (`wsmbridge windows`) and
//! shows Linux windows as real macOS windows (`wsmbridge view`), in place of the JXA poller and Safari.
use anyhow::{Context, Result};
use std::io::Write;
use std::process::Stdio;
use wsm_core::ssh::{self, Target};

const ZIP: &[u8] = include_bytes!("../../../packaging/macos/WSM-Bridge.zip");
const HASH: &str = include_str!("../../../packaging/macos/WSM-Bridge.source-hash");

/// Where it lives in the guest (shell-quoted).
pub const APP: &str = "\"$HOME/Applications/WSM Bridge.app\"";

pub fn version() -> &'static str { HASH.trim() }

/// The shell that installs the zip on stdin when the guest's copy is missing or another version.
pub fn install_script(version: &str) -> String {
    format!(r#"set -e
app={APP}
if [ "$(cat "$app/Contents/Resources/version" 2>/dev/null)" = "{version}" ]; then cat >/dev/null; echo "bridge {version} already installed"; exit 0; fi
mkdir -p ~/.wsm ~/Applications
cat > ~/.wsm/WSM-Bridge.zip
rm -rf "$app"
ditto -x -k ~/.wsm/WSM-Bridge.zip ~/Applications
xattr -dr com.apple.quarantine "$app" 2>/dev/null || true
rm -f ~/.wsm/WSM-Bridge.zip
echo "bridge {version} installed"
"#)
}

/// Install or update the bridge in the guest. Cheap when it is current (one round trip). True when
/// this call installed it (programs already running in the guest still use the old way).
pub fn ensure(t: &Target) -> Result<bool> {
    let mut c = ssh::command(t, None);
    c.arg(install_script(version())).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut ch = c.spawn().context("running ssh")?;
    // A current install exits without reading; a broken pipe then is fine.
    if let Some(mut i) = ch.stdin.take() { let _ = i.write_all(ZIP); }
    let o = ch.wait_with_output()?;
    anyhow::ensure!(o.status.success(), "installing the WSM Bridge: {}", String::from_utf8_lossy(&o.stderr).trim());
    let out = String::from_utf8_lossy(&o.stdout).trim().to_string();
    log::info!("bridge: {out}");
    Ok(out.ends_with(" installed"))
}

/// Open a Linux window's stream as a native macOS window; falls back to Safari without the bridge.
pub fn view_command(url: &str, title: &str) -> String {
    let (u, t) = (crate::linuxapps::sq(url), crate::linuxapps::sq(title));
    let native = crate::linuxapps::gui_open(&format!("-n -a {APP} --args view --url {u} --title {t}"));
    let safari = crate::linuxapps::gui_open(&format!("-a Safari {u}"));
    format!("if [ -x {APP}/Contents/MacOS/wsmbridge ]; then {native}; else {safari}; fi")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_zip_matches_its_hash() {
        assert_eq!(&ZIP[..2], b"PK");
        assert_eq!(version().len(), 16);
        let s = install_script(version());
        assert!(s.contains(version()) && s.contains("ditto -x -k"));
    }

    #[test]
    fn view_falls_back_to_safari() {
        let c = view_command("http://10.0.2.2:5/t/", "Discord (Linux)");
        assert!(c.contains("--args view --url 'http://10.0.2.2:5/t/' --title 'Discord (Linux)'"));
        assert!(c.contains("-a Safari"));
    }
}
