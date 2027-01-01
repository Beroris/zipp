<img src="assets/icon.svg" width="64" height="64" alt="">

# Zipp

Send files and folders between your devices on the same network, quickly and privately. No account, no cloud, no ads and no telemetry: files go straight from one device to the other, encrypted. The one exception is a link you share for someone without Zipp, which isn't encrypted.

> Early development. The Windows app works end to end; macOS, Linux and iOS are catching up.

## Install

On Windows, download **Zipp-&lt;version&gt;-Setup.exe** from [Releases](https://github.com/Beroris/zipp/releases/latest) and run it. It installs for you only, so it doesn't ask for admin rights, and adds Zipp to the Start menu. Uninstall it from Settings → Apps like any other app.

To run Zipp without installing, download **Zipp-&lt;version&gt;-Portable.exe** instead. Run it from anywhere, a USB stick included. It keeps its settings in a "Zipp settings" folder beside itself rather than in your profile.

The first time another device sends to this PC, Windows may ask whether Zipp can use the network. Allow it on private networks, or nothing can reach it.

On a Linux server, a Raspberry Pi or any computer you reach over SSH, install the `zipp` command with one line:

```
curl -fsSL https://raw.githubusercontent.com/Beroris/zipp/main/scripts/install.sh | sh -s -- --service
```

It works on any 64-bit Intel, AMD or ARM Linux. That puts `zipp` in `~/.local/bin` (no sudo) and, with `--service`, keeps it receiving in the background from start-up. Leave `--service` off to just install the command. Then run `zipp pair`: it draws a QR code in the terminal, and scanning it with Zipp on your phone makes each the other's own device, so they send to each other without asking. Your phone and computers then see the server like any other device.

```
zipp devices                       what's nearby
zipp send backup.tar --to "Alex's iPhone"
zipp receive                       watch what arrives, and answer devices that aren't yours yet
zipp share photos/                 a link (and QR code) any browser on the network can open
zipp config downloads /srv/inbox   where received files go
zipp service logs                  what the service has been doing
```

If the server has a firewall, open TCP port 41820 and UDP port 5353 (mDNS) to your network.

On a Mac, a Linux desktop or an iPhone, build it from source for now (below).

## How it works

- **Finds devices by itself** on Wi-Fi or Ethernet (DNS-SD over mDNS), or by typing an IP address.
- **Encrypted and authenticated.** Every connection between two devices with Zipp is TLS 1.3, and both devices prove who they are with their own key. A device's ID is the fingerprint of that key, so another device can copy its name but not its identity.
- **You approve what arrives.** Every incoming transfer asks first (once: if the connection drops part-way, the rest follows without asking again). The first time one of your own devices sends, say it's yours: check that both screens show the same 8-digit code and pick "Mine", and from then on it sends without asking. Or choose to receive only from your own devices.
- **QR codes, no numbers.** Scan a computer's code with your phone and each becomes the other's own device, both ways. Show a "Receive once" code and whoever scans it can send you one thing without a prompt, even if you only take files from your own devices.
- **A link for people without Zipp.** Share files from a computer as a link (and a QR code): any phone's browser on the same Wi-Fi sees previews of the photos and videos and downloads them straight from your device, one by one or all at once as a zip. It works until you stop sharing, share something else or quit Zipp. A link is plain HTTP, not encrypted: anyone who can watch the network's traffic could see the files, so send private ones from Zipp to Zipp.
- **Watch it arrive.** The receiving device shows what's coming as it lands: previews of the photos and videos filling in, with the percentage and time left. On a computer it's a card in the corner of the screen (on Windows, even with Zipp's window closed). On an iPhone it's a sheet in the app, a Live Activity on the Lock Screen and in the Dynamic Island, and a notification with a preview if Zipp wasn't on screen when it finished.
- **Keeps going when you switch apps.** On an iPhone a transfer under way carries on for a while after you leave Zipp, and picks up where it left off if iOS stops it.
- **Opens what arrives with a tap.** A received file opens in its app, and on a phone everything previews right there, ready to share or save to Photos. Programs are never opened with one click: they're shown in their folder instead.
- **Safe with what it receives.** Names from the network are cleaned before anything touches the disk: no `..`, no paths, no reserved Windows names, no hidden right-to-left characters that make a program look like `photoexe.png`. Nothing received is ever opened or run automatically, and nothing already on your disk is overwritten: a second `report.pdf` arrives as `report (2).pdf`.
- **Large files are fine.** Files stream in 256 KB chunks with a few MB of memory, whatever their size. Every file is checked with SHA-256 before it's kept, and if the Wi-Fi drops 9 GB into 10 GB, Zipp reconnects by itself and carries on from 9 GB rather than starting over.
- **Works without a screen.** The `zipp` command does everything from a terminal, and as a service it's always ready to receive: an easy way to get files onto a home server or off it.
- **Light.** In the tray it uses about 3 MB of memory and no CPU. The window is built only when you open it and dropped again when you close it.

## Building

Needs Rust 1.89 or newer and, on Windows, the MSVC build tools.

```
cargo build --release -p zipp-windows   # Windows: target\release\zipp.exe
pwsh scripts/package-windows.ps1        # Windows: the installer and portable copy in dist\
sh scripts/package-macos.sh --install   # macOS: builds Zipp.app and puts it in Applications
sh scripts/install-linux.sh             # Linux: the app, with an entry in the app menu, and the zipp command
cargo build --release -p zipp-cli       # the zipp command alone: target/release/zipp-cli
sh scripts/package-linux.sh             # Linux or macOS: the command for x86_64 and arm64 Linux in dist/
pwsh scripts/package-linux.ps1          # the same, from Windows
sh scripts/package-ios.sh               # iOS Simulator: dist/ios-sim/Zipp.app
sh scripts/package-ios.sh --install     # iPhone: signs, installs and opens it
cargo test -p zipp-core -p zipp-ui -p zipp-cli
```

On macOS the build needs Xcode's command line tools. On Linux it needs a C compiler and the
fontconfig, xkbcommon and D-Bus development packages (on Debian and Ubuntu: `build-essential
libfontconfig-dev libxkbcommon-dev libdbus-1-dev`). The Mac and Linux apps don't have a tray
icon yet, so they run while their window is open.

The iOS app (iOS 17 or later) needs Xcode and `rustup target add aarch64-apple-ios-sim aarch64-apple-ios`. Install
the simulator build with `xcrun simctl install booted dist/ios-sim/Zipp.app`. `--device` builds
for an iPhone or iPad, and `--install` also signs it with your Apple ID, installs it on the phone
on the cable and opens it. For that, sign in to Xcode under Settings > Accounts (a free personal
team works, but its builds stop opening after 7 days), turn on Developer Mode on the phone under
Settings > Privacy & Security, and after the first install trust your developer certificate under
Settings > General > VPN & Device Management. If your team can't use the bundle id, pass another
with `--bundle-id=com.example.zipp`. Received files are in Zipp's folder in the Files app.

The Windows app takes a few arguments: `--background` starts it in the tray, `--quit` closes a running copy, and any file or folder paths open it ready to send them. `--profile <name>` runs a separate copy with its own settings and identity, so two can talk to each other on one PC.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for how it fits together.

## License

GPL-3.0-only. See [LICENSE](LICENSE).

## Support

Zipp is free. If it's useful to you, you can [support me on Ko-fi](https://ko-fi.com/beroris).
