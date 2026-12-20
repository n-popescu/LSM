# WSM (Linux fork)

macOS Tahoe in QEMU/KVM, integrated with Hyprland as one shared desktop. Read
[docs/HANDOFF.md](docs/HANDOFF.md) first: setup on the real machine, the bring-up checklist, the
code map and the open work.

- Work on `main` directly; no new branches, no PRs unless asked.
- Commit as the owner (`n-popescu`). No attribution lines (`Co-Authored-By:`, `Claude-Session:`,
  "Generated with ..." footers) and no model names, in commits, PRs or code.
- Before pushing: `cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D warnings`.
  Keep the four CI jobs green (Linux, Arch, Windows cross-build, macOS bridge app).
- Changing `macos/bridge`: push, run `macos/bridge/fetch-ci-build.sh`, commit `packaging/macos/`
  (see HANDOFF.md section 3).
