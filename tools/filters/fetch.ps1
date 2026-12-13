# Downloads the ad and tracker filter lists built into the Browser (EasyList, EasyPrivacy) and
# stores them deflate-compressed in kernel\data\, where web/blocker.rs includes them.
#   powershell -ExecutionPolicy Bypass -File tools\filters\fetch.ps1 [-Force]
# Run by tools\build.ps1. Lists younger than 4 days (their own update interval) are kept; if a
# download fails, the copy from the last build is used; with no copy at all an empty list is
# built in (blocking is then off) and the build says so.
#
# The lists are by The EasyList authors (https://easylist.to), dual licensed GPLv3 and
# Creative Commons Attribution-ShareAlike 3.0; their licence text travels with them.
param([switch]$Force)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$dest = Join-Path $root 'kernel\data'
New-Item -ItemType Directory -Force $dest | Out-Null

function Deflate([byte[]]$data, [string]$out) {
    $ms = New-Object IO.MemoryStream
    $z = New-Object IO.Compression.DeflateStream($ms, [IO.Compression.CompressionLevel]::Optimal)
    $z.Write($data, 0, $data.Length)
    $z.Close()
    [IO.File]::WriteAllBytes($out, $ms.ToArray())
}

foreach ($name in 'easylist', 'easyprivacy') {
    $out = Join-Path $dest "$name.txt.deflate"
    $fresh = (Test-Path $out) -and ((Get-Date) - (Get-Item $out).LastWriteTime).TotalDays -lt 4
    if ($fresh -and -not $Force) { continue }
    $tmp = Join-Path $dest "$name.txt.part"
    & curl.exe -sSfL -A 'ghost-build/1.0 curl' -o $tmp "https://easylist.to/easylist/$name.txt"
    if ($LASTEXITCODE -eq 0 -and (Get-Item $tmp).Length -gt 100000 -and (Get-Content $tmp -TotalCount 1) -match '^\[Adblock') {
        Deflate ([IO.File]::ReadAllBytes($tmp)) $out
        Remove-Item $tmp
        Write-Host "filters: $name updated ($([math]::Round((Get-Item $out).Length / 1KB)) KiB compressed)"
    } else {
        Remove-Item $tmp -ErrorAction SilentlyContinue
        if (Test-Path $out) {
            Write-Host "filters: couldn't download $name; keeping the last copy" -ForegroundColor Yellow
        } else {
            Write-Host "filters: couldn't download $name and have no copy: the Browser won't block with it" -ForegroundColor Yellow
            Deflate ([Text.Encoding]::UTF8.GetBytes("[Adblock Plus 2.0]`n! empty: download failed at build time`n")) $out
        }
    }
}
$lic = Join-Path $dest 'LICENCE.easylist.txt'
if (-not (Test-Path $lic)) {
    Set-Content -Encoding utf8 $lic @'
EasyList and EasyPrivacy are written by The EasyList authors (https://easylist.to/) and are
dual licensed under the GNU General Public License version 3 (or later) and the Creative
Commons Attribution-ShareAlike 3.0 Unported licence (or later). GH.OS.T ships them unmodified
(compressed) inside the Browser's content blocker.
https://easylist.to/pages/licence.html
'@
}
