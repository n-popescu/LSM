# macOS on a Hyprland workspace

`wsm gui start` puts the macOS desktop on its own Hyprland workspace, fullscreen, with the keyboard,
mouse and clipboard working as if it were local. `wsm gui stop` hides it again and macOS keeps
running in the background. `wsm stop` suspends the whole VM to disk (resume takes about 2 s).

You need a **full base** (`wsm base build --iso ...`). The lite base has no desktop.

## Setup

```sh
sudo pacman -S --needed qemu-ui-gtk wl-clipboard     # desktop window + clipboard bridge
wsm doctor                                           # checks everything below
wsm create --name mac                                # desktop size taken from your focused monitor
wsm --name mac gui start                             # boots if needed, opens on workspace "macOS"
```

Defaults on Linux:
- **Desktop size** = your monitor's size. Panels above about 6 MP (4K, 5120x1440) get exactly half in
  each direction, which scales a crisp 2:1. Override with `wsm create --resolution 2560x1440`.
- **RAM** = 6 GiB on hosts with 14 GiB or more (4 GiB otherwise); `--ram` overrides.
- **vCPUs** = half your threads, capped at 8 (8 on a Ryzen 7 7800X3D).

## How it works

The VM always has a display. When wsmd runs inside your Hyprland session, that display is QEMU's
own GTK window. wsmd parks it on the special workspace `special:wsm` at boot. `wsm gui start`
moves it to your workspace, focuses it and makes it fullscreen; `wsm gui stop` parks it again.
macOS never notices, and its session keeps running the whole time.

Inside the window:
- The pointer is absolute (USB tablet): no capture and no release key; it just moves across the edge.
- The keyboard is grabbed while the pointer is over the window (`grab-on-hover`), so Cmd shortcuts
  reach macOS. Hyprland's own binds can still win; see the passthrough submap below.
- Text clipboard syncs both ways (`wsm clip sync` runs in the background; `wsm clip push` / `pull`
  do it once). It needs the guest user's session to be logged in on the desktop.
- Closing the window is disabled (`window-close=off`), so a stray close never kills macOS.

## hyprland.conf

```ini
# Park the desktop silently from the first frame (avoids a flash on your current workspace at boot).
windowrulev2 = workspace special:wsm silent, title:^(QEMU \(wsm-)

# Keys: Super+M shows macOS, Super+Shift+M hides it.
bind = SUPER, M, exec, wsm --name mac gui start
bind = SUPER SHIFT, M, exec, wsm --name mac gui stop

# Pass every key (Super/Cmd included) to macOS: Super+Escape toggles.
bind = SUPER, Escape, submap, macos
submap = macos
bind = SUPER, Escape, submap, reset
submap = reset
```

Use a numbered workspace instead of the named one with `wsm gui start -w 2`, or set
`WSM_WORKSPACE=2` in your environment.

If wsmd runs as a systemd user service, the service needs the session's Wayland variables. Most
Hyprland setups already have this line:
`exec-once = dbus-update-activation-environment --systemd WAYLAND_DISPLAY XDG_CURRENT_DESKTOP HYPRLAND_INSTANCE_SIGNATURE`.
Otherwise let `wsm` start wsmd on demand from a terminal inside Hyprland.

## Performance: what to expect, and the one fix that matters

macOS ships drivers only for Apple GPUs and a few AMD Radeon generations. **It has no driver for
QEMU's virtual GPUs or for NVIDIA cards**, so on a typical Linux box (an RTX 4070 Ti Super, for
example) it draws the entire desktop with the CPU, with no Metal. WSM keeps that path as fast as it
can:

| Layer | What WSM does |
|---|---|
| Display | QEMU GTK window, redrawn at the monitor's refresh rate. VNC would cap at ~33 Hz: QEMU's VNC refresh interval is fixed at build time. |
| Framebuffer copies | None between processes: the frame goes from guest RAM straight into the window. |
| Resolution | Matched to the monitor, or exactly half on huge panels: fewer pixels for the CPU to draw. |
| CPU | KVM, 8 vCPUs, guest RAM on transparent hugepages (`wsm doctor` checks the setting). |
| Optional | `WSM_GTK_GL=1` presents frames through OpenGL/EGL (less CPU on large windows; try it on your driver). |

Even with all of that, **software-rendered macOS is not a real machine**. Typing, terminals,
editors, browsing and Xcode builds are fine. Window animations, Mission Control, Liquid Glass
effects, video and anything using Metal are choppy or unavailable. No setting fixes this, because
the missing piece is a GPU macOS can drive.

### Native graphics: pass through a supported AMD GPU

With a second GPU that macOS supports, macOS gets the real card: full Metal, a 60+ Hz desktop at
native speed. `wsm doctor` lists every GPU and says whether macOS can drive it:

| Works in macOS 26 | Doesn't |
|---|---|
| RX 5500/5600/5700 (Navi 10/14), RX 6600/6650/6800/6900/6950 (Navi 21/23), Vega 56/64, Radeon VII, RX 460-590 (Polaris) | All NVIDIA, RX 6400/6500 (Navi 24), RX 6700/6750 (Navi 22), all RX 7000, Ryzen integrated graphics |

A used RX 6600 is the cheapest good choice. The card's own outputs drive a monitor (or a second
input on the same monitor); its picture does not appear in a Hyprland window, because no
frame-capture tool supports macOS guests.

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

Passthrough instances can't be suspended (QEMU can't save a physical card's state), so `wsm stop`
shuts them down cleanly and the next start cold-boots (about 25 s).

## Troubleshooting

| Symptom | Fix |
|---|---|
| `wsm gui start` opens a separate viewer window | QEMU has no GTK UI: `sudo pacman -S qemu-ui-gtk`, then `wsm stop && wsm gui start` |
| Window appears on the current workspace at boot | Add the `windowrulev2` line above |
| Cmd shortcuts trigger Hyprland | Use the `macos` submap (Super+Escape) |
| Clipboard doesn't sync | `wsm gui status`; it needs `wl-clipboard` and a logged-in desktop session in macOS |
| Panic at boot right after OpenCore | `kvm.ignore_msrs=1` missing (`wsm doctor`). On AMD, try `WSM_OC_VARIANT=amd` |
| Desktop stutters | Smaller `--resolution`, check transparent hugepages in `wsm doctor`, close other heavy apps; see Performance |
