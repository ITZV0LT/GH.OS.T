# Downloads the device firmware listed in firmware.txt into kernel\firmware and checks hashes.
#   powershell -ExecutionPolicy Bypass -File tools\firmware\fetch.ps1
# Files that are already present and match are skipped, so this is cheap to run on every build.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$dest = Join-Path $root 'kernel\firmware'
$base = 'https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain'
New-Item -ItemType Directory -Force $dest | Out-Null

function Hash($p) { (Get-FileHash -Algorithm SHA256 $p).Hash.ToLower() }

foreach ($line in Get-Content (Join-Path $PSScriptRoot 'firmware.txt')) {
    if ($line -match '^\s*(#|$)') { continue }
    $name, $sha, $src = ($line -split '\s+') | Where-Object { $_ }
    $out = Join-Path $dest $name
    if ((Test-Path $out) -and ($sha -eq '-' -or (Hash $out) -eq $sha)) { continue }
    Write-Host "firmware: downloading $name"
    # curl.exe (built into Windows 10+), with its own user agent: git.kernel.org shows browser-like
    # clients a bot check page
    & curl.exe -sSfL -o "$out.part" "$base/$src"
    if ($LASTEXITCODE -ne 0) { throw "firmware: download of $name failed" }
    if ($sha -ne '-' -and (Hash "$out.part") -ne $sha) {
        Remove-Item "$out.part"
        throw "firmware: $name doesn't match its expected SHA-256 - refusing to use it"
    }
    Move-Item -Force "$out.part" $out
}
