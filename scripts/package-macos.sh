#!/bin/sh
# Builds Zipp.app in dist/. With --install, also copies it to /Applications (or
# ~/Applications if that isn't writable) and opens it.
#
#   sh scripts/package-macos.sh [--install]
set -eu
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cargo build --release -p zipp-desktop

app=dist/Zipp.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/zipp-desktop "$app/Contents/MacOS/Zipp"
cp LICENSE "$app/Contents/Resources/LICENSE.txt"
cp assets/fonts/Geist-LICENSE.txt "$app/Contents/Resources/"

# The icon, at every size macOS asks for.
set_dir=$(mktemp -d)/Zipp.iconset
mkdir -p "$set_dir"
for s in 16 32 128 256 512; do
    sips -z $s $s assets/icon-macos.png --out "$set_dir/icon_${s}x${s}.png" >/dev/null
    sips -z $((s * 2)) $((s * 2)) assets/icon-macos.png --out "$set_dir/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$set_dir" -o "$app/Contents/Resources/Zipp.icns"
rm -rf "$(dirname "$set_dir")"

cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Zipp</string>
    <key>CFBundleDisplayName</key><string>Zipp</string>
    <key>CFBundleIdentifier</key><string>com.beroris.zipp</string>
    <key>CFBundleExecutable</key><string>Zipp</string>
    <key>CFBundleIconFile</key><string>Zipp</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
    <!-- macOS asks before an app talks to devices on the local network. -->
    <key>NSLocalNetworkUsageDescription</key>
    <string>Zipp finds nearby devices and sends files to them over your local network.</string>
    <key>NSBonjourServices</key>
    <array><string>_zipp._tcp</string></array>
</dict>
</plist>
EOF

# Signed for this Mac only (no developer account): enough for it to run here.
codesign --force --sign - "$app"
echo "built $app ($version)"

if [ "${1:-}" = "--install" ]; then
    dest=/Applications
    [ -w "$dest" ] || dest="$HOME/Applications"
    mkdir -p "$dest"
    osascript -e 'tell application "Zipp" to quit' >/dev/null 2>&1 || true
    # By its path: a copy running in an iPhone simulator is a process called Zipp too.
    pkill -f "^$dest/Zipp.app/Contents/MacOS/Zipp" 2>/dev/null || true
    rm -rf "$dest/Zipp.app"
    cp -R "$app" "$dest/"
    open "$dest/Zipp.app"
    echo "installed to $dest/Zipp.app"
fi
