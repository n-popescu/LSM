# WSM on Linux (Arch Linux)

WSM runs on Linux with **KVM** in place of WHPX. The CLI, daemon, instance layout, suspend/resume
and SSH plumbing are the same code; only the host layer differs:

| | Windows | Linux |
|---|---|---|
| hypervisor | QEMU + WHPX (WSM's patched build) | distribution QEMU + KVM |
| firmware | bundled OVMF | `edk2-ovmf` (`/usr/share/edk2/x64/OVMF_*.4m.fd`) |
| CLI ↔ daemon | owner-only named pipe | `$XDG_RUNTIME_DIR/wsm-<hash>.sock`, mode 0600 |
| QMP / serial / migration | Winsock AF_UNIX, ACL owner+SYSTEM | AF_UNIX socket files, mode 0600 in a 0700 dir |
| runtime home | `%LOCALAPPDATA%\wsm` | `$XDG_DATA_HOME/wsm` (`~/.local/share/wsm`) |
| `wsm mount` | WebDAV drive letter | `sshfs` into `~/wsm/<instance>` |
| desktop | GPU profile window (reims-vgpu, Metal) | QEMU GTK window on a Hyprland workspace, software-rendered; native Metal with a passed-through AMD GPU |
| clipboard | n/a | two-way text sync (`wsm clip`, started by `wsm gui start`) |

Core (headless) instances, lite and full bases, `exec`, `run --detach`, `cp`, `share`, suspend/resume
and idle auto-suspend all work. **Desktop on Hyprland, performance and GPU passthrough:
[HYPRLAND.md](HYPRLAND.md).**

## Install (Arch)

```sh
git clone https://github.com/n-popescu/LSM && cd LSM/packaging/arch
makepkg -si          # builds wsm + wsmd, pulls qemu-system-x86, qemu-img, edk2-ovmf, openssh
```

Without packaging: `cargo build --release` and put `target/release/{wsm,wsmd}` in the same directory
on your `PATH` (`wsm` starts `wsmd` from next to itself).

### One-time host setup

```sh
sudo usermod -aG kvm "$USER"                        # /dev/kvm access; log out and back in
echo 'options kvm ignore_msrs=1 report_ignored_msrs=0' | sudo tee /etc/modprobe.d/wsm-kvm.conf
echo 1 | sudo tee /sys/module/kvm/parameters/ignore_msrs   # apply now (the package installs the .conf)
sudo pacman -S --needed 7zip sshfs                  # base builds / wsm mount (optional)
```

`kvm.ignore_msrs=1` is required: macOS reads MSRs KVM doesn't emulate, and without it the guest panics
early in boot.

Copy the OpenCore templates (`firmware/opencore-intel.img`, `firmware/opencore-amd.img`) from the
WSM release ZIP to `/usr/share/wsm/firmware/` or `~/.local/share/wsm/runtime/firmware/`. Then:

```sh
wsm doctor
```

`doctor` checks QEMU (≥ 9.1, for the macOS XHCI interrupt mapping), KVM access, `ignore_msrs`,
OVMF, the OpenCore template, OpenSSH, disk space and optional tools, and prints the `pacman`
command for anything missing.

## Use

Same commands as on Windows:

```sh
wsm base build-lite --iso ~/Downloads/macOS\ Tahoe\ 26.3.iso   # or: wsm base import FILE.qcow2
wsm create
wsm                      # shell
wsm stop                 # suspend to ~/.local/share/wsm/instances/default/state.bin
wsm mount                # guest home at ~/wsm/default (sshfs); `wsm unmount` to remove
```

Bases and instances are portable between hosts: an instance whose manifest says
`accel = "whpx,hyperv=off"` runs with KVM on Linux (and the other way round). A saved state is
not portable across hypervisors; start such an instance with `wsm start --cold` once.

### Optional: systemd user service

`wsm` starts `wsmd` on demand. To have systemd supervise it instead:

```sh
systemctl --user enable --now wsmd
```

## Host smoke test (no macOS image needed)

```sh
cargo run --release -p wsm-core --example suspend_smoke          # KVM
cargo run --release -p wsm-core --example suspend_smoke -- tcg   # no /dev/kvm (CI, containers)
```

Boots a blank VM from WSM's own command line, suspends it to a file and resumes it. This exercises QEMU,
OVMF, the accelerator, QMP and the migration stream before a 1-18 GB base is involved.

## Performance notes (Linux)

- The suspend and resume streams use `splice`/`sendfile` (`std::io::copy` between a file and a Unix
  socket), so guest RAM never passes through userspace buffers. KVM's QEMU closes the stream at
  completion, so the Windows-only drain-until-idle wait doesn't apply.
- CLI ↔ daemon IO is blocking with kernel timeouts (no polling loop), and process liveness is a
  `/proc/<pid>/stat` read (start time guards against PID reuse) rather than a spawned process.
- Transparent hugepages (`always` or `madvise`) reduce EPT misses for multi-GB guests; `doctor` reports
  the setting.
- Keep instances on a local SSD filesystem (ext4, xfs, or btrfs with `chattr +C` on
  `~/.local/share/wsm/instances` to disable copy-on-write for the qcow2 files).
- vCPU threads are pinned one per physical core (highest cores first), and QEMU's other threads go
  to the cores left over (`WSM_PIN=0` turns this off). Instances that can't be suspended (PCI
  passthrough) get `+invtsc`, a stable clocksource for macOS.
- Per-app windows (`wsm gui apps`) go through QEMU's VNC server, which stock QEMU caps at ~33 Hz.
  `packaging/arch/qemu-wsm/build.sh` builds a patched `qemu-system-x86_64` into wsm's runtime
  directory; see [HYPRLAND.md](HYPRLAND.md#macos-apps-as-hyprland-windows-wsm-gui-apps).
