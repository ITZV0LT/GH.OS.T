#!/bin/bash
# GH.OS.T replays Linux's ext4 journal. A volume is copied while Linux still has it mounted
# (after writes, renames and deletes, so the journal holds committed transactions and revoke
# records): that copy is what a drive pulled out of a running Linux looks like. fstest repair
# replays it; then e2fsck must find the volume clean, Linux must see exactly the files its own
# replay (e2fsck -E journal_only) gives, and GH.OS.T must be able to write to it (a short
# torture run).
#   sudo bash tools/testdisks/journal-test.sh
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
FSTEST="$HERE/../fstest/target/release/fstest.exe"
WIN_TMP=$(wslpath "$(cmd.exe /c 'echo %TEMP%' 2>/dev/null | tr -d '\r')")
SNAP="$WIN_TMP/ghost-journal.img"
WIN_SNAP="$(wslpath -w "$SNAP")"
IMG=/tmp/ghost-journal-live.img
REF=/tmp/ghost-journal-ref.img
MNT=/tmp/ghost-journal-mnt
mkdir -p "$MNT"
fail=0

manifest() {
  (cd "$1" && find . -path ./lost+found -prune -o -print0 | sort -z | xargs -0 -I{} sh -c 'if [ -d "{}" ]; then echo "{}/"; else echo "{} $(md5sum < "{}" | cut -c1-32)"; fi')
}

for opts in "" "-O ^metadata_csum" "-O ^64bit,^metadata_csum" "-b 1024" "-b 2048 -O ^flex_bg"; do
  echo "== mkfs.ext4 $opts"
  rm -f "$IMG"; truncate -s 300M "$IMG"
  mkfs.ext4 -q -F $opts -L Journaled "$IMG"
  mount -o loop,commit=1 "$IMG" "$MNT"
  for d in 1 2 3 4; do
    mkdir -p "$MNT/dir$d/sub"
    for i in $(seq 1 40); do head -c $((RANDOM * 3 + i)) /dev/urandom > "$MNT/dir$d/f$i"; done
  done
  head -c 30000000 /dev/urandom > "$MNT/big"
  sync; sleep 2
  # deletes and renames free metadata blocks: the journal gets revoke records
  rm -rf "$MNT/dir2"; mv "$MNT/dir3" "$MNT/dir1/moved"; rm -f "$MNT/dir4/f1"*
  for i in $(seq 1 300); do echo "$i" > "$MNT/dir1/sub/n$i"; done
  rm -f "$MNT/big"; head -c 7000000 /dev/urandom > "$MNT/big2"
  # no sync: the journal commits these (commit=1) but the metadata isn't written back to its
  # places yet, so only a replay gets the volume right
  sleep 3
  cp --sparse=always "$IMG" "$SNAP"
  umount "$MNT"
  feats=$(dumpe2fs -h "$SNAP" 2>/dev/null | grep -o needs_recovery)
  # what's on disk without the journal, and Linux's own replay of it (the reference)
  mount -o loop,ro,noload "$SNAP" "$MNT" && manifest "$MNT" > /tmp/stale.txt; umount "$MNT"
  cp --sparse=always "$SNAP" "$REF"
  e2fsck -E journal_only -y "$REF" > /dev/null 2>&1
  mount -o loop,ro "$REF" "$MNT" && manifest "$MNT" > /tmp/ref.txt; umount "$MNT"
  if diff -q /tmp/stale.txt /tmp/ref.txt > /dev/null; then rp="NOTHING (this run doesn't test the replay)"; else rp="$(diff /tmp/stale.txt /tmp/ref.txt | grep -c '^[<>]') entries"; fi
  echo "  snapshot: ${feats:-no needs_recovery flag}; Linux's replay changes $rp"
  out=$("$FSTEST" "$WIN_SNAP" check < /dev/null 2>&1); code=$?
  echo "$out" | sed 's/^/  check: /' | head -3
  [ $code -ne 0 ] || { echo "  CHECK DIDN'T NOTICE"; fail=1; }
  out=$("$FSTEST" "$WIN_SNAP" repair < /dev/null 2>&1); code=$?
  echo "$out" | sed 's/^/  repair: /' | head -3
  [ $code -eq 0 ] || { echo "  REPAIR FAILED"; fail=1; }
  if e2fsck -fn "$SNAP" > /tmp/e.txt 2>&1; then echo "  e2fsck: clean"; else echo "  E2FSCK FAILS:"; grep -vE "^(Pass|e2fsck)" /tmp/e.txt | head -8 | sed 's/^/    /'; fail=1; fi
  mount -o loop,ro "$SNAP" "$MNT" && manifest "$MNT" > /tmp/after.txt; umount "$MNT"
  if diff -q /tmp/ref.txt /tmp/after.txt > /dev/null; then echo "  same $(wc -l < /tmp/after.txt) entries as Linux's own replay"; else echo "  DIFFERENT FROM LINUX'S REPLAY:"; diff /tmp/ref.txt /tmp/after.txt | head -6; fail=1; fi
  t=$("$FSTEST" "$WIN_SNAP" torture 3 150 < /dev/null 2>&1 | grep -E "^torture|fstest:" | tail -1)
  echo "  then GH.OS.T writes: $t"
  e2fsck -fn "$SNAP" > /dev/null 2>&1 || { echo "  E2FSCK FAILS AFTER GH.OS.T WROTE"; fail=1; }
done
rm -f "$IMG" "$SNAP" "$REF"
[ $fail -eq 0 ] && echo "== journal replay: PASSED" || { echo "== journal replay: FAILED"; exit 1; }
