# macOS on a Hyprland workspace

`wsm gui start` puts the macOS desktop on its own Hyprland workspace, fullscreen, with the keyboard,
mouse and clipboard working as if it were local. `wsm gui stop` hides it again and macOS keeps
running in the background. `wsm stop` suspends the whole VM to disk (resume takes about 2 s).

You need a **full base** (`wsm base build --iso ...`). The lite base has no desktop.

> To switch one session between your Linux desktop and the macOS desktop (Linux apps in the macOS
> Dock, games on top at native speed), see [SESSION.md](SESSION.md): `wsm mode`, Super+Ctrl+M.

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
- **vCPUs** = physical cores minus 2 (6 on an 8-core Ryzen 7 7800X3D), each pinned to its own core;
  QEMU's own threads get the other two. `--vcpus` overrides (pinning is skipped when no core is left).
- **macOS UI tuning**: the first `wsm gui start` runs `wsm tune` once (transparency, motion and
  window animations off, no display sleep; Spotlight stays on so app search works). `wsm tune --undo` reverts it.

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

## macOS apps as Hyprland windows (`wsm gui apps`)

`wsm gui apps` hides the desktop and gives every macOS window its own Hyprland window instead,
tiled, floated and moved between workspaces like any Linux app. Each one is labelled
`wsm.macos.<app>` (Safari is `wsm.macos.safari`), and the menu bar is a window of its own.

- Window positions come from macOS (`CGWindowListCopyWindowInfo`, polled every 50 ms over SSH);
  pixels come from QEMU's VNC socket. Each host window shows only its own part of the screen, and
  parts covered by another macOS window are left untouched.
- Menus and popups appear inside the window that owns them.
- Clicking a window raises the macOS app underneath it. Keys go to the frontmost macOS app.
  Closing a host window sends Cmd+W.
- `wsm gui start` brings back the whole desktop; `wsm gui stop` hides both.

macOS decides window sizes, so float these windows rather than tiling them:

```ini
windowrulev2 = float, class:^(wsm\.macos\.)
windowrulev2 = noborder, class:^(wsm\.macos\.)
```

**Frame rate.** Stock QEMU's VNC server refreshes at most ~33 times a second, which caps this mode
at ~33 fps (the full-desktop window isn't affected). A ~30-line patch lifts that cap. It ships with
wsm, and this script builds your installed QEMU version with it:

```sh
sudo pacman -S --needed base-devel meson ninja python glib2 pixman gtk3 libepoxy libslirp
/usr/share/wsm/qemu-wsm/build.sh     # (from a checkout: packaging/arch/qemu-wsm/build.sh)
wsm stop mac && wsm --name mac gui apps
```

Only `qemu-system-x86_64` is replaced, installed into `~/.local/share/wsm/runtime/qemu/`. Nothing
under `/usr` changes, and `build.sh --uninstall` removes it. wsmd then sets the refresh rate from
your monitor (`WSM_REFRESH_HZ=165` overrides it). With a guest that redraws the full screen
non-stop, this measured **32.8 fps stock and 142-167 fps patched**, through the same client.
`wsm doctor` shows which QEMU you have.

## Linux windows inside macOS (`wsm linux-window`)

```sh
wsm linux-window firefox          # by class, title or address (hyprctl clients)
wsm linux-window --stop
```

The Linux window is captured with Hyprland's toplevel-export protocol and streamed as MJPEG into a
Safari window in macOS (`http://10.0.2.2:<port>/<random token>/`; the server listens on the host's loopback, and the guest reaches it through QEMU's NAT).
Keys typed there go back to the Linux window, with Cmd mapped to Ctrl. Limits: keyboard only (no
mouse yet), JPEG quality, 30 fps by default (`--fps`).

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

If wsmd runs as a systemd user service (started before or without your Hyprland session), it finds
the running Hyprland instance itself through `$XDG_RUNTIME_DIR/hypr/*/hyprland.lock` and opens the
QEMU window inside it. No `dbus-update-activation-environment` line is needed.

## Performance: what to expect, and the one fix that matters

macOS ships drivers only for Apple GPUs and a few AMD Radeon generations. **It has no driver for
QEMU's virtual GPUs or for NVIDIA cards**, so on a typical Linux box (an RTX 4070 Ti Super, for
example) it draws the entire desktop with the CPU, with no Metal. WSM keeps that path as fast as it
can:

| Layer | What WSM does |
|---|---|
| Display (desktop) | QEMU GTK window, redrawn at the monitor's refresh rate. |
| Display (per-app) | VNC at the monitor's refresh rate with the patched QEMU (stock: ~33 Hz). Only damaged rows are copied, and only the visible parts of each window; the Wayland commit waits for the compositor's frame callback, so hidden windows cost nothing. |
| Framebuffer copies | Desktop mode: none between processes, the frame goes from guest RAM straight into the window. |
| Resolution | Matched to the monitor, or exactly half on huge panels: fewer pixels for the CPU to draw. |
| CPU | KVM; vCPUs pinned one per physical core, with QEMU's display and I/O threads on the remaining cores; invariant TSC on instances that can't be suspended; guest RAM on transparent hugepages (`wsm doctor` checks the setting). |
| Guest | `wsm tune`: transparency, motion and window animations off. These are the effects that cost most without a GPU. |
| Optional | `WSM_GTK_GL=1` presents frames through OpenGL/EGL (less CPU on large windows; try it on your driver). `WSM_PIN=0` turns pinning off. |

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

Start with `wsm doctor`. It checks the running VM too (pinning, refresh rate, a health sample).
Then try `wsm logs -l warn --since 1h`. Anything slow or stuck is logged there with what was being
done.

| Symptom | Fix |
|---|---|
| Stutters that come and go | `wsm logs -g health`: shows whether vCPUs waited for the CPU, guest RAM was swapped, or the host was under memory or I/O pressure |
| `wsm gui start` opens a separate viewer window | QEMU has no GTK UI: `sudo pacman -S qemu-ui-gtk`, then `wsm stop && wsm gui start` |
| Window appears on the current workspace at boot | Add the `windowrulev2` line above |
| Cmd shortcuts trigger Hyprland | Use the `macos` submap (Super+Escape) |
| Clipboard doesn't sync | `wsm gui status`; it needs `wl-clipboard` and a logged-in desktop session in macOS |
| Panic at boot right after OpenCore | `kvm.ignore_msrs=1` missing (`wsm doctor`). On AMD, try `WSM_OC_VARIANT=amd` |
| Desktop stutters | `wsm tune`, smaller `--resolution`, check transparent hugepages in `wsm doctor`, close other heavy apps; see Performance |
| `gui apps` windows feel ~30 fps | Stock QEMU: build the patched one (see "Frame rate" above); `wsm doctor` shows "per-app windows" |
| `gui apps` windows are stretched or tiled | Add the `float` window rule above |
| Linux window doesn't show in macOS | It needs Hyprland's toplevel-export protocol and a logged-in macOS desktop session (Safari opens there); the log is `~/.local/share/wsm/instances/<name>/logs/linux-window-<class>.log` |
