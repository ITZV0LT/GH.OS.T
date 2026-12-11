#!/bin/bash
# Cross-checks GH.OS.T's HFS+ driver (run in WSL as root). The WSL kernel can't mount HFS+, so
# the checks are fsck.hfsplus and libyal's independent reader (tools/testdisks/yal_manifest.py):
#   1. a macOS-made volume: GH.OS.T must list and read exactly what libyal does
#   2. GH.OS.T makes random changes (tools/fstest torture) on volumes mkfs.hfsplus made:
#      fsck.hfsplus must find nothing wrong, and libyal must see exactly the files GH.OS.T wrote
#
#   mac-crosstest.sh [seed] [operations] [macos-made image]
set -u
SEED=${1:-1}
OPS=${2:-600}
MACIMG=${3:-/mnt/c/Users/royce/AppData/Local/Temp/ghost-macimg/hfsplus.raw}
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FSTEST="$ROOT/tools/fstest/target/release/fstest.exe"
YAL="$ROOT/tools/testdisks/yal_manifest.py"
W=/mnt/c/Users/royce/AppData/Local/Temp
WIMG=$W/ghost-fstest-hfs.img
WPATH=$(wslpath -w "$WIMG")
fail=0
compare() {
  if diff <(sort "$1") <(sort "$2") > /tmp/hfs-diff.txt; then echo "  same files on both sides ($(wc -l < "$1") entries)"
  else echo "  DIFFERENT:"; head -20 /tmp/hfs-diff.txt; fail=1; fi
}

if [ -f "$MACIMG" ]; then
  echo "== HFS+: a volume macOS made, GH.OS.T reads"
  cp "$MACIMG" "$WIMG"
  "$FSTEST" "$WPATH" manifest | tr -d '\r' > /tmp/hfs-g0.txt
  python3 "$YAL" hfsplus "$WIMG" > /tmp/hfs-y0.txt
  compare /tmp/hfs-g0.txt /tmp/hfs-y0.txt
fi

VARIANTS=("hfsplus" "hfsx -s" "journaled -J")
[ -n "${GHOST_FORMAT:-}" ] && VARIANTS=("ghost-hfsplus" "ghost-hfsx")
for variant in "${VARIANTS[@]}"; do
  set -- $variant
  name=$1; shift
  echo "== $name: GH.OS.T writes ($OPS random changes, seed $SEED), fsck.hfsplus and libyal check"
  rm -f /tmp/hfs.img; truncate -s 96M /tmp/hfs.img
  if [ "${name#ghost-}" != "$name" ]; then
    # GH.OS.T formats it, and fsck.hfsplus checks the fresh volume first
    cp /tmp/hfs.img "$WIMG"
    "$FSTEST" "$WPATH" format "${name#ghost-}" "Ghost $name" > /dev/null || { echo "  format failed"; fail=1; continue; }
    cp "$WIMG" /tmp/hfs.img
    echo "  fresh: $(fsck.hfsplus -fn /tmp/hfs.img 2>&1 | tail -1)"
  else
    mkfs.hfsplus "$@" -v "Ghost $name" /tmp/hfs.img > /dev/null || { echo "  mkfs failed"; fail=1; continue; }
  fi
  cp /tmp/hfs.img "$WIMG"
  "$FSTEST" "$WPATH" torture "$SEED" "$OPS" 2>/tmp/hfs-err.txt | tr -d '\r' > /tmp/hfs-g.txt || { echo "  torture FAILED"; tail -5 /tmp/hfs-err.txt; fail=1; continue; }
  tail -1 /tmp/hfs-err.txt | tr -d '\r'
  cp "$WIMG" /tmp/hfs.img
  echo "  fsck:"
  if [ "$name" = journaled ]; then
    # Linux's fsck.hfsplus already calls a fresh mkfs.hfsplus -J volume's header in need of
    # "minor repair": compare its detailed verdict with the fresh volume's instead
    mkfs.hfsplus "$@" -v "Ghost $name" /tmp/fresh.img > /dev/null 2>&1 || { rm -f /tmp/fresh.img; truncate -s 96M /tmp/fresh.img; mkfs.hfsplus "$@" -v "Ghost $name" /tmp/fresh.img > /dev/null; }
    before=$(fsck.hfsplus -fn -d /tmp/fresh.img 2>&1 | grep -A1 "Verify Status" | tr -s ' ')
    after=$(fsck.hfsplus -fn -d /tmp/hfs.img 2>&1 | grep -A1 "Verify Status" | tr -s ' ')
    echo "    fresh volume: $(echo $before)"
    echo "    after GH.OS.T: $(echo $after)"
    [ "$before" = "$after" ] || { echo "  FSCK FOUND NEW PROBLEMS"; fail=1; }
    rm -f /tmp/fresh.img
  else
    fsck.hfsplus -fn /tmp/hfs.img 2>&1 | sed 's/^/    /' | tail -6
    [ "${PIPESTATUS[0]}" -eq 0 ] || { echo "  FSCK FOUND PROBLEMS"; fail=1; }
  fi
  python3 "$YAL" hfsplus /tmp/hfs.img > /tmp/hfs-y.txt
  compare /tmp/hfs-g.txt /tmp/hfs-y.txt
done
rm -f "$WIMG"
[ $fail -eq 0 ] && echo "== HFS+: PASSED" || { echo "== HFS+: FAILED"; exit 1; }
