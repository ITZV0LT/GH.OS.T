#!/bin/bash
# Shrinks FAT and exFAT volumes with GH.OS.T's drivers and checks them with Linux's tools (run
# in WSL as root). Each volume is filled by Linux to its end, every other file is deleted, then
# GH.OS.T shrinks it as far as it says it can (and a second one halfway). Afterwards:
#   fsck.vfat -n / fsck.exfat -n   nothing wrong
#   every file                     read back by Linux, sizes and CRCs as before
#   Linux writes more, GH.OS.T writes more, and fsck passes again
#
#   fat-shrink-test.sh [variant...]    (default: all; images live in memory)
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FSTEST="$ROOT/tools/fstest/target/x86_64-unknown-linux-musl/release/fstest"
for src in kernel/src/fs/fat.rs kernel/src/fs/exfat.rs tools/fstest/src/main.rs; do
  [ "$FSTEST" -nt "$ROOT/$src" ] || { echo "fstest is missing or older than $src: build it first"; exit 1; }
done
WORK="$ROOT/build/vmtmp/fat-shrink"
RAM=/dev/shm/ghost-fatshrink
mkdir -p "$WORK" "$RAM"
cleanup() {
  local m
  for m in "$RAM"/*.mnt; do mountpoint -q "$m" && umount -l "$m"; done
  rm -rf "$RAM"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
modprobe exfat 2>/dev/null; modprobe vfat 2>/dev/null

manifest() {
  python3 - "$1" <<'PY'
import os, sys, zlib
root = sys.argv[1]
out = []
for d, dirs, files in os.walk(root):
    rel = os.path.relpath(d, root)
    base = '' if rel == '.' else '/' + rel
    out += [f"{base}/{n}/\t-\t-" for n in dirs]
    for n in files:
        data = open(os.path.join(d, n), 'rb').read()
        out.append(f"{base}/{n}\t{len(data)}\t{zlib.crc32(data) & 0xffffffff:08x}")
print('\n'.join(sorted(out)))
PY
}

fill() { # $1 = mount point, $2 = size in KiB
  python3 - "$1" <<'PY'
import os, sys, random
root = sys.argv[1]
r = random.Random(7)
os.makedirs(root + '/docs/deep/er/still', exist_ok=True)
os.makedirs(root + '/media', exist_ok=True)
sizes = [0, 3, 900, 5000, 70000, 300000, 2000000]
blob = os.urandom(4 << 20)
i = 0
two = [open(root + '/frag-a.bin', 'wb'), open(root + '/frag-b.bin', 'wb')]
made = []
try:
    while True:
        st = os.statvfs(root)
        if st.f_bavail * 100 < st.f_blocks * 4:
            break
        d = ['/media', '/docs', '/docs/deep/er', '/docs/deep/er/still', f'/dir{i // 60}'][i % 5]
        os.makedirs(root + d, exist_ok=True)
        n = f'{d}/a long file name number {i} ünï.dat' if i % 2 else f'{d}/F{i}.BIN'
        s = sizes[i % 7]
        o = r.randrange(0, 1 << 20)
        with open(root + n, 'wb') as f:
            f.write(blob[o:o + s])
        made.append(n)
        if i % 3 == 0 and i < 900:
            for k, t in enumerate(two):
                t.write(blob[o:o + 40000]); t.flush(); os.fsync(t.fileno())
        i += 1
except OSError as e:
    print('  stopped:', e)
for t in two:
    t.close()
for k, n in enumerate(made):
    if k % 2 == 0:
        os.remove(root + n)
# folders made late sit at the end of the volume, with files older than them moved in
os.makedirs(root + '/late/inner', exist_ok=True)
for k, n in enumerate(made[1:400:2]):
    os.rename(root + n, f'{root}/late/{"inner/" if k % 2 else ""}moved {k}.dat')
print(f'  {i} files made, half deleted')
PY
}

fsck_it() {
  case $KIND in
    vfat) fsck.vfat -n "$IMG" ;;
    exfat) fsck.exfat -n "$IMG" ;;
  esac
}

run() {
  local name=$1 size=$2 make=$3 how=$4 ok=1
  KIND=$5
  OPT=; [ "$KIND" = vfat ] && OPT=,utf8
  IMG="$RAM/$name.img"; MNT="$RAM/$name.mnt"; mkdir -p "$MNT"
  truncate -s "$size" "$IMG"
  eval "$make" > /dev/null || { echo "  FAIL: can't make the volume"; return 1; }
  mount -o "loop$OPT" "$IMG" "$MNT" || { echo "  FAIL: can't mount"; return 1; }
  fill "$MNT"
  umount "$MNT"
  mount -o "loop,ro$OPT" "$IMG" "$MNT"; manifest "$MNT" > "$WORK/$name.before"; umount "$MNT"
  local sz used min want got
  read -r _ sz _ used _ min <<< "$("$FSTEST" "$IMG" shrink-info)"
  if [ "$how" = min ]; then want=$min; else want=$(((sz + min) / 2)); fi
  echo "  size $sz used $used smallest $min -> $want"
  got=$("$FSTEST" "$IMG" shrink "$want" 2>&1) || { echo "  FAIL: shrink: $got"; return 1; }
  echo "  $got"
  got=${got##* }
  [ "$got" -le "$want" ] || { echo "  FAIL: bigger than asked"; ok=0; }
  truncate -s "$got" "$IMG"
  fsck_it > "$WORK/$name.fsck" 2>&1 || { echo "  FAIL: fsck"; tail -5 "$WORK/$name.fsck"; ok=0; }
  mount -o "loop,ro$OPT" "$IMG" "$MNT" || { echo "  FAIL: Linux can't mount it"; return 1; }
  manifest "$MNT" > "$WORK/$name.after"; umount "$MNT"
  cmp -s "$WORK/$name.before" "$WORK/$name.after" && echo "  $(wc -l < "$WORK/$name.after") entries the same" || { echo "  FAIL: files differ"; diff "$WORK/$name.before" "$WORK/$name.after" | head -5; ok=0; }
  # both systems go on writing to it
  head -c 40000 /dev/urandom > "$RAM/$name.new"
  "$FSTEST" "$IMG" put "$RAM/$name.new" "/late/from ghost.bin" > /dev/null || { echo "  FAIL: GH.OS.T can't write"; ok=0; }
  mount -o "loop$OPT" "$IMG" "$MNT"
  cp "$RAM/$name.new" "$MNT/late/inner/from linux.bin" || ok=0
  cmp -s "$RAM/$name.new" "$MNT/late/from ghost.bin" || { echo "  FAIL: GH.OS.T's new file differs"; ok=0; }
  umount "$MNT"
  fsck_it > "$WORK/$name.fsck2" 2>&1 || { echo "  FAIL: fsck after writing"; tail -5 "$WORK/$name.fsck2"; ok=0; }
  rm -f "$IMG" "$RAM/$name.new"
  [ $ok = 1 ] && echo "  PASS"
  [ $ok = 1 ]
}

# name|size|make|how far|kind
VARIANTS=(
  'fat32-min|400M|mkfs.vfat -F 32 -s 2 "$IMG"|min|vfat'
  'fat32-half|300M|mkfs.vfat -F 32 -s 1 "$IMG"|half|vfat'
  'fat32-small|60M|mkfs.vfat -F 32 -s 1 "$IMG"|min|vfat'
  'fat16-min|200M|mkfs.vfat -F 16 -s 8 "$IMG"|min|vfat'
  'fat12-half|14M|mkfs.vfat -F 12 -s 8 "$IMG"|half|vfat'
  'exfat-min|300M|mkfs.exfat "$IMG"|min|exfat'
  'exfat-half|300M|mkfs.exfat -c 32K "$IMG"|half|exfat'
  'exfat-1k|250M|mkfs.exfat -c 1K "$IMG"|min|exfat'
  'exfat-ghost|280M|"$FSTEST" "$IMG" format exfat TEST|min|exfat'
)
pids=(); names=()
for v in "${VARIANTS[@]}"; do
  IFS='|' read -r n s m h k <<< "$v"
  [ $# -gt 0 ] && [[ " $* " != *" $n "* ]] && continue
  (run "$n" "$s" "$m" "$h" "$k" > "$WORK/$n.log" 2>&1) &
  pids+=($!); names+=("$n")
done
fails=0
for i in "${!pids[@]}"; do
  wait "${pids[$i]}" || fails=$((fails + 1))
  echo "== ${names[$i]}"; cat "$WORK/${names[$i]}.log"
done
[ $fails = 0 ] && echo "all passed" || echo "$fails FAILED"
exit $fails
