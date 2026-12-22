#!/bin/bash
# Shrinks NTFS volumes with GH.OS.T's driver and checks them with ntfs-3g's tools (run in WSL
# as root). Each volume is filled by Linux until files reach its very end, every other file is
# deleted (scattered free space), then GH.OS.T shrinks it. Afterwards:
#   ntfsresize --check  cluster accounting: every cluster used once, $Bitmap right
#   ntfsfix -n          boot sectors, $MFT against $MFTMirr
#   fstest check        GH.OS.T's own checker
#   every file          read back by Linux, sizes and CRCs as before
#   Linux writes more   and ntfsresize --check passes again
#
#   ntfs-shrink-test.sh [variant...]    (default: all)
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
# the checker as a Linux program (see ntfs-remove-test.sh for how to build it)
FSTEST="$ROOT/tools/fstest/target/x86_64-unknown-linux-musl/release/fstest"
for src in kernel/src/fs/ntfs.rs tools/fstest/src/main.rs; do
  [ "$FSTEST" -nt "$ROOT/$src" ] || { echo "fstest is missing or older than $src: build it first"; exit 1; }
done
# images live in memory (nothing lands on C: or in WSL's disk file, which never shrinks again)
# and go at the end; the variants run at the same time. Logs: build/vmtmp.
WORK="$ROOT/build/vmtmp/ntfs-shrink"
RAM=/dev/shm/ghost-ntfsshrink
mkdir -p "$WORK" "$RAM"
fails=0
cleanup() {
  local m
  for m in "$RAM"/*.mnt; do mountpoint -q "$m" && umount -l "$m"; done
  rm -rf "$RAM"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

manifest() {
  python3 - "$1" <<'EOF'
import os, sys, zlib
root = sys.argv[1]
out = []
for d, dirs, files in os.walk(root):
    rel = os.path.relpath(d, root)
    base = '' if rel == '.' else '/' + rel.replace(os.sep, '/')
    for n in dirs:
        out.append(f"{base}/{n}/\t-\t-")
    for n in files:
        p = os.path.join(d, n)
        with open(p, 'rb') as f:
            data = f.read()
        out.append(f"{base}/{n}\t{len(data)}\t{zlib.crc32(data) & 0xffffffff:08x}")
for l in sorted(out):
    print(l)
EOF
}

mnt() { ntfs-3g -o big_writes "$@" "$IMG" "$MNT" || { echo "  FAIL: ntfs-3g can't mount"; return 1; }; }
umnt() { sync -f "$MNT"; umount "$MNT"; }

# Files of many sizes until the volume is ~90% full, then every other one deleted, so data and
# free space are spread to the very end.
fill() {
  local i=0 sizes=(3 40 900 5000 70000 300000 4000000)
  mkdir -p "$MNT/docs/deep/er" "$MNT/media"
  while :; do
    local avail; avail=$(df -k --output=avail "$MNT" | tail -1)
    [ "$avail" -lt $((TOTAL_KB * (100 - ${FILL_PCT:-90}) / 100)) ] && break
    local s=${sizes[$((i % 7))]}
    case $((i % 3)) in
      0) head -c $s /dev/urandom > "$MNT/media/f$i.bin" ;;
      1) head -c $s /dev/urandom > "$MNT/docs/f$i.dat" ;;
      2) head -c $s /dev/urandom > "$MNT/docs/deep/er/f$i.txt" ;;
    esac
    i=$((i + 1))
  done
  # every other file goes
  find "$MNT" -type f -name 'f*[02468].*' -delete
  echo "  filled with $i files, half deleted"
}

# $MFT grown into the end of the volume: big files fill it (MFT zone included), the newest go,
# thousands of small files make the MFT grow into that space, then the oldest big files go.
mft_high() {
  mkdir -p "$MNT/big" "$MNT/small"
  local i=0
  while head -c 4000000 /dev/urandom > "$MNT/big/b$i.bin" 2>/dev/null; do i=$((i + 1)); done
  rm -f "$MNT/big/b$i.bin"
  local n=$i k
  # the files in the top tenth of the volume go, so that's the only free space
  umnt
  local cl; cl=$(ntfsinfo -m "$IMG" | awk '/Volume Size in Clusters/ {print $NF}')
  local top; top=$(ntfscluster -c $((cl * 9 / 10))-$((cl - 1)) "$IMG" 2>/dev/null | grep -o '/big/b[0-9]*\.bin' | sort -u)
  mnt -o streams_interface=xattr
  for f in $top; do rm -f "$MNT$f"; done
  for k in $(seq 1 6000); do echo "small $k" > "$MNT/small/s$k.txt"; done
  for k in $(seq 0 $((n * 6 / 10))); do rm -f "$MNT/big/b$k.bin"; done
  mkdir -p "$MNT/docs"
  echo "  $n big files, $(echo $top | wc -w) at the top removed, MFT grown by 6000 records"
}

# The extra shapes of data a Windows drive has.
extras() {
  # many names in one folder (an index with blocks)
  mkdir -p "$MNT/many"
  for i in $(seq 1 1500); do echo "file $i" > "$MNT/many/name-$i.txt"; done
  # a sparse file
  truncate -s 50M "$MNT/sparse.bin"
  printf 'start' | dd of="$MNT/sparse.bin" conv=notrunc status=none
  printf 'middle' | dd of="$MNT/sparse.bin" bs=1 seek=$((25 << 20)) conv=notrunc status=none
  printf 'end' | dd of="$MNT/sparse.bin" bs=1 seek=$(((50 << 20) - 3)) conv=notrunc status=none
  # two files grown in turns (fragmented)
  for i in $(seq 1 60); do
    head -c 65536 /dev/urandom >> "$MNT/frag-a.bin"
    head -c 65536 /dev/urandom >> "$MNT/frag-b.bin"
  done
  # a hard link and a named stream
  ln "$MNT/frag-a.bin" "$MNT/docs/frag-a-link.bin"
  setfattr -n user.note -v "a named stream on a file" "$MNT/sparse.bin" 2>/dev/null || true
}

run() {
  local name=$1 size=$2 make=$3 fraction=$4
  echo "== $name"
  IMG="$RAM/$name.img"; MNT="$RAM/$name.mnt"; mkdir -p "$MNT"
  rm -f "$IMG"
  truncate -s "$size" "$IMG"
  eval "$make" > /dev/null || { echo "  FAIL: can't make the volume"; fails=$((fails + 1)); return; }
  TOTAL_KB=$(($(stat -c %s "$IMG") / 1024))
  mnt -o streams_interface=xattr || { fails=$((fails + 1)); return; }
  if [ "${SHAPE:-}" = mft-high ]; then mft_high; else fill; fi
  extras
  umnt
  # compressed files: a folder marked compressed
  mnt -o compression,streams_interface=xattr && {
    mkdir -p "$MNT/zipped"
    setfattr -h -v 0x00000800 -n system.ntfs_attrib_be "$MNT/zipped" 2>/dev/null
    for i in 1 2 3; do yes "compressible line $i" | head -c 3000000 > "$MNT/zipped/z$i.txt"; done
    umnt
  }
  mnt -o ro && { manifest "$MNT" > "$WORK/$name.before"; umnt; }
  echo "  $(wc -l < "$WORK/$name.before") entries"
  read -r _ sz _ used _ min <<< "$("$FSTEST" "$IMG" shrink-info | tr -d '\r')"
  # where $MFT, $MFTMirr and $LogFile are (do they reach past the new end?)
  local mft; mft=$(ntfsinfo -m "$IMG" 2>/dev/null | awk '/MFT LCN|MFTMirr LCN|Cluster Size:/ {printf "%s ", $0}')
  local target=$(((min + (sz - min) * fraction / 100) / 1048576 * 1048576))
  echo "  $(echo $mft | tr -s ' \t' ' ')"
  "$FSTEST" "$IMG" mft-runs 2>/dev/null | tr -d '\r' | sed 's/^/  /'
  echo "  size $((sz >> 20)) MiB, used $((used >> 20)) MiB, min $((min >> 20)) MiB -> shrinking to $((target >> 20)) MiB"
  local t0=$(date +%s%N)
  "$FSTEST" "$IMG" shrink "$target" 2>&1 | tr -d '\r' | awk '/^shrink: moved/ { last = $0; next } { print "  " $0 } END { if (last) print "  " last }'
  echo "  took $((($(date +%s%N) - t0) / 1000000)) ms"
  truncate -s "$target" "$IMG"
  local bad=0
  if ! ntfsresize --check --no-progress-bar "$IMG" > "$WORK/$name.resize" 2>&1; then
    echo "  FAIL: ntfsresize --check"; sed 's/^/    /' "$WORK/$name.resize" | tail -8; bad=1
  fi
  if ! ntfsfix -n "$IMG" > "$WORK/$name.fix" 2>&1 || grep -qi "bad\|error\|corrupt" "$WORK/$name.fix"; then
    echo "  FAIL: ntfsfix -n"; sed 's/^/    /' "$WORK/$name.fix" | tail -6; bad=1
  fi
  if ! "$FSTEST" "$IMG" check > "$WORK/$name.check" 2>&1; then
    echo "  FAIL: fstest check"; sed 's/^/    /' "$WORK/$name.check" | head -8; bad=1
  fi
  if mnt -o ro; then
    manifest "$MNT" > "$WORK/$name.after"
    umnt
    if ! diff -q "$WORK/$name.before" "$WORK/$name.after" > /dev/null; then
      echo "  FAIL: files differ after shrinking"; diff "$WORK/$name.before" "$WORK/$name.after" | head -6 | sed 's/^/    /'; bad=1
    fi
  else
    bad=1
  fi
  # Linux keeps using it
  if mnt; then
    head -c 20000000 /dev/urandom > "$MNT/after.bin" 2>/dev/null
    rm -rf "$MNT/many"
    umnt
    ntfsresize --check --no-progress-bar "$IMG" > /dev/null 2>&1 || { echo "  FAIL: ntfsresize --check after Linux wrote to it"; bad=1; }
  fi
  local vol; vol=$(ntfsinfo -m "$IMG" 2>/dev/null | awk '/Volume Size in Clusters/ {print $NF}')
  [ "$bad" = 0 ] && echo "  ok ($vol clusters, every file the same)" || fails=$((fails + 1))
}

ALL="mkntfs-4k mkntfs-512 mkntfs-64k ghost-4k tight low mft-high"
variant() {
  local v=$1
  case $v in
    mkntfs-4k) run $v 1G "mkntfs -F -f -q \"\$IMG\"" 50 ;;
    mkntfs-512) run $v 600M "mkntfs -F -f -q -c 512 \"\$IMG\"" 40 ;;
    mkntfs-64k) run $v 1500M "mkntfs -F -f -q -c 65536 \"\$IMG\"" 30 ;;
    ghost-4k) run $v 1G "\"$FSTEST\" \"\$IMG\" format ntfs Ghost" 50 ;;
    tight) run $v 800M "mkntfs -F -f -q \"\$IMG\"" 0 ;;
    low) FILL_PCT=45 run $v 1G "mkntfs -F -f -q \"\$IMG\"" 0 ;;
    mft-high) SHAPE=mft-high run $v 600M "mkntfs -F -f -q \"\$IMG\"" 0 ;;
  esac
  [ "$fails" = 0 ]
}
pids=()
for v in ${@:-$ALL}; do
  ( trap - EXIT; variant "$v" ) > "$WORK/$v.log" 2>&1 < /dev/null &
  pids+=("$v:$!")
done
failed=0
for p in "${pids[@]}"; do
  wait "${p#*:}" || failed=$((failed + 1))
  grep -v "not a block device\|forced anyway\|was not specified\|cannot use compression\|To boot from a device\|will not be able" "$WORK/${p%%:*}.log"
done
echo
[ "$failed" = 0 ] && echo "all variants passed" || echo "$failed variant(s) FAILED"
exit $failed
