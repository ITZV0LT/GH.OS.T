#!/bin/bash
# GH.OS.T's LUKS and LVM against Linux's dm-crypt and LVM. For each kind of volume cryptsetup
# makes: Linux fills it (ext4 inside, or LVM with an ext4 logical volume, as Ubuntu's encrypted
# installs do), then GH.OS.T's decryption must equal dm-crypt's byte for byte, a wrong
# passphrase must be refused, and after GH.OS.T writes through the encryption (torture) Linux
# must find a clean filesystem holding exactly what GH.OS.T wrote.
#   sudo bash tools/testdisks/luks-test.sh
set -u
export WSLENV="GHOST_UNLOCK:GHOST_LV${WSLENV:+:$WSLENV}"
HERE=$(cd "$(dirname "$0")" && pwd)
FSTEST="$HERE/../fstest/target/release/fstest.exe"
WIN_TMP=$(wslpath "$(cmd.exe /c 'echo %TEMP%' 2>/dev/null | tr -d '\r')")
IMG="$WIN_TMP/ghost-luks.img"; WIMG="$(wslpath -w "$IMG")"
PLAIN="$WIN_TMP/ghost-luks-plain.img"; WPLAIN="$(wslpath -w "$PLAIN")"
PASS="correct horse battery staple"
MNT=/tmp/ghost-luks-mnt; mkdir -p "$MNT"
fail=0

fill() { # a tree of files into a mounted filesystem
  mkdir -p "$1/Documents/Reports" "$1/Música" "$1/deep/a/b/c"
  for i in $(seq 1 40); do head -c $((RANDOM * 4 + i)) /dev/urandom > "$1/Documents/file $i.bin"; done
  head -c 9000000 /dev/urandom > "$1/Música/song.flac"
  echo "bottom" > "$1/deep/a/b/c/x.txt"
}

manifest() { # mounted tree -> fstest's manifest format
  python3 - "$1" <<'EOF'
import os, sys, zlib
root = sys.argv[1]; out = []
for d, dirs, files in os.walk(root):
    for n in dirs:
        p = os.path.relpath(os.path.join(d, n), root)
        if p == 'lost+found' or p.startswith('lost+found/'): continue
        out.append('/' + p + '/\t-\t-')
    for n in files:
        p = os.path.relpath(os.path.join(d, n), root)
        if p.startswith('lost+found/'): continue
        b = open(os.path.join(d, n), 'rb').read()
        out.append('/%s\t%d\t%08x' % (p, len(b), zlib.crc32(b) & 0xffffffff))
for l in sorted(out): print(l)
EOF
}

for v in "luks1 aes-xts-plain64 sha256 512" "luks1 aes-cbc-essiv:sha256 sha1 512" "luks2 default - 512" "luks2 aes-xts-plain64 pbkdf2 512" "luks2 aes-xts-plain64 argon2i 4096" "luks2+lvm default - 512"; do
  set -- $v
  type=$1; cipher=$2; kdf=$3; sector=$4
  echo "== $v"
  rm -f "$IMG"; truncate -s 160M "$IMG"
  args=(--batch-mode --type "${type%+lvm}")
  [ "$cipher" != default ] && args+=(--cipher "$cipher")
  case "$type:$kdf" in
    luks1:*) args+=(--hash "$kdf" --iter-time 100) ;;
    luks2:pbkdf2|luks2+lvm:pbkdf2) args+=(--pbkdf pbkdf2 --iter-time 100) ;;
    luks2:argon2i) args+=(--pbkdf argon2i --pbkdf-memory 262144) ;;
  esac
  [ "$sector" != 512 ] && args+=(--sector-size "$sector")
  echo -n "$PASS" | cryptsetup luksFormat "${args[@]}" "$IMG" --key-file=- || { echo "  luksFormat failed"; fail=1; continue; }
  echo -n "$PASS" | cryptsetup open "$IMG" ghostluks --key-file=- || { echo "  cryptsetup open failed"; fail=1; continue; }
  lv=""
  if [ "$type" = luks2+lvm ]; then
    pvcreate -q /dev/mapper/ghostluks > /dev/null && vgcreate -q vgghost /dev/mapper/ghostluks > /dev/null
    lvcreate -q -y -L 100M -n root vgghost > /dev/null && lvcreate -q -y -l 100%FREE -n swap_1 vgghost > /dev/null
    mkfs.ext4 -q -F /dev/vgghost/root && mount /dev/vgghost/root "$MNT" && fill "$MNT" && manifest "$MNT" > /tmp/linux1.txt && umount "$MNT"
    vgchange -q -an vgghost > /dev/null
    lv=root
  else
    mkfs.ext4 -q -F /dev/mapper/ghostluks && mount /dev/mapper/ghostluks "$MNT" && fill "$MNT" && manifest "$MNT" > /tmp/linux1.txt && umount "$MNT"
  fi
  dd if=/dev/mapper/ghostluks of=/tmp/dmplain.img bs=1M status=none
  cryptsetup close ghostluks
  "$FSTEST" "$WIMG" luks < /dev/null | sed 's/^/  /'
  GHOST_UNLOCK="not it" "$FSTEST" "$WIMG" info < /dev/null > /dev/null 2>&1 && { echo "  WRONG PASSPHRASE ACCEPTED"; fail=1; }
  GHOST_UNLOCK="$PASS" "$FSTEST" "$WIMG" plain "$WPLAIN" < /dev/null > /dev/null
  if cmp -s "$PLAIN" /tmp/dmplain.img; then echo "  decrypted: identical to dm-crypt"; else echo "  DECRYPTION DIFFERS FROM DM-CRYPT"; fail=1; fi
  [ -n "$lv" ] && GHOST_UNLOCK="$PASS" "$FSTEST" "$WIMG" lvm < /dev/null | sed 's/^/  /'
  t=$(GHOST_UNLOCK="$PASS" GHOST_LV="$lv" "$FSTEST" "$WIMG" torture 4 200 < /dev/null 2>&1 | grep -E "^torture|fstest:" | tail -1)
  echo "  GH.OS.T writes through it: $t"
  GHOST_UNLOCK="$PASS" GHOST_LV="$lv" "$FSTEST" "$WIMG" manifest < /dev/null 2>/dev/null > /tmp/ghost.txt
  echo -n "$PASS" | cryptsetup open "$IMG" ghostluks --key-file=-
  dev=/dev/mapper/ghostluks
  if [ -n "$lv" ]; then vgchange -q -ay vgghost > /dev/null; dev=/dev/vgghost/root; fi
  if e2fsck -fn "$dev" > /tmp/e.txt 2>&1; then echo "  e2fsck through dm-crypt: clean"; else echo "  E2FSCK FAILS:"; grep -vE "^(Pass|e2fsck)" /tmp/e.txt | head -5 | sed 's/^/    /'; fail=1; fi
  mount -o ro "$dev" "$MNT" && manifest "$MNT" > /tmp/linux2.txt; umount "$MNT"
  if diff -q /tmp/ghost.txt /tmp/linux2.txt > /dev/null; then echo "  Linux reads the same $(wc -l < /tmp/linux2.txt) entries GH.OS.T wrote"; else echo "  FILES DIFFER:"; diff /tmp/ghost.txt /tmp/linux2.txt | head -6 | sed 's/^/    /'; fail=1; fi
  [ -n "$lv" ] && vgchange -q -an vgghost > /dev/null
  cryptsetup close ghostluks
done
rm -f "$IMG" "$PLAIN" /tmp/dmplain.img
[ $fail -eq 0 ] && echo "== LUKS: PASSED" || { echo "== LUKS: FAILED"; exit 1; }
