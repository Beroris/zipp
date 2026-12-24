#!/bin/sh
# Builds the zipp command for Linux, on Linux or macOS, into dist/:
#
#   sh scripts/package-linux.sh            both
#   sh scripts/package-linux.sh x86_64     just the one (x86_64 or arm64)
#
#   dist/Zipp-<version>-Linux-x86_64   for most PCs and servers
#   dist/Zipp-<version>-Linux-arm64    for a Raspberry Pi (64-bit) and ARM servers
#
# Each is one self-contained program (static, musl), which runs on any Linux distribution.
# scripts/install.sh downloads these from the release by exactly these names, so a release needs
# both or the one-line install in the README fails. (On Windows, scripts/package-linux.ps1 makes
# the same files.) Needs Zig and cargo-zigbuild:
#
#   python3 -m pip install ziglang     (or Zig from ziglang.org or your package manager)
#   cargo install cargo-zigbuild
#   rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
set -eu
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

command -v cargo-zigbuild >/dev/null 2>&1 || { echo "Needs cargo-zigbuild: cargo install cargo-zigbuild" >&2; exit 1; }

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || { echo "Couldn't find the version in Cargo.toml" >&2; exit 1; }
built="${CARGO_TARGET_DIR:-target}"
mkdir -p dist

for arch in ${1:-x86_64 arm64}; do
    case "$arch" in
        x86_64) target=x86_64-unknown-linux-musl ;;
        arm64) target=aarch64-unknown-linux-musl ;;
        *) echo "Unknown kind of computer: $arch (x86_64 or arm64)" >&2; exit 2 ;;
    esac
    cargo zigbuild --release --locked -p zipp-cli --target "$target"
    out="dist/Zipp-$version-Linux-$arch"
    cp "$built/$target/release/zipp-cli" "$out"
    chmod 755 "$out"
    # One that needs a system's own libraries would fail on some other distribution.
    if command -v readelf >/dev/null 2>&1 && readelf -l "$out" | grep -q INTERP; then
        echo "$out isn't self-contained" >&2
        exit 1
    fi
    # Where it can run here, it should say the version it's named after.
    case "$(uname -s) $(uname -m) $arch" in
        "Linux x86_64 x86_64" | "Linux aarch64 arm64")
            said=$("$out" --version)
            case "$said" in *"$version"*) ;; *) echo "$out says it's $said" >&2; exit 1 ;; esac ;;
    esac
    echo "wrote $out"
done
