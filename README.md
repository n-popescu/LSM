<p align="center">
  <img src="docs/images/social-preview.png" alt="WSM: macOS next to Linux and Windows" width="900">
</p>

<h1 align="center">WSM: macOS as part of your Linux desktop</h1>

<p align="center">
  <a href="docs/SESSION.md">The shared session</a> &middot;
  <a href="docs/LINUX.md">Install on Linux</a> &middot;
  <a href="docs/HYPRLAND.md">Display &amp; performance</a> &middot;
  <a href="docs/DEPENDENCIES.md">What to download</a> &middot;
  <a href="docs/ROADMAP.md">Roadmap</a> &middot;
  <a href="CHANGELOG.md">Changelog</a>
</p>

WSM runs macOS Tahoe (x86-64) in a fast, suspendable VM and makes it part of your desktop. On Linux
with Hyprland, macOS and Linux become one machine: one key switches between your Hyprland desktop
with macOS apps in it and the macOS desktop with your Linux apps in it. Both systems share apps, files,
"Open With", the clipboard, sound, notifications, settings and one login.

This repository is a Linux-focused fork of [HemantKArya/WSM](https://github.com/HemantKArya/WSM)
("Windows Subsystem for macOS"). The Windows support from upstream is kept and still builds; see
[Windows](#windows).

```sh
wsm            # a shell in macOS (resumes the VM in ~2 s if it was suspended)
wsm mode       # switch the whole desktop between Linux and macOS (or Super+Ctrl+M)
```

## What it does on Linux

| | |
|---|---|
| **Two modes, one key** | *Linux mode*: your Hyprland, bar and binds; every macOS window is a Hyprland window. *macOS mode*: the macOS desktop, menu bar and Dock fill the screen; Linux windows float on top, drawn natively by your GPU, so games run at full speed. Super+Ctrl+M switches in a fraction of a second, inside the same session: nothing closes, so a Discord call or a game started in one mode carries on in the other. A "macOS (wsm)" entry in your login manager boots straight into macOS mode. |
| **One app list** | macOS apps in rofi, wofi, fuzzel and menus, with their icons, and in Waybar's taskbar. Linux apps in Spotlight, Launchpad, Finder and the Dock, running, raising and quitting like Mac apps. |
| **Same files** | Your Desktop, Documents, Downloads, Music, Pictures and Videos in macOS (`~/Linux`, in Finder's sidebar). The macOS home in your file manager. |
| **Open With** | Linux files in macOS apps, and macOS files in Linux apps, from the file manager's "Open With". A Linux browser can be macOS's default browser. |
| **Clipboard** | Text, images and files, both ways. |
| **Sound** | macOS plays through PipeWire/PulseAudio. |
| **Notifications, tray** | macOS banners in Linux mode; Linux tray icons in the macOS menu bar (experimental). |
| **Settings** | macOS follows Linux's dark/light mode, time zone and keyboard layout (and wallpaper, if you want). |
| **One login** | macOS logs itself in and never locks; hyprlock locks both. |
| **Fast VM** | Suspend to a file and resume in about 2 s; idle auto-suspend or always-on; snapshots; pinned vCPUs, hugepages, splice-based suspend. |
| **Diagnostics** | `wsm doctor` checks the host, the VM and the session and says how to fix what's wrong; `wsm logs`; `wsm report`. |

The full tour, settings and honest limits: **[docs/SESSION.md](docs/SESSION.md)**.

### The limit to know first: graphics

macOS has drivers only for Apple GPUs and a few AMD Radeon generations, and no NVIDIA driver can be
ported into it. There are three ways to draw macOS:

- **Paravirtual GPU (`wsm create --gpu`, new, experimental on Linux).** WSM builds
  [reims-vgpu](https://github.com/tqmane/reims-vgpu), a virtual GPU whose own macOS drivers give macOS
  a Metal device. The host runs that work on your real GPU through Vulkan (NVIDIA, AMD or Intel), so
  macOS gets hardware acceleration on an RTX card. It needs **Linux 7.2+** and **macOS 26.4+** in the
  guest. GPU instances can't be saved to disk, so suspending pauses them in memory (instant resume)
  ([HYPRLAND.md](docs/HYPRLAND.md#paravirtual-gpu-metal-on-your-gpu-reims-vgpu)).
- **Software (the default).** The CPU draws macOS. Typing, browsing, office work, Xcode and most
  apps are fine; animations, video editing and Metal apps are slow or unavailable.
- **Passthrough.** A second, macOS-supported AMD card gets native Metal
  ([HYPRLAND.md](docs/HYPRLAND.md#native-graphics-pass-through-a-supported-amd-gpu)).

Linux apps and games are unaffected in every case: they run natively in both modes.

## Quick start (Arch Linux)

```sh
git clone https://github.com/n-popescu/LSM && cd LSM/packaging/arch && makepkg -si
sudo usermod -aG kvm "$USER"                                  # then log out and back in
sudo pacman -S --needed wl-clipboard sshfs librsvg qemu-ui-gtk
wsm doctor                                                    # says what is missing and how to fix it
wsm base build --iso ~/Downloads/macOS\ Tahoe\ 26.3.iso       # your own base image, 1-2 h unattended
wsm create                                                    # sized for this machine and monitor
wsm mode                                                      # the shared session
```

Then add `exec-once = wsm session agent` to `hyprland.conf` (or the `hl.on("hyprland.start", ...)` equivalent in `hyprland.lua`, see [HYPRLAND.md](docs/HYPRLAND.md#hyprland-config)), and preferably build the patched QEMU
for full-refresh-rate macOS windows (`/usr/share/wsm/qemu-wsm/build.sh`). Details, the one-time KVM
setting and the OpenCore templates: [docs/LINUX.md](docs/LINUX.md).

WSM ships no Apple software. You bring a macOS installer and build your own base from it; the exact
download and its checksum are in [docs/DEPENDENCIES.md](docs/DEPENDENCIES.md).

## Commands

All instance commands take `--name N` (default `default`) and `-v`/`-vv` for more output on the
terminal.

**Use macOS**

| command | does |
|---|---|
| `wsm` / `wsm shell [--serial\|--ssh]` | start or resume the instance and attach a shell |
| `wsm exec [--root] -- cmd args` | run a command; output streamed, exit code returned |
| `wsm run --detach -- cmd` / `wsm jobs` / `wsm kill ID` | background job that outlives the SSH session |
| `wsm cp SRC DST [-r]` | copy; guest paths start with `:` |
| `wsm mount [DIR]` / `wsm unmount` | the macOS home on the host (Linux: sshfs, default `~/wsm/<instance>`; Windows: a drive letter) |
| `wsm share DIR [--as NAME]` / `wsm unshare NAME` | a host folder in macOS at `~/win/NAME` |

**Desktop (Linux)**

| command | does |
|---|---|
| `wsm mode [macos\|linux\|toggle\|status]` | switch the session between Linux mode and macOS mode (Super+Ctrl+M) |
| `wsm session agent\|start\|exit\|launcher` | the session agent, the login-manager session, a safe logout, the macOS launcher |
| `wsm apps [sync\|list]` | the shared app list, both directions |
| `wsm open-app APP [FILES...]` | open a macOS app, optionally with files or URLs |
| `wsm clip push\|pull\|sync` | clipboard with macOS (the session runs `sync`) |
| `wsm gui start\|stop\|apps\|logout\|status` | the macOS desktop on a workspace, or its windows as Hyprland windows, without the session |
| `wsm linux-window CLASS` / `--stop` | show one Linux window in macOS as a native window (WSM Bridge app) |
| `wsm resolution [WxH\|auto]` | the macOS desktop size (from the next cold boot) |
| `wsm tune [--undo]` | turn off the macOS effects that cost most without a GPU |
| `wsm background [always\|on-demand\|off]` | keep the VM running in the background, or not |

**Instances and diagnostics**

| command | does |
|---|---|
| `wsm start [--cold]` / `wsm stop [--shutdown\|--kill]` | resume or cold boot / suspend (default) |
| `wsm create [--ram MiB] [--vcpus N] [--resolution WxH] [--passthrough PCI] [--gpu]` / `wsm delete` | instances (overlays on a read-only base); `--gpu`: paravirtual GPU, Metal on your GPU |
| `wsm list`, `wsm status` | |
| `wsm snapshot [save\|list\|restore\|delete] [NAME]` | disk snapshots of a stopped or suspended instance |
| `wsm base build\|build-lite\|import\|export\|list` | make or move a base image |
| `wsm doctor [--fix] [--json]` | host, service, VM and session checks, with a numbered list of fixes |
| `wsm logs [wsmd\|wsm\|qemu\|serial\|boot\|coherence] [-f] [-l warn] [--since 1h] [-g TEXT]` | read or follow any log; `--list` shows them all |
| `wsm report [-o FILE]` | diagnostics bundle for a bug report (no keys, no disks, Mac serials redacted) |
| `wsm completions SHELL`, `wsm quit`, `wsm uninstall --yes` | |

## How it works

```
wsm (CLI) ── owner-only socket/pipe + JSON RPC ── wsmd (per-user service)
   │                                                ├─ QEMU + KVM (Linux) / WHPX (Windows)
   │                                                │    QMP, serial console, suspend stream: owner-only sockets
   │                                                │    SSH: 127.0.0.1:<port> → guest sshd (key only)
   │                                                ├─ SSH connection pool (wsm exec)
   │                                                └─ WebDAV on 127.0.0.1 (shared folders)
   └─ wsm session agent (one per Hyprland session)
        ├─ Hyprland: binds, submap, window events (hyprctl, socket2)
        ├─ wsm-coherence: draws the macOS screen as the desktop layer or as one window per macOS window
        ├─ app bridge on 127.0.0.1 (the guest's stand-in apps, Open With, tray menu)
        └─ clipboard bridge, shared folders, settings sync
```

- **Instant start:** `wsm stop` saves the VM to `state.bin` and the next command resumes it in about
  2 s. The guest clock is frozen while saved and set from the host on resume (and after host sleep).
  Instances with no shell, command, file access or session are suspended after a while (`wsm background`).
- **Cold boot** (no saved state) reaches SSH in about 25 s.
- **The guest reaches the host** only through QEMU's NAT at 10.0.2.2, on loopback services protected
  by random tokens.

## Security notes

- The serial console is a passwordless login for the instance owner, reachable only through a socket
  file only the owner can open. QMP and the suspend stream use the same protection.
- SSH is key-only; the key is generated per instance and readable only by the owner.
- Every host service the guest can reach (WebDAV shares, the app bridge, `linux-window`) listens on
  127.0.0.1 only and answers only under a random 128-bit token. The app bridge can launch only apps
  from your menus, and the tray endpoints only click entries the tray apps offer.
- Shared folders are your XDG user folders only, never your home with its dotfiles.
- The base image contains no user, keys, host keys or machine identity; each instance generates its
  own at first boot, including the random password used for macOS's automatic login, which never
  leaves the VM. SIP stays enabled on full bases.

## Windows

The upstream project runs macOS on Windows 11 the way WSL2 runs Linux: QEMU on the Windows Hypervisor
Platform, one command to a shell, suspend to a file, and a GPU profile with a paravirtual Apple GPU
(reims-vgpu on Vulkan, Metal inside macOS) showing the desktop in a window. The shared session above is
Linux-only.

Requirements: Windows 11 x86-64, **Virtual Machine Platform** and **Windows Hypervisor Platform**
enabled (`wsm doctor` checks), 16 GB RAM recommended, ~40 GB free disk. No administrator rights are
needed to run wsm.

```powershell
.\install.ps1                                   # from the extracted wsm-setup.zip; or -Root D:\wsm -NoPath
wsm base build --iso "D:\images\macOS Tahoe 26.3.iso"     # or: wsm base import BASE.qcow2
wsm create            # core instance; wsm create --gpu --ram 4096 for the desktop profile
wsm                   # shell
wsm gui start         # GPU instances: the desktop window
```

<p align="center"><img src="docs/images/gpu-desktop.png" alt="WSM GPU profile on Windows: macOS Tahoe with Safari and Terminal" width="800"></p>

Measured on one AMD 7840HS / RTX 4050 laptop (upstream v0.1, [RESULTS.md](RESULTS.md)): resume to a
shell 2.0-2.7 s, suspend 1.7-2.7 s, warm `wsm exec true` 57-117 ms, cold boot to SSH 24-37 s; GPU
profile animation 30-45 fps presented. GPU instances cannot be suspended. Two kinds of base exist: a
**lite** base (`wsm base build-lite`, 8 minutes, 1 GB, headless, no sudo: use `wsm exec --root`) and a
**full** base (`wsm base build`, 1-2 hours, 17.9 GB, needed for any desktop). More:
[docs/WRITEUP.md](docs/WRITEUP.md), [docs/AMD-OPENCORE-PATCHES.md](docs/AMD-OPENCORE-PATCHES.md),
[docs/RESULTS-summary.md](docs/RESULTS-summary.md), [docs/RELEASING.md](docs/RELEASING.md).

## Building from source

```sh
cargo build --release                           # wsm, wsmd, wsm-coherence (Rust workspace, crates/)
cargo clippy --all-targets -- -D warnings && cargo test
cargo run --release -p wsm-core --example suspend_smoke -- tcg   # QEMU suspend/resume without macOS
```

CI runs the Linux build, tests, clippy and the QEMU smoke test, an Arch `makepkg`, and the Windows
build. Windows packaging and the QEMU/reims-vgpu build are described in
[docs/RELEASING.md](docs/RELEASING.md) and `src/build/`.

## Credits

Upstream WSM by [HemantKArya](https://github.com/HemantKArya/WSM). Built on QEMU, OpenCore (acidanthera), AMD_Vanilla, OVMF and
reims-vgpu; ideas from OSX-KVM, Docker-OSX and quickemu. Full list with sources:
[docs/DEPENDENCIES.md](docs/DEPENDENCIES.md).
