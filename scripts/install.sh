#!/bin/sh
# Installs the zipp command on a Linux computer, for example over SSH:
#
#   curl -fsSL https://raw.githubusercontent.com/Beroris/zipp/main/scripts/install.sh | sh
#
# and to keep it receiving in the background from start-up as well:
#
#   curl -fsSL https://raw.githubusercontent.com/Beroris/zipp/main/scripts/install.sh | sh -s -- --service
#
# Options:
#   --service            also set it up as a service (systemd), so it's always receiving
#   --version <x.y.z>    a particular release instead of the latest
#   --remove             take it out again (your settings and devices are kept)
#
# As a normal user it goes in ~/.local/bin, and needs no sudo. As root it goes in /usr/local/bin.
set -eu

repo="Beroris/zipp"
service=no
version=""
remove=no
while [ $# -gt 0 ]; do
    case "$1" in
        --service) service=yes ;;
        --version) version="${2:-}"; shift ;;
        --remove) remove=yes ;;
        *) echo "zipp install: unknown option $1" >&2; exit 2 ;;
    esac
    shift
done

if [ "$(id -u)" = 0 ]; then bindir=/usr/local/bin; else bindir="$HOME/.local/bin"; fi
bin="$bindir/zipp"

if [ "$remove" = yes ]; then
    if [ -x "$bin" ]; then "$bin" service remove >/dev/null 2>&1 || true; fi
    rm -f "$bin"
    echo "Removed zipp. Your settings and devices are kept in ~/.config/zipp."
    exit 0
fi

[ "$(uname -s)" = Linux ] || { echo "This installs zipp on Linux. On a Mac, build it from source: https://github.com/$repo" >&2; exit 1; }
case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=arm64 ;;
    *) echo "There's no zipp build for $(uname -m) yet. Build it from source: https://github.com/$repo" >&2; exit 1 ;;
esac

fetch() { # url, file
    if command -v curl >/dev/null 2>&1; then curl -fsSL -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then wget -qO "$2" "$1"
    else echo "zipp install needs curl or wget." >&2; exit 1; fi
}

if [ -z "$version" ]; then
    # The latest release's page redirects to its tag.
    if command -v curl >/dev/null 2>&1; then
        url=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest")
    else
        url=$(wget -S --spider "https://github.com/$repo/releases/latest" 2>&1 | sed -n 's/^ *Location: *//p' | tail -n 1)
    fi
    version=${url##*/v}
    case "$version" in
        [0-9]*.[0-9]*.[0-9]*) ;;
        *) echo "Couldn't find the latest zipp release." >&2; exit 1 ;;
    esac
fi

# Beside where it's going: a program in /tmp can't be run on every computer.
mkdir -p "$bindir"
tmp=$(mktemp "$bindir/.zipp.XXXXXX")
trap 'rm -f "$tmp"' EXIT
trap 'exit 1' HUP INT TERM
echo "Downloading zipp $version for $arch…"
fetch "https://github.com/$repo/releases/download/v$version/Zipp-$version-Linux-$arch" "$tmp" || {
    echo "Couldn't download zipp $version for Linux ($arch)." >&2
    echo "See whether that release has it: https://github.com/$repo/releases/tag/v$version" >&2
    echo "If it doesn't, pick another with --version, or build it: https://github.com/$repo#building" >&2
    exit 1
}
chmod 755 "$tmp"
"$tmp" --version >/dev/null 2>&1 || { echo "The download doesn't run on this computer." >&2; exit 1; }
mv -f "$tmp" "$bin"
trap - EXIT
echo "Installed $bin"

# A service already running carries on with the new version.
if [ "$(id -u)" = 0 ]; then sc="systemctl"; else sc="systemctl --user"; fi
$sc try-restart zipp.service >/dev/null 2>&1 || true

case ":$PATH:" in
    *":$bindir:"*) ;;
    *) echo "Add $bindir to your PATH to run it as zipp (it is on most systems after you sign in again)." ;;
esac

if [ "$service" = yes ]; then
    "$bin" service install
else
    echo
    echo "Try:  zipp devices                 see what's nearby"
    echo "      zipp pair                    add your phone or computer with a QR code"
    echo "      zipp send <file> --to <name>"
    echo "      zipp service install         keep receiving in the background"
fi
