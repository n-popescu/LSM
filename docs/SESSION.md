# One machine, two systems: the shared session

This is the part of WSM that makes macOS and Linux feel like one computer. You run Hyprland as
usual, macOS runs in a VM next to it, and you switch between two ways of using the machine with one
key:

| | Linux mode | macOS mode |
|---|---|---|
| Desktop | your Hyprland: bar, wallpaper, tiling, binds | the macOS desktop: menu bar, Dock, Finder, full screen |
| The other system's apps | each macOS window is a Hyprland window | each Linux window floats on the macOS desktop |
| Super key | your Hyprland binds | Command, for macOS (your binds are off) |
| App launcher | yours (rofi, wofi, fuzzel...), with macOS apps in it | Spotlight, Launchpad/Apps, with Linux apps in them |
| Taskbar / Dock | Waybar shows macOS windows with their icons | the Dock shows running Linux apps |

Whichever mode you are in, the two systems share apps, files, "Open With", the clipboard, sound,
notifications, appearance, the time zone, the keyboard layout and one login.

```sh
wsm mode            # toggle (also: wsm mode macos / linux / status)
```

The toggle key is **Super+Ctrl+M** in both modes. Switching takes a fraction of a second, because
the VM keeps running and only the way its screen is shown changes.

Contents: [Setup](#setup) · [The two modes](#the-two-modes) · [Apps](#apps-one-list-for-both-systems)
· [Files](#files) · [Open With](#open-with-across-systems) · [Clipboard](#clipboard) ·
[Sound](#sound) · [Notifications](#notifications) · [Tray icons](#tray-icons) ·
[Appearance and settings](#appearance-time-zone-keyboard) · [Login and lock](#one-login-one-lock) ·
[Screen size](#screen-size) · [Keys](#keys) · [Background](#keep-the-vm-running-or-not) ·
[config.toml](#configtoml) · [Limits](#limits) · [Troubleshooting](#troubleshooting)

## Setup

You need a **full base** (`wsm base build --iso ...`) and an instance (`wsm create`). See
[LINUX.md](LINUX.md) for installing WSM on Arch.

```sh
sudo pacman -S --needed wl-clipboard sshfs librsvg     # clipboard, macOS home in Linux, SVG app icons
wsm doctor                                             # the Desktop section checks all of this
```

**Strongly recommended:** build the patched QEMU (`/usr/share/wsm/qemu-wsm/build.sh`, details in
[HYPRLAND.md](HYPRLAND.md#frame-rate-the-patched-qemu)). Both modes draw macOS through wsm's own
viewer over QEMU's VNC socket. Stock QEMU caps that at about 33 fps, while the patched build follows
your monitor's refresh rate. With it, `display = "auto"` (the default) uses the viewer, so the VM no
longer depends on the compositor and survives logging out of Hyprland.

To have everything ready as soon as Hyprland starts, add this to `~/.config/hypr/hyprland.conf`:

```
exec-once = wsm session agent
```

or, with a Lua config (`hyprland.lua`, Hyprland 0.57+):

```lua
hl.on("hyprland.start", function() hl.exec_cmd("wsm session agent") end)
```

Otherwise the first `wsm mode` (or the first macOS app you open from a launcher) starts it. The agent
does its setup once per start, in the background: it logs macOS in, shares the folders, syncs both app
lists and applies your settings. Nothing waits for it.

### The "macOS (wsm)" login session

The package installs `/usr/share/wayland-sessions/wsm-macos.desktop`. Pick **macOS (wsm)** in your
login manager (SDDM, GDM, greetd/tuigreet, ly) to boot straight into macOS mode. It runs your normal
Hyprland config and starts the agent in macOS mode. When you log out, it suspends the VM
(`on_exit = "suspend"`; the alternatives are `keep` and `shutdown`). The toggle key still takes you
to Linux mode whenever you want.

### Switch modes, don't log out

Both modes are the **same login session**: one Hyprland, one macOS user session, the same apps.
Switching with the toggle key (or `wsm mode toggle`) never closes anything. A Discord call, a game, a
download or a terminal started in Linux mode keeps running in macOS mode (floating over the macOS
desktop, and in the Dock as its stand-in), and every macOS app stays open when you go back. The two
login-manager entries only choose which mode you start in, so pick one and toggle from there.
`[session] start_mode = "macos"` makes your normal Hyprland start in macOS mode too.

Logging out is different. Linux apps are Wayland clients, and they close when Hyprland exits. No
compositor can keep them alive across a logout. macOS survives a logout: the "macOS (wsm)" session
suspends the VM, which keeps its apps open (GPU instances are paused in memory), and a plain
Hyprland session leaves it running.

`wsm session exit` is the safe way to log out. If Linux apps are open, it lists them and asks first:
on a terminal it prompts, and from a key bind it shows a notification so a second press within 10
seconds confirms. `--force` skips the question. If the VM's screen is a GTK window, it suspends the
VM first, because that window, and the VM with it, dies with the compositor. Bind it in place of
Hyprland's own `exit`:

```ini
bind = SUPER SHIFT, E, exec, wsm session exit
```

```lua
hl.bind("SUPER + SHIFT + E", hl.dsp.exec_cmd("wsm session exit"))
```

(HyDE already uses Super+Shift+E for its file menu. Pick another combination there, such as
Super+Ctrl+Shift+E.)

## The two modes

### macOS mode

- **The macOS screen becomes the desktop.** wsm-coherence puts it on the compositor's bottom layer
  (wlr-layer-shell), under every window, scaled to the monitor. Clicking it gives macOS the keyboard;
  clicking a Linux window gives it back.
- **Hyprland switches to a workspace named `macOS`** and runs your `hide_bar` command (by default
  this toggles Waybar with SIGUSR1). Your binds are replaced by a small submap: the toggle key, the
  launcher key, and Super+Ctrl+drag to move (left button) or resize (right button) Linux windows.
  Every other Super shortcut reaches macOS as Command.
- **Linux windows float on top.** A Linux app started in macOS mode opens floating and centred.
  Hyprland draws it on your GPU at full speed, so a game runs exactly as it does in Linux mode
  (fullscreen covers everything, as usual).
- **Linux apps behave like macOS apps.** They are in the Dock, Spotlight, Launchpad/Apps and Cmd-Tab
  (see [Apps](#apps-one-list-for-both-systems)).

### Linux mode

- **Each macOS window is its own Hyprland window**, labelled `wsm.macos.<app>` (Safari is
  `wsm.macos.safari`), and the macOS menu bar is a window of its own. Tile, float and move them
  between workspaces like any Linux app.
- Window positions come from macOS through the WSM Bridge app (every 16 ms over one SSH stream;
  without the app, a JXA script every 50 ms); pixels come from QEMU's VNC socket.
  Each window shows only its own part of the macOS screen. Menus and popups appear inside the window
  that owns them. Clicking a window raises the macOS app underneath it. Closing one sends Cmd+W.
- macOS decides window sizes, so float them rather than tiling them:

  ```ini
  windowrulev2 = float, class:^(wsm\.macos\.)
  windowrulev2 = noborder, class:^(wsm\.macos\.)
  ```

  In `hyprland.lua`: `hl.window_rule({ name = "wsm_macos_windows", match = { class = "^(wsm\\.macos\\.)" }, float = true, border_size = 0 })`.

**Switching back to Linux mode** restores everything: the bar, your binds, the workspace you were on.
Every window that macOS mode moved returns to its own workspace, tiled again if it was tiled. Windows
opened in macOS mode join the workspace you return to.

## The WSM Bridge app

wsm ships a small native macOS app, **WSM Bridge**, and installs it in the guest at
`~/Applications/WSM Bridge.app` when the session agent starts (and on `wsm linux-window`). It is
updated whenever wsm brings a new version. It is the one way in and out of macOS for things the
desktop needs:

- **Window list** for Linux mode (`wsmbridge windows`): a native CoreGraphics query every 16 ms,
  streamed over one SSH connection, which replaces a JXA script polled every 50 ms. Windows follow
  macOS moves within a frame, and the guest uses less CPU.
- **Linux windows as macOS windows** (`wsm linux-window`): each one is a real macOS window (its own
  title, Mission Control, Cmd-Tab, resize, close) instead of a Safari tab. Typing goes back to the
  Linux window with Cmd as Ctrl. Resizing the macOS window resizes the Linux one, and closing it
  closes the Linux window.

It is built from `macos/bridge` on a macOS CI runner (universal, ad-hoc signed) and embedded in
`wsm`. `wsm doctor` says whether the guest has the current version. Without it, wsm falls back to
the JXA window list and Safari.

## Apps: one list for both systems

Whichever launcher you are looking at lists the apps of both systems.

**macOS apps in Linux.** Every macOS app (in `/Applications`, `/System/Applications`, their
`Utilities` folders and `~/Applications`) gets a desktop entry with its real icon, in
`~/.local/share/applications/wsm-macos-<bundle id>.desktop`. Rofi, wofi, fuzzel, tofi, anyrun,
walker, nwg-drawer and desktop menus pick them up like any app. Choosing one runs `wsm open-app`, which
resumes the VM if needed and opens the app. In Linux mode, the app's windows become Hyprland windows
whose class matches the entry, so Waybar's taskbar, `hyprctl clients` and window switchers show the
macOS app's name and icon.

**Linux apps in macOS.** Every application in your Linux menus (each `.desktop` file) gets a stand-in
app in the guest's `~/Applications/Linux`, with its name and icon. A "Linux" folder appears in the Dock
next to the Trash. In macOS:
- Spotlight (Cmd+Space), Launchpad / the Apps view and Finder find them;
- opening a stand-in launches the Linux app, or raises it if it is already running;
- a running Linux app shows as running in the Dock, and Dock clicks and Cmd-Tab raise its window (a
  window on another workspace is brought to the `macOS` workspace);
- quitting it from the Dock or with Cmd-Q closes its Linux windows (the app asks about unsaved work);
- windows with no `.desktop` file (a Steam game, a script's window) get a stand-in named after the
  window, with the Steam icon for Steam games.

When both systems have an app with the same name, they are told apart: "Firefox (macOS)" in Linux,
"Firefox (Linux)" in macOS.

Both lists refresh each time the agent starts. Only what changed is redone, so after the first time
it takes seconds. To refresh or use them by hand:

```sh
wsm apps                       # refresh both directions now
wsm apps list                  # the macOS apps your Linux launchers see
wsm open-app Safari            # by name, bundle id (com.apple.Safari) or path
wsm open-app Preview ~/Documents/report.pdf
```

The stand-ins are built with `osacompile` (a minute or so for a hundred apps, the first time) and
rebuilt only when an app's name, icon or file types change. Stand-ins of uninstalled apps are removed.

## Files

Your files are the same files on both sides, not copies:

| | where | how |
|---|---|---|
| Linux folders in macOS | `~/Linux/Desktop`, `Documents`, `Downloads`, `Music`, `Pictures`, `Videos` in macOS, with `~/Linux` in Finder's sidebar | WebDAV served by wsmd on the host's loopback, mounted by macOS |
| macOS home in Linux | `~/wsm/<instance>` (`~/wsm/default`), bookmarked as "macOS" in Nautilus, Thunar, Nemo and the GTK file chooser | sshfs |

The Linux folders are your XDG user folders (`~/.config/user-dirs.dirs`, so localised names such as
`~/Téléchargements` work). They appear in macOS under their English names. Only these folders are
shared, never your whole home: dotfiles (SSH keys, browser profiles, tokens) stay out of the VM.

Save work in a shared folder and both systems see it instantly. The macOS home mount needs `sshfs` and
is removed when the agent stops. `share_folders = false` turns all of this off. `wsm share DIR` shares
any other folder by hand (at `~/win/<name>` in macOS), and `wsm mount` mounts the macOS home without the
agent.

## Open With, across systems

**Linux files in macOS apps.** Each macOS app's desktop entry lists the file types the app declares
(its `CFBundleDocumentTypes`, translated to MIME types), so Nautilus, Thunar, Dolphin and `xdg-open`
offer "Open With → Preview", "Pages", "Pixelmator" and so on. A file in a shared folder opens in place,
so saving in macOS saves the Linux file. A file anywhere else is copied into macOS first
(`~/.wsm/from-linux`), and then changes stay in that copy. To make a macOS app the default for a type:
`xdg-mime default wsm-macos-com.apple.Preview.desktop application/pdf`.

**macOS files in Linux apps.** Each stand-in declares the file types of its Linux app (from its
`MimeType=` line), so Finder's "Open With" offers "GIMP", "VLC", "LibreOffice" and so on. Linux apps
are registered as alternate handlers, so they never take over a default from a Mac app; you choose them
in "Open With" or "Get Info → Open with". Files in `~/Linux/...` open in place. A file elsewhere in the
macOS home opens through the sshfs mount, and anything else (a mounted DMG, `/tmp`) is copied to
`~/.cache/wsm/from-macos/` first.

**Links.** Linux apps that handle `x-scheme-handler/https` (Firefox, Chromium...) also declare those
URL schemes. You can therefore pick a Linux browser as macOS's default browser (System Settings →
Desktop & Dock → Default web browser), and links clicked in macOS then open in it.

## Clipboard

Copy on one side, paste on the other. Text, images and files all work:

- **Text** both ways.
- **Images** (a screenshot, an image copied in a browser or an image editor) both ways, as PNG.
- **Files** copied in Finder paste into Nautilus/Thunar, and the other way round, when they are in
  the shared folders (or, from Linux, in the macOS home mount). Files elsewhere paste as their paths in
  text.

It runs as `wsm clip sync`, which the agent and `wsm gui start` start, and it is event-driven on both
sides: `wl-paste --watch` on Linux and a pasteboard watcher in macOS. Nothing is polled over SSH, so an
idle clipboard costs nothing. It needs `wl-clipboard` and a logged-in macOS desktop session (which the
agent makes sure of).

## Sound

macOS plays through your Linux sound server: PipeWire, PulseAudio or ALSA, whichever is running
(`audio = "auto"`). The VM gets a USB audio device, which macOS supports natively, so there is nothing
to install in macOS. Volume, output device and per-app volume are controlled on Linux as usual
(pavucontrol and Waybar's pulseaudio module show "QEMU"). The device is unplugged for a moment while
the VM is suspended and plugged back in on resume. `audio = "off"` removes it.

## Notifications

- **macOS notifications in Linux mode** appear as their own small windows, pinned to every workspace
  in the top-right corner, without taking focus. Click one to act on it in macOS.
- **Linux notifications in macOS mode**: mako, dunst or swaync draw on the overlay layer, above the
  macOS desktop, so they show as usual.

## Tray icons

- **Linux tray icons in macOS**: each icon in Waybar's tray (Steam, Discord, nm-applet, anything
  using StatusNotifierItem) gets its own item in macOS's menu bar, with its real icon (the app's
  pixmap or its themed icon; SVG icons need `rsvg-convert` or ImageMagick). Its menu has
  "Open <app>" (the icon's click) and then the app's own menu, submenus and greyed-out entries
  included. Icons come and go with the apps, and changes show within 2 seconds. The WSM Bridge app
  does this; without it, a text-only "Linux" menu with one submenu per icon takes its place. It needs
  a tray host on Linux (Waybar's `tray` module, or any StatusNotifierWatcher). `tray = false` turns
  it off.
- **macOS menu bar extras in Linux mode** need nothing: they are part of the macOS menu bar, which
  Linux mode shows as its own window.

## Appearance, time zone, keyboard

With `sync_settings = true` (the default), macOS follows Linux each time the agent starts and each
time you switch to macOS mode. Only what differs is changed.

| | from Linux | in macOS |
|---|---|---|
| Dark or light | `gsettings` `color-scheme` (what GTK/libadwaita apps and portals use), else the GTK theme name | Appearance |
| Time zone | `/etc/localtime` | Date & Time |
| Keyboard layout | Hyprland's `input:kb_layout`/`kb_variant`, else `localectl` | Input source (French, German, Swiss, US International...; unknown layouts are logged and left alone) |
| Wallpaper (opt-in) | hyprpaper or swww | Desktop picture (`sync_wallpaper = true`) |

The first change of appearance or wallpaper makes macOS ask once whether wsm may control "System
Events". Allow it. Keyboard layouts that cannot be switched live are applied at the next macOS login.

## One login, one lock

- **macOS logs itself in** with the instance's own random password, which is generated at first
  boot and never leaves the VM. You never see a macOS login window: logging in to Linux is enough.
- **macOS never locks itself**, sleeps its display or starts a screen saver. Locking is Linux's job:
  hyprlock covers macOS too (in either mode), and a suspended VM cannot be used at all.
- **Host sleep**: when the PC wakes up, wsmd notices the clock jump and sets macOS's clock again.

## Screen size

macOS draws the desktop at a fixed size chosen at boot. By default it matches your monitor; panels
above about 6 megapixels (4K, 5120x1440) get exactly half in each direction, which scales a crisp
2:1 and halves the CPU cost. After changing monitors:

```sh
wsm resolution            # current size, and what the focused monitor wants
wsm resolution auto       # match the focused monitor (from the next cold boot)
wsm resolution 2560x1440
```

On a GPU instance the size is the virtual GPU's mode and applies from the next start. `wsm doctor`
warns when they differ. A suspended VM keeps its old size until it is shut down
(`wsm stop --shutdown`). Rounded corners, borders and shadows of macOS windows in Linux mode come from
your Hyprland decoration settings, like any other window.

## Keys

| key | where | does |
|---|---|---|
| Super+Ctrl+M | both modes | switch modes (`toggle_key`) |
| Super+A | macOS mode | macOS's Apps/Launchpad (`launcher_key`) |
| Super+Ctrl+drag | macOS mode | move (left button) or resize (right button) a Linux window |
| Super+... | macOS mode | Command+... in macOS |
| Super+... | Linux mode | your Hyprland binds; in a focused macOS window, Super is still Command |

`swap_ctrl_cmd = true` makes Ctrl act as Command in macOS windows in Linux mode, so Ctrl+C, Ctrl+V,
Ctrl+S, Ctrl+Z and so on work in macOS apps the way they do in Linux apps. Command then sits on Ctrl.
macOS mode is not affected.

**`launcher_key = "SUPER, A"` takes Command+A (Select All) away from macOS.** If you want Select All
back, use another key, for example `"SUPER, SPACE"` (Spotlight's own key) or `"SUPER ALT, A"`.

## Keep the VM running or not

```sh
wsm background              # show
wsm background always       # resume at login and never idle-suspend: switching is always instant
wsm background on-demand    # start when used, suspend after the idle time (default)
wsm background off          # suspend a minute after nothing uses it
```

`always` enables the `wsmd` user service so it starts at login. While a session agent runs, the VM is
in use, so it is never idle-suspended, whatever the setting.

## config.toml

`~/.config/wsm/config.toml`. Every key is optional; these are the defaults:

```toml
display = "auto"          # auto | gtk | viewer: how the macOS screen reaches the host
background = "on-demand"  # on-demand | always | off
audio = "auto"            # auto | pipewire | pa | alsa | off
gpu_window = false        # GPU instances: also open reims-vgpu's own Vulkan window
gpu_suspend = "pause"     # GPU/passthrough instances: pause (in RAM, instant) | shutdown (apps reopen at boot)

[session]
instance = "default"      # the VM the session uses
start_mode = "linux"      # mode `wsm session agent` starts in (the login session always starts in macOS mode)
toggle_key = "SUPER CTRL, M"
launcher_key = "SUPER, A"
on_exit = "suspend"       # login session, on logout: suspend | keep | shutdown
hide_bar = "pkill -USR1 -x waybar"
show_bar = "pkill -USR1 -x waybar"
dock_apps = true          # the shared app list (Dock folder, stand-ins, macOS apps in Linux launchers)
share_folders = true      # Linux folders in macOS ~/Linux; macOS home at ~/wsm/<instance>
sync_settings = true      # appearance, time zone and keyboard layout follow Linux
sync_wallpaper = false    # the Linux wallpaper on the macOS desktop too
tray = true               # Linux tray icons in the macOS menu bar
swap_ctrl_cmd = false     # Linux mode: Ctrl works as Command in macOS windows
```

Keys use Hyprland's bind syntax (`MODS, key`). Changes apply the next time the agent starts
(`wsm mode` after logging out and in, or `pkill -f "wsm session agent"`).

## Limits

- **Graphics.** A normal instance has no GPU: macOS has no driver for NVIDIA cards or QEMU's standard
  virtual GPUs, so the CPU draws the desktop. Typing, browsing, office work and Xcode are fine; heavy
  animations, video editing and Metal apps are not. A **GPU instance** (`wsm create --gpu`, reims-vgpu)
  gives macOS Metal on your real GPU through Vulkan. It needs Linux 7.2+ and macOS 26.4+. It can't be
  saved to disk, so suspending pauses it in memory instead: resuming is instant, but its RAM stays
  in use until `wsm stop --shutdown`. See
  [HYPRLAND.md](HYPRLAND.md#paravirtual-gpu-metal-on-your-gpu-reims-vgpu). Linux apps and games are
  unaffected: they run natively on your GPU in both modes.
- **Linux windows keep their own title bars**, and their menus stay inside them. The macOS menu bar
  shows the stand-in's name, not the Linux app's menus.
- **Stacking**: Linux windows are always above the macOS desktop and its windows. A macOS window
  cannot sit in front of a Linux window, so move the Linux window or use Cmd-Tab.
- **Files outside the shared folders** are copied, not shared, when opened or pasted across systems.
- **Tray menus** have no icons next to their entries, and they update every 2 seconds, not instantly.
  Checkmarks and radio items show as plain entries.
- **Keyboard layouts** without a macOS equivalent in wsm's table are left for you to set in macOS.
- **Spotlight** needs indexing, which costs CPU for a while after the first boot.
- **Quitting a stand-in closes the Linux app**, including when macOS shuts down or logs out.
- **Logging out of Hyprland closes Linux apps** (see [Switch modes, don't log out](#switch-modes-dont-log-out)).
- **Tested here**: the Linux side of all of the above (Hyprland events, the bridge, D-Bus tray
  reading, MIME translation, path mapping, the clipboard watcher logic, sound through suspend and
  resume). The WSM Bridge app is built and tested on a real Mac in CI (window list, a Linux window
  as a native window, keys back). The other macOS-side scripts (osacompile, PlistBuddy, JXA, sfltool)
  are syntax-checked but need a real macOS guest to prove. If something does not work, `wsm logs wsm -g session` says which step
  failed.

## Troubleshooting

Start with `wsm doctor` (Desktop section), then `wsm logs wsm -g session`.

| Symptom | Look at |
|---|---|
| `wsm mode` hangs or fails | `wsm logs wsm -g session`; `wsm doctor` |
| Desktop black or frozen | `wsm logs coherence`; is the VM running (`wsm status`)? |
| Dock has no Linux apps | `wsm logs wsm -g "linux apps"` (SSH must work: `wsm exec true`) |
| Launcher has no macOS apps | `wsm apps`, then `wsm logs wsm -g "mac apps"` |
| No "Open With" entries for macOS apps | `update-desktop-database ~/.local/share/applications` (from `desktop-file-utils`) |
| `~/Linux` is empty in macOS | `wsm logs wsm -g "shared folders"`; in macOS: `mount \| grep Linux` |
| No macOS bookmark in the file manager | install `sshfs`; `wsm logs wsm -g "shared folders"` |
| Clipboard images or files don't cross | `wsm logs wsm -g clipboard`; `wl-paste --list-types` on Linux |
| No sound from macOS | `wsm doctor` (Desktop → sound); `pactl list short sinks`; the VM must have been started after setting `audio` |
| Appearance doesn't follow | allow wsm to control "System Events" in macOS (System Settings → Privacy & Security → Automation) |
| No Linux tray icons in the macOS menu bar | is Waybar's `tray` module on? `busctl --user tree org.kde.StatusNotifierWatcher` |
| Spotlight misses Linux apps | `mdutil -s /` in macOS: indexing must be enabled |
| Stand-in does nothing | in macOS: `cat ~/.wsm/bridge`, then `curl http://10.0.2.2:PORT/TOKEN/alive/firefox` |
| Super shortcuts go to Hyprland in macOS mode | another `submap` in your config? `hyprctl submap` |
| VM gone after logging out | display is GTK: set `display = "viewer"` (with the patched QEMU) or use `wsm session exit` |
