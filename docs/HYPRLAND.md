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
| Linux window in macOS | `wsm linux-window firefox` | one Linux window as a native macOS window (WSM Bridge) |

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
- **vCPUs** = physical cores minus 2 (6 on an 8-core Ryzen 7 5800X), each pinned to its own core.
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

The Linux window is captured with Hyprland's toplevel-export protocol and streamed as MJPEG
(`http://10.0.2.2:<port>/<random token>/`; the server listens on the host's loopback, and the guest
reaches it through QEMU's NAT). In macOS it becomes a native window of the WSM Bridge app, with
the Linux window's title, in Mission Control and Cmd-Tab. Keys typed there go back to the Linux
window, with Cmd mapped to Ctrl. Resizing the macOS window resizes the Linux one, and closing it
closes it. Safari is used only when the bridge can't be installed. Limits: keyboard only (no mouse),
JPEG quality, 30 fps by default (`--fps`).
macOS mode in the shared session is the better way: there, Linux windows are real windows drawn by
Hyprland.

## Hyprland config

Hyprland reads either `hyprland.conf` (hyprlang) or, from 0.57, `hyprland.lua`. wsm works with both.
It detects which one the session uses (only a Lua config answers `hyprctl eval`). For a Lua config,
it translates its dispatchers and runtime binds into `hl.dsp.*` / `hl.bind` calls
(`crates/wsm-core/src/hypr.rs`).

`hyprland.conf`:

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

`hyprland.lua` (or a file next to it, pulled in with `require`):

```lua
hl.on("hyprland.start", function() hl.exec_cmd("wsm session agent") end)

hl.window_rule({
    name = "wsm_macos_windows",
    match = { class = "^(wsm\\.macos\\.)" },
    float = true,
    border_size = 0,
    no_shadow = true,
})

-- Only with display = "gtk".
hl.window_rule({ name = "wsm_gtk_desktop", match = { title = "^(QEMU \\(wsm-)" }, workspace = "special:wsm silent" })

hl.bind("SUPER + M", hl.dsp.exec_cmd("wsm gui start"))
hl.bind("SUPER + SHIFT + M", hl.dsp.exec_cmd("wsm gui stop"))
```

The binds that `wsm session agent` sets at runtime (`toggle_key`, `launcher_key`) are written in hyprlang
form in `config.toml` (`"SUPER CTRL, M"`), whatever the config dialect. A config reload drops them,
so the agent sets them again on Hyprland's `configreloaded` event.

The guest desktop takes the size and refresh rate of the focused monitor. On a multi-monitor setup,
pin it to one monitor with `monitor = "DP-1"` (the output name from `hyprctl monitors`) in
`~/.config/wsm/config.toml`.

`wsm gui start -w 2` (or `WSM_WORKSPACE=2`) uses a numbered workspace instead of the named one.

If wsmd runs as a systemd user service (started before or without your Hyprland session), it finds the
running Hyprland instance itself through `$XDG_RUNTIME_DIR/hypr/*/hyprland.lock`. No
`dbus-update-activation-environment` line is needed.

## Performance: what to expect

macOS ships drivers only for Apple GPUs and a few AMD Radeon generations. **It has no driver for
QEMU's standard virtual GPUs or for NVIDIA cards**, so a normal instance draws the entire desktop with
the CPU, with no Metal. A GPU instance (next section) changes that. For the software path, WSM keeps
things as fast as it can:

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

## Paravirtual GPU: Metal on your GPU (reims-vgpu)

Porting NVIDIA's driver into macOS isn't possible: there is no NVIDIA macOS driver for anything newer
than Pascal, and the RTX driver stack (GSP firmware, closed kernel interfaces) has no macOS
counterpart to port to. What works is the reverse: give macOS a virtual GPU it *does* have a driver
for, and run that GPU's work on the real one. [reims-vgpu](https://github.com/tqmane/reims-vgpu)
does exactly that:

- macOS sees `reims-graphics-pci`, with reims-vgpu's own kexts (Graft, ReimsGraphics, RgfxGate) and a
  Metal driver bundle, so apps get a real `MTLDevice`;
- QEMU's side translates the Metal commands to Vulkan and runs them on your GPU (tested upstream on
  RTX 2080, 3090 and 5080 Laptop, and Radeon 780M);
- the guest's RAM is shared with the GPU through `/dev/udmabuf`, without copies.

WSM integrates it as the Linux GPU profile (`wsm create --gpu`). Everything else works the same
(coherence windows, both session modes, Dock, clipboard, sound, shared folders), because the device
also feeds QEMU's console, which WSM reads over the VNC socket as before.

### Requirements

| | |
|---|---|
| Host kernel | **Linux 7.2 or later**. Before 7.2, udmabuf over huge pages is malformed and the GPU reads the wrong guest pages; upstream's QEMU refuses older kernels |
| `/dev/udmabuf` | read/write for the `kvm` group. The package loads the module at boot (`/usr/lib/modules-load.d/wsm-udmabuf.conf`) and sets the permissions (`/usr/lib/udev/rules.d/60-wsm-udmabuf.rules`) |
| Vulkan | your GPU's driver: `nvidia-utils` (NVIDIA), `vulkan-radeon` (AMD), `vulkan-intel`; `vulkan-tools` lets `wsm doctor` check it |
| NVIDIA | `vm.max_map_count` high enough to map all guest RAM (`wsm doctor` prints the exact value and command) |
| Guest | **macOS 26.4 or later**. The base is labelled 26.3; build the base from a 26.4+ installer, or update macOS inside the guest (`sudo softwareupdate -i -a -R` in `wsm shell`) |
| RAM | all guest RAM is allocated when the VM starts (shared memfd); 6 GiB by default on 16 GB hosts |

### Setup

```sh
/usr/share/wsm/reims/build.sh     # or packaging/arch/reims/build.sh; 10-30 min, into ~/.local/share/wsm/runtime/reims
wsm doctor                        # "Graphics": kernel, udmabuf, Vulkan, map count, the build
wsm create -n gpu --gpu           # OpenCore gets the reims-vgpu kexts; resolution = your monitor's
wsm -n gpu gui start              # or [session] instance = "gpu" in config.toml for the shared session
wsm doctor                        # with it running: the guest's macOS version and whether the driver loaded
```

The build script pins a tested reims-vgpu commit (`REIMS_REV=` picks another) and applies WSM's VNC
refresh patch to its QEMU, so coherence windows follow the monitor's refresh rate.

### How it is wired, and its limits

- QEMU runs headless (`REIMS_VGPU_WINDOW=0`). The desktop reaches Hyprland through the VNC socket,
  which costs one read-back copy per frame. `gpu_window = true` in config.toml also opens
  reims-vgpu's own Vulkan window, which shows the full desktop with no copy.
- **Suspend means pause.** The device's state lives in your GPU's driver, outside the VM, so it can't
  be written to disk (QEMU blocks migration for it). `wsm stop`, idle and `on_exit = "suspend"`
  therefore **pause** a GPU instance: the vCPUs freeze, macOS and everything on the GPU stay exactly
  as they were, CPU use drops to zero, and `wsm start` (or switching back to macOS) resumes in well
  under a second. The guest's RAM stays allocated while paused. `wsm stop --shutdown` frees it,
  and macOS then shuts down through the login window, so your apps and windows reopen at the next
  boot. With `gpu_suspend = "shutdown"` in config.toml every suspend becomes that shutdown. A pause
  doesn't survive a host reboot. It does survive host sleep if the GPU driver keeps video memory
  across it (NVIDIA: `nvidia-suspend.service` with `NVreg_PreserveVideoMemoryAllocations=1`, the
  default on Arch). Passthrough instances behave the same.
- Boots are slower than they look. The first boot compiles macOS's shaders into Vulkan pipelines
  (cached after that). On NVIDIA, the driver only loads about 29 MB of cached pipelines per process,
  so the largest Liquid Glass pipelines compile again on every boot, at 14 to 24 s each in
  upstream's measurements (RTX 3090, RTX 5080 Laptop). Pausing instead of shutting down avoids that
  entirely.
- One GPU instance runs at a time.
- It is young software: upstream lists known issues (some WebGL content, video decode paths). Bugs
  in the device or the guest drivers belong upstream; `wsm logs qemu` holds the device's log.
- Not tested by WSM on real hardware yet (the CI has no GPU). The argv, OpenCore injection and host
  checks are unit-tested, and the build was checked against upstream's sources.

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
