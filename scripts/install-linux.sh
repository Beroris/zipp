#!/bin/sh
# Builds Zipp and installs it for this user: the app in ~/.local/bin/zipp-desktop with an icon and
# an entry in the app menu, and the zipp command beside it. Nothing outside your home folder is
# touched. (On a computer without a screen, scripts/install.sh installs just the command.)
#
#   sh scripts/install-linux.sh            build and install
#   sh scripts/install-linux.sh --remove   take it out again (settings are kept)
set -eu
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

bin="$HOME/.local/bin/zipp-desktop"
cli="$HOME/.local/bin/zipp"
icon="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/256x256/apps/zipp.png"
entry="${XDG_DATA_HOME:-$HOME/.local/share}/applications/zipp.desktop"

if [ "${1:-}" = "--remove" ]; then
    rm -f "$bin" "$cli" "$icon" "$entry"
    update-desktop-database "$(dirname "$entry")" 2>/dev/null || true
    echo "removed Zipp (settings in ~/.config/zipp are kept)"
    exit 0
fi

cargo build --release -p zipp-desktop -p zipp-cli
pkill -x zipp-desktop 2>/dev/null || true
install -Dm755 target/release/zipp-desktop "$bin"
install -Dm755 target/release/zipp-cli "$cli"
install -Dm644 assets/icon.png "$icon"
mkdir -p "$(dirname "$entry")"
cat > "$entry" <<EOF
[Desktop Entry]
Type=Application
Name=Zipp
GenericName=File Transfer
Comment=Send files to nearby devices
Exec=$bin %F
Icon=zipp
Terminal=false
Categories=Network;FileTransfer;
Keywords=send;share;transfer;files;
StartupWMClass=zipp
EOF
update-desktop-database "$(dirname "$entry")" 2>/dev/null || true
gtk-update-icon-cache -q "${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor" 2>/dev/null || true
echo "installed $bin and added Zipp to the app menu, and the zipp command as $cli"
