# WSM on Linux (Arch Linux)

WSM runs on Linux with **KVM** in place of Windows' hypervisor. The CLI, daemon, instance layout,
suspend/resume and SSH plumbing are the same code as on Windows; the host layer differs, and Linux
adds the shared desktop session ([SESSION.md](SESSION.md)).

| | Windows | Linux |
|---|---|---|
| hypervisor | QEMU + WHPX (WSM's patched build) | distribution QEMU + KVM |
| firmware | bundled OVMF | `edk2-ovmf` (`/usr/share/edk2/x64/OVMF_*.4m.fd`) |
| CLI ↔ daemon | owner-only named pipe | `$XDG_RUNTIME_DIR/wsm-<hash>.sock`, mode 0600 |
| QMP / serial / migration | Winsock AF_UNIX, ACL owner+SYSTEM | AF_UNIX socket files, mode 0600 in a 0700 dir |
| runtime home | `%LOCALAPPDATA%\wsm` | `$XDG_DATA_HOME/wsm` (`~/.local/share/wsm`) |
| `wsm mount` | WebDAV drive letter | `sshfs` into `~/wsm/<instance>` |
| desktop | GPU profile window (reims-vgpu, Metal) | the shared session on Hyprland (two modes), or the desktop on a workspace; software-rendered, Metal on your GPU (`--gpu`, reims-vgpu), or native with a passed-through AMD GPU |
| apps | | one app list for both systems: launchers, Dock, Spotlight, Open With |
| clipboard | | text, images and files, both ways |
| sound | | macOS through PipeWire/PulseAudio/ALSA |
| files | `wsm share` | Linux user folders in macOS `~/Linux`, macOS home in the file manager |

Core (headless) instances, lite and full bases, `exec`, `run --detach`, `cp`, `share`, suspend/resume,
snapshots and idle auto-suspend all work.

- **Using macOS and Linux together:** [SESSION.md](SESSION.md)
- **Display, performance, GPU passthrough:** [HYPRLAND.md](HYPRLAND.md)

## Install (Arch)

```sh
git clone https://github.com/n-popescu/LSM && cd LSM/packaging/arch
makepkg -si          # builds wsm, wsmd, wsm-coherence; pulls qemu-system-x86, qemu-img, edk2-ovmf, openssh
```

Optional packages, each used by one feature (`wsm doctor` says which are missing):

```sh
sudo pacman -S --needed qemu-ui-gtk wl-clipboard sshfs librsvg desktop-file-utils 7zip
#                       GTK display  clipboard    files  SVG icons "Open With" cache  base builds
```

Without packaging: `cargo build --release` and put `target/release/{wsm,wsmd,wsm-coherence}` in the
same directory on your `PATH` (`wsm` starts `wsmd` and `wsm-coherence` from next to itself).

### One-time host setup

```sh
sudo usermod -aG kvm "$USER"                        # /dev/kvm access; log out and back in
echo 'options kvm ignore_msrs=1 report_ignored_msrs=0' | sudo tee /etc/modprobe.d/wsm-kvm.conf
echo 1 | sudo tee /sys/module/kvm/parameters/ignore_msrs   # apply now (the package installs the .conf)
```

`kvm.ignore_msrs=1` is required: macOS reads MSRs that KVM doesn't emulate, and without it the guest
panics early in boot.

Copy the OpenCore templates (`firmware/opencore-intel.img`, `firmware/opencore-amd.img`) from the WSM
release ZIP to `/usr/share/wsm/firmware/` or `~/.local/share/wsm/runtime/firmware/`. Then:

```sh
wsm doctor
```

`doctor` checks QEMU (9.1 or newer, for the macOS XHCI interrupt mapping), KVM access, `ignore_msrs`,
OVMF, the OpenCore template, OpenSSH, disk space and the optional tools, and prints the `pacman`
command for anything missing.

## First steps

```sh
wsm base build --iso ~/Downloads/macOS\ Tahoe\ 26.3.iso    # full base, 1-2 h unattended (desktop)
# or: wsm base build-lite --iso ...   (8 min, headless only)   or: wsm base import FILE.qcow2
wsm create                 # instance "default", sized for this machine and monitor
wsm                        # a shell in macOS
wsm mode                   # the shared desktop session (Hyprland)
wsm stop                   # suspend to ~/.local/share/wsm/instances/default/state.bin
```

Bases and instances are portable between hosts: an instance whose manifest says
`accel = "whpx,hyperv=off"` runs with KVM on Linux (and the other way round). A saved state is not
portable across hypervisors, so start such an instance once with `wsm start --cold`.

### The service

`wsm` starts `wsmd` on demand. To have systemd supervise it, and to keep macOS resumed in the
background from login:

```sh
systemctl --user enable --now wsmd
wsm background always       # or on-demand (default) / off; see SESSION.md
```

## Snapshots

Before an update or an experiment, stop or suspend the instance and take a snapshot:

```sh
wsm stop                           # suspend (or: wsm stop --shutdown)
wsm snapshot save before-update    # no name: the current date and time
wsm snapshot list
wsm snapshot restore before-update # rewinds the disk; a saved suspend state is discarded
wsm snapshot delete before-update
```

Snapshots are internal to the instance's own qcow2 overlay (and the data disk of a lite instance), plus
a copy of the UEFI variables. The base image is never touched. They cost only the blocks that change
afterwards. A suspended instance stays suspended across `save`. `restore` makes the next start a cold
boot, because the saved memory no longer matches the disk.

## Host smoke test (no macOS image needed)

```sh
cargo run --release -p wsm-core --example suspend_smoke          # KVM
cargo run --release -p wsm-core --example suspend_smoke -- tcg   # no /dev/kvm (CI, containers)
WSM_AUDIO=wav cargo run --release -p wsm-core --example suspend_smoke -- tcg   # with the sound device
```

This boots a blank VM from WSM's own command line, suspends it to a file and resumes it. It exercises
QEMU, OVMF, the accelerator, QMP, the migration stream and (with `WSM_AUDIO`) unplugging and
replugging the sound device, before a 1-18 GB base is involved.

## Performance notes

- The suspend and resume streams use `splice`/`sendfile` (`std::io::copy` between a file and a Unix
  socket), so guest RAM never passes through userspace buffers.
- CLI ↔ daemon IO is blocking with kernel timeouts (no polling loop), and process liveness is a
  `/proc/<pid>/stat` read (start time guards against PID reuse) rather than a spawned process.
- Transparent hugepages (`always` or `madvise`) reduce EPT misses for multi-GB guests; `doctor` reports
  the setting.
- Keep instances on a local SSD filesystem (ext4, xfs, or btrfs with `chattr +C` on
  `~/.local/share/wsm/instances` to disable copy-on-write for the qcow2 files).
- vCPU threads are pinned one per physical core (highest cores first), and QEMU's other threads go to
  the cores left over (`WSM_PIN=0` turns this off). Instances that can't be suspended (PCI
  passthrough) get `+invtsc`, a stable clocksource for macOS.
- The clipboard bridge is event-driven on both sides, and app-list and settings syncs only redo what
  changed, so an idle session costs next to nothing beyond drawing the screen.
- Display and frame rate: [HYPRLAND.md](HYPRLAND.md#performance-what-to-expect).

**Host sleep.** While the PC sleeps, a running macOS guest's clock stops. The service notices the jump
(wall clock against the monotonic clock, checked every 15 s) and sets the guest clock again over SSH,
as it does after `wsm start` resumes a suspended instance.

## Diagnostics: doctor, logs, report

**`wsm doctor`** checks everything that decides whether macOS runs and how well, grouped by area:
- host: CPU frequency governor, hugepages, free memory, CPU pressure;
- virtualization: KVM, `ignore_msrs`;
- QEMU and firmware;
- desktop: Hyprland, monitor and desktop size, display backend, clipboard, sound, session agent,
  login session, config file;
- graphics: GPUs macOS can drive, IOMMU, VFIO;
- storage: free space; btrfs copy-on-write, tmpfs or network filesystems;
- tools, the wsm service, and recent warnings and errors in the logs.

For each **running** VM it also checks whether QMP answers quickly, whether the vCPUs are pinned,
which refresh rate QEMU got and whether SSH answers, and it takes a one-second health sample. For each
**stopped** VM it runs `qemu-img check` on its disks, so corruption after a host crash or a full disk
shows up before macOS meets it. Each check is `ok`, `info`, `warn` or `FAIL`, and the report ends with
a numbered list of what to fix and how. `--json` gives the same data for scripts. The exit code is 1
when anything fails.

**Logs.** Every process writes its own log under `~/.local/share/wsm/logs/` (`wsm.log`, `wsmd.log`,
`coherence.log`, `linux-window.log`). Each line has a UTC timestamp, level, pid and thread (`req-12` is
the daemon's 12th request). Files rotate at 8 MiB and three generations are kept. Per-instance logs are
in `instances/<name>/logs/` (`qemu.err.log`, `serial.log`, `serial-timed.log`).

```sh
wsm logs                      # the daemon, last 80 lines
wsm logs -f -l warn           # follow, warnings and errors only
wsm logs wsm -g session       # the session agent: apps, files, settings, tray, clipboard
wsm logs wsmd --since 1h -g slow
wsm logs qemu                 # QEMU's stderr for --name (default instance)
wsm logs boot                 # macOS console with seconds since QEMU started
wsm logs --list               # every log file, size and age
```

What shows up without asking:
- **`slow:` warnings.** Each step has a time budget: resume (5 s), cold boot to SSH (60 s), saving
  state (2 s + 1 s per GiB of RAM), QMP answers (1 s), hyprctl (0.5 s), wsmd pings (0.5 s), SSH
  commands (10 s), frame copies in per-app mode (12 ms). Anything over budget is logged as a warning,
  and the CLI prints it on the terminal.
- **Stuck requests.** wsmd warns about a request still running after 10 s, 30 s, 1 min, 2 min, and so
  on, naming the command and the instance.
- **`health '<vm>':` warnings.** Every 15 s wsmd samples each running VM and warns when something holds
  it back: vCPUs waiting for a host CPU, QEMU's main thread (display, VNC, disk I/O) saturated, guest
  RAM swapped out on the host, or host memory, CPU or I/O pressure (PSI). The full numbers are logged
  at debug level (`wsm logs -g health`).
- **QEMU exits.** The exit status, plus the end of `qemu.err.log` when QEMU didn't exit cleanly.
- **Guest trouble.** macOS kernel panics, watchdog timeouts and jetsam kills seen on the serial console
  are logged as errors.
- **Panics in wsm itself.** These are logged with a backtrace before the process exits.

Levels: `WSM_LOG=trace|debug|info|warn|error|off` sets what goes to the files (default `debug`).
`WSM_LOG_STDERR=...` sets what goes to the terminal (the CLI's default is `warn`; `-v` and `-vv` raise
it).

**`wsm report`** writes `wsm-report-<time>.tar.gz` for a bug report. It contains the doctor output
(text and JSON), the end of every log, per-instance manifests (Mac serial numbers, UUID and MAC address
redacted) and basic system information. SSH keys, disks, saved RAM and the daemon token are never
included. Logs contain local paths and the macOS console output, so read the bundle before sharing it.
