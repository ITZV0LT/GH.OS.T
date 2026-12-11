#!/bin/bash
# Cross-checks GH.OS.T's btrfs reader against Linux (run in WSL as root; needs btrfs-progs): for
# each kind of btrfs volume, the Linux kernel writes a tree meant to reach every on-disk form
# (inline and regular extents, zlib/LZO/zstd compression, holes, preallocated space, shared
# (reflinked) extents, multi-level trees, subvolumes, snapshots, RAID1 over two drives), then
# GH.OS.T's files, contents and times must match Linux's exactly.
#
#   btrfs-test.sh [variant...]   variants: default zstd lzo zlib small-nodes big-nodes mixed
#                                          old-format subvolumes raid1
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FSTEST="$ROOT/tools/fstest/target/release/fstest.exe"
WORK=/tmp/ghost-btrfs
MNT=/tmp/ghost-btrfs-mnt
mkdir -p "$WORK" "$MNT"
fail=0

# path<TAB>size<TAB>crc32 (a symbolic link as the path it points to), folders as path/<TAB>-<TAB>-
linux_manifest() {
  python3 - "$1" "$2" <<'EOF'
import os, sys, zlib
root, kind = sys.argv[1], sys.argv[2]
out = []
def rel(p):
    r = os.path.relpath(p, root)
    return '' if r == '.' else '/' + r
for d, dirs, files in os.walk(root):
    for n in dirs + files:
        p = os.path.join(d, n)
        st = os.lstat(p)
        if kind == 'times':
            out.append(f'{rel(p)}\t{int(st.st_mtime)}')
        elif os.path.islink(p):
            t = os.readlink(p).encode()
            out.append(f'{rel(p)}\t{len(t)}\t{zlib.crc32(t) & 0xffffffff:08x}')
        elif os.path.isdir(p):
            out.append(f'{rel(p)}/\t-\t-')
        else:
            data = open(p, 'rb').read()
            out.append(f'{rel(p)}\t{len(data)}\t{zlib.crc32(data) & 0xffffffff:08x}')
for l in sorted(out):
    print(l)
EOF
}

populate() { # $1 = folder to fill
  local m=$1
  mkdir -p "$m/docs/deep/er/still" "$m/Photos/2026 Trip" "$m/Unicode ünïcödé 日本" "$m/empty dir" "$m/many"
  echo "hello from linux" > "$m/Read Me.txt"
  seq 1 200000 > "$m/docs/big-numbers.txt"
  python3 -c "print('compress me ' * 150)" > "$m/docs/small-compressible.txt"
  head -c 3000000 /dev/urandom > "$m/Photos/2026 Trip/beach.raw"
  : > "$m/empty.bin"
  echo deep > "$m/docs/deep/er/still/here.txt"
  echo "名前" > "$m/Unicode ünïcödé 日本/ファイル.txt"
  python3 -c "print('x' * 70000)" > "$m/$(python3 -c "print('long name ' * 25 + '.txt')")"
  for i in $(seq 1 6000); do echo "$i" > "$m/many/entry with a longer name number $i.txt"; done
  rm -f "$m"/many/*7.txt
  python3 - "$m" <<'EOF'
import os, sys
m = sys.argv[1]
with open(f'{m}/sparse.bin', 'wb') as f:
    for off in (0, 5 << 20, 40 << 20):
        f.seek(off); f.write(os.urandom(70000))
    f.truncate(50 << 20)
fd = os.open(f'{m}/prealloc.bin', os.O_CREAT | os.O_WRONLY)
os.posix_fallocate(fd, 0, 8 << 20)
os.pwrite(fd, os.urandom(100000), 3 << 20)
os.close(fd)
# thousands of pieces, half of them compressible, rewritten in places (copy-on-write)
fd = os.open(f'{m}/fragmented.bin', os.O_CREAT | os.O_WRONLY)
for i in range(3000):
    os.pwrite(fd, os.urandom(2048) + bytes([i & 255]) * 2048, i * 8192)
    if i % 50 == 0:
        os.fsync(fd)
for i in range(0, 3000, 7):
    os.pwrite(fd, b'rewritten' * 100, i * 8192 + 1000)
os.fsync(fd)
os.close(fd)
EOF
  cp --reflink=always "$m/Photos/2026 Trip/beach.raw" "$m/Photos/reflinked copy.raw"
  # part of a file shared into the middle of another
  python3 -c "
import fcntl, os, sys
src = os.open('$m/docs/big-numbers.txt', os.O_RDONLY); dst = os.open('$m/docs/cloned-range.bin', os.O_CREAT | os.O_RDWR)
os.pwrite(dst, b'head' * 5000, 0)
fcntl.ioctl(dst, 0x4020940d, __import__('struct').pack('qQQQ', src, 4096, 65536, 8192))
os.close(src); os.close(dst)" 2>/dev/null || true
  ln -s "Read Me.txt" "$m/short-link"
  ln -s "$(python3 -c "print('/very/long/target/' * 40)")" "$m/long-link"
  ln "$m/Read Me.txt" "$m/docs/hard link.txt"
  touch -d "2045-06-01 12:00:00 UTC" "$m/docs/deep/er/still/here.txt"
  touch -d "1999-12-31 23:59:58 UTC" "$m/empty.bin"
}

check() { # name, image to give GH.OS.T
  local name=$1 img=$2
  local w; w=$(wslpath -w "$img")
  "$FSTEST" "$w" info | tr -d '\r' | sed 's/^/  /'
  "$FSTEST" "$w" manifest | tr -d '\r' > "$WORK/ghost.txt" || { echo "  GH.OS.T FAILED to read it"; fail=1; return; }
  "$FSTEST" "$w" times | tr -d '\r' > "$WORK/ghost-times.txt"
  # Linux gives the empty folder standing for a subvolume inside a snapshot the time it's
  # looked at: nothing to compare
  sed -i '/^\/snap\/nested\t/d' "$WORK/linux-times.txt" "$WORK/ghost-times.txt"
  if diff "$WORK/linux.txt" "$WORK/ghost.txt" > "$WORK/diff.txt"; then
    echo "  same files and contents ($(wc -l < "$WORK/ghost.txt") entries)"
  else
    echo "  DIFFERENT:"; head -10 "$WORK/diff.txt" | sed 's/^/    /'; fail=1
  fi
  if diff "$WORK/linux-times.txt" "$WORK/ghost-times.txt" > "$WORK/diff.txt"; then
    echo "  same times ($(grep -c . "$WORK/ghost-times.txt") entries)"
  else
    echo "  TIMES DIFFER:"; head -6 "$WORK/diff.txt" | sed 's/^/    /'; fail=1
  fi
}

run() { # name, mkfs options, mount options, [subvolumes]
  local name=$1 opts=$2 mopts=$3 layout=${4:-}
  local img="$WORK/$name.img"
  echo "== btrfs $name: mkfs.btrfs $opts, mount -o ${mopts:-defaults}"
  rm -f "$img" "$WORK/$name-2.img"; truncate -s 1G "$img"
  local devs=$img
  if [ "$name" = raid1 ]; then
    truncate -s 1G "$WORK/$name-2.img"
    L1=$(losetup -f --show "$img"); L2=$(losetup -f --show "$WORK/$name-2.img"); devs="$L1 $L2"
  fi
  if ! mkfs.btrfs -q -f -L "gx-$name" $opts $devs > "$WORK/mkfs.txt" 2>&1; then
    echo "  SKIPPED: mkfs.btrfs refuses it: $(head -1 "$WORK/mkfs.txt")"; return
  fi
  local dev=$img lo=loop,
  [ "$name" = raid1 ] && { dev=$L1; lo=; btrfs device scan > /dev/null 2>&1; }
  mount -o "$lo${mopts:-defaults}" "$dev" "$MNT" || { echo "  SKIPPED: can't mount"; return; }
  if [ -n "$layout" ]; then
    # Fedora's layout: subvolumes "root" and "home", plus a snapshot of root taken with a
    # subvolume nested in it (which shows as an empty folder inside the snapshot)
    btrfs -q subvolume create "$MNT/root"; btrfs -q subvolume create "$MNT/home"
    btrfs -q subvolume create "$MNT/root/nested"; echo "inside nested" > "$MNT/root/nested/n.txt"
    populate "$MNT/root"
    mkdir -p "$MNT/home/alex"; echo "alex's file" > "$MNT/home/alex/notes.txt"
    btrfs -q subvolume snapshot "$MNT/root" "$MNT/snap"
    echo "changed after the snapshot" > "$MNT/root/Read Me.txt"
    rm -rf "$MNT/root/many"
  else
    populate "$MNT"
  fi
  umount "$MNT"
  mount -o "${lo}ro" "$dev" "$MNT"
  linux_manifest "$MNT" files > "$WORK/linux.txt"
  linux_manifest "$MNT" times > "$WORK/linux-times.txt"
  echo "  on disk: $(btrfs filesystem df "$MNT" 2>/dev/null | tr '\n' ';' | sed 's/, used=[^;]*//g')"
  umount "$MNT"
  if [ "$name" = raid1 ]; then
    losetup -d "$L1" "$L2"
    echo "  -- the first drive alone:"; check "$name" "$img"
    echo "  -- the second drive alone:"; check "$name" "$WORK/$name-2.img"
  else
    check "$name" "$img"
  fi
  [ -n "${KEEP:-}" ] || rm -f "$img" "$WORK/$name-2.img"
}

VARIANTS=${*:-"default zstd lzo zlib small-nodes big-nodes mixed old-format subvolumes raid1"}
for v in $VARIANTS; do
  case $v in
    default) run default "" "" ;;
    zstd) run zstd "" "compress-force=zstd" ;;
    lzo) run lzo "" "compress-force=lzo" ;;
    zlib) run zlib "" "compress-force=zlib:9" ;;
    small-nodes) run small-nodes "-n 4096" "compress=zstd" ;;
    big-nodes) run big-nodes "-n 65536" "" ;;
    mixed) run mixed "--mixed" "" ;;
    old-format) run old-format "-O ^no-holes,^free-space-tree -R ^free-space-tree" "" ;;
    subvolumes) run subvolumes "" "compress=zstd:1" fedora ;;
    raid1) run raid1 "-d raid1 -m raid1" "" ;;
  esac
done
[ $fail -eq 0 ] && echo "== btrfs: PASSED" || { echo "== btrfs: FAILED"; exit 1; }
