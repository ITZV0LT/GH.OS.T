#!/bin/bash
# GH.OS.T's ISO 9660 and UDF readers against Linux's. A tree of files (long and Unicode names,
# folders nested past ISO 9660's 8 levels, empty and large files) goes into discs made by
# genisoimage, xorriso and mkudffs; every file GH.OS.T lists and reads must match what Linux's
# own iso9660/udf drivers see (size and CRC). BIG=1 adds a file over 4 GiB (several extents).
#   sudo bash tools/testdisks/iso-test.sh
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
FSTEST="$HERE/../fstest/target/release/fstest.exe"
WIN_TMP=$(wslpath "$(cmd.exe /c 'echo %TEMP%' 2>/dev/null | tr -d '\r')")
IMG="$WIN_TMP/ghost-iso.img"; WIMG="$(wslpath -w "$IMG")"
SRC=/tmp/ghost-iso-src; MNT=/tmp/ghost-iso-mnt
mkdir -p "$MNT"
fail=0

make_source() {
  rm -rf "$SRC"; mkdir -p "$SRC"
  mkdir -p "$SRC/Docs/Reports 2026" "$SRC/Música/Álbum été" "$SRC/日本語フォルダ"
  d="$SRC/deep"; for i in 1 2 3 4 5 6 7 8 9 10 11; do d="$d/level$i"; mkdir -p "$d"; done
  echo "at the bottom" > "$d/bottom.txt"
  head -c 1000 /dev/urandom > "$SRC/Docs/Reports 2026/quarterly report with a long name.pdf"
  head -c 3000000 /dev/urandom > "$SRC/Música/Álbum été/canción número uno.flac"
  head -c 777 /dev/urandom > "$SRC/日本語フォルダ/ファイル.txt"
  : > "$SRC/empty file"
  head -c 20000000 /dev/urandom > "$SRC/big.bin"
  for i in $(seq 1 60); do echo "file $i" > "$SRC/Docs/note-$i.txt"; done
  echo "README" > "$SRC/README"
  [ -n "${BIG:-}" ] && truncate -s 4400M "$SRC/huge.img" && head -c 1000000 /dev/urandom | dd of="$SRC/huge.img" bs=1M seek=4300 conv=notrunc status=none
}

manifest_of() { # mounted tree -> "path<TAB>size<TAB>crc32", like fstest's
  python3 - "$1" <<'EOF'
import os, sys, zlib
root = sys.argv[1]
out = []
for d, dirs, files in os.walk(root):
    rel = os.path.relpath(d, root)
    for n in dirs:
        out.append('/' + os.path.relpath(os.path.join(d, n), root) + '/\t-\t-')
    for n in files:
        p = os.path.join(d, n)
        crc, size = 0, 0
        with open(p, 'rb') as f:
            while True:
                b = f.read(1 << 20)
                if not b: break
                crc = zlib.crc32(b, crc); size += len(b)
        out.append('%s\t%d\t%08x' % ('/' + os.path.relpath(os.path.join(d, n), root), size, crc & 0xffffffff))
for l in sorted(out):
    print(l)
EOF
}

compare() { # <label> <mount options> [lowercase]
  "$FSTEST" "$WIMG" info < /dev/null 2>&1 | head -2 | sed 's/^/  /'
  "$FSTEST" "$WIMG" manifest < /dev/null 2>/tmp/ghost-err.txt | sort > /tmp/ghost.txt
  mount -o "loop,ro,$2" "$IMG" "$MNT" || { echo "  LINUX COULDN'T MOUNT IT"; fail=1; return; }
  manifest_of "$MNT" > /tmp/linux.txt
  umount "$MNT"
  if [ -n "${3:-}" ]; then
    tr '[:upper:]' '[:lower:]' < /tmp/ghost.txt | sort > /tmp/g2; mv /tmp/g2 /tmp/ghost.txt
    tr '[:upper:]' '[:lower:]' < /tmp/linux.txt | sort > /tmp/l2; mv /tmp/l2 /tmp/linux.txt
  fi
  if diff -q /tmp/ghost.txt /tmp/linux.txt > /dev/null; then
    echo "  same $(wc -l < /tmp/linux.txt) entries as Linux"
  else
    echo "  DIFFERENT FROM LINUX: $(head -c 300 /tmp/ghost-err.txt)"; diff /tmp/ghost.txt /tmp/linux.txt | head -8 | sed 's/^/    /'; fail=1
  fi
}

make_source
for v in "genisoimage -R -J" "genisoimage -J -joliet-long" "genisoimage -iso-level 1" "genisoimage -R -J -udf" "xorriso -as mkisofs -R -J -iso-level 3"; do
  echo "== $v"
  rm -f "$IMG"
  if [ "$v" = "genisoimage -iso-level 1" ]; then
    # plain ISO 9660 can't hold this tree's names or depth: a simple one
    rm -rf /tmp/plain; mkdir -p /tmp/plain/DOCS; echo a > /tmp/plain/README.TXT; head -c 5000 /dev/urandom > /tmp/plain/DOCS/DATA.BIN; echo b > /tmp/plain/DOCS/NOTES
    $v -quiet -V PLAIN -o "$IMG" /tmp/plain 2>/dev/null || { echo "  couldn't make it"; fail=1; continue; }
    compare "$v" "norock,nojoliet" lower
    continue
  fi
  $v -quiet -V "GHOST ISO" -o "$IMG" "$SRC" 2>/dev/null || { echo "  couldn't make it"; fail=1; continue; }
  case "$v" in
    *-udf*) compare "$v" "" ;;       # Linux mounts the UDF part first too
    *" -R "*|*" -R") compare "$v" "" ;;
    *) compare "$v" "norock" ;;
  esac
done
for rev in 1.02 1.50 2.01; do
  for bs in 512 2048; do
    echo "== mkudffs --udfrev=$rev --blocksize=$bs"
    rm -f "$IMG"; truncate -s 200M "$IMG"
    mkudffs --media-type=hd --udfrev=$rev --blocksize=$bs --label="GHOST UDF" "$IMG" > /dev/null 2>&1 || { echo "  couldn't make it"; fail=1; continue; }
    mount -o loop "$IMG" "$MNT" && cp -r "$SRC/." "$MNT/" 2>/dev/null; umount "$MNT"
    compare "UDF $rev" ""
  done
done
rm -f "$IMG"
[ $fail -eq 0 ] && echo "== ISO 9660 and UDF: PASSED" || { echo "== ISO 9660 and UDF: FAILED"; exit 1; }
