# Handoff: setting WSM up on the real machine, and what to do next

This is for a Claude Code session running on the owner's PC (Arch Linux, Hyprland 0.57 with
HyDE and a **Lua** config, Ryzen 7 5800X, RTX 4070 Ti 12 GB, 16 GB RAM, `/home` on btrfs; monitors
DP-1 2560x1440@180 and HDMI-A-1 1920x1080@72). Everything so far was written in a cloud container with no KVM, no
GPU and no Hyprland. The Linux side is unit-tested and CI-tested, and the native macOS app (WSM
Bridge) is built and tested on a macOS CI runner. **Nothing has run end to end on real hardware
yet.** The first job is to bring it up and fix what breaks. After that, carry on with the open work
below.

## Ground rules for this repository

- Work directly on `main`; don't create branches or pull requests unless asked.
- Commit as the owner (`git config user.name n-popescu`, and their usual email). **No attribution
  lines**: no `Co-Authored-By:`, no `Claude-Session:`, no "Generated with" footers, in commits or PRs.
- No model names in commits or code.
- CI (`.github/workflows/ci.yml`) has four jobs: Linux (build, tests, clippy `-D warnings`, a QEMU
  smoke boot), Arch `makepkg`, a Windows cross-build (upstream's platform, still supported) and
  **macOS bridge app** (builds `macos/bridge`, runs `macos/bridge/ci-test.sh` on a real Mac, and
  fails if `packaging/macos/WSM-Bridge.zip` is stale). Keep all four green.
- Before pushing: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`.
  CI's clippy can be newer than yours and catch more.
- Logs are the main debugging tool: `wsm logs wsm -g session`, `wsm logs coherence`, `wsm logs
  qemu`, `wsm logs serial`, `wsm doctor`, `wsm report`.

## Map of the code

| Path | What |
|---|---|
| `crates/wsm-cli` (`wsm`) | the CLI and the session agent: `session.rs` (two modes, agent, logout guard), `linuxapps.rs` (Linux apps as macOS stand-ins, the host-side app bridge HTTP server on 127.0.0.1, seen by the guest as 10.0.2.2), `macapps.rs` (macOS apps in Linux launchers), `bridge.rs` (installs the WSM Bridge in the guest), `tray.rs`, `shared.rs` (folders), `settings.rs`, `desktop.rs` (gui, clipboard, `linux-window`), `doctor.rs` |
| `crates/wsmd` | the per-user service: VM lifecycle (start, suspend, pause for GPU instances, shutdown), QMP, SSH pool, idle sweep |
| `crates/wsm-core` | shared: QEMU argv (`provider.rs`), OpenCore image edits, config, manifest, reims-vgpu (`reims.rs`), Hyprland IPC (`hypr.rs`), SSH |
| `crates/wsm-coherence` | the Wayland client that shows macOS on Hyprland: VNC framebuffer reader, per-window surfaces (Linux mode) or a layer-shell desktop (macOS mode), the window list watcher (`geom.rs`), the Linux-window exporter (`export.rs`) |
| `macos/bridge` | **WSM Bridge**, the native macOS app (Swift, one file): `windows` (window list), `view` (a Linux window as a macOS window), `tray` (Linux tray icons in the menu bar), `activate`, `version` |
| `packaging/arch` | PKGBUILD, the patched-QEMU build (`qemu-wsm`), the reims-vgpu build (`reims/build.sh`) |
| `docs/` | LINUX.md (install), SESSION.md (the shared session, every feature), HYPRLAND.md (coherence, GPU, performance), ROADMAP.md |

## 1. Setup on the PC

Follow [LINUX.md](LINUX.md), then [SESSION.md](SESSION.md#setup). In short:

```sh
git clone https://github.com/n-popescu/LSM && cd LSM/packaging/arch && makepkg -si
sudo pacman -S --needed qemu-ui-gtk wl-clipboard sshfs librsvg desktop-file-utils 7zip vulkan-tools
sudo usermod -aG kvm "$USER"            # then log out and in
/usr/share/wsm/qemu-wsm/build.sh        # the patched QEMU (monitor refresh rate instead of ~33 fps)
wsm doctor                              # fix everything it reports, in order
```

- **OpenCore templates**: `firmware/opencore-{intel,amd}.img` from the upstream WSM release ZIP go in
  `~/.local/share/wsm/runtime/firmware/`. On Linux the **Intel** image is used on any x86 host,
  AMD included (`hostinfo::oc_variant`: KVM virtualises CPUID fully and `ignore_msrs` absorbs the
  Intel-only MSRs that the AMD patches exist for under WHPX). `WSM_OC_VARIANT=amd` forces the AMD
  one if the Intel image doesn't boot on the 5800X. Nobody has inspected the image yet: check its
  `config.plist` (`Kernel > Add`, `SecureBootModel`, `csr-active-config`) when the GPU kexts are
  added, see below.
- **Base image**: `wsm base build --iso <macOS Tahoe installer ISO>` (1–2 h, unattended). The owner
  provides the installer; nothing Apple is bundled. **For the GPU, macOS must be 26.4 or later.**
  Either build the base from a 26.4+ installer, or update inside the guest.
- **Instance**: `wsm create` (software rendering), or `wsm create -n gpu --gpu` for reims-vgpu
  (needs `/usr/share/wsm/reims/build.sh` first, plus Linux 7.2+, `/dev/udmabuf` and NVIDIA
  `vm.max_map_count`: `wsm doctor` prints the exact commands).
- **Hyprland**: the owner's config is `~/.config/hypr/hyprland.lua` (Hyprland 0.57, HyDE), not
  `hyprland.conf`. The WSM part is `~/.config/hypr/wsm.lua`, loaded with `check_require("wsm")` at
  the end of `hyprland.lua`: the `wsm.macos.*` window rule (float, `border_size = 0`), the logout
  bind on **Super+Ctrl+Shift+E** (Super+Shift+E is HyDE's file menu) and the agent at
  `hyprland.start`. That last one is gated on `instances/default/manifest.toml` existing, so it does
  nothing until `wsm create`. In a Lua session `hyprctl keyword` doesn't exist and `hyprctl dispatch`
  takes Lua only. `hypr.rs` detects that and translates (see HYPRLAND.md "Hyprland config").

  Optionally, `[session] instance = "gpu"` in `~/.config/wsm/config.toml` to use the GPU instance for
  the session. `wsm mode` (Super+Ctrl+M) switches modes.
- `systemctl --user enable --now wsmd` and, if wanted, `wsm background always`.

## 1b. State on the real machine (2026-12-20)

Done, without root:
- built (`cargo build --release`), binaries in `~/.local/bin` (no package yet: `makepkg -si` needs
  sudo). Reinstall after a change: `install -m755 -t ~/.local/bin target/release/{wsm,wsmd,wsm-coherence}`.
- `~/.local/share/wsm/instances` created with `chattr +C` (btrfs, no copy-on-write).
- `~/.config/wsm/config.toml`: `monitor = "DP-1"` (new setting: without it the guest was sized for
  whichever monitor had focus, often the 1080p one).
- Hyprland layer ported to the Lua dialect and checked live on 0.57.2, on a throwaway window: every
  dispatcher wsm uses, runtime binds and submaps (no duplicates when the agent restarts;
  `hl.dsp.submap("reset")` returns to the default submap), socket2 events in the old format
  (`openwindow`, `movewindowv2`, `closewindow`, `configreloaded`). A config reload clears runtime
  binds and Lua globals alike, so the agent sets its binds again on `configreloaded`. Like `--batch`,
  `hypr::batch` reports success even when a dispatcher found no window. Keystrokes for
  `linux-window` go through `batch_quiet`, which keeps them out of the logs.
- doctor: an audio check that tells "no sound server" apart from "QEMU lacks the audio module".

Later the same day, after the owner ran the root steps (`ignore_msrs`, packages, `max_map_count`):
- `wsm doctor`: everything ok. `suspend_smoke` passes on KVM with sound: cold start 0.33 s, save
  (47 MB) 0.16 s, resume 0.33 s.
- OpenCore templates from upstream `wsm-setup.zip` v0.1.0 (sha256 matches its `SHA256SUMS`;
  kept in `~/.cache/wsm-downloads/wsm-v0.1.0`) in `~/.local/share/wsm/runtime/firmware/`. Intel
  template's `config.plist`: `Kernel > Add` empty, one kernel patch (early serial output),
  `SecureBootModel` Disabled, **`csr-active-config` 0 (SIP fully on)**, ScanPolicy 0x301, boot-args
  `-v keepsyms=1 serial=3 debug=0x108`. SIP on does not block the reims kexts: OpenCore injects them.
- Patched QEMU built (`packaging/arch/qemu-wsm/build.sh`, 11.1.4, all audio drivers built in) in
  `runtime/qemu`; `display = "viewer"` in config.toml (the VM survives logging out).
- reims-vgpu built with `meson` from a private venv (`~/.cache/wsm/meson-venv`), since the script
  insists on a `meson` command and Arch's isn't installed.
- Installer: Tahoe **26.7.4 (25G429)** `InstallAssistant.pkg` (18,391,199,226 bytes, product
  142-74223; verified against Apple's chunklist `InstallAssistant.pkg.integrityDataV1`, 1754
  SHA-256 chunks; the catalog's `Digest` is *not* a SHA-1 of the whole file) from
  swcdn.apple.com in `~/.cache/wsm-downloads/tahoe-26.7.4-25G429/`. 26.4+ for the GPU; 27.x drops
  Intel.
- Installer disk built on Linux: `sudo packaging/linux/installer-from-pkg.sh <pkg> <img>` (APM, one
  HFS+ volume; ~15 min). What it had to learn about 26.7.4:
  - `SharedSupport.dmg` must be the **whole .pkg** (the postinstall hard-links the package there).
    The installer opens it as a "pkgdmg" and checks the package's trailing `koly`; the bare dmg
    fails with "pkgdmg is missing a footer" / "the installer is damaged".
  - BaseSystem exists only as `AssetData/payloadv2/basesystem_patches/x86_64BaseSystem.dmg` in the
    update zip: BXDIFF50 against an empty source, i.e. the image pbzx-compressed. `bxdiff.py`
    rebuilds it and checks the header SHA-1 and `Restore/BaseSystem.chunklist`. The result is a
    plain UDIF that Arch's `qemu-img` converts (no LZFSE problem).
- Base build on 26.7.4, what changed in the builder:
  - Stage 1: the seed disk's controller is probed after the single-user shell is up; the search
    retries for a minute.
  - Stage 2: during the autoinstall phase the installer **emptied `EFI/` on the OpenCore volume**
    (MBR type 06 FAT16, mounted as an ordinary volume), so the next restart found nothing to
    boot. The builder now attaches OpenCore read-only on virtio-blk (ide-hd refuses read-only
    drives) with OpenCore's file log off, and the waits stop at once on "BdsDxe: No bootable
    option" or a kernel panic.
  - The serial progress markers do appear on 26.7.4.
- Base `base-tahoe-26.3-622ab14216c2.qcow2` (the name and manifest `os` still say 26.3: a fixed
  label in the builder; the system is 26.7.4) built in 16 min. `wsm create --gpu`: 6144 MiB,
  6 vCPUs, cold boot to SSH 29.6 s, doctor shows macOS 26.7.4, the reims-vgpu kext loaded and
  Metal 3 (checklist item 2).

- First `wsm mode macos` on the real machine, three fixes:
  - Under hyprland.lua a key has **one bind across all submaps**: binding the toggle in `wsm-macos`
    replaced the plain one, so Super+Ctrl+M did nothing in Linux mode. The agent now sets the
    current mode's binds on every switch (hyprland.conf keeps the single list).
  - The desktop layer had no output, so Hyprland put it under the pointer (the 1080p HDMI screen).
    It now goes on `monitor` from config.toml, else the focused monitor.
  - reims-vgpu's macOS cursor is a hardware one and never reaches the VNC framebuffer; coherence hid
    the host's, so there was no cursor. GPU instances pass `--host-cursor` (verified: the cursor
    shows). Only the arrow, though: macOS's own shapes (I-beam, resize) need QEMU's VNC cursor
    pseudo-encoding (-239) in `rfb.rs`.
  - `hide_bar`/`show_bar` are one SIGUSR1 toggle: any extra signal leaves Waybar inverted.

- Daily use on the real machine, what broke and why:
  - **The PC has 15 GiB and the VM takes 6.** A reims rebuild at full `-j` next to the running VM
    made the kernel OOM-kill the whole Hyprland session (the owner was logged out). Build with
    `CARGO_BUILD_JOBS=4` / `make -j4`, or stop the VM, and launch long builds with `setsid -f`.
  - **reims-vgpu without its window offers macOS one fixed mode, 1920x1080 at 60 Hz**, whatever
    `resolution=` says (that property only sizes the window). `packaging/arch/reims/headless-mode.patch`
    makes the library read `REIMS_VGPU_HEADLESS_MODE=<w>x<h>@<hz>`, which `build_env` sets from the
    instance's display and the guest monitor's refresh. `build.json` records `headless_mode`.
  - **macOS's Local Network privacy silently blocks GUI apps from the host's 10.0.2.2**: the Linux
    app stand-ins (all one applet binary, so one identity to macOS) could never reach the bridge,
    so they opened and quit. The agent keeps a reverse SSH tunnel to the guest's loopback (exempt);
    the applets and the tray try 127.0.0.1 first, then 10.0.2.2.
  - Stand-in icons: osacompile names `droplet.icns` and adds an `Assets.car` whose icon macOS
    prefers; both are replaced. System icons can be read-only (cups), and a read-only copy in the
    guest failed every later upload.
  - HyDE sets `DCONF_PROFILE` to a file that does not exist, so `gsettings` answers defaults (light)
    and every restart switched macOS to light. Dark mode now comes from the desktop portal.
  - The macOS app scan (zsh is the guest's login shell) stopped at an empty glob, then, once past
    it, hung on `qlmanage` for WSM Bridge.app; and wsm's own `wsm-macos-*.desktop` entries were
    mirrored back as "Safari (Linux)" stand-ins.
  - **Apple Account sign-in failed** ("verification failed", `akd`: `AKAnisetteError -8008`): the
    serial was `C02` + random hex. `wsm_core::smbios` ports macserial's iMac20,1 serial/MLB rules;
    new instances get one, `wsm identity --new` replaces a stopped instance's. The owner checks the
    serial at checkcoverage.apple.com (CAPTCHA: theirs to do).
    The serial alone was not enough: with `kern.hv_vmm_present` = 1, Anisette provisioning fails
    (`-8008`). Hiding the CPU's hypervisor bit (`-hypervisor`) fixed provisioning but panicked XNU
    in XCPM a minute later, and the restart found OpenCore's writable volume emptied ("no bootable
    device"; OpenCore is now read-only virtio at runtime too). Provisioning done in that boot
    persisted, and sign-in then worked with the bit back. For later re-provisioning, OpenCore now
    swaps the kernel's `hv_vmm_present`/`hibernatecount` sysctl names (reims-vgpu's method,
    Darwin 25 only); first cold boot with it not yet verified. `DeviceIdentity`/BAA `-10000` lines
    show even when sign-in succeeds: look for `ADIProvisioningEnd succeeded` or `-8008`.
  - Two monitors: macOS mode moves the windows on the guest monitor's workspace to the other
    monitor and gives them back in Linux mode.

Open:
- The runtime VM (`provider.rs`) still attaches OpenCore writable on SATA (`snapshot=on`, so each
  QEMU start is clean). A macOS update that restarts inside the same QEMU run may hit the same
  emptied `EFI/`: give it the builder's read-only virtio disk once an instance runs.

## 2. Bring-up checklist (never run on real hardware)

Work through these in order, and fix what breaks. For each one, the log that tells you why:

1. **Plain boot**: `wsm create && wsm` gives a shell. `wsm logs serial`, `wsm logs qemu`.
2. **GPU instance**: reims-vgpu boots, `wsm doctor` shows macOS ≥ 26.4 and the reims kexts loaded,
   Metal present. Things to watch:
   - the kext entries `opencore::add_kexts` writes (their order, `MinKernel`/`MaxKernel`);
   - the AMD OpenCore template's security settings, which may block unsigned kexts;
   - first-boot shader compiles (expect minutes) and NVIDIA's 14–24 s per-boot recompiles;
   - `prealloc` of all guest RAM on 16 GB.
3. **Suspend/pause**: `wsm stop` pauses a GPU instance (QMP `stop`). `wsm start` resumes in under a
   second. `wsm stop --shutdown` shuts down through loginwindow and the apps reopen at the next
   boot. Also check pause across host sleep.
4. **Coherence, Linux mode**: macOS windows as Hyprland windows. The window list should come from
   `wsmbridge windows` (`wsm logs coherence`; `ps` in the guest shows `wsmbridge windows`). Check
   that titles appear. CGWindowList returns other apps' titles only with Screen Recording permission;
   the bridge has none yet. If titles are empty, grant it to `WSM Bridge.app` once (System Settings
   > Privacy & Security > Screen & System Audio Recording), or live with app names.
5. **macOS mode**: the desktop on the bottom layer. Linux windows float over it. The toggle keeps
   everything open. A Discord call survives switching both ways. `wsm session exit` asks before
   closing Linux apps.
6. **Shared session features** (SESSION.md, each in `wsm logs wsm -g session`):
   - stand-in apps in the Dock and Launchpad;
   - Open With in both directions;
   - clipboard (text, images, files);
   - sound through suspend and resume;
   - shared folders (`~/Linux` in macOS);
   - settings sync (dark mode, wallpaper, input source);
   - notification banners;
   - one login: macOS logs itself in.

   The macOS-side scripts (osacompile, PlistBuddy, JXA, sfltool) have only been syntax-checked.
7. **WSM Bridge**:
   - installed at `~/Applications/WSM Bridge.app` at session start (`wsm doctor` row "WSM Bridge");
   - `wsm linux-window kitty` opens a native macOS window: typing works, and resize and close reach
     Hyprland;
   - the Linux tray icons (Steam, Discord) are menu bar items with their own icons, and their menus
     work. This needs Waybar's tray, or any StatusNotifierWatcher.
8. **Performance**: frame rate of coherence windows with the patched QEMU (should follow the
   monitor), CPU use of wsm-coherence and of the guest at idle, input latency. HYPRLAND.md
   "Performance notes" lists the knobs.

## 3. Iterating on the WSM Bridge

The app is `macos/bridge/main.swift` (+ `Info.plist`, `build.sh`). The committed build
`packaging/macos/WSM-Bridge.zip` is embedded in `wsm` with `include_bytes!`. `WSM-Bridge.source-hash`
says which sources it came from.

- **Through CI**: edit, push, then run `macos/bridge/fetch-ci-build.sh`. It waits for the job, puts
  CI's build into `packaging/macos`, and you commit those two files. The first push fails the
  freshness check on purpose. The second one is green.
- **Inside the VM, much faster**: `xcode-select --install` in the guest (Command Line Tools have
  swiftc), then `wsm cp -r macos :/tmp/wsm-macos && wsm exec /tmp/wsm-macos/bridge/build.sh /tmp/out`
  (the script finds its sources next to itself). Or keep the repo on a shared folder (`~/Linux/...`
  in the guest) and build there. Unzip `/tmp/out/WSM-Bridge.zip` and run the binary in the GUI
  session (`sudo launchctl asuser $(id -u) ".../wsmbridge" tray`), or copy the zip to
  `packaging/macos/` and let `wsm` install it. A zip built in the
  guest has the same source hash, so it can be committed too. Still let CI run `ci-test.sh`.
- `wsm` reinstalls the bridge in the guest whenever the embedded version differs (`bridge::ensure`).

## 4. Open work, in priority order

### A. Make Linux windows fully native in macOS mode (the big one)

Today in macOS mode, Linux windows are Hyprland windows floating over the macOS desktop: full GPU
speed, games included. But macOS doesn't know about them. They're always above every macOS window,
and they're absent from Mission Control and Exposé. Cmd-Tab works through the Dock stand-ins.

The plan:

- A `wsmbridge proxies` subcommand reads JSON lines on stdin from the session agent
  (`{op:set,id,title,app,x,y,w,h}` / `{op:remove,id}`, in guest points). For each Linux window it
  keeps a borderless, transparent NSWindow at the same place, owned by the matching stand-in (or the
  bridge), and reports back on stdout: the user activated it (Mission Control, Cmd-`, a click on an
  exposed part), and "now covered by macOS window W / uncovered" from CGWindowList z-order.
- The agent streams the Linux windows' geometry from Hyprland events (`movewindowv2`, `resizewindow`,
  plus `hyprctl clients` for the first sync) in macOS mode only, scaled to guest coordinates (the
  desktop is scaled to the monitor by wsm-coherence; it knows the factor).
- **Z-order**: when a macOS window is above a Linux window's proxy and overlaps it, the Linux window
  must look covered. Hyprland can't put a client under a layer-shell surface, so: either cut the
  covered area out of the Linux window (Hyprland has no per-window clip, so no); or hide the Linux
  window (`movetoworkspacesilent special:wsm-hidden`) and paint it inside the proxy from a capture.
  This is `wsm-coherence --export` (hyprland-toplevel-export, works on hidden windows) feeding the
  proxy the way `view` is fed. When it comes back to the front, show the real window again. Games
  then run natively whenever they're in front, which is when it matters.
- Mission Control thumbnails come for free once the proxy paints the capture.
- Test the bridge half in CI (`ci-test.sh`, a fake agent on stdin). The Hyprland half needs the real
  session.

**Built so far (2026-12-20), first run with macOS pending:** `wsmbridge proxies` (bridge) and
`crates/wsm-cli/src/proxies.rs` (agent, started in macOS mode, `[session] proxies = false` turns it
off). Each floating Linux window on the macOS workspace gets a proxy whose transparent content rect
lies under it, so macOS draws its title bar and shadow around the Linux window. Drag, resize,
zoom, minimise (to `special:wsm-min`), restore from the Dock, close and title-bar focus go back to
Hyprland; Hyprland's focus brings the proxy to the front. `ci-test.sh` drives a proxy through
AppKit on the macOS runner. Not done: the z-order part (covered Linux windows) above.

**Since then (2026-12-20, run with macOS):** proxies reconnect on their own (2 s, doubling to
30 s) when their SSH session ends, as it does when the session boots the VM before SSH is up, and
the bridge's stderr is logged. Each proxied Linux window loses Hyprland's look in macOS mode
(`NATIVE_LOOK` in proxies.rs: border, rounding, shadow, blur, dim, opacity, animations, through
`set_prop`) and gets it back in Linux mode, so the macOS title bar meets it edge to edge.

**reims-vgpu's own window as the desktop (`gpu_window = true`).** Headless reims (the default)
currently hands QEMU and the GPU exporter an all-black display on this machine, though macOS
draws: with its own window the same boot shows the desktop, and VNC reads it too. Not yet
explained; the export patch is not it (off, still black). With `gpu_window`, the proxies' loop
treats the window (class `reims-vgpu`, `DESKTOP_CLASS`) as the macOS desktop: floating, exactly
over the guest monitor, frameless, lowered under the Linux windows whenever Hyprland raises it,
on the macOS workspace in macOS mode and on `special:wsm` in Linux mode. wsmd starts it with
`REIMS_VGPU_WINDOW_CAPTURE=0`, so a click into macOS never captures the pointer or keyboard.
`provider::tests::linux_gpu_argv_is_reims_vgpu_with_vnc` reads the real config: it fails on a
machine with `gpu_window = true`.

### B. Linux mode: render occluded macOS windows

Linux mode crops each macOS window out of the single VNC framebuffer, so where macOS windows overlap,
the covered parts can't be shown (coherence masks them). Per-window capture fixes that:
ScreenCaptureKit (`SCStream` with `SCContentFilter(desktopIndependentWindow:)`) in the bridge,
encoded and sent to the host. Cost: encoding on a GPU-less guest is CPU-heavy; VideoToolbox's
H.264/HEVC encoder only helps with reims-vgpu (check whether it exposes a media engine; likely not).
A cheaper start: only for windows that are actually occluded, with JPEG at 30 fps. Needs Screen
Recording permission (see 2.4).

### C. GPU frames without the read-back (built; first macOS run pending)

The VNC path tops out well below 180 Hz at 2560x1440: each frame is drawn, copied to a staging
buffer (a second GPU wait), copied into QEMU's console, compared and encoded by VNC, sent over a
socket (~5.8 ms per 14.7 MB frame on loopback, measured) and copied again into shm, which Hyprland
then uploads (wl_shm full-frame commits top out at 174-175/s on the 180 Hz monitor, measured).

Now: `packaging/arch/reims/gpu-export.patch` adds `graphics/export.rs` to reims-vgpu. With
`REIMS_VGPU_EXPORT_SOCKET` (wsm sets `<instance>/gpu.sock` for GPU instances without
`gpu_window`) a thread draws display 0 into three exported linear XRGB8888 dma-bufs and tells the
client which one holds the next frame (wire format in the file's doc). wsm-coherence `--gpu SOCK`
(`gpu.rs`) imports them with `zwp_linux_dmabuf_v1` and attaches them to the desktop surface,
paced by frame callbacks; VNC then carries input only. In desktop mode coherence stops asking for
VNC frames, and the patched VNC refresh skips the read-back while no client asks, so QEMU
reads nothing. Apps mode still crops the VNC framebuffer.

Linear frames on NVIDIA: EGL lists LINEAR XR24 as `external_only` (sample only), Hyprland leaves
it out of its `zwp_linux_dmabuf_v1` modifiers, takes such a buffer anyway and shows **black**: an
earlier "180/s" was black frames. So coherence (`tile.rs`) checks the advertised modifiers and,
when the exporter's is missing, copies each frame on the GPU (EGL + GBM opened with `dlopen`, one
draw sampling the linear buffer as an external texture) into three GBM buffers in an advertised
layout (`0x300000000e08014` here). The copy takes 0.86 ms at worst; failing, coherence falls back
to VNC frames. `WSM_RENDER_NODE` picks the render node (default `/dev/dri/renderD128`).

Measured without macOS, in a bare QEMU with the real exporter: 179 frames/s on the 180 Hz
monitor, copy included. `REIMS_VGPU_EXPORT_TEST=1` makes the exporter draw a colour that changes
every frame instead of the display (black with no guest); sampled on screen with `grim`, the
colours changed every sample, so those are distinct frames, not repeated ones. (A test exporter that fills
GBM buffers through a CPU mapping shows partly drawn frames unless it brackets the writes with
`DMA_BUF_IOCTL_SYNC`: that's the test tool, not this path.) The exporter wakes
on a condvar at each present (no polling) and draws on an unshared queue. The stats line
(`wsm-coherence --stats`, or coherence.log at debug every 10 s) shows `GPU: N frames/s, guest M
presents/s, slowest draw, slowest copy`: with macOS running, guest presents/s is the rate macOS
itself draws, the ceiling of the rest. When no frame can be shown for 1 s, coherence.log says why
(no frame callback: the desktop layer is covered; or every buffer still with the compositor).

### D. Smaller items

- Mouse input for `wsm linux-window` views: Hyprland has no per-window pointer injection. Options: a
  virtual pointer (`zwlr_virtual_pointer_v1`) that warps the real cursor briefly (disruptive), or a
  nested approach. Keyboard works today.
- Tray: checkmark and radio entries (dbusmenu `toggle-type`/`toggle-state`), icons in menus, D-Bus
  signals (`NewIcon`, `LayoutUpdated`) instead of the bridge's 2 s polling.
- Move the clipboard watcher from JXA (`desktop.rs` `GUEST_WATCH`) to the bridge (`wsmbridge clip`,
  same line protocol). It costs less CPU, and images and files get handled natively.
- macOS notifications as Linux notifications (`notify-send`) instead of banner windows. Reading
  other apps' notifications needs the usernoted database (Full Disk Access) or Accessibility; a
  bridge subcommand with `AXObserver` on NotificationCenter's windows may be the least invasive.
- Linux app menus in the macOS menu bar (dbusmenu "global menu" through the stand-in).
- Drag and drop between macOS windows and Linux windows.
- Live desktop resize without a cold boot. reims-vgpu has a `resolution` property and maybe runtime
  modes. The plain VGA path doesn't.
- `geom.rs` still runs the JXA watcher until the bridge is installed (the agent restarts coherence
  after the first install). Once the bridge is proven, the JXA fallback could go.
- Windows support: upstream's platform. The owner said it can be dropped if it gets in the way. So
  far it costs only a cross-check in CI.

## 5. Known limits to explain to the owner, not bugs

- **No NVIDIA driver for macOS can exist.** Metal comes from reims-vgpu translating it to Vulkan on
  the host.
- **GPU instances can't be saved to disk.** They pause in memory instead.
- **Logging out of Hyprland closes Linux apps** (they're Wayland clients). Switching modes never
  does.
- **Tahoe 26.x is the last Intel macOS.** The base can't go further.
