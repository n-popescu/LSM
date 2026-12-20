# Changelog

## Unreleased (Linux fork)

### WSM Bridge: a native macOS helper app
- `macos/bridge`: a Swift app built (universal, ad-hoc signed) and tested on a macOS CI runner, committed
  as `packaging/macos/WSM-Bridge.zip`, embedded in `wsm` and installed or updated in the guest by the
  session agent and `wsm linux-window`.
- Linux mode's window list comes from `wsmbridge windows` (CoreGraphics, 16 ms, one SSH stream)
  instead of a JXA script polled every 50 ms; the JXA script stays as the fallback.
- `wsm linux-window` shows the Linux window as a real macOS window instead of a Safari tab: its own
  title, Mission Control, Cmd-Tab; resizing or closing it resizes or closes the Linux window.
- `wsm doctor` checks the guest's bridge version.
- Linux tray icons are separate macOS menu bar items with their real icons and menus (`wsmbridge tray`,
  served by the app bridge as `tray/list` + `trayicon/<id>` PNGs), instead of one text "Linux" menu.
- wsm-coherence restarts onto the bridge's window list as soon as the bridge is first installed.
- `macos/bridge/fetch-ci-build.sh` puts CI's build of a commit into `packaging/macos`.

### One session for both modes
- `wsm session exit` lists the Linux apps a logout would close and asks first (a prompt on a terminal;
  from a key bind, a notification and a second press within 10 s; `--force` skips it). Switching modes
  never closes anything.

### Paravirtual GPU on Linux (Metal in macOS on the host's GPU)
- `wsm create --gpu` on Linux runs upstream reims-vgpu: macOS gets the `reims-graphics-pci` device and
  its Metal driver; the host runs the work on its GPU through Vulkan (NVIDIA, AMD, Intel).
- `packaging/arch/reims/build.sh` (installed as `/usr/share/wsm/reims/build.sh`) builds a pinned
  reims-vgpu commit's QEMU, with wsm's VNC refresh patch, into `~/.local/share/wsm/runtime/reims`.
- The instance's OpenCore image gets reims-vgpu's guest kexts (`Kernel > Add`); guest RAM is a
  preallocated shared memfd, with 1 GiB below 4 GiB for the device's BAR; headless device, with the
  desktop on the VNC socket so coherence and both session modes work unchanged (`gpu_window = true`
  also opens the device's own Vulkan window).
- No 4 GiB RAM cap on Linux; GPU instances size RAM, vCPUs and resolution like desktop instances.
- `wsm doctor`: kernel 7.2+, `/dev/udmabuf`, Vulkan devices, `vm.max_map_count` on NVIDIA, the build;
  for a running GPU instance, the guest's macOS version (26.4+) and whether the driver loaded.
- Package: udmabuf loaded at boot, `/dev/udmabuf` for the `kvm` group.
- Suspend for GPU and passthrough instances: a pause in memory (vCPUs frozen, GPU state kept,
  instant resume) for `wsm stop`, idle and the session's `on_exit`; status `paused`.
  `gpu_suspend = "shutdown"` restores the old behaviour.
- Shutdowns go through the macOS login window, which saves the open apps and windows; macOS is set to
  reopen them at login, so a cold boot brings the session back.

### Linux and Arch support
- KVM host support: Unix sockets for the daemon, QMP, serial and migration; the distribution's QEMU,
  OVMF and OpenCore templates; sshfs for `wsm mount`. Arch `PKGBUILD`, systemd user unit, modprobe
  config, shell completions.
- `wsm doctor` checks for Linux hosts (KVM, `ignore_msrs`, QEMU version and features, GPUs and VFIO).

### Desktop on Hyprland
- `wsm gui start` puts the macOS desktop (QEMU GTK window, monitor refresh rate) on its own
  workspace; `wsm gui stop` parks it on a hidden special workspace. Two-way clipboard (`wsm clip`).
- `wsm gui apps`: each macOS window becomes its own Wayland window (`wsm-coherence`).
- `wsm linux-window`: a Linux window streamed into macOS, with keyboard input sent back.
- GPU passthrough (`wsm create --passthrough`) for AMD cards macOS supports.

### Performance
- Release builds at `opt-level = 3`; qcow2 L2 cache; splice-based suspend/resume streams.
- vCPUs pinned one per physical core, QEMU's other threads on the remaining cores; desktop instances
  default to cores minus 2 vCPUs and 6 GiB on 16 GiB hosts; `+invtsc` for instances that can't suspend.
- `wsm tune`: turns off the macOS UI effects that cost most without a GPU.
- A patched QEMU build (`packaging/arch/qemu-wsm`) lifts the ~33 fps VNC cap for per-app windows
  (measured 33 -> 142-167 fps).

### Two-mode desktop session (Linux/Hyprland)
- `wsm mode`: switch one Hyprland session between Linux mode (macOS windows as Hyprland windows) and
  macOS mode (the macOS desktop on the bottom layer, the bar hidden, Super passed to macOS as Command,
  Linux windows floating on top at native speed); Super+Ctrl+M toggles.
- Linux applications in macOS: stand-in apps in `~/Applications/Linux` and a Dock folder; they launch,
  raise and close the Linux apps through a loopback bridge, and show running Linux apps in the Dock.
- One app list for both systems: every macOS app gets a desktop entry with its icon (Linux launchers,
  Waybar taskbar icons via `StartupWMClass`), opened with `wsm open-app`; Linux apps are in Spotlight
  and Launchpad/Apps. `wsm apps` refreshes both. `wsm tune` no longer turns Spotlight indexing off.
- "macOS (wsm)" login session (`wsm session start`), `wsm session exit`, launcher key for macOS's Apps.
- `~/.config/wsm/config.toml`: display backend, background mode, session settings.
- `display = auto` uses the viewer (VM independent of the compositor) with the patched QEMU;
  `wsm gui start` shows the viewer through wsm-coherence instead of TigerVNC.
- `wsm background always|on-demand|off`.
- `wsm doctor`: display backend (GTK windows die with the compositor), session agent, config errors.

### Shared system (Linux/Hyprland)
- Shared folders: the XDG user folders (Desktop, Documents, Downloads, Music, Pictures, Videos) in
  macOS at `~/Linux`, in Finder's sidebar; the macOS home mounted at `~/wsm/<instance>` and bookmarked
  in GTK file managers. Paths are translated between the systems.
- Open With across systems: macOS apps declare their document types as MIME types in their desktop
  entries (`wsm open-app APP FILES...`); Linux stand-ins declare their file types and URL schemes in
  macOS and open files through the bridge (in place when shared, copied otherwise).
- Clipboard: images and files as well as text, event-driven on both sides (`wl-paste --watch`, a
  pasteboard watcher in macOS).
- Sound: a USB audio device on PipeWire, PulseAudio or ALSA (`audio` in config.toml), unplugged for
  suspend and plugged back in on resume.
- macOS notification banners get their own window in Linux mode, pinned top right without focus.
- Linux tray icons (StatusNotifierItem and their dbusmenu menus) in a "Linux" menu of the macOS menu
  bar (experimental; `tray`).
- macOS follows Linux's dark/light mode, time zone and keyboard layout, optionally the wallpaper
  (`sync_settings`, `sync_wallpaper`).
- One login: macOS logs itself in on every instance and never locks or sleeps on its own.
- `wsm resolution [WxH|auto]`, and a doctor warning when the desktop size doesn't match the monitor.
- `swap_ctrl_cmd`: Ctrl acts as Command in macOS windows in Linux mode.
- `wsm doctor`: sound backend, desktop size.
- Documentation rewritten around the shared session.

### Instances
- `wsm snapshot save|list|restore|delete`: qcow2 snapshots of a stopped or suspended instance's
  disks and UEFI variables.
- The guest clock is set again after the host wakes from sleep (or its clock is stepped).

### Diagnostics
- `wsm doctor` runs `qemu-img check` on stopped instances' disks.
- Logging in every process (`<home>/logs/`), with slow-operation warnings, a stuck-request
  watchdog, per-VM health sampling (vCPU wait, main-thread saturation, swap, PSI), QEMU exit status,
  guest panic detection, and panic backtraces.
- `wsm doctor` rewritten: grouped checks with ok/info/warn/FAIL and fixes, live checks of running
  VMs, recent log problems, `--json`.
- `wsm logs` (any component; follow, level, time and text filters), `wsm report` (diagnostics bundle).
- CI on Linux (with a QEMU suspend/resume smoke test), Arch (`makepkg`) and Windows.
