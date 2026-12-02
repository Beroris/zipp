# Builds the zipp command for Linux, from Windows, into dist/ (after package-windows.ps1, which
# clears dist/ first):
#
#   pwsh scripts/package-linux.ps1
#
#   dist/Zipp-<version>-Linux-x86_64   for most PCs and servers
#   dist/Zipp-<version>-Linux-arm64    for a Raspberry Pi (64-bit) and ARM servers
#
# Each is one self-contained program (static, musl), which runs on any Linux distribution.
# scripts/install.sh downloads these from the release. Cross-compiling needs Zig and
# cargo-zigbuild:
#
#   winget install zig.zig
#   cargo install cargo-zigbuild
#   rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
$ErrorActionPreference = "Stop"
$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
try {
    $version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
    $dist = Join-Path $root "dist"
    New-Item -ItemType Directory -Force $dist | Out-Null
    foreach ($t in @(@{ Target = "x86_64-unknown-linux-musl"; Arch = "x86_64" }, @{ Target = "aarch64-unknown-linux-musl"; Arch = "arm64" })) {
        cargo zigbuild --release -p zipp-cli --target $t.Target
        if ($LASTEXITCODE -ne 0) { throw "build for $($t.Target) failed" }
        $out = Join-Path $dist "Zipp-$version-Linux-$($t.Arch)"
        Copy-Item "target\$($t.Target)\release\zipp-cli" $out -Force
        Write-Host "wrote $out"
    }
} finally { Pop-Location }
