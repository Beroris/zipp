#!/bin/sh
# Builds Zipp.app for the iOS Simulator (default) or an iPhone/iPad (--device), in
# dist/ios-sim or dist/ios. Needs Xcode and the Rust targets aarch64-apple-ios-sim and
# aarch64-apple-ios.
#
# The Live Activity is drawn by a widget extension (platforms/ios/widget), and a share
# extension (platforms/ios/share) puts Zipp in the share sheet for web pages. Xcode builds
# both and embeds them.
#
# --sign signs the device build with your Apple ID through platforms/ios/xcode, which needs
# Xcode signed in under Settings > Accounts. --install also installs and launches it on the
# connected iPhone or iPad. The team comes from your Apple Development certificate, or
# ZIPP_TEAM; the device is the first connected one, or ZIPP_DEVICE.
#
#   sh scripts/package-ios.sh [--device] [--debug] [--sign] [--install] [--bundle-id=ID]
set -eu
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

target=aarch64-apple-ios-sim
out=dist/ios-sim
profile=release
sign=
install=
bundle_id=com.beroris.zipp
for arg in "$@"; do
    case "$arg" in
        --device) target=aarch64-apple-ios; out=dist/ios ;;
        --debug) profile=debug ;;
        --sign) sign=1; target=aarch64-apple-ios; out=dist/ios ;;
        --install) install=1; sign=1; target=aarch64-apple-ios; out=dist/ios ;;
        --bundle-id=*) bundle_id=${arg#--bundle-id=} ;;
    esac
done
export IPHONEOS_DEPLOYMENT_TARGET=17.0
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

if [ "$profile" = release ]; then
    cargo build --release --target "$target" -p zipp-ios
else
    cargo build --target "$target" -p zipp-ios
fi

app="$out/Zipp.app"
rm -rf "$app"
mkdir -p "$app"
cp "target/$target/$profile/zipp-ios" "$app/Zipp"
# The interface font, built in and kept to the app, with its licence beside it.
cp assets/fonts/GeistVariable.ttf assets/fonts/Geist-LICENSE.txt "$app/"
for s in 60 76 83.5; do
    for x in 2 3; do
        [ "$s" = 76 ] && [ "$x" = 3 ] && continue
        [ "$s" = 83.5 ] && [ "$x" = 3 ] && continue
        px=$(echo "$s * $x" | bc | cut -d. -f1)
        sips -z "$px" "$px" assets/icon-ios.png --out "$app/AppIcon${s}x${s}@${x}x.png" >/dev/null
    done
done

cat > "$app/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key><string>Zipp</string>
    <key>CFBundleDisplayName</key><string>Zipp</string>
    <key>CFBundleIdentifier</key><string>$bundle_id</string>
    <key>CFBundleExecutable</key><string>Zipp</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>CFBundleDevelopmentRegion</key><string>en</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>MinimumOSVersion</key><string>17.0</string>
    <key>LSRequiresIPhoneOS</key><true/>
    <key>UIDeviceFamily</key><array><integer>1</integer><integer>2</integer></array>
    <key>UIRequiredDeviceCapabilities</key><array><string>arm64</string></array>
    <key>UILaunchScreen</key><dict/>
    <key>UIApplicationSceneManifest</key>
    <dict><key>UIApplicationSupportsMultipleScenes</key><false/></dict>
    <key>UISupportedInterfaceOrientations</key>
    <array><string>UIInterfaceOrientationPortrait</string><string>UIInterfaceOrientationLandscapeLeft</string><string>UIInterfaceOrientationLandscapeRight</string></array>
    <key>UISupportedInterfaceOrientations~ipad</key>
    <array><string>UIInterfaceOrientationPortrait</string><string>UIInterfaceOrientationPortraitUpsideDown</string><string>UIInterfaceOrientationLandscapeLeft</string><string>UIInterfaceOrientationLandscapeRight</string></array>
    <key>CFBundleIcons</key>
    <dict><key>CFBundlePrimaryIcon</key><dict>
        <key>CFBundleIconFiles</key><array><string>AppIcon60x60</string></array>
        <key>CFBundleIconName</key><string>AppIcon</string>
    </dict></dict>
    <key>CFBundleIcons~ipad</key>
    <dict><key>CFBundlePrimaryIcon</key><dict>
        <key>CFBundleIconFiles</key><array><string>AppIcon60x60</string><string>AppIcon76x76</string><string>AppIcon83.5x83.5</string></array>
        <key>CFBundleIconName</key><string>AppIcon</string>
    </dict></dict>
    <!-- zipp:// links: a Zipp code read with the system Camera opens here. -->
    <key>CFBundleURLTypes</key>
    <array><dict>
        <key>CFBundleURLName</key><string>$bundle_id</string>
        <key>CFBundleURLSchemes</key><array><string>zipp</string></array>
    </dict></array>
    <!-- Received files land in Documents, which the Files app shows under the app's name. -->
    <key>UIFileSharingEnabled</key><true/>
    <key>LSSupportsOpeningDocumentsInPlace</key><true/>
    <!-- iOS asks before an app talks to devices on the local network. -->
    <key>NSLocalNetworkUsageDescription</key>
    <string>Zipp finds nearby devices and sends files to them over your local network.</string>
    <key>NSBonjourServices</key>
    <array><string>_zipp._tcp</string></array>
    <!-- Asked the first time someone takes a photo or video to send. Picking from the photo
         library needs no permission: the system's picker hands over only what's chosen. -->
    <key>NSCameraUsageDescription</key>
    <string>Zipp opens the camera when you take a photo or video to send, and to read a Zipp code.</string>
    <key>NSMicrophoneUsageDescription</key>
    <string>Zipp records sound with videos you take to send.</string>
    <!-- Asked the first time someone saves what arrived to Photos. -->
    <key>NSPhotoLibraryAddUsageDescription</key>
    <string>Zipp adds the photos and videos you receive to your library when you ask it to.</string>
    <!-- A transfer shows on the Lock Screen and in the Dynamic Island while it moves. -->
    <key>NSSupportsLiveActivities</key><true/>
</dict>
</plist>
EOF
printf 'APPL????' > "$app/PkgInfo"

if [ "$target" = aarch64-apple-ios-sim ]; then
    # The extensions (the Live Activity's widget and Zipp in the share sheet), built by Xcode
    # and signed for the Simulator.
    mkdir -p "$app/PlugIns"
    for ext in ZippLive ZippShare; do
        xcodebuild -quiet -project platforms/ios/xcode/Zipp.xcodeproj -target "$ext" -configuration Release \
            -sdk iphonesimulator SYMROOT="$PWD/target/xcode-sim" CODE_SIGNING_ALLOWED=NO \
            ZIPP_BUNDLE_ID="$bundle_id" MARKETING_VERSION="$version" CURRENT_PROJECT_VERSION="$version" build
        rm -rf "$app/PlugIns/$ext.appex"
        cp -R "target/xcode-sim/Release-iphonesimulator/$ext.appex" "$app/PlugIns/"
        codesign --force --sign - "$app/PlugIns/$ext.appex"
    done
    codesign --force --sign - "$app"
fi
echo "built $app ($version, $target, $profile)"

if [ -n "$install" ]; then
    # Prefer a phone on the cable over one that is only paired over the network.
    device=${ZIPP_DEVICE:-$(xcrun devicectl list devices 2>/dev/null | awk '
        / physical/ { for (i = 1; i <= NF; i++) if ($i ~ /^[0-9A-F]{8}-/) id = $i }
        / physical/ && / connected/ && !c { c = id }
        / physical/ && / available/ && !a { a = id }
        END { print c ? c : a }')}
    if [ -z "$device" ]; then
        echo "no iPhone or iPad connected: plug one in, unlock it and tap Trust" >&2
        exit 1
    fi
    destination="id=$device"
else
    destination=generic/platform=iOS
fi

if [ -n "$sign" ]; then
    team=${ZIPP_TEAM:-$(security find-certificate -c "Apple Development" -p 2>/dev/null |
        openssl x509 -noout -subject 2>/dev/null | sed -n 's/.*OU=\([A-Z0-9]*\).*/\1/p')}
    if [ -z "$team" ]; then
        echo "no Apple Development certificate: sign in to Xcode under Settings > Accounts" >&2
        exit 1
    fi
    # Xcode skips re-signing when only the copied-in binary changed, so start clean.
    rm -rf target/xcode/Build/Products/Release-iphoneos/Zipp.app
    xcodebuild -quiet -project platforms/ios/xcode/Zipp.xcodeproj -scheme Zipp \
        -configuration Release -destination "$destination" -derivedDataPath target/xcode \
        -allowProvisioningUpdates DEVELOPMENT_TEAM="$team" ZIPP_BUNDLE_ID="$bundle_id" \
        MARKETING_VERSION="$version" CURRENT_PROJECT_VERSION="$version" build
    codesign --verify target/xcode/Build/Products/Release-iphoneos/Zipp.app
    rm -rf "$app"
    cp -R target/xcode/Build/Products/Release-iphoneos/Zipp.app "$app"
    echo "signed $app (team $team, $bundle_id)"
fi

if [ -n "$install" ]; then
    xcrun devicectl device install app --device "$device" "$app"
    xcrun devicectl device process launch --device "$device" "$bundle_id"
fi
