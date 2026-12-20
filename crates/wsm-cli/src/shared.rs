//! The same files on both sides.
//!
//! * Linux -> macOS: your XDG user folders (Desktop, Documents, Downloads, Music, Pictures, Videos)
//!   are served by wsmd over WebDAV and mounted in the guest under `~/Linux/<folder>`, which is added
//!   to Finder's sidebar. Not the whole home: dotfiles (keys, tokens) stay out of the VM.
//! * macOS -> Linux: the guest home is mounted with sshfs at `~/wsm/<instance>` and bookmarked for
//!   GTK file managers (Nautilus, Thunar, Nemo, Caja, the GTK file chooser) as "macOS".
//!
//! `Paths` translates between the two, so a file opened across systems is the same file, not a copy.
use crate::linuxapps::sq;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use wsm_core::ssh::Target;

/// One shared folder: the host directory and its name under the guest's `~/Linux`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Share { pub host: PathBuf, pub label: String }

/// Path translation, saved per instance (`shares.json`) for `wsm open-app` and the bridge.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Paths {
    pub guest_home: String,
    pub shares: Vec<Share>,
    /// Where the guest home is mounted on the host, if it is.
    pub mac_home: Option<PathBuf>,
}

impl Paths {
    pub fn host_to_guest(&self, p: &Path) -> Option<String> {
        for s in &self.shares {
            if let Ok(rel) = p.strip_prefix(&s.host) {
                let rel = rel.to_string_lossy();
                return Some(if rel.is_empty() { format!("{}/Linux/{}", self.guest_home, s.label) } else { format!("{}/Linux/{}/{rel}", self.guest_home, s.label) });
            }
        }
        if let Some(m) = &self.mac_home && let Ok(rel) = p.strip_prefix(m) {
            return Some(format!("{}/{}", self.guest_home, rel.to_string_lossy()).trim_end_matches('/').to_string());
        }
        None
    }

    pub fn guest_to_host(&self, p: &str) -> Option<PathBuf> {
        let linux = format!("{}/Linux/", self.guest_home);
        if let Some(rest) = p.strip_prefix(&linux) {
            let (label, rel) = rest.split_once('/').unwrap_or((rest, ""));
            let s = self.shares.iter().find(|s| s.label == label)?;
            return Some(if rel.is_empty() { s.host.clone() } else { s.host.join(rel) });
        }
        let home = format!("{}/", self.guest_home);
        if let (Some(m), Some(rel)) = (&self.mac_home, p.strip_prefix(&home)) { return Some(m.join(rel)); }
        None
    }

    fn file(d: &wsm_core::paths::InstanceDirs) -> PathBuf { d.root.join("shares.json") }

    pub fn load(name: &str) -> Paths {
        let Ok(home) = wsm_core::paths::home() else { return Paths::default() };
        std::fs::read_to_string(Self::file(&wsm_core::paths::InstanceDirs::new(&home, name)))
            .ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    fn save(&self, name: &str) -> Result<()> {
        let d = wsm_core::paths::InstanceDirs::new(&wsm_core::paths::home()?, name);
        std::fs::write(Self::file(&d), serde_json::to_string_pretty(self)?)?;
        Ok(())
    }
}

/// `$HOME/.config/user-dirs.dirs` (`XDG_DOCUMENTS_DIR="$HOME/Documents"`), else the usual English
/// names; only folders that exist and are not the home itself.
pub fn user_dirs() -> Vec<Share> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return Vec::new() };
    let cfg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
    let text = std::fs::read_to_string(cfg.join("user-dirs.dirs")).unwrap_or_default();
    let keys = [("DESKTOP", "Desktop"), ("DOCUMENTS", "Documents"), ("DOWNLOAD", "Downloads"), ("MUSIC", "Music"), ("PICTURES", "Pictures"), ("VIDEOS", "Videos")];
    let mut out: Vec<Share> = Vec::new();
    for (k, default) in keys {
        let v = text.lines().find_map(|l| l.trim().strip_prefix(&format!("XDG_{k}_DIR="))).map(|v| v.trim_matches('"').replace("$HOME", &home.to_string_lossy()));
        let dir = v.map(PathBuf::from).unwrap_or_else(|| home.join(default));
        if dir.is_dir() && dir != home && !out.iter().any(|s| s.host == dir) {
            // The guest sees English names (Finder localises its own folders, not these).
            out.push(Share { host: dir, label: default.to_string() });
        }
    }
    out
}

/// Guest script: mount one WebDAV share at `~/Linux/<label>` unless it is already mounted.
pub fn mount_script(label: &str, url: &str) -> String {
    format!(r#"d="$HOME/Linux/"{l}; mkdir -p "$d"
if ! mount | grep -qF " on $d ("; then
  nohup /sbin/mount_webdav -v {l} {u} "$d" >/dev/null 2>&1 </dev/null &
  i=0; while [ $i -lt 75 ] && ! mount | grep -qF " on $d ("; do sleep 0.2; i=$((i+1)); done
fi
mount | grep -qF " on $d (" && echo "mounted "{l} || echo "failed "{l}
"#, l = sq(label), u = sq(url))
}

/// Finder sidebar entry for `~/Linux` (sfltool exists from macOS 13; harmless where it doesn't).
pub fn sidebar_script() -> String {
    r#"if command -v sfltool >/dev/null 2>&1 && ! sfltool dump-storage ~/Library/Application\ Support/com.apple.sharedfilelist/com.apple.LSSharedFileList.ApplicationRecentDocuments 2>/dev/null | grep -q x; then :; fi
sfltool add-item com.apple.LSSharedFileList.FavoriteItems "file://$HOME/Linux/" >/dev/null 2>&1 || true
"#.into()
}

/// Add `uri name` to the GTK bookmarks once.
pub fn gtk_bookmark(uri: &str, name: &str) -> Result<()> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME")?);
    let f = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config")).join("gtk-3.0").join("bookmarks");
    let text = std::fs::read_to_string(&f).unwrap_or_default();
    if text.lines().any(|l| l.split_whitespace().next() == Some(uri)) { return Ok(()); }
    if let Some(d) = f.parent() { std::fs::create_dir_all(d)?; }
    let mut t = text;
    if !t.is_empty() && !t.ends_with('\n') { t.push('\n'); }
    t.push_str(&format!("{uri} {name}\n"));
    std::fs::write(&f, t)?;
    Ok(())
}

/// Percent-encode a path for a file:// URI.
pub fn file_uri(p: &Path) -> String {
    let mut o = String::from("file://");
    for b in p.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) { o.push(b as char); } else { o.push_str(&format!("%{b:02X}")); }
    }
    o
}

/// Share the user folders into the guest and mount the guest home on the host. Saves the mapping.
pub fn setup(name: &str, t: &Target) -> Result<Paths> {
    let t0 = std::time::Instant::now();
    let guest_home = wsm_core::ssh::exec(t, &["printf %s \"$HOME\"".into()]).map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .ok().filter(|h| h.starts_with('/')).unwrap_or_else(|| format!("/Users/{}", t.user));
    let mut paths = Paths { guest_home, ..Default::default() };
    let mut script = String::new();
    for s in user_dirs() {
        match crate::rpc("share", name, serde_json::json!({"folder": s.host.display().to_string()})) {
            Ok(r) => if let Some(url) = r["url"].as_str() { script.push_str(&mount_script(&s.label, url)); paths.shares.push(s); },
            Err(e) => log::warn!("shared folders: serving {}: {e:#}", s.host.display()),
        }
    }
    if !script.is_empty() {
        script.push_str(&sidebar_script());
        match wsm_core::ssh::exec(t, &[script]) {
            Ok(o) => {
                let out = String::from_utf8_lossy(&o.stdout);
                for l in out.lines().filter(|l| l.starts_with("failed ")) { log::warn!("shared folders: mount_webdav {l}"); }
                log::info!("shared folders: {} Linux folders in macOS ~/Linux", out.lines().filter(|l| l.starts_with("mounted ")).count());
            }
            Err(e) => log::warn!("shared folders: {e:#}"),
        }
    }
    // The guest home on the host (sshfs), for the file manager and for opening macOS files in Linux apps.
    if wsm_core::hostinfo::which("sshfs").is_some() {
        let mnt = crate::default_mountpoint(name)?;
        let mounted = std::fs::read_to_string("/proc/mounts").is_ok_and(|m| m.lines().any(|l| l.split_whitespace().nth(1) == Some(&mnt.to_string_lossy())));
        if mounted || crate::unix_mount_quiet(name, &mnt).is_ok() {
            let _ = gtk_bookmark(&file_uri(&mnt), "macOS");
            paths.mac_home = Some(mnt);
        }
    } else {
        log::info!("shared folders: no sshfs, so the macOS home is not mounted on Linux (sudo pacman -S sshfs)");
    }
    paths.save(name)?;
    log::info!("shared folders ready in {:.1}s", t0.elapsed().as_secs_f64());
    Ok(paths)
}

// ------------------------------------------------------------------------------------- MIME types

/// The host's freedesktop MIME database: extension <-> type (`/usr/share/mime/globs2`).
#[derive(Default)]
pub struct Mime { by_ext: HashMap<String, String>, by_type: HashMap<String, BTreeSet<String>> }

impl Mime {
    pub fn load() -> Mime {
        let mut m = Mime::default();
        let dirs = std::env::var("XDG_DATA_DIRS").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/usr/local/share:/usr/share".into());
        for d in dirs.split(':') {
            if let Ok(t) = std::fs::read_to_string(Path::new(d).join("mime/globs2")) { m.add(&t); }
        }
        m
    }

    pub fn add(&mut self, globs2: &str) {
        for l in globs2.lines().filter(|l| !l.starts_with('#')) {
            let mut p = l.splitn(4, ':');
            let (_, ty, glob) = (p.next(), p.next(), p.next());
            let (Some(ty), Some(glob)) = (ty, glob) else { continue };
            let Some(ext) = glob.strip_prefix("*.") else { continue };
            if ext.contains(['*', '?', '[']) { continue; }
            let ext = ext.to_lowercase();
            self.by_ext.entry(ext.clone()).or_insert_with(|| ty.to_string());
            self.by_type.entry(ty.to_string()).or_default().insert(ext);
        }
    }

    pub fn type_of(&self, ext: &str) -> Option<&str> { self.by_ext.get(&ext.to_lowercase()).map(String::as_str) }
    pub fn exts_of(&self, ty: &str) -> Vec<String> { self.by_type.get(ty).map(|s| s.iter().cloned().collect()).unwrap_or_default() }
}

/// The host's MIME database, read once.
pub fn mime() -> &'static Mime {
    static M: std::sync::OnceLock<Mime> = std::sync::OnceLock::new();
    M.get_or_init(Mime::load)
}

/// macOS Uniform Type Identifiers that mean one MIME type (the common ones apps declare).
pub fn uti_mime(uti: &str) -> Option<&'static str> {
    Some(match uti {
        "public.jpeg" => "image/jpeg", "public.png" => "image/png", "com.compuserve.gif" => "image/gif",
        "public.tiff" => "image/tiff", "public.heic" => "image/heic", "org.webmproject.webp" => "image/webp",
        "com.microsoft.bmp" => "image/bmp", "public.svg-image" => "image/svg+xml",
        "com.adobe.pdf" => "application/pdf", "public.plain-text" | "public.text" | "public.utf8-plain-text" => "text/plain",
        "public.html" => "text/html", "public.rtf" => "text/rtf", "public.comma-separated-values-text" => "text/csv",
        "public.json" => "application/json", "public.xml" => "application/xml", "net.daringfireball.markdown" => "text/markdown",
        "public.mp3" => "audio/mpeg", "public.mpeg-4-audio" | "com.apple.m4a-audio" => "audio/mp4", "com.microsoft.waveform-audio" => "audio/x-wav",
        "public.aiff-audio" => "audio/x-aiff", "org.xiph.flac" => "audio/flac",
        "public.mpeg-4" => "video/mp4", "com.apple.quicktime-movie" => "video/quicktime", "public.avi" => "video/x-msvideo",
        "public.zip-archive" => "application/zip", "org.openxmlformats.wordprocessingml.document" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "org.openxmlformats.spreadsheetml.sheet" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "org.openxmlformats.presentationml.presentation" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "com.microsoft.word.doc" => "application/msword", "com.microsoft.excel.xls" => "application/vnd.ms-excel",
        "com.apple.iwork.pages.sffpages" | "com.apple.iwork.pages.pages" => "application/vnd.apple.pages",
        "com.apple.iwork.numbers.sffnumbers" | "com.apple.iwork.numbers.numbers" => "application/vnd.apple.numbers",
        "com.apple.iwork.keynote.sffkey" | "com.apple.iwork.keynote.key" => "application/vnd.apple.keynote",
        _ => return None,
    })
}

/// MIME types a macOS app opens, from its `CFBundleDocumentTypes` (as `plutil -convert json`).
pub fn doc_mimes(doc_types: &serde_json::Value, mime: &Mime) -> Vec<String> {
    let mut out = BTreeSet::new();
    for d in doc_types.as_array().into_iter().flatten() {
        if d["CFBundleTypeRole"].as_str() == Some("None") { continue; }
        for e in d["CFBundleTypeExtensions"].as_array().into_iter().flatten().filter_map(|e| e.as_str()) {
            if e != "*" && let Some(t) = mime.type_of(e) { out.insert(t.to_string()); }
        }
        for u in d["LSItemContentTypes"].as_array().into_iter().flatten().filter_map(|u| u.as_str()) {
            if let Some(t) = uti_mime(u) { out.insert(t.to_string()); }
        }
        for m in d["CFBundleTypeMIMETypes"].as_array().into_iter().flatten().filter_map(|m| m.as_str()) { out.insert(m.to_string()); }
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> Paths {
        Paths { guest_home: "/Users/dev".into(), mac_home: Some("/home/n/wsm/mac".into()),
            shares: vec![Share { host: "/home/n/Documents".into(), label: "Documents".into() }, Share { host: "/home/n/Téléchargements".into(), label: "Downloads".into() }] }
    }

    #[test]
    fn translates_both_ways() {
        let p = paths();
        assert_eq!(p.host_to_guest(Path::new("/home/n/Documents/a b.txt")).as_deref(), Some("/Users/dev/Linux/Documents/a b.txt"));
        assert_eq!(p.host_to_guest(Path::new("/home/n/Téléchargements")).as_deref(), Some("/Users/dev/Linux/Downloads"));
        assert_eq!(p.host_to_guest(Path::new("/home/n/wsm/mac/Desktop/x.pages")).as_deref(), Some("/Users/dev/Desktop/x.pages"));
        assert_eq!(p.host_to_guest(Path::new("/etc/passwd")), None);
        assert_eq!(p.guest_to_host("/Users/dev/Linux/Documents/a b.txt"), Some(PathBuf::from("/home/n/Documents/a b.txt")));
        assert_eq!(p.guest_to_host("/Users/dev/Desktop/x.pages"), Some(PathBuf::from("/home/n/wsm/mac/Desktop/x.pages")));
        assert_eq!(p.guest_to_host("/Users/dev/Linux/Nope/x"), None);
        assert_eq!(p.guest_to_host("/Applications/x"), None);
        assert_eq!(file_uri(Path::new("/home/n/wsm/my mac")), "file:///home/n/wsm/my%20mac");
    }

    #[test]
    fn mime_and_document_types() {
        let mut m = Mime::default();
        m.add("# c\n50:image/jpeg:*.jpg\n50:image/jpeg:*.jpeg\n50:text/plain:*.txt\n50:application/x-foo:*.[ch]\n");
        assert_eq!(m.type_of("JPG"), Some("image/jpeg"));
        assert_eq!(m.exts_of("image/jpeg"), vec!["jpeg", "jpg"]);
        let dt: serde_json::Value = serde_json::from_str(r#"[{"CFBundleTypeExtensions":["jpg","*"],"CFBundleTypeRole":"Viewer"},
            {"LSItemContentTypes":["com.adobe.pdf","com.example.unknown"]},{"CFBundleTypeExtensions":["txt"],"CFBundleTypeRole":"None"}]"#).unwrap();
        assert_eq!(doc_mimes(&dt, &m), vec!["application/pdf", "image/jpeg"]);
        assert!(std::process::Command::new("sh").args(["-n", "-c", &(mount_script("Docs 'x'", "http://10.0.2.2:1/t") + &sidebar_script())]).status().unwrap().success());
    }
}
