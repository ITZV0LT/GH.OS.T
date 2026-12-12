#!/bin/bash
# Checks GH.OS.T's APFS formatting against apfsprogs' apfsck (in its strictest mode: -cuw) and
# libfsapfs (run in WSL as root; needs apfsprogs and python3-fsapfs).
#
#   apfs-test.sh [size...]        sizes for the format check (default: 16M to 9T)
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FSTEST="$ROOT/tools/fstest/target/release/fstest.exe"
WORK=/root/ghost-apfs
mkdir -p "$WORK"
IMG=$WORK/vol.img
fail=0

libyal() { # what libfsapfs sees: the volume's name and its root folder's entry count
  python3 -c "
import pyfsapfs
c = pyfsapfs.container(); c.open('$1')
v = c.get_volume(0)
print(repr(v.name), v.get_root_directory().number_of_sub_file_entries, 'entries')" 2>&1 | tail -1
}

echo "== APFS format (case-insensitive, and case-sensitive at 64M)"
for size in ${@:-16M 64M 300M 1G 3G 20G 100G 9T} cs64M; do
  kind=apfs; s=$size
  [ "${size#cs}" != "$size" ] && { kind=apfs-cs; s=${size#cs}; }
  rm -f "$IMG"; truncate -s "$s" "$IMG"
  if ! out=$("$FSTEST" "$(wslpath -w "$IMG")" format $kind GhostAPFS 2>&1); then
    echo "  $s ($kind): FORMAT FAILED: $(echo "$out" | tr -d '\r')"; fail=1; continue
  fi
  if ck=$(apfsck -cuw "$IMG" 2>&1); then
    echo "  $s ($kind): apfsck clean; libfsapfs: $(libyal "$IMG")"
  else
    echo "  $s ($kind): APFSCK FOUND PROBLEMS:"; echo "$ck" | head -5 | sed 's/^/    /'; fail=1
  fi
done
rm -f "$IMG"
[ $fail -eq 0 ] && echo "== APFS: PASSED" || { echo "== APFS: FAILED"; exit 1; }
