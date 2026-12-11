#!/bin/bash
# GH.OS.T's check and repair against damage made on purpose. For each kind of damage: Linux
# makes a volume full of files, the damage is done, fstest checks (it must notice) and repairs,
# then the native fsck must find the volume clean and Linux must see the same files as before.
# Unfixable damage (cross-linked files) must be reported and left alone.
#   sudo bash tools/testdisks/repair-test.sh exfat
set -u
FS=${1:-exfat}
HERE=$(cd "$(dirname "$0")" && pwd)
FSTEST="$HERE/../fstest/target/release/fstest.exe"
WIN_TMP=$(wslpath "$(cmd.exe /c 'echo %TEMP%' 2>/dev/null | tr -d '\r')")
IMG="$WIN_TMP/ghost-repair.img"
WIN_IMG="$(wslpath -w "$IMG")"
MNT=/tmp/ghost-repair-mnt
mkdir -p "$MNT"
fail=0

fresh() {
  rm -f "$IMG"; truncate -s 128M "$IMG"
  case $FS in
    exfat) mkfs.exfat -L Repair "$IMG" > /dev/null ;;
  esac
  mount -o loop "$IMG" "$MNT"
  for d in a b "c/d e"; do
    mkdir -p "$MNT/$d"
    for i in 1 2 3 4 5; do head -c $((RANDOM * 20 + i)) /dev/urandom > "$MNT/$d/file $i.bin"; done
  done
  head -c 9000000 /dev/urandom > "$MNT/big.bin"
  (cd "$MNT" && find . -type f -exec md5sum {} + | sort -k2) > /tmp/before.txt
  umount "$MNT"
}

native_fsck() {
  case $FS in
    exfat) fsck.exfat -n "$IMG" > /tmp/fsck.txt 2>&1 ;;
  esac
}

same_files() {
  mount -o loop,ro "$IMG" "$MNT" || return 1
  (cd "$MNT" && find . -type f -exec md5sum {} + | sort -k2) > /tmp/after.txt
  umount "$MNT"
  diff -q /tmp/before.txt /tmp/after.txt > /dev/null
}

for damage in "dirty" "bitmap 40" "checksum" "bitmap 25;dirty;checksum" "crosslink"; do
  echo "== $FS: $damage"
  fresh
  IFS=';' read -ra steps <<< "$damage"
  for s in "${steps[@]}"; do python3 "$HERE/${FS}_damage.py" "$IMG" $s; done
  out=$("$FSTEST" "$WIN_IMG" check < /dev/null 2>&1); code=$?
  echo "$out" | sed 's/^/  check: /' | head -6
  [ $code -ne 0 ] || { echo "  CHECK DIDN'T NOTICE"; fail=1; }
  out=$("$FSTEST" "$WIN_IMG" repair < /dev/null 2>&1); code=$?
  echo "$out" | sed 's/^/  repair: /' | head -8
  if [ "$damage" = "crosslink" ]; then
    # can't be fixed: reported, and the volume stays as it was (still dirty-free here, but
    # the problem is still there for the next check)
    [ $code -ne 0 ] || { echo "  REPAIR CLAIMED TO FIX A CROSS-LINK"; fail=1; }
    "$FSTEST" "$WIN_IMG" check < /dev/null > /dev/null 2>&1 && { echo "  CROSS-LINK GONE AFTER REPAIR?"; fail=1; }
    continue
  fi
  [ $code -eq 0 ] || { echo "  REPAIR LEFT PROBLEMS"; fail=1; }
  if native_fsck; then echo "  native fsck: clean"; else echo "  NATIVE FSCK FAILS:"; sed 's/^/    /' /tmp/fsck.txt | head -8; fail=1; fi
  if same_files; then echo "  same files as before"; else echo "  FILES DIFFER"; diff /tmp/before.txt /tmp/after.txt | head; fail=1; fi
  "$FSTEST" "$WIN_IMG" check < /dev/null > /dev/null 2>&1 || { echo "  STILL NOT CLEAN"; fail=1; }
done
rm -f "$IMG"
[ $fail -eq 0 ] && echo "== $FS repair: PASSED" || { echo "== $FS repair: FAILED"; exit 1; }
