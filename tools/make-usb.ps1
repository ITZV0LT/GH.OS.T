# Copies GH.OS.T onto a USB stick so it can boot on a real PC (UEFI, Secure Boot off).
#   powershell -ExecutionPolicy Bypass -File tools\make-usb.ps1 -Drive E:
#
# Safe by design: it never formats or erases anything. It only adds \EFI\BOOT\BOOTX64.EFI
# (backing up an existing one) to a removable FAT32 drive you name explicitly.
# If your stick isn't FAT32, format it yourself first (File Explorer > Format > FAT32).
param([Parameter(Mandatory = $true)][string]$Drive)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$letter = $Drive.TrimEnd(':', '\').ToUpper()

$vol = Get-Volume -DriveLetter $letter -ErrorAction Stop
$disk = Get-Partition -DriveLetter $letter | Get-Disk
if ($disk.BusType -ne 'USB') { throw "$letter`: is on a $($disk.BusType) disk, not USB. Refusing." }
if ($vol.FileSystem -ne 'FAT32') { throw "$letter`: is $($vol.FileSystem). UEFI needs FAT32; format the stick as FAT32 first." }

$efi = Join-Path $root 'build\esp\EFI\BOOT\BOOTX64.EFI'
if (-not (Test-Path $efi)) { & (Join-Path $PSScriptRoot 'build.ps1') }

Write-Host "Target: $letter`: '$($vol.FileSystemLabel)' on $($disk.FriendlyName) ($([math]::Round($disk.Size/1GB,1)) GB)"
$answer = Read-Host "Copy GH.OS.T to this drive? Existing files are kept. [y/N]"
if ($answer -notmatch '^[yY]') { Write-Host 'Cancelled.'; exit 1 }

$dest = "$letter`:\EFI\BOOT"
New-Item -ItemType Directory -Force $dest | Out-Null
if (Test-Path "$dest\BOOTX64.EFI") { Copy-Item "$dest\BOOTX64.EFI" "$dest\BOOTX64.EFI.bak" -Force }
Copy-Item $efi "$dest\BOOTX64.EFI" -Force
Write-Host "Done. Boot the PC from this USB (one-time boot menu: F12 on Acer, Esc/F9/F11 on others)." -ForegroundColor Cyan
Write-Host "Secure Boot must be off for unsigned GH.OS.T builds." -ForegroundColor Yellow
