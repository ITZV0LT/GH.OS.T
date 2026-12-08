# Builds GH.OS.T and boots it in QEMU with UEFI firmware.
#   powershell -ExecutionPolicy Bypass -File tools\run.ps1 [options]
#
#   (default)            boot the development disk build\ghost-boot.img (like an installed stick)
#   -Media iso           boot build\ghost.iso as a DVD (installer)
#   -Media usb           boot build\ghost.iso as a USB stick (installer, hybrid boot)
#   -Target <file>       attach an install target disk (created blank if missing, 8 GiB)
#   -TargetBus nvme|sata bus for the target disk (default nvme)
#   -Display gtk|sdl     window backend (sdl renders through the GPU and may feel smoother)
#   -Net e1000|none      network card (default e1000 on QEMU's NAT, which gives DHCP and DNS)
#   -WifiSim             add the simulated Wi-Fi card (start the access point first, in WSL:
#                        sudo sh tools/wifisim/sim.sh start wpa2   -- see tools/wifisim)
#   -NoBuild -Headless -NoAccel -Memory 2G
#   -Extra '-device','sdhci-pci'   extra QEMU arguments (test hardware)
#
# The mouse works without clicking in: GH.OS.T uses QEMU's absolute pointer (no capture needed).
# Known QEMU limitation: with Windows Hypervisor acceleration, "Restart" inside GH.OS.T can freeze
# the VM (the reset never completes). Close the window and run again, or use -NoAccel (slower),
# where restart works. Real PCs are not affected.
param(
    [switch]$NoBuild, [switch]$Headless, [switch]$NoAccel,
    [ValidateSet('disk', 'iso', 'usb', 'none')][string]$Media = 'disk',
    [string]$Target = '', [ValidateSet('nvme', 'sata')][string]$TargetBus = 'nvme',
    [ValidateSet('gtk', 'sdl')][string]$Display = 'gtk',
    [ValidateSet('e1000', 'none')][string]$Net = 'e1000', [switch]$WifiSim,
    [string]$Memory = '1G', [int]$MonitorPort = 4444, [string[]]$Extra = @()
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $NoBuild) { & (Join-Path $PSScriptRoot 'build.ps1') }

$qemuDir = 'C:\Program Files\qemu'
$qemu = Join-Path $qemuDir 'qemu-system-x86_64.exe'
if (-not (Test-Path $qemu)) { $qemu = (Get-Command qemu-system-x86_64 -ErrorAction Stop).Source; $qemuDir = Split-Path $qemu }
$code = Join-Path $qemuDir 'share\edk2-x86_64-code.fd'
$varsTemplate = Join-Path $qemuDir 'share\edk2-i386-vars.fd'
$vars = Join-Path $root 'build\ovmf-vars.fd'
if (-not (Test-Path $vars)) { Copy-Item $varsTemplate $vars }

$img = Join-Path $root 'build\ghost-boot.img'
$iso = Join-Path $root 'build\ghost.iso'
$testDisk = Join-Path $root 'build\testdisk.img'
$log = Join-Path $root 'build\serial.log'
$qargs = @(
    '-machine', 'q35',
    '-m', $Memory,
    '-drive', "if=pflash,format=raw,readonly=on,file=$code",
    '-drive', "if=pflash,format=raw,file=$vars",
    '-vga', 'std',
    '-serial', "file:$log",
    '-monitor', "tcp:127.0.0.1:$MonitorPort,server,nowait",
    '-qmp', "tcp:127.0.0.1:$($MonitorPort + 1),server,nowait",
    '-device', 'qemu-xhci,id=xhci',
    '-name', 'GH.OS.T'
)
# Networking: QEMU's user-mode NAT (DHCP + DNS built in) behind an emulated Intel e1000.
if ($Net -eq 'none') { $qargs += @('-net', 'none') } else { $qargs += @('-nic', "user,model=$Net") }
# Simulated Wi-Fi: a second card whose MAC (02:57:49:..) marks it as the pipe to tools/wifisim/bridge.py.
if ($WifiSim) { $qargs += @('-netdev', 'stream,id=wsim,server=off,addr.type=inet,addr.host=127.0.0.1,addr.port=5555,reconnect-ms=1000', '-device', 'e1000,netdev=wsim,mac=02:57:49:46:49:01') }
switch ($Media) {
    'disk' { $qargs += @('-drive', "id=boot,format=raw,file=$img,if=none", '-device', 'ide-hd,drive=boot,bootindex=0') }
    'iso' { $qargs += @('-drive', "id=cd,format=raw,file=$iso,if=none,media=cdrom,readonly=on", '-device', 'ide-cd,drive=cd,bootindex=0') }
    'usb' { $qargs += @('-drive', "id=stick,format=raw,file=$iso,if=none,readonly=on", '-device', 'usb-storage,bus=xhci.0,drive=stick,bootindex=0') }
}
if ($Target) {
    if (-not (Test-Path $Target)) {
        & (Join-Path $root 'tools\ghostimg\target\release\ghostimg.exe') blank $Target 8192
    }
    if ($TargetBus -eq 'nvme') {
        $qargs += @('-drive', "id=tgt,format=raw,file=$Target,if=none", '-device', 'nvme,serial=GHOSTTARGET,drive=tgt')
    } else {
        $qargs += @('-drive', "id=tgt,format=raw,file=$Target,if=none", '-device', 'ide-hd,drive=tgt')
    }
} elseif ($Media -eq 'disk' -and (Test-Path $testDisk)) {
    # Optional test disk (tools\testdisks\make-test-disk.sh) attached as an NVMe SSD.
    $qargs += @('-drive', "id=nvm,format=raw,file=$testDisk,if=none", '-device', 'nvme,serial=GHOSTTEST01,drive=nvm')
}
# Hardware acceleration (Windows Hypervisor Platform) with software fallback.
if (-not $NoAccel) { $qargs += @('-accel', 'whpx,kernel-irqchip=off', '-accel', 'tcg') }
# show-cursor: the host draws the mouse pointer (GH.OS.T hides its own in VMs), so it never lags.
if ($Headless) { $qargs += @('-display', 'none') }
elseif ($Display -eq 'sdl') { $qargs += @('-display', 'sdl,show-cursor=on') }
else { $qargs += @('-display', 'gtk,zoom-to-fit=on,show-cursor=on') }
$qargs += $Extra
Write-Host "Starting QEMU ($Media) - serial log: build\serial.log, monitor: 127.0.0.1:$MonitorPort" -ForegroundColor Cyan
& $qemu @qargs
