#!/bin/bash
# GH.OS.T's BitLocker against libbde. For each encrypted test volume: GH.OS.T's decryption of the
# whole volume must equal libbde's; then GH.OS.T writes through the encryption (torture), and
# libbde's decryption of the result must hold a clean filesystem with exactly the files GH.OS.T
# says it wrote. Also: a wrong password is refused.
#   sudo bash tools/testdisks/bde-test.sh <image> <password> [<image> <password>...]
# ("" as the password: a suspended drive, unlocked without one)
set -u
# fstest.exe is a Windows program: WSL hands it only the variables WSLENV names
export WSLENV="GHOST_UNLOCK${WSLENV:+:$WSLENV}"
HERE=$(cd "$(dirname "$0")" && pwd)
FSTEST="$HERE/../fstest/target/release/fstest.exe"
WIN_TMP=$(wslpath "$(cmd.exe /c 'echo %TEMP%' 2>/dev/null | tr -d '\r')")
W="$WIN_TMP/ghost-bde.img"; WW="$(wslpath -w "$W")"
P="$WIN_TMP/ghost-bde-plain.img"; PW="$(wslpath -w "$P")"
MNT=/tmp/ghost-bde-mnt; mkdir -p "$MNT"
fail=0

libbde_plain() { # <encrypted> <secret> <out>
  python3 - "$1" "$2" "$3" <<'EOF'
import sys, pybde
v = pybde.volume()
s = sys.argv[2]
if len(s.replace('-', '')) == 48 and s.replace('-', '').isdigit():
    v.set_recovery_password(s)
elif s:
    v.set_password(s)
v.open(sys.argv[1])
with open(sys.argv[3], 'wb') as f:
    left, off = v.get_size(), 0
    while left:
        n = min(left, 1 << 20)
        f.write(v.read_buffer_at_offset(n, off))
        off += n; left -= n
EOF
}

# the manifest fstest prints, from a mounted filesystem (Linux's own reading)
linux_manifest() {
  python3 - "$1" <<'EOF'
import os, sys, zlib
root = sys.argv[1]
out = []
for d, dirs, files in os.walk(root):
    rel = os.path.relpath(d, root)
    for n in dirs:
        p = '/' + os.path.normpath(os.path.join(rel, n)).lstrip('./')
        if p.lower().startswith('/system volume information'):
            continue
        out.append(p + '/\t-\t-')
    for n in files:
        p = os.path.join(d, n)
        data = open(p, 'rb').read()
        q = '/' + os.path.normpath(os.path.join(rel, n)).lstrip('./')
        if q.lower().startswith('/system volume information'):
            continue
        out.append('%s\t%d\t%08x' % (q, len(data), zlib.crc32(data) & 0xffffffff))
for l in sorted(out):
    print(l)
EOF
}

while [ $# -ge 2 ]; do
  img=$1; secret=$2; shift 2
  unlock=${secret:--}  # fstest's "no secret"
  echo "== $(basename "$img")"
  cp "$img" "$W"
  "$FSTEST" "$WW" bitlocker < /dev/null | sed 's/^/  /'
  [ -n "$secret" ] && GHOST_UNLOCK="not the password" "$FSTEST" "$WW" ls < /dev/null > /dev/null 2>&1 && { echo "  WRONG PASSWORD ACCEPTED"; fail=1; }
  libbde_plain "$W" "$secret" /tmp/ref.img
  GHOST_UNLOCK="$unlock" "$FSTEST" "$WW" bitlocker "$PW" < /dev/null > /dev/null
  if cmp -s "$P" /tmp/ref.img; then echo "  decrypted: identical to libbde"; else echo "  DECRYPTION DIFFERS FROM LIBBDE ($(cmp -l "$P" /tmp/ref.img | wc -l) bytes)"; fail=1; fi
  t=$(GHOST_UNLOCK="$unlock" "$FSTEST" "$WW" torture 9 300 < /dev/null 2>&1 | grep -E "^torture|fstest:" | tail -1)
  echo "  GH.OS.T writes through BitLocker: $t"
  GHOST_UNLOCK="$unlock" "$FSTEST" "$WW" manifest < /dev/null 2>/dev/null | grep -vi "^/system volume information" > /tmp/ghost.txt
  libbde_plain "$W" "$secret" /tmp/after.img
  case $(blkid -o value -s TYPE /tmp/after.img) in
    # (the 2014 test volume's empty boot-sector label makes fsck.vfat exit 1 even untouched:
    # only other findings count)
    vfat) fsck.vfat -n /tmp/after.img > /tmp/fsck.txt 2>&1; ! grep -vqE "^fsck.fat|Label '' stored|Auto-removing label|^$|Leaving filesystem|files, .* clusters" /tmp/fsck.txt ;;
    ntfs) ntfsfix -n /tmp/after.img > /tmp/fsck.txt 2>&1 ;;
    exfat) fsck.exfat -n /tmp/after.img > /tmp/fsck.txt 2>&1 ;;
  esac && echo "  libbde's decryption: fsck clean" || { echo "  FSCK FAILS ON LIBBDE'S DECRYPTION:"; grep -viE "label|^fsck|^$|leaving" /tmp/fsck.txt | head -12 | sed 's/^/    /'; fail=1; }
  opts=loop,ro; [ "$(blkid -o value -s TYPE /tmp/after.img)" = vfat ] && opts=$opts,utf8
  mount -o $opts /tmp/after.img "$MNT" && linux_manifest "$MNT" > /tmp/linux.txt; umount "$MNT"
  if diff -q /tmp/ghost.txt /tmp/linux.txt > /dev/null; then echo "  Linux reads the same $(wc -l < /tmp/linux.txt) entries GH.OS.T wrote"; else echo "  FILES DIFFER:"; diff /tmp/ghost.txt /tmp/linux.txt | head -6 | sed 's/^/    /'; fail=1; fi
done
rm -f "$W" "$P" /tmp/ref.img /tmp/after.img
[ $fail -eq 0 ] && echo "== BitLocker: PASSED" || { echo "== BitLocker: FAILED"; exit 1; }
