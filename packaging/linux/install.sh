#!/bin/sh
# Install Odin's Mirror for the current user, plus the uinput rule (needs sudo).
#   ./packaging/linux/install.sh target/release/odins-mirror
set -eu
BIN=${1:-target/release/odins-mirror}
HERE=$(cd "$(dirname "$0")" && pwd)
ASSETS="$HERE/../../apps/odins-mirror/assets"

install -Dm755 "$BIN" "$HOME/.local/bin/odins-mirror"
install -Dm644 "$HERE/odins-mirror.desktop" "$HOME/.local/share/applications/odins-mirror.desktop"
for size in 64 128 256; do
  install -Dm644 "$ASSETS/odins_mirror_$size.png" "$HOME/.local/share/icons/hicolor/${size}x${size}/apps/odins-mirror.png"
done
command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -q "$HOME/.local/share/icons/hicolor" || true

echo "Installing the uinput rule (sudo)…"
sudo install -Dm644 "$HERE/70-odins-mirror-uinput.rules" /etc/udev/rules.d/70-odins-mirror-uinput.rules
sudo udevadm control --reload && sudo udevadm trigger
if ! id -nG | grep -qw input; then
  sudo usermod -aG input "$USER"
  echo "Added $USER to the 'input' group: log out and back in for it to take effect."
fi
