#!/usr/bin/env bash
# Desktop installers from an existing release build (run scripts/build_release.sh first).
#   macOS   -> dist/MEMNOS-<ver>-darwin-arm64.dmg
#   Linux   -> dist/memnos-<ver>-linux-amd64.deb (skipped without dpkg-deb)
#   Windows -> dist/memnos-windows-amd64.zip including install-desktop.ps1
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
VER="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"
BIN_DIR="$PWD/target/release"
mkdir -p dist
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

case "$(uname -s)" in
  Darwin)
    MEMNOS_SKIP_AUTO_WIRE=1 MEMNOS_APP_DIR="$STAGE/root" "$BIN_DIR/memnos" app --install
    ln -s /Applications "$STAGE/root/Applications"
    hdiutil create -volname MEMNOS -srcfolder "$STAGE/root" -ov -format UDZO \
      "dist/MEMNOS-${VER}-darwin-arm64.dmg"
    ;;
  Linux)
    if ! command -v dpkg-deb >/dev/null 2>&1; then
      echo "dpkg-deb not found; skipping .deb"
      exit 0
    fi
    ROOT="$STAGE/root"
    mkdir -p "$ROOT/DEBIAN" "$ROOT/usr/bin"
    install -m 0755 "$BIN_DIR/memnos" "$BIN_DIR/memnos-desktop" "$ROOT/usr/bin/"
    MEMNOS_SKIP_AUTO_WIRE=1 XDG_DATA_HOME="$ROOT/usr/share" "$BIN_DIR/memnos" app --install
    sed -i 's|^Exec=.*|Exec=/usr/bin/memnos-desktop|' "$ROOT/usr/share/applications/memnos.desktop"
    cat > "$ROOT/DEBIAN/control" <<CONTROL
Package: memnos
Version: ${VER}
Architecture: amd64
Depends: libc6 (>= 2.35)
Recommends: xdg-utils
Maintainer: MEMNOS <noreply@memnos.net>
Section: devel
Priority: optional
Description: Memory and coordination engine for AI coding agents
CONTROL
    dpkg-deb --root-owner-group --build "$ROOT" "dist/memnos-${VER}-linux-amd64.deb"
    ;;
  MINGW* | MSYS* | CYGWIN*)
    cp "$BIN_DIR/memnos.exe" "$BIN_DIR/memnos-desktop.exe" "$STAGE/"
    cat > "$STAGE/install-desktop.ps1" <<'PS1'
# Installs MEMNOS for the current user. Run from the extracted folder:
#   powershell -ExecutionPolicy Bypass -File .\install-desktop.ps1
$ErrorActionPreference = 'Stop'
$dest = Join-Path $env:LOCALAPPDATA 'Memnos\bin'
New-Item -ItemType Directory -Force -Path $dest | Out-Null
foreach ($exe in 'memnos.exe', 'memnos-desktop.exe') {
    Copy-Item -Force (Join-Path $PSScriptRoot $exe) $dest
}
# Read and write the registry value unexpanded so %VAR% entries stay as the user wrote them.
$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
$userPath = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
if (($userPath -split ';') -notcontains $dest) {
    $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
    if ($key.GetValueNames() -contains 'Path') { $kind = $key.GetValueKind('Path') }
    $newPath = (@($userPath.TrimEnd(';'), $dest) | Where-Object { $_ }) -join ';'
    $key.SetValue('Path', $newPath, $kind)
    # Clearing a missing variable makes Windows announce the environment change.
    [Environment]::SetEnvironmentVariable('MEMNOS_PATH_REFRESH', $null, 'User')
}
$key.Close()
& (Join-Path $dest 'memnos.exe') app --install
if ($LASTEXITCODE -ne 0) { throw 'Start Menu shortcut creation failed' }
Write-Host "MEMNOS installed to $dest (open a new terminal to use 'memnos')."
PS1
    OUT="$(cygpath -w "$PWD/dist/memnos-windows-amd64.zip")"
    (cd "$STAGE" && powershell -NoProfile -Command \
      "Compress-Archive -Path memnos.exe,memnos-desktop.exe,install-desktop.ps1 -DestinationPath '$OUT' -Force")
    ;;
  *)
    echo "unsupported platform: $(uname -s)" >&2
    exit 1
    ;;
esac
ls -l dist
