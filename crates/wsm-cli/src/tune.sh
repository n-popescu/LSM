# wsm tune: make a software-rendered macOS desktop fast. Every change is a documented user default
# or system setting; `wsm tune --undo` reverts them.
# Transparency, blur ("Liquid Glass") and motion effects are the most expensive things a CPU-drawn
# WindowServer composites.
defaults write com.apple.universalaccess reduceTransparency -bool true
defaults write com.apple.universalaccess reduceMotion -bool true
defaults write NSGlobalDomain NSAutomaticWindowAnimationsEnabled -bool false
defaults write NSGlobalDomain NSWindowResizeTime -float 0.001
defaults write NSGlobalDomain NSScrollAnimationEnabled -bool false
defaults write NSGlobalDomain NSToolbarFullScreenAnimationDuration -float 0
defaults write NSGlobalDomain QLPanelAnimationDuration -float 0
defaults write com.apple.dock launchanim -bool false
defaults write com.apple.dock expose-animation-duration -float 0.1
defaults write com.apple.dock autohide-time-modifier -float 0
defaults write com.apple.dock autohide-delay -float 0
defaults write com.apple.dock mineffect -string scale
defaults write com.apple.finder DisableAllAnimations -bool true
# No screen saver or display sleep: waking a CPU-rendered display costs seconds.
defaults -currentHost write com.apple.screensaver idleTime -int 0
if sudo -n true 2>/dev/null; then
  sudo -n pmset -a displaysleep 0 sleep 0 >/dev/null 2>&1
fi
# Spotlight indexing stays on: it is how Spotlight and Launchpad/Apps find apps, the Linux ones
# (~/Applications/Linux) included. It costs CPU mostly once, right after the first boot.
killall Dock Finder SystemUIServer 2>/dev/null
echo "tuned: transparency/motion/animations off, no display sleep, Spotlight kept for app search"
