# Changelog

## Unreleased (Linux fork)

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
