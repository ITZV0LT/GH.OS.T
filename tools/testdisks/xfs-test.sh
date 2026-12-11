#!/bin/bash
# Cross-checks GH.OS.T's XFS reader against Linux (run in WSL as root; needs xfsprogs): for each
# kind of XFS volume, the Linux kernel writes a tree meant to reach every on-disk form (inline,
# block, leaf and node directories; extent lists and multi-level extent B+trees; holes,
# preallocated space, shared (reflinked) blocks; inline and remote symbolic links; times past
# 2038), then GH.OS.T's files, contents and times must match Linux's exactly.
#
#   xfs-test.sh [variant...]     variants: v5 newest small-blocks big-dirblocks v4 v4-ftype ci
#                                          legacy-times 64k
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FSTEST="$ROOT/tools/fstest/target/release/fstest.exe"
WORK=/tmp/ghost-xfs
MNT=/tmp/ghost-xfs-mnt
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

populate() { # $1 = mount point, $2 = a modification time far in the future (or not)
  local m=$1
  mkdir -p "$m/docs/deep/er/still" "$m/Photos/2026 Trip" "$m/Unicode ünïcödé 日本" "$m/empty dir" "$m/many" "$m/some"
  echo "hello from linux" > "$m/Read Me.txt"
  seq 1 200000 > "$m/docs/big-numbers.txt"
  head -c 3000000 /dev/urandom > "$m/Photos/2026 Trip/beach.raw"
  : > "$m/empty.bin"
  echo deep > "$m/docs/deep/er/still/here.txt"
  echo "名前" > "$m/Unicode ünïcödé 日本/ファイル.txt"
  python3 -c "print('x' * 70000)" > "$m/$(python3 -c "print('long name ' * 25 + '.txt')")"
  # a block directory, and one big enough for leaf and node forms
  for i in $(seq 1 40); do echo "some $i" > "$m/some/file-$i.txt"; done
  for i in $(seq 1 6000); do echo "$i" > "$m/many/entry with a longer name number $i.txt"; done
  rm -f "$m"/many/*7.txt   # free space inside directory blocks
  # holes, preallocated (unwritten) space partly written, and a file in thousands of pieces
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
fd = os.open(f'{m}/fragmented.bin', os.O_CREAT | os.O_WRONLY)
bs = os.statvfs(m).f_bsize
for i in range(min(9000, (200 << 20) // (2 * bs))):
    os.pwrite(fd, os.urandom(bs // 2) + bytes([i & 255]) * (bs // 2), i * 2 * bs)
os.fsync(fd)
os.close(fd)
EOF
  cp --reflink=always "$m/Photos/2026 Trip/beach.raw" "$m/Photos/reflinked copy.raw" 2>/dev/null || cp "$m/Photos/2026 Trip/beach.raw" "$m/Photos/reflinked copy.raw"
  ln -s "Read Me.txt" "$m/short-link"
  ln -s "$(python3 -c "print('/very/long/target/' * 40)")" "$m/long-link"
  ln "$m/Read Me.txt" "$m/docs/hard link.txt"
  touch -d "$2" "$m/docs/deep/er/still/here.txt"
  touch -d "1999-12-31 23:59:58 UTC" "$m/empty.bin"
}

run() { # name, mkfs options, far time [proto: mkfs.xfs fills it from a folder, for volumes
       # this Linux can't mount (v4); that folder is then what GH.OS.T must see]
  local name=$1 opts=$2 far=$3 mode=${4:-mount}
  local img="$WORK/$name.img"
  echo "== XFS $name: mkfs.xfs $opts${4:+ (filled by mkfs.xfs -p)}"
  rm -f "$img"; truncate -s 2G "$img"
  if [ "$mode" = proto ]; then
    rm -rf "$WORK/src"; mkdir -p "$WORK/src"; populate "$WORK/src" "$far"
    opts="$opts -p $WORK/src"
  fi
  if ! mkfs.xfs -q -f -L "gx-${name:0:9}" $opts "$img" 2> "$WORK/mkfs.txt"; then
    echo "  SKIPPED: mkfs.xfs refuses it: $(grep -v deprecated "$WORK/mkfs.txt" | head -1)"; return
  fi
  if [ "$mode" = proto ]; then
    linux_manifest "$WORK/src" files > "$WORK/linux.txt"
    linux_manifest "$WORK/src" times > "$WORK/linux-times.txt"
    xfs_repair -n "$img" > /dev/null 2>&1 && echo "  xfs_repair -n: clean" || { echo "  xfs_repair -n FOUND PROBLEMS"; fail=1; }
  else
    if ! mount -o loop "$img" "$MNT" 2> "$WORK/mount.txt"; then
      echo "  SKIPPED: this Linux can't mount it: $(head -1 "$WORK/mount.txt")"; return
    fi
    populate "$MNT" "$far"
    umount "$MNT"
    mount -o loop,ro "$img" "$MNT"
    linux_manifest "$MNT" files > "$WORK/linux.txt"
    linux_manifest "$MNT" times > "$WORK/linux-times.txt"
    umount "$MNT"
  fi
  xfs_db -r -c "sb 0" -c "p versionnum features2 features_incompat" "$img" 2>/dev/null | tr '\n' ' ' | sed 's/^/  /'; echo
  local w; w=$(wslpath -w "$img")
  "$FSTEST" "$w" info | tr -d '\r' | sed 's/^/  /'
  "$FSTEST" "$w" manifest | tr -d '\r' > "$WORK/ghost.txt" || { echo "  GH.OS.T FAILED to read it"; fail=1; return; }
  "$FSTEST" "$w" times | tr -d '\r' > "$WORK/ghost-times.txt"
  if diff "$WORK/linux.txt" "$WORK/ghost.txt" > "$WORK/diff.txt"; then
    echo "  same files and contents ($(wc -l < "$WORK/ghost.txt") entries)"
  else
    echo "  DIFFERENT:"; head -10 "$WORK/diff.txt" | sed 's/^/    /'; fail=1
  fi
  if diff "$WORK/linux-times.txt" "$WORK/ghost-times.txt" > "$WORK/diff.txt"; then
    echo "  same times ($(grep -c . "$WORK/ghost-times.txt") entries; $(grep 'here.txt' "$WORK/ghost-times.txt" | cut -f2) = $(date -u -d @"$(grep 'here.txt' "$WORK/ghost-times.txt" | cut -f2)" +%F))"
  else
    echo "  TIMES DIFFER:"; head -6 "$WORK/diff.txt" | sed 's/^/    /'; fail=1
  fi
  # how the tree came out on disk: directory and file map forms Linux chose
  python3 - "$img" <<'EOF' 2>/dev/null
import subprocess, sys
img = sys.argv[1]
def db(*c):
    return subprocess.run(['xfs_db', '-r'] + [a for x in c for a in ('-c', x)] + [img], capture_output=True, text=True).stdout
forms = []
for path in ('/', '/docs/deep', '/some', '/many', '/fragmented.bin', '/short-link', '/long-link'):
    out = db(f'path {path}', 'p core.format core.nextents core.size')
    f = out.split('\n')[0].split('= ')[-1] if out else '?'
    lvl = ''
    if 'btree' in f:
        lvl = ' level ' + (db(f'path {path}', 'p u3.bmbt.level') or db(f'path {path}', 'p u.bmbt.level')).split('= ')[-1].strip()
    forms.append(f'{path} {f.strip()}{lvl}')
print('  on disk: ' + ', '.join(forms))
EOF
  [ -n "${KEEP:-}" ] || rm -f "$img"
}

VARIANTS=${*:-"v5 newest small-blocks big-dirblocks v4 v4-ftype ci legacy-times 64k"}
for v in $VARIANTS; do
  case $v in
    v5) run v5 "" "2045-06-01 12:00:00 UTC" ;;
    newest) run newest "-n parent=1 -m metadir=1 -i exchange=1" "2045-06-01 12:00:00 UTC" ;;
    small-blocks) run small-blocks "-b size=1024 -n size=8192" "2045-06-01 12:00:00 UTC" ;;
    big-dirblocks) run big-dirblocks "-n size=65536" "2045-06-01 12:00:00 UTC" ;;
    v4) run v4 "-m crc=0 -n ftype=0 -i size=256" "2030-06-01 12:00:00 UTC" proto ;;
    v4-ftype) run v4-ftype "-m crc=0 -n ftype=1,size=16384 -b size=2048" "2030-06-01 12:00:00 UTC" proto ;;
    ci) run ci "-n version=ci" "2030-06-01 12:00:00 UTC" ;;
    legacy-times) run legacy-times "-m bigtime=0 -i size=2048,nrext64=0" "2030-06-01 12:00:00 UTC" ;;
    64k) run 64k "-b size=65536" "2045-06-01 12:00:00 UTC" ;;
  esac
done
[ $fail -eq 0 ] && echo "== XFS: PASSED" || { echo "== XFS: FAILED"; exit 1; }
