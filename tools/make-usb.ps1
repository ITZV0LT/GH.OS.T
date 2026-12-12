# Copies GH.OS.T onto a USB stick so it can boot on a real PC (UEFI, Secure Boot off).
#   powershell -ExecutionPolicy Bypass -File tools\make-usb.ps1 -Drive E:
#
# Safe by design: it never formats or erases anything. It only adds \EFI\BOOT\BOOTX64.EFI to a
# removable FAT drive you name explicitly; an existing one is backed up to build\usb-backup on
# this PC first (small GH.OS.T sticks have no room for a second copy).
# If your stick isn't FAT, format it yourself first (File Explorer > Format > FAT32), or write the
# whole image with tools\flash-usb.ps1 (that erases the stick).
param([Parameter(Mandatory = $true)][string]$Drive)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$letter = $Drive.TrimEnd(':', '\').ToUpper()

$vol = Get-Volume -DriveLetter $letter -ErrorAction Stop
$disk = Get-Partition -DriveLetter $letter | Get-Disk
if ($disk.BusType -ne 'USB') { throw "$letter`: is on a $($disk.BusType) disk, not USB. Refusing." }
if ($vol.FileSystem -notin @('FAT32', 'FAT')) { throw "$letter`: is $($vol.FileSystem). UEFI needs FAT; format the stick as FAT32 first." }

$efi = Join-Path $root 'build\esp\EFI\BOOT\BOOTX64.EFI'
if (-not (Test-Path $efi)) { & (Join-Path $PSScriptRoot 'build.ps1') }

Write-Host "Target: $letter`: '$($vol.FileSystemLabel)' on $($disk.FriendlyName) ($([math]::Round($disk.Size/1GB,1)) GB)"
$answer = Read-Host "Copy GH.OS.T to this drive? Existing files are kept. [y/N]"
if ($answer -notmatch '^[yY]') { Write-Host 'Cancelled.'; exit 1 }

$dest = "$letter`:\EFI\BOOT"
New-Item -ItemType Directory -Force $dest | Out-Null
$old = "$dest\BOOTX64.EFI"
if (Test-Path $old) {
    $backups = Join-Path $root 'build\usb-backup'
    New-Item -ItemType Directory -Force $backups | Out-Null
    $bak = Join-Path $backups ("BOOTX64-{0}-{1}.efi" -f $vol.FileSystemLabel, (Get-Date -Format 'yyyyMMdd-HHmmss'))
    Copy-Item $old $bak
    if ((Get-FileHash $bak).Hash -ne (Get-FileHash $old).Hash) { throw "Backing up the old BOOTX64.EFI failed; nothing changed." }
    Write-Host "Old BOOTX64.EFI backed up to $bak"
    Remove-Item $old
}
if ((Get-Volume -DriveLetter $letter).SizeRemaining -lt (Get-Item $efi).Length) { throw "$letter`: has no room for BOOTX64.EFI ($([math]::Round((Get-Item $efi).Length / 1MB, 1)) MB). Use tools\flash-usb.ps1 for a fresh stick." }
Copy-Item $efi $old
if ((Get-FileHash $old).Hash -ne (Get-FileHash $efi).Hash) { throw "The copy on $letter`: doesn't match the build. Try again." }
Write-Host "Done. Boot the PC from this USB (one-time boot menu: F12 on Acer, Esc/F9/F11 on others)." -ForegroundColor Cyan
Write-Host "Secure Boot must be off for unsigned GH.OS.T builds." -ForegroundColor Yellow
