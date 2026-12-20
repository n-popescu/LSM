# Two desktops in one session: Linux mode and macOS mode

One Hyprland session, two ways to use it, one key to switch:

| | Linux mode | macOS mode |
|---|---|---|
| Desktop | your Hyprland (bar, wallpaper, tiling, binds) | the macOS desktop: menu bar, Dock, Finder, full screen |
| The other system's apps | each macOS window is its own Hyprland window | each Linux window floats on the macOS desktop |
| Super key | your Hyprland binds | Command, for macOS (your binds are off) |
| App launcher | yours | the launcher key opens macOS's Apps/Launchpad |
| App launchers | yours lists macOS apps too | Spotlight, Launchpad/Apps list Linux apps too |
| Taskbar / Dock | Waybar shows macOS windows with their icons | the Dock shows running Linux apps |

```sh
wsm mode            # toggle (also: wsm mode macos / linux / status)
```

The toggle key is **Super+Ctrl+M** in both modes. Switching takes a fraction of a second: the VM keeps
running, and only how its screen is shown changes.

## Setup

```sh
sudo pacman -S --needed wl-clipboard librsvg        # clipboard; SVG app icons for the macOS Dock
wsm doctor                                          # Desktop section: display, session agent
```

Optional but recommended: build the patched QEMU (`/usr/share/wsm/qemu-wsm/build.sh`, see
[HYPRLAND.md](HYPRLAND.md)). Both modes draw macOS through wsm's own viewer over QEMU's VNC socket,
which stock QEMU caps at about 33 fps; the patched build follows your monitor's refresh rate. With it,
`display = "auto"` (the default) uses the viewer, so the VM no longer depends on the compositor.

To have the agent ready as soon as Hyprland starts, add to `~/.config/hypr/hyprland.conf`:

```
exec-once = wsm session agent
```

Otherwise the first `wsm mode` starts it.

### The "macOS (wsm)" login session

The package installs `/usr/share/wayland-sessions/wsm-macos.desktop`. Pick **macOS (wsm)** in your
login manager (SDDM, GDM, greetd/tuigreet, ly) to boot straight into macOS mode: it runs your normal
Hyprland config, starts the agent in macOS mode, and when you log out it suspends the VM
(`on_exit = "suspend"`; or `keep`, `shutdown`). You can still switch to Linux mode with the toggle key.

To log out safely from either session: `wsm session exit` (it suspends a VM whose screen is a GTK
window first, because that window, and with it the VM, dies with the compositor).

## What macOS mode does

- **The macOS screen becomes the desktop.** wsm-coherence puts it on the compositor's bottom layer
  (wlr-layer-shell), under every window, scaled to the monitor. Clicking it gives macOS the keyboard;
  clicking a Linux window gives it back.
- **Hyprland goes to a workspace named `macOS`** and runs your `hide_bar` command (default: toggle
  Waybar with SIGUSR1). Your binds are replaced by a small submap: the toggle key, the launcher key,
  and Super+Ctrl+drag to move (left button) or resize (right button) Linux windows. Every other Super
  shortcut reaches macOS as Command.
- **Linux windows float on top.** A Linux app started in macOS mode opens floating and centred. They
  are drawn by Hyprland on your GPU at full speed, so a game runs exactly as it does in Linux mode
  (fullscreen covers everything, as usual).
- **Linux apps are macOS apps.** Each application in your menus (its `.desktop` file) gets a
  stand-in in the guest's `~/Applications/Linux`, with its name and icon, and a "Linux" folder appears
  in the Dock next to the Trash. In macOS:
  - opening a stand-in launches the Linux app, or raises it if it is running;
  - a running Linux app shows as running in the Dock; Dock clicks and Cmd-Tab raise its window
    (a window on another workspace is brought to the `macOS` workspace);
  - quitting it from the Dock or with Cmd-Q closes its Linux windows (the app asks about unsaved work);
  - windows with no `.desktop` file (a Steam game, a script) get a stand-in named after the window,
    with the Steam icon for Steam games.
- **Back to Linux mode** puts things back: the bar, your binds, the workspace you were on, and every
  window macOS mode moved returns to its workspace (tiled again if it was). Windows opened in macOS
  mode join that workspace.

The stand-ins are built once with `osacompile` (a minute or so for a hundred apps, in the background
after the first switch) and rebuilt only when an app's name or icon changes. Uninstalled apps lose
theirs.

## One app list for both systems

Whichever mode you are in, the launcher you are looking at lists the apps of both systems:

- **In Linux**, every macOS app (in `/Applications`, `/System/Applications`, their `Utilities` and
  `~/Applications`) has a desktop entry, `~/.local/share/applications/wsm-macos-<bundle id>.desktop`,
  with its real icon. Rofi, wofi, fuzzel, tofi, anyrun, walker, nwg-drawer and desktop menus pick them
  up like any app. Choosing one runs `wsm open-app`, which resumes the VM if needed and opens the app.
  In Linux mode its windows become Hyprland windows whose class matches the entry
  (`wsm.macos.<app>`), so Waybar's taskbar, `hyprctl clients` and window switchers show the macOS app's
  name and icon.
- **In macOS**, every Linux app has a stand-in in `~/Applications/Linux`, so Spotlight (Cmd+Space),
  Launchpad / the Apps view, Finder and the Dock's "Linux" folder all find it.
- When both systems have an app of the same name, they are told apart: "Firefox (macOS)" in Linux,
  "Firefox (Linux)" in macOS.

Both lists are refreshed each time the session agent starts (in the background, only what changed),
or on demand:

```sh
wsm apps            # refresh both directions now
wsm apps list       # the macOS apps your Linux launchers see
wsm open-app Safari # by name, bundle id (com.apple.Safari) or path
```

## Settings

`~/.config/wsm/config.toml` (every key optional):

```toml
display = "auto"          # auto | gtk | viewer
background = "on-demand"  # see below

[session]
instance = "default"      # the VM the session uses
start_mode = "linux"      # mode the agent starts in (the login session always starts in macOS mode)
toggle_key = "SUPER CTRL, M"
launcher_key = "SUPER, A"
on_exit = "suspend"       # login session, on logout: suspend | keep | shutdown
hide_bar = "pkill -USR1 -x waybar"
show_bar = "pkill -USR1 -x waybar"
dock_apps = true          # Linux apps in the macOS Dock
```

Keys use Hyprland's bind syntax (`MODS, key`). **`launcher_key = "SUPER, A"` takes Command+A
(Select All) away from macOS**, because macOS sees Super as Command. If you want Select All back, use
another key, for example `"SUPER, SPACE"` (Spotlight's own key) or `"SUPER ALT, A"`.

## Background: keep the VM running or not

```sh
wsm background              # show
wsm background always       # resume at login and never idle-suspend: switching is always instant
wsm background on-demand    # start when used, suspend after the instance's idle time (default)
wsm background off          # suspend a minute after nothing uses it (no shell, command or session)
```

`always` enables the `wsmd` user service so it starts at login. While a session agent runs, the VM is
in use, so it is never idle-suspended in any mode.

## Limits (honest)

- **macOS itself has no GPU.** There is no macOS driver for NVIDIA (or any recent) GPUs. The macOS
  desktop and macOS apps are rendered in software on the CPU, the same as in `wsm gui`. Linux apps
  and games on top of it are not affected: they run natively.
- **Linux windows keep their own title bars**, and their menus stay inside them. The macOS menu bar
  shows the stand-in's name, not the Linux app's menus.
- **Tray icons** (Waybar's tray, StatusNotifierItem) are not mirrored into the macOS menu bar.
- **Stacking**: Linux windows are always above the macOS desktop and its windows. A macOS window
  cannot be placed in front of a Linux window. Move the Linux window, or switch with Cmd-Tab.
- **Spotlight** needs indexing, which costs CPU for a while after the first boot (older versions of
  `wsm tune` turned it off; the session turns it back on for the system volume).
- **Quitting a stand-in closes the app**, including when macOS shuts down or logs out.
- The launcher key opens `Apps` (macOS Tahoe) or `Launchpad` and gives macOS the keyboard.

## Troubleshooting

| Symptom | Look at |
|---|---|
| `wsm mode` hangs or fails | `wsm logs wsm -g session`; `wsm doctor` (Desktop) |
| Desktop black or frozen | `wsm logs coherence`; is the VM running (`wsm status`)? |
| Dock has no Linux apps | `wsm logs wsm -g "linux apps"` (SSH must work: `wsm exec true`) |
| Launcher has no macOS apps | `wsm apps`, then `wsm logs wsm -g "mac apps"` |
| Spotlight misses Linux apps | `mdutil -s /` in macOS: indexing must be enabled |
| Stand-in does nothing | in macOS: `cat ~/.wsm/bridge`, then `curl http://10.0.2.2:PORT/TOKEN/alive/firefox` |
| Super shortcuts go to Hyprland in macOS mode | another `submap` in your config? `hyprctl submap` |
| VM gone after logging out | display is GTK: set `display = "viewer"` or use `wsm session exit` |
