# Roadmap and known gaps

"Not run" means implemented but never measured on real hardware. Upstream's Windows measurements are in
[RESULTS.md](../RESULTS.md).

## Linux: shared session

Done: two modes, the shared app list, shared folders, Open With both ways, clipboard (text, images,
files), sound, notifications, Linux tray icons in macOS, settings sync, one login, screen size,
Ctrl/Cmd swap. See [SESSION.md](SESSION.md).

To prove on a real Hyprland + macOS guest (the Linux side is tested; the macOS-side scripts are
syntax-checked only):
- stand-in apps with document types and URL schemes (`on open`, `on open location`, lsregister);
- the JXA pasteboard watcher (images, files); the WSM Bridge's tray and window list inside a real
  guest (they pass on a macOS CI runner against a fake host);
- input-source switching (Text Input Sources from JXA), appearance and wallpaper via System Events;
- the Finder sidebar entry (`sfltool`) and WebDAV mounts at `~/Linux`;
- notification banners as separate windows (owner names on Tahoe).

Next:
- Linux app menus in the macOS menu bar (dbusmenu/global menu → the stand-in's menu bar).
- Tray: checkmark/radio entries, menu icons, icon updates pushed (D-Bus signals) instead of polled.
- Drag and drop between macOS windows and Linux windows.
- macOS notifications as native Linux notifications (notify-send) instead of banner windows.
- Language/locale sync (needs a macOS logout to apply).
- Change the desktop size live, without a cold boot.

## Linux: graphics

- Paravirtual GPU on Linux: upstream reims-vgpu is integrated (`wsm create --gpu`). Next: validate on
  real NVIDIA/AMD hosts, present frames to coherence windows without the VNC read-back (dma-buf
  export from the device to Wayland), and save GPU instances to disk once the device can migrate (they pause in memory today).
- AMD passthrough works for supported cards; showing its picture in a Hyprland window needs a frame
  capture path macOS guests don't have.

## Lite base (headless)
- A `wsm` command to install the Command Line Tools and Homebrew (today: manual steps).
- Wire `local.sh` earlier, or hold the SSH-ready marker until it has run (the first `exec` right after
  boot can race the CLT links).
- The guest does not power off by itself on `wsm stop --shutdown` (60 s timeout fallback).
- A working serial login and `id`/group list (needs a membership service BaseSystem lacks); sudo is
  replaced by `wsm exec --root`.
- `shasum`, `top`, `uptime` (missing Perl modules / dyld cache libraries).
- Ship the tools-pack build as a script.

## Windows (upstream)
- Not run: Intel CPU hosts (the Intel OpenCore image exists), 1 h idle, 20-cycle suspend A/B, 30 min
  GUI soak, Finder drag, two GPU instances.
- GPU instances that can be suspended (the paravirtual GPU blocks migration).
- 60 fps presentation and smoother window dragging (30-45 fps, ~12 Hz drag in v0.1).
- Upstream the six QEMU WHPX patches (`src/patches/`) and the AMD OpenCore notes.

## Everywhere
- Newer macOS: Tahoe 26.x is the last Intel release, so the base cannot go further.
- Detached jobs that survive a cold boot (launchd-managed jobs) and a `wsm jobs --log` reader.

## Not planned
- Bundling any Apple software, installer or base image.
