# The macOS screen on Hyprland: display, performance, GPU passthrough

How the macOS screen gets onto your Hyprland desktop, how fast it can be, and how to give macOS a real
GPU. For using both systems as one machine (two modes, shared apps, files, clipboard, sound...), read
[SESSION.md](SESSION.md) first. This page covers what sits underneath.

You need a **full base** (`wsm base build --iso ...`). The lite base has no desktop.

## Ways to show macOS

| | command | what you get |
|---|---|---|
| Shared session | `wsm mode` (Super+Ctrl+M) | Linux mode / macOS mode: see [SESSION.md](SESSION.md). The everyday way. |
| Desktop on a workspace | `wsm gui start` / `wsm gui stop` | the macOS desktop fullscreen on its own workspace, hidden again with `stop`; macOS keeps running |
| Apps as windows | `wsm gui apps` | each macOS window a Hyprland window (what Linux mode does, without the agent) |
| Linux window in macOS | `wsm linux-window firefox` | one Linux window streamed into a Safari window in macOS |

```sh
sudo pacman -S --needed wl-clipboard          # clipboard (all of them)
wsm create --name mac                         # desktop size taken from your focused monitor
wsm --name mac gui start                      # boots if needed, opens on workspace "macOS"
```

Defaults on Linux:
- **Desktop size** = your monitor's size. Panels above about 6 MP (4K, 5120x1440) get exactly half in
  each direction, which scales a crisp 2:1. Set it at creation (`wsm create --resolution 2560x1440`)
  or later (`wsm resolution auto|WxH`, applied at the next cold boot).
- **RAM** = 6 GiB on hosts with 14 GiB or more (4 GiB otherwise); `--ram` overrides.
- **vCPUs** = physical cores minus 2 (6 on an 8-core Ryzen 7 7800X), each pinned to its own core.
  QEMU's own threads get the other two. `--vcpus` overrides (pinning is skipped when no core is left).
- **macOS UI tuning**: the first `wsm gui start` runs `wsm tune` once. It turns off transparency,
  motion and window animations and disables display sleep; Spotlight stays on so app search works.
  `wsm tune --undo` reverts it.

## Display backends

`display` in `~/.config/wsm/config.toml` decides how the VM's screen reaches the host:

| `display` | how | trade-off |
|---|---|---|
| `viewer` | QEMU serves the screen on a VNC socket in the instance directory; wsm-coherence draws it (the desktop, or one window per macOS window) | the VM survives Hyprland exiting; needs the patched QEMU for more than ~33 fps |
| `gtk` | QEMU's own GTK window, parked on `special:wsm` and moved to a workspace by `wsm gui start` | monitor refresh rate with stock QEMU, but the window, **and the VM with it**, dies when Hyprland exits |
| `auto` (default) | `viewer` when the patched QEMU is installed, else `gtk` when there is a desktop session | |

`wsm doctor` shows which one is in use. With `gtk`, log out with `wsm session exit`, which suspends the
VM first.

Inside a GTK window, the pointer is absolute (a USB tablet: no capture or release key), the keyboard is
grabbed while the pointer is over the window so Cmd shortcuts reach macOS, and closing the window is
disabled so a stray close never kills macOS.

## Frame rate: the patched QEMU

Stock QEMU's VNC server refreshes at most about 33 times a second, which caps the viewer (both session
modes and `wsm gui apps`). A ~30-line patch lifts that cap. It ships with wsm, and this script builds
your installed QEMU version with it:

```sh
sudo pacman -S --needed base-devel meson ninja python glib2 pixman gtk3 libepoxy libslirp
/usr/share/wsm/qemu-wsm/build.sh     # (from a checkout: packaging/arch/qemu-wsm/build.sh)
wsm stop                             # the next start uses it
```

Only `qemu-system-x86_64` is replaced, installed into `~/.local/share/wsm/runtime/qemu/`. Nothing
under `/usr` changes, and `build.sh --uninstall` removes it. wsmd then sets the refresh rate from your
monitor (`WSM_REFRESH_HZ=165` overrides it). With a guest that redraws the full screen non-stop, this
measured **32.8 fps stock and 142-167 fps patched**, through the same client. `wsm doctor` shows which
QEMU you have.

## Linux windows inside macOS without the session (`wsm linux-window`)

```sh
wsm linux-window firefox          # by class, title or address (hyprctl clients)
wsm linux-window --stop
```

The Linux window is captured with Hyprland's toplevel-export protocol and streamed as MJPEG into a
Safari window in macOS (`http://10.0.2.2:<port>/<random token>/`; the server listens on the host's
loopback, and the guest reaches it through QEMU's NAT). Keys typed there go back to the Linux window,
with Cmd mapped to Ctrl. Limits: keyboard only (no mouse), JPEG quality, 30 fps by default (`--fps`).
macOS mode in the shared session is the better way: there, Linux windows are real windows drawn by
Hyprland.

## hyprland.conf

```ini
# The shared session, ready at login (see SESSION.md).
exec-once = wsm session agent

# macOS windows in Linux mode: macOS decides their size.
windowrulev2 = float, class:^(wsm\.macos\.)
windowrulev2 = noborder, class:^(wsm\.macos\.)

# Only with display = "gtk": park the desktop silently from the first frame.
windowrulev2 = workspace special:wsm silent, title:^(QEMU \(wsm-)

# Optional, without the session: Super+M shows the desktop, Super+Shift+M hides it.
bind = SUPER, M, exec, wsm gui start
bind = SUPER SHIFT, M, exec, wsm gui stop
```

`wsm gui start -w 2` (or `WSM_WORKSPACE=2`) uses a numbered workspace instead of the named one.

If wsmd runs as a systemd user service (started before or without your Hyprland session), it finds the
running Hyprland instance itself through `$XDG_RUNTIME_DIR/hypr/*/hyprland.lock`. No
`dbus-update-activation-environment` line is needed.

## Performance: what to expect

macOS ships drivers only for Apple GPUs and a few AMD Radeon generations. **It has no driver for
QEMU's virtual GPUs or for NVIDIA cards**, so on a typical Linux box (an RTX 4070 Ti Super, for
example) it draws the entire desktop with the CPU, with no Metal. WSM keeps that path as fast as it
can:

| Layer | What WSM does |
|---|---|
| Display (viewer) | VNC at the monitor's refresh rate with the patched QEMU. Only damaged rows are copied, and only the visible parts of each window; Wayland commits wait for the compositor's frame callback, so hidden windows cost nothing; the desktop is scaled by the compositor (wp_viewporter) |
| Display (GTK) | redrawn at the monitor's refresh rate; the frame goes from guest RAM straight into the window |
| Resolution | matched to the monitor, or exactly half on huge panels: fewer pixels for the CPU to draw |
| CPU | KVM; vCPUs pinned one per physical core, QEMU's display and I/O threads on the remaining cores; invariant TSC on instances that can't be suspended; guest RAM on transparent hugepages (`wsm doctor` checks the setting) |
| Disk | qcow2 with a large L2 cache, discard and write-zeroes passed through |
| Suspend | the memory stream goes file ↔ socket through `splice`, never through userspace buffers |
| Guest | `wsm tune`: transparency, motion and window animations off, the effects that cost most without a GPU |
| Optional | `WSM_GTK_GL=1` presents GTK frames through OpenGL/EGL (less CPU on large windows; try it on your driver). `WSM_PIN=0` turns pinning off |

Even with all of that, **software-rendered macOS is not a real Mac**. Typing, terminals, editors,
browsing, office work and Xcode builds are fine. Window animations, Mission Control, Liquid Glass
effects, video and anything using Metal are choppy or unavailable. No setting fixes this, because the
missing piece is a GPU that macOS can drive. Linux apps and games are not affected: in either session
mode they run natively on your GPU.

## Native graphics: pass through a supported AMD GPU

With a second GPU that macOS supports, macOS gets the real card: full Metal and a 60+ Hz desktop at
native speed. `wsm doctor` lists every GPU and says whether macOS can drive it:

| Works in macOS 26 | Doesn't |
|---|---|
| RX 5500/5600/5700 (Navi 10/14), RX 6600/6650/6800/6900/6950 (Navi 21/23), Vega 56/64, Radeon VII, RX 460-590 (Polaris) | all NVIDIA, RX 6400/6500 (Navi 24), RX 6700/6750 (Navi 22), all RX 7000, Ryzen integrated graphics |

A used RX 6600 is the cheapest good choice. The card's own outputs drive a monitor (or a second input
on the same monitor). Its picture does not appear in a Hyprland window, because no frame-capture tool
supports macOS guests.

Setup (once, as root):

```sh
# 1. IOMMU on: enable SVM and IOMMU in the BIOS, then add to the kernel command line:
#      amd_iommu=on iommu=pt vfio-pci.ids=1002:73ff,1002:ab28    # your GPU + its HDMI audio (lspci -nn)
# 2. Load vfio-pci early: add `vfio_pci vfio vfio_iommu_type1` to MODULES in /etc/mkinitcpio.conf,
#    then `mkinitcpio -P` and reboot.
# 3. Let your user open the VFIO group and pin guest RAM:
echo 'SUBSYSTEM=="vfio", OWNER="root", GROUP="kvm", MODE="0660"' > /etc/udev/rules.d/90-wsm-vfio.rules
printf '@kvm soft memlock unlimited\n@kvm hard memlock unlimited\n' > /etc/security/limits.d/90-wsm.conf
```

Then:

```sh
wsm doctor                                                    # "passthrough: ... ready"
wsm create --name mac --passthrough 0000:0b:00.0 --passthrough 0000:0b:00.1
```

Passthrough instances can't be suspended (QEMU can't save a physical card's state), so `wsm stop` shuts
them down cleanly and the next start cold-boots (about 25 s).

## Troubleshooting

Start with `wsm doctor`. It checks the running VM too (pinning, refresh rate, a health sample). Then
try `wsm logs -l warn --since 1h`: anything slow or stuck is logged there, with what was being done.

| Symptom | Fix |
|---|---|
| Stutters that come and go | `wsm logs -g health`: shows whether vCPUs waited for the CPU, guest RAM was swapped, or the host was under memory or I/O pressure |
| ~30 fps in the session or `gui apps` | stock QEMU: build the patched one (above); `wsm doctor` shows "per-app windows" |
| Desktop stutters | `wsm tune`, a smaller `wsm resolution`, transparent hugepages (`wsm doctor`), close other heavy apps |
| macOS blurry or too small | `wsm resolution auto` after changing monitors |
| `wsm gui start` opens a separate viewer window | no GTK UI in QEMU and no wsm-coherence: `sudo pacman -S qemu-ui-gtk` or reinstall wsm |
| Window appears on the current workspace at boot (GTK) | add the `special:wsm` window rule above |
| VM gone after logging out of Hyprland | display is GTK: build the patched QEMU (then `auto` uses the viewer) or use `wsm session exit` |
| macOS windows in Linux mode are stretched or tiled | add the `float` window rule above |
| Panic at boot right after OpenCore | `kvm.ignore_msrs=1` missing (`wsm doctor`). On AMD, try `WSM_OC_VARIANT=amd` |
| Linux window doesn't show in macOS (`linux-window`) | needs Hyprland's toplevel-export protocol and a logged-in macOS desktop session; log in `~/.local/share/wsm/instances/<name>/logs/linux-window-<class>.log` |
