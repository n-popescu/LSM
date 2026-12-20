//! Disk snapshots: `wsm snapshot save|list|restore|delete`.
//!
//! Internal qcow2 snapshots of the instance's own overlay (`disk.qcow2`, and `data.qcow2` for lite
//! instances), taken with `qemu-img snapshot` while QEMU is not running, plus a copy of the UEFI
//! variables (boot entries, NVRAM) in `snapshots/<tag>.vars`. The base image is never touched.
//!
//! A suspended instance keeps its saved state across `save` (the active disk layer is unchanged, so
//! the state still matches it) but loses it on `restore`, which rewinds the disk under it.
use anyhow::{Context, Result, bail};
use log::{info, warn};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use wsm_core::paths::InstanceDirs;
use wsm_core::provider;
use wsm_core::timed;

use crate::manager::{Manager, StateMeta, acquire, mtime_ns};

fn vars_copy(d: &InstanceDirs, tag: &str) -> PathBuf { d.root.join("snapshots").join(format!("{tag}.vars")) }

/// Letters, digits, `.`, `_`, `-`; no leading dot; at most 64 characters.
pub fn valid_tag(tag: &str) -> bool {
    !tag.is_empty() && tag.len() <= 64 && !tag.starts_with('.')
        && tag.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The disks a snapshot covers: the overlay, and the data overlay when the instance has one.
fn disks(d: &InstanceDirs) -> Vec<PathBuf> {
    [d.disk(), d.data_disk()].into_iter().filter(|p| p.exists()).collect()
}

/// `(name, unix seconds)` of each internal snapshot in `qemu-img info` JSON.
pub fn parse_snapshots(info: &Value) -> Vec<(String, u64)> {
    info["snapshots"].as_array().map(|a| a.iter().filter_map(|s| {
        Some((s["name"].as_str()?.to_string(), s["date-sec"].as_u64().unwrap_or(0)))
    }).collect()).unwrap_or_default()
}

impl Manager {
    fn qemu_img(&self, args: &[&str], disk: &Path) -> Result<std::process::Output> {
        let mut c = Command::new(self.rt.qemu_img());
        c.args(args).arg(disk);
        let o = wsm_core::ssh::hidden(&mut c).output().context("running qemu-img")?;
        if !o.status.success() {
            bail!("qemu-img {} {}: {}", args.join(" "), disk.display(), String::from_utf8_lossy(&o.stderr).trim());
        }
        Ok(o)
    }

    fn snapshots_of(&self, disk: &Path) -> Result<Vec<(String, u64)>> {
        let o = self.qemu_img(&["info", "--output=json", "-U"], disk)?;
        Ok(parse_snapshots(&serde_json::from_slice(&o.stdout).context("qemu-img info output")?))
    }

    /// The saved state of a suspended instance matched the disk file's size and mtime; a snapshot
    /// operation rewrites qcow2 metadata (not guest data), so record the new values.
    fn refresh_state_meta(&self, d: &InstanceDirs) {
        let Ok(s) = std::fs::read_to_string(d.state_meta()) else { return };
        let Ok(mut meta) = serde_json::from_str::<StateMeta>(&s) else { return };
        meta.disk_len = std::fs::metadata(d.disk()).map(|x| x.len()).unwrap_or(0);
        meta.disk_mtime_ns = mtime_ns(&d.disk());
        match serde_json::to_string(&meta) {
            Ok(j) => if let Err(e) = std::fs::write(d.state_meta(), j) { warn!("snapshot: could not update state.json: {e}"); },
            Err(e) => warn!("snapshot: {e}"),
        }
    }

    pub fn snapshot(&self, name: &str, action: &str, tag: &str) -> Result<Value> {
        let l = self.lock(name);
        let _g = acquire(&l, name, "snapshot");
        let (_, d) = self.load(name)?;
        if action == "list" {
            let disk = d.disk();
            let list = self.snapshots_of(&disk)?;
            return Ok(json!(list.iter().map(|(n, t)| json!({
                "tag": n, "unix": t, "vars": vars_copy(&d, n).exists(),
            })).collect::<Vec<_>>()));
        }
        if !valid_tag(tag) { bail!("snapshot name '{tag}': use letters, digits, '.', '_' or '-' (at most 64)"); }
        if provider::running_pid(&d).is_some() {
            bail!("instance is running; `wsm stop` (suspend) or `wsm stop --shutdown` first");
        }
        let existing = self.snapshots_of(&d.disk())?;
        let exists = existing.iter().any(|(n, _)| n == tag);
        let suspended = d.state().exists();
        let t = timed!(30_000, "snapshot {action} '{name}' {tag}");
        let r = match action {
            "save" => {
                if exists { bail!("snapshot '{tag}' already exists (`wsm snapshot delete {tag}` first)"); }
                let mut done: Vec<PathBuf> = Vec::new();
                for disk in disks(&d) {
                    if let Err(e) = self.qemu_img(&["snapshot", "-c", tag], &disk) {
                        // All or nothing: take back what was already created.
                        for p in &done { let _ = self.qemu_img(&["snapshot", "-d", tag], p); }
                        return Err(e);
                    }
                    done.push(disk);
                }
                std::fs::create_dir_all(d.root.join("snapshots"))?;
                std::fs::copy(d.vars(), vars_copy(&d, tag)).context("copying the UEFI variables")?;
                if suspended { self.refresh_state_meta(&d); }
                info!("snapshot '{name}': saved '{tag}' ({} disk(s){})", done.len(), if suspended { ", suspended state kept" } else { "" });
                json!({"tag": tag, "disks": done.len(), "kept_state": suspended})
            }
            "restore" => {
                if !exists { bail!("no snapshot '{tag}' (wsm snapshot list)"); }
                for disk in disks(&d) {
                    if self.snapshots_of(&disk)?.iter().any(|(n, _)| n == tag) {
                        self.qemu_img(&["snapshot", "-a", tag], &disk)?;
                    } else {
                        warn!("snapshot '{name}': {} has no snapshot '{tag}'; left as it is", disk.display());
                    }
                }
                let vars = vars_copy(&d, tag);
                if vars.exists() { std::fs::copy(&vars, d.vars()).context("restoring the UEFI variables")?; }
                if suspended { warn!("snapshot '{name}': discarding the saved state, it belongs to the disk before the restore"); }
                self.drop_state(&d);
                info!("snapshot '{name}': restored '{tag}'");
                json!({"tag": tag, "dropped_state": suspended})
            }
            "delete" => {
                if !exists { bail!("no snapshot '{tag}' (wsm snapshot list)"); }
                for disk in disks(&d) {
                    if self.snapshots_of(&disk)?.iter().any(|(n, _)| n == tag) {
                        self.qemu_img(&["snapshot", "-d", tag], &disk)?;
                    }
                }
                let _ = std::fs::remove_file(vars_copy(&d, tag));
                if suspended { self.refresh_state_meta(&d); }
                info!("snapshot '{name}': deleted '{tag}'");
                json!({"tag": tag})
            }
            other => bail!("unknown snapshot action {other}"),
        };
        t.finish();
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags() {
        for ok in ["before-update", "v1.2", "a_b", "X"] { assert!(valid_tag(ok), "{ok}"); }
        for bad in ["", ".hidden", "a b", "a/b", "ä", &"x".repeat(65)] { assert!(!valid_tag(bad), "{bad}"); }
    }

    #[test]
    fn parses_qemu_img_info() {
        let v: Value = serde_json::from_str(r#"{"format":"qcow2","snapshots":[
            {"id":"1","name":"clean","vm-state-size":0,"date-sec":1700000000,"date-nsec":0},
            {"id":"2","name":"after-brew","vm-state-size":0,"date-sec":1700000100,"date-nsec":5}]}"#).unwrap();
        assert_eq!(parse_snapshots(&v), vec![("clean".into(), 1700000000), ("after-brew".into(), 1700000100)]);
        assert!(parse_snapshots(&serde_json::json!({"format":"qcow2"})).is_empty());
    }
}
