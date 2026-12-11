#!/bin/bash
# Cross-checks GH.OS.T's filesystem drivers against Linux (run in WSL as root):
#   1. Linux makes a volume and fills it; GH.OS.T's reading must match Linux's files exactly.
#   2. GH.OS.T makes hundreds of random changes (tools/fstest torture); Linux's fsck must find
#      nothing wrong, and Linux must see exactly the files GH.OS.T says it wrote.
#
#   fs-crosstest.sh <exfat|ext4|ntfs|hfsplus|apfs> [seed] [operations]
set -u
FS=$1
SEED=${2:-1}
OPS=${3:-600}
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FSTEST="$ROOT/tools/fstest/target/release/fstest.exe"
WORK=/tmp/ghost-fstest
mkdir -p "$WORK" /tmp/ghost-mnt
IMG="$WORK/$FS.img"
# fstest.exe is a Windows program: it works on a copy of the image on a Windows path
WINDIR_IMG=/mnt/c/Users/royce/AppData/Local/Temp/ghost-fstest-$FS.img
WIN_PATH=$(wslpath -w "$WINDIR_IMG")
fail=0

# The same file list format fstest prints: path<TAB>size<TAB>crc32, folders as "path/<TAB>-<TAB>-"
linux_manifest() {
  python3 - "$1" <<'EOF'
import os, sys, zlib
root = sys.argv[1]
out = []
for d, dirs, files in os.walk(root):
    rel = os.path.relpath(d, root)
    base = '' if rel == '.' else '/' + rel.replace(os.sep, '/')
    for n in list(dirs):
        if base == '' and n in ('.fseventsd', 'System Volume Information', '$RECYCLE.BIN'):
            dirs.remove(n)
            continue
        out.append(f'{base}/{n}/\t-\t-')
    for n in files:
        try:
            data = open(os.path.join(d, n), 'rb').read()
        except PermissionError:  # EFS-encrypted: unreadable without the key
            out.append(f'{base}/{n}	{os.path.getsize(os.path.join(d, n))}	encrypted')
            continue
        out.append(f'{base}/{n}\t{len(data)}\t{zlib.crc32(data) & 0xffffffff:08x}')
for l in sorted(out):
    print(l)
EOF
}

make_source() {
  rm -rf "$WORK/src" && mkdir -p "$WORK/src/Photos/2026 Trip" "$WORK/src/docs/deep/er/still" "$WORK/src/Unicode ünïcödé 日本"
  echo "hello from linux" > "$WORK/src/Read Me.txt"
  seq 1 200000 > "$WORK/src/docs/big-numbers.txt"
  head -c 3000000 /dev/urandom > "$WORK/src/Photos/2026 Trip/beach.raw"
  head -c 0 /dev/urandom > "$WORK/src/empty.bin"
  for i in $(seq 1 400); do echo "file $i" > "$WORK/src/docs/file-$i.txt"; done
  echo deep > "$WORK/src/docs/deep/er/still/here.txt"
  echo "名前" > "$WORK/src/Unicode ünïcödé 日本/ファイル.txt"
  python3 -c "print('x' * 70000)" > "$WORK/src/$(python3 -c "print('long name ' * 20 + '.txt')")"
}

compare() { # what fstest sees vs what Linux sees
  if diff <(sort "$1") <(sort "$2") > "$WORK/diff.txt"; then
    echo "  same files on both sides ($(wc -l < "$1") entries)"
  else
    echo "  DIFFERENT:"; head -20 "$WORK/diff.txt"; fail=1
  fi
}

mount_ro() {
  case $FS in
    ntfs) ntfs-3g -o ro "$IMG" /tmp/ghost-mnt ;;
    fat) mount -o loop,ro,utf8 "$IMG" /tmp/ghost-mnt ;;
    *) mount -o loop,ro "$IMG" /tmp/ghost-mnt ;;
  esac
}
mount_rw() {
  case $FS in
    ntfs) ntfs-3g "$IMG" /tmp/ghost-mnt ;;
    fat) mount -o loop,utf8 "$IMG" /tmp/ghost-mnt ;;
    *) mount -o loop "$IMG" /tmp/ghost-mnt ;;
  esac
}

fsck_img() {
  case $FS in
    exfat) fsck.exfat -n "$IMG" ;;
    fat) fsck.fat -n "$IMG" ;;
    ext4) e2fsck -fn "$IMG" ;;
    ntfs) ntfsfix -n "$IMG" ;;
    hfsplus) fsck.hfsplus -fn "$IMG" ;;
    apfs) apfsck "$IMG" ;;
  esac
}

echo "== $FS: Linux writes, GH.OS.T reads"
rm -f "$IMG"
truncate -s 96M "$IMG"
case $FS in
  exfat) mkfs.exfat ${MKFS_OPTS:-} -L GHOSTX "$IMG" > /dev/null ;;
  fat) mkfs.vfat -F 32 ${MKFS_OPTS:-} -n GHOSTFAT "$IMG" > /dev/null ;;
  ext4) mkfs.ext4 -q -F ${MKFS_OPTS:-} -L ghost-ext4 "$IMG" ;;
  ntfs) mkntfs -q -F -f -L GHOSTN "$IMG" > /dev/null ;;
  hfsplus) mkfs.hfsplus -v GhostHFS "$IMG" > /dev/null ;;
  apfs) mkapfs -L GhostAPFS "$IMG" > /dev/null ;;
esac
if [ -n "${GHOST_FORMAT:-}" ]; then
  # GH.OS.T formats the volume instead of mkfs, and Linux checks it before anything else
  rm -f "$IMG"; truncate -s 96M "$IMG"; cp "$IMG" "$WINDIR_IMG"
  "$FSTEST" "$WIN_PATH" format "$FS" GHOSTFMT | tr -d '' | sed 's/^/  /'
  cp "$WINDIR_IMG" "$IMG"
  echo "  fsck of the fresh volume:"; fsck_img 2>&1 | sed 's/^/    /' | tail -3
  [ "${PIPESTATUS[0]}" -eq 0 ] || { echo "  FRESH VOLUME FAILS FSCK"; exit 1; }
fi
make_source
# the Linux kernel itself writes (so big folders get htree indexes)
mount_rw && cp -r "$WORK/src/." /tmp/ghost-mnt/ && umount /tmp/ghost-mnt && mount_ro
linux_manifest /tmp/ghost-mnt > "$WORK/linux1.txt"; umount /tmp/ghost-mnt
cp "$IMG" "$WINDIR_IMG"
"$FSTEST" "$WIN_PATH" manifest | tr -d '\r' | grep -v -E '^/(System Volume Information|\$RECYCLE\.BIN)/' > "$WORK/ghost1.txt"
compare "$WORK/ghost1.txt" "$WORK/linux1.txt"
own_check() { # GH.OS.T's own checker (NTFS has one: a read-only chkdsk)
  out=$("$FSTEST" "$WIN_PATH" check 2>&1 | tr -d '\r')
  case "$out" in *"no built-in checker"*) ;; *": clean"*) echo "  GH.OS.T check: clean" ;; *) echo "  GH.OS.T check FOUND PROBLEMS:"; echo "$out" | head -20 | sed 's/^/    /'; fail=1 ;; esac
}
own_check

echo "== $FS: GH.OS.T writes ($OPS random changes, seed $SEED), Linux checks"
"$FSTEST" "$WIN_PATH" torture "$SEED" "$OPS" | tr -d '\r' | grep -v -E '^/(System Volume Information|\$RECYCLE\.BIN)/' > "$WORK/ghost2.txt" || { echo "  torture FAILED"; exit 1; }
own_check
cp "$WINDIR_IMG" "$IMG"
echo "  fsck:"
fsck_img 2>&1 | sed 's/^/    /' | tail -12
[ "${PIPESTATUS[0]}" -eq 0 ] || { echo "  FSCK FOUND PROBLEMS"; fail=1; }
mount_ro && linux_manifest /tmp/ghost-mnt > "$WORK/linux2.txt"; umount /tmp/ghost-mnt
compare "$WORK/ghost2.txt" "$WORK/linux2.txt"
rm -f "$WINDIR_IMG"
[ $fail -eq 0 ] && echo "== $FS: PASSED" || { echo "== $FS: FAILED"; exit 1; }
