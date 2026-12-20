for k in reduceTransparency reduceMotion; do defaults delete com.apple.universalaccess $k 2>/dev/null; done
for k in NSAutomaticWindowAnimationsEnabled NSWindowResizeTime NSScrollAnimationEnabled NSToolbarFullScreenAnimationDuration QLPanelAnimationDuration; do
  defaults delete NSGlobalDomain $k 2>/dev/null; done
for k in launchanim expose-animation-duration autohide-time-modifier autohide-delay mineffect; do defaults delete com.apple.dock $k 2>/dev/null; done
defaults delete com.apple.finder DisableAllAnimations 2>/dev/null
defaults -currentHost delete com.apple.screensaver idleTime 2>/dev/null
if sudo -n true 2>/dev/null; then sudo -n pmset -a displaysleep 10 sleep 1 >/dev/null 2>&1; sudo -n mdutil -a -i on >/dev/null 2>&1; fi
killall Dock Finder SystemUIServer 2>/dev/null
echo "restored macOS defaults"
