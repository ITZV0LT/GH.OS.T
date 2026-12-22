# Builds GH.OS.T, lays out build\esp, and creates/updates the bootable disk image build\ghost-boot.img.
#   powershell -ExecutionPolicy Bypass -File tools\build.ps1 [-Fast] [-Debug] [-NewImage]
# -Fast compiles much sooner and runs a little slower: for VM tests, never for a release.
# The image keeps its \GHOST folder (your saved files and settings) across rebuilds; only
# \EFI\BOOT\BOOTX64.EFI is replaced. -NewImage starts from a blank image.
param([switch]$Fast, [switch]$Debug, [switch]$NewImage)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$buildProfile = if ($Debug) { 'debug' } elseif ($Fast) { 'fast' } else { 'release' }

# Device firmware that ships inside the drivers (downloaded once, hash-checked).
& (Join-Path $PSScriptRoot 'firmware\fetch.ps1')
# The Browser's ad and tracker filter lists (refreshed every few days).
& (Join-Path $PSScriptRoot 'filters\fetch.ps1')

Push-Location (Join-Path $root 'kernel')
try {
    if ($Debug) { cargo build } else { cargo build --profile $buildProfile }
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
} finally { Pop-Location }

Push-Location (Join-Path $root 'tools\ghostimg')
try {
    cargo build --release --quiet
    if ($LASTEXITCODE -ne 0) { throw "ghostimg build failed" }
} finally { Pop-Location }
$ghostimg = Join-Path $root 'tools\ghostimg\target\release\ghostimg.exe'

$efi = Join-Path $root "kernel\target\x86_64-unknown-uefi\$buildProfile\ghost.efi"
$bootDir = Join-Path $root 'build\esp\EFI\BOOT'
New-Item -ItemType Directory -Force $bootDir | Out-Null
Copy-Item $efi (Join-Path $bootDir 'BOOTX64.EFI') -Force

$img = Join-Path $root 'build\ghost-boot.img'
if ($NewImage -or -not (Test-Path $img)) {
    & $ghostimg create $img 256 $efi
} else {
    & $ghostimg update $img $efi
}
if ($LASTEXITCODE -ne 0) { throw "disk image step failed" }

# Installation media
& $ghostimg iso (Join-Path $root 'build\ghost.iso') $efi
& $ghostimg usbimg (Join-Path $root 'build\ghost-usb.img') $efi
if ($LASTEXITCODE -ne 0) { throw "installation media step failed" }
Copy-Item (Join-Path $root 'build\ghost.iso') (Join-Path $root 'ghost.iso') -Force
$size = [math]::Round((Get-Item $efi).Length / 1KB)
Write-Host "Built BOOTX64.EFI ($size KiB) -> build\ghost-boot.img (dev), build\ghost.iso + build\ghost-usb.img (installer)" -ForegroundColor Cyan
