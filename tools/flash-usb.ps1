# Writes a GH.OS.T image (build\ghost-usb.img by default) to a whole USB stick, the way
# balenaEtcher does: EVERYTHING on the stick is erased. Then reads the stick back and compares
# every byte.
#   powershell -ExecutionPolicy Bypass -File tools\flash-usb.ps1 -Disk 3
#   powershell -ExecutionPolicy Bypass -File tools\flash-usb.ps1 -Disk 3 -DryRun   (checks only)
#   -Disk is the disk number from Disk Management or Get-Disk; -Image <file> picks another image.
#
# To refresh a stick that already has GH.OS.T, tools\make-usb.ps1 is enough: it only replaces
# \EFI\BOOT\BOOTX64.EFI and keeps everything else (logs, settings).
#
# Refuses anything that isn't a USB disk, the disk Windows runs from, and disks smaller than the
# image, and asks before erasing (type the disk number; -Yes skips that). Writing to a raw disk
# needs administrator rights: without them it asks Windows to run itself elevated (one UAC
# prompt) and shows that window's output here when it's done.
param(
    [Parameter(Mandatory = $true)][int]$Disk,
    [string]$Image = '',
    [switch]$Yes,
    [switch]$DryRun,
    # set by the elevated copy: the disk it must find (so a renumbered disk is never written)
    [string]$Expect = '',
    [string]$Log = '',
    # testing: write into this existing file instead of a disk (no disk checks, no admin)
    [string]$TestFile = ''
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $Image) { $Image = Join-Path $root 'build\ghost-usb.img' }
if (-not (Test-Path $Image)) { throw "No image at $Image (run tools\build.ps1 first)" }
$img = Get-Item $Image
if ($Log) { Start-Transcript -Path $Log -Force | Out-Null }

function Say($text, $color = 'Gray') { Write-Host $text -ForegroundColor $color }

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class GhostRawDisk {
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    public static extern SafeFileHandle CreateFile(string name, uint access, uint share, IntPtr sa, uint disposition, uint flags, IntPtr template);
}
'@

# Read exactly $n bytes at $offset from a stream into $buf (zeros past its end).
function Fill($stream, $buf, [long]$offset, [int]$n, [bool]$mustFill) {
    [Array]::Clear($buf, 0, $buf.Length)
    $stream.Position = $offset
    $got = 0
    while ($got -lt $n) {
        $r = $stream.Read($buf, $got, $n - $got)
        if ($r -le 0) {
            if ($mustFill) { throw "Reading back stopped at byte $($offset + $got)." }
            break
        }
        $got += $r
    }
}

try {
    if ($TestFile) {
        $sectorSize = 512
        $target = (Resolve-Path $TestFile).Path
    } else {
        $d = Get-Disk -Number $Disk
        $identity = "$($d.FriendlyName)|$($d.SerialNumber)|$($d.Size)"
        if ($d.BusType -ne 'USB') { throw "Disk $Disk ($($d.FriendlyName)) is on $($d.BusType), not USB. Refusing." }
        if ($d.IsBoot -or $d.IsSystem) { throw "Disk $Disk is the disk Windows runs from. Refusing." }
        if ($d.Size -lt $img.Length) { throw "Disk $Disk ($([math]::Round($d.Size / 1MB)) MB) is smaller than the image ($([math]::Round($img.Length / 1MB)) MB)." }
        if ($Expect -and $Expect -ne $identity) { throw "Disk $Disk is no longer the disk that was chosen ($identity). Nothing written." }

        Say "Target: disk $Disk - $($d.FriendlyName), $([math]::Round($d.Size / 1GB, 1)) GB, $($d.PartitionStyle)" 'White'
        foreach ($p in (Get-Partition -DiskNumber $Disk -ErrorAction SilentlyContinue)) {
            $v = $p | Get-Volume -ErrorAction SilentlyContinue
            $name = if ($p.DriveLetter) { "$($p.DriveLetter):" } else { '(no letter)' }
            Say ("  partition {0}: {1} '{2}' {3} {4} MB" -f $p.PartitionNumber, $name, $v.FileSystemLabel, $v.FileSystem, [math]::Round($p.Size / 1MB))
        }
        Say "Image:  $($img.FullName) ($([math]::Round($img.Length / 1MB, 1)) MB)" 'White'
        if ($DryRun) { Say 'Dry run: checks passed, nothing written.' 'Cyan'; exit 0 }

        if (-not $Yes) {
            $a = Read-Host "This ERASES everything on disk $Disk. Type the disk number ($Disk) to continue"
            if ($a.Trim() -ne "$Disk") { Say 'Cancelled.'; exit 1 }
        }

        $admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
        if (-not $admin) {
            Say 'Asking Windows for administrator rights (writing to a raw disk needs them)...'
            $logFile = Join-Path $env:TEMP 'ghost-flash.log'
            Remove-Item $logFile -ErrorAction SilentlyContinue
            $argList = "-ExecutionPolicy Bypass -NoProfile -File `"$PSCommandPath`" -Disk $Disk -Image `"$($img.FullName)`" -Yes -Expect `"$identity`" -Log `"$logFile`""
            $proc = Start-Process powershell -Verb RunAs -ArgumentList $argList -Wait -PassThru
            if (Test-Path $logFile) {
                Get-Content $logFile | Where-Object { $_ -notmatch '^\*{10}|^(Start|End) time|^Username|^RunAs|^Configuration|^Machine|^Host Application|^Process ID|^PS(Version|Edition|Compatible)|^BuildVersion|^CLRVersion|^WSManStack|^PSRemoting|^SerializationVersion|^Transcript started|^Windows PowerShell transcript' }
            }
            exit $proc.ExitCode
        }

        # 1. no partitions left, so Windows has nothing mounted on the stick while it's written
        Say 'Removing the partitions...'
        Clear-Disk -Number $Disk -RemoveData -RemoveOEM -Confirm:$false
        Start-Sleep -Milliseconds 500
        $sectorSize = [math]::Max(512, $d.LogicalSectorSize)
        $target = "\\.\PhysicalDrive$Disk"
    }

    # 2. the image, the first megabyte last: Windows only sees the new partition table once
    #    everything else is in place. Unbuffered and write-through: whole sectors only.
    # (PowerShell reads 0xC0000000 as a negative Int32: these are spelled as unsigned values)
    $readWrite = [uint32]3221225472   # GENERIC_READ | GENERIC_WRITE
    $writeThrough = [uint32]2147483648 # FILE_FLAG_WRITE_THROUGH
    $h = [GhostRawDisk]::CreateFile($target, $readWrite, 3, [IntPtr]::Zero, 3, $writeThrough, [IntPtr]::Zero)
    if ($h.IsInvalid) { throw "Can't open $target for writing (Windows error $([Runtime.InteropServices.Marshal]::GetLastWin32Error()))." }
    $dst = New-Object IO.FileStream($h, [IO.FileAccess]::ReadWrite, 1)
    $src = [IO.File]::OpenRead($img.FullName)
    $chunk = 1MB
    $total = [long][math]::Ceiling($img.Length / $sectorSize) * $sectorSize
    $buf = New-Object byte[] $chunk
    $order = New-Object System.Collections.Generic.List[long]
    for ($o = [long]$chunk; $o -lt $total; $o += $chunk) { $order.Add($o) }
    $order.Add(0)
    $done = [long]0
    foreach ($o in $order) {
        $n = [int][math]::Min($chunk, $total - $o)
        Fill $src $buf $o $n $false
        $dst.Position = $o
        $dst.Write($buf, 0, $n)
        $done += $n
        Write-Progress -Activity "Writing GH.OS.T" -PercentComplete ([int](100 * $done / $total))
    }
    $dst.Flush()
    Write-Progress -Activity "Writing GH.OS.T" -Completed

    # 3. read everything back: a hash of the image (padded to whole sectors) against one of
    #    what was written, a chunk at a time
    Say 'Verifying...'
    $hImg = [Security.Cryptography.SHA256]::Create()
    $hDst = [Security.Cryptography.SHA256]::Create()
    $back = New-Object byte[] $chunk
    for ($o = [long]0; $o -lt $total; $o += $chunk) {
        $n = [int][math]::Min($chunk, $total - $o)
        Fill $src $buf $o $n $false
        Fill $dst $back $o $n $true
        [void]$hImg.TransformBlock($buf, 0, $n, $null, 0)
        [void]$hDst.TransformBlock($back, 0, $n, $null, 0)
    }
    [void]$hImg.TransformFinalBlock($buf, 0, 0)
    [void]$hDst.TransformFinalBlock($back, 0, 0)
    $src.Close()
    $dst.Close()
    if (-not $TestFile) { Update-Disk -Number $Disk -ErrorAction SilentlyContinue }
    if ([BitConverter]::ToString($hImg.Hash) -ne [BitConverter]::ToString($hDst.Hash)) {
        throw 'Verification FAILED: what was written differs from the image. Try another stick or USB port.'
    }
    if ($TestFile) { Say "Test: $total bytes written to $target and verified." 'Cyan'; exit 0 }
    Say "Done: disk $Disk holds GH.OS.T and every byte checked out. Boot the PC from it (Secure Boot off)." 'Cyan'
    exit 0
} catch {
    Say "flash-usb: $($_.Exception.Message)" 'Red'
    exit 1
} finally {
    if ($Log) { Stop-Transcript | Out-Null }
}
