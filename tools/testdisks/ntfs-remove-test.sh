#!/bin/bash
# Removes a pretend Windows installation from an NTFS volume with GH.OS.T's driver, the way
# "Replace Windows" and "Remove Windows" do (fstest remove-trees), and grows volumes (fstest
# grow); checks the results with ntfs-3g's tools (run in WSL as root):
#   ntfsresize --check  cluster accounting: every cluster used once, $Bitmap right
#   ntfsfix -n          boot sectors, $MFT against $MFTMirr
#   fstest check        GH.OS.T's own checker (indexes, $Reparse and $ObjId entries too)
#   kept files          read back by Linux, sizes and CRCs as before
#   Linux writes more   and both checks pass again
# Images live in RAM (/dev/shm: nothing lands on C: or D:, and it's fast) and are deleted at the
# end; the variants run at the same time, each with its own mount point. Logs: build/vmtmp.
#
#   ntfs-remove-test.sh [variant...]    (default: all)
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
# the checker as a Linux program: the images are in WSL's memory, and a Windows program would
# reach every cluster of them through WSL's slow file bridge. Build it (from Windows) with
#   rustup target add x86_64-unknown-linux-musl
#   cd tools/fstest; CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld cargo build --release --target x86_64-unknown-linux-musl
FSTEST="$ROOT/tools/fstest/target/x86_64-unknown-linux-musl/release/fstest"
for src in kernel/src/fs/ntfs.rs tools/fstest/src/main.rs; do
  [ "$FSTEST" -nt "$ROOT/$src" ] || { echo "fstest is missing or older than $src: build it first (see this script)"; exit 1; }
done
WORK="$ROOT/build/vmtmp/ntfs-remove"
RAM=/dev/shm/ghost-ntfsremove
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
  # manifest <root> <path>...: every file under the paths as "path<TAB>size<TAB>crc32"
  python3 - "$@" <<'EOF'
import os, sys, zlib
root = sys.argv[1]
out = []
for top in sys.argv[2:]:
    start = os.path.join(root, top.lstrip('/'))
    for d, dirs, files in os.walk(start):
        rel = '/' + os.path.relpath(d, root).replace(os.sep, '/')
        for n in dirs:
            out.append(f"{rel}/{n}/\t-\t-")
        for n in files:
            p = os.path.join(d, n)
            try:
                with open(p, 'rb') as f:
                    data = f.read()
                out.append(f"{rel}/{n}\t{len(data)}\t{zlib.crc32(data) & 0xffffffff:08x}")
            except OSError as e:
                out.append(f"{rel}/{n}\tunreadable\t{e.errno}")
for l in sorted(out):
    print(l)
EOF
}

mnt() { ntfs-3g -o big_writes "$@" "$IMG" "$MNT" || { echo "  FAIL: ntfs-3g can't mount"; return 1; }; }
umnt() { sync -f "$MNT"; umount "$MNT"; }
# GH.OS.T's checker, its findings shown if it has any: check_vol <log> <when>
check_vol() {
  "$FSTEST" "$IMG" check 2>&1 | tr -d '\r' > "$1"
  [ "${PIPESTATUS[0]}" = 0 ] && return 0
  echo "  FAIL: fstest check$2 ($(grep -c 'problem:' "$1") problems)"; head -12 "$1" | sed 's/^/    /'
  return 1
}

# A volume that looks like a Windows C: (smaller): system folders with thousands of files,
# WinSxS hard links into System32, junction-like reparse points, object ids, OneDrive
# placeholders, compressed, sparse and very fragmented files, a page file and the user's own
# folders (which are kept).
populate() {
  python3 - "$MNT" <<'EOF'
import os, sys, random
W = sys.argv[1]
random.seed(7)
def mk(path, size):
    p = os.path.join(W, path)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, 'wb') as f:
        f.write(random.randbytes(size))
def many(folder, n, lo, hi, ext):
    for i in range(n):
        mk(f"{folder}/f{i}{ext}", random.randint(lo, hi))
# Windows itself
many("Windows/System32", 3000, 100, 30000, ".dll")
many("Windows/System32/drivers", 300, 1000, 60000, ".sys")
many("Windows/SysWOW64", 1500, 100, 20000, ".dll")
many("Windows/Fonts", 120, 5000, 200000, ".ttf")
for i in range(40):
    many(f"Windows/WinSxS/amd64_component_{i}", 40, 50, 8000, ".manifest")
# WinSxS hard links into System32 (both go)
os.makedirs(f"{W}/Windows/WinSxS/links", exist_ok=True)
for i in range(0, 3000, 2):
    os.link(f"{W}/Windows/System32/f{i}.dll", f"{W}/Windows/WinSxS/links/f{i}.dll")
many("Program Files/Contoso App", 600, 100, 50000, ".bin")
many("Program Files (x86)/Old App/plugins", 400, 100, 30000, ".dll")
many("ProgramData/Microsoft/Windows/Caches", 500, 100, 10000, ".dat")
many("Users/Royce/AppData/Local/Temp", 700, 10, 40000, ".tmp")
many("Users/Royce/AppData/Roaming/SomeApp/cache", 600, 10, 20000, ".bin")
many("Users/Default/AppData/Local", 50, 10, 2000, ".dat")
many("Users/Public/Libraries", 5, 10, 200, ".library-ms")
many("PerfLogs/Admin", 10, 10, 2000, ".etl")
many("System Volume Information", 4, 1000000, 2000000, ".vss")
many("$Recycle.Bin/S-1-5-21-1000", 30, 100, 300000, ".del")
many("Recovery/WindowsRE", 3, 500000, 1000000, ".wim")
mk("Users/Royce/NTUSER.DAT", 2000000)
mk("bootmgr", 400000)
mk("swapfile.sys", 4 << 20)
# what the user keeps
many("Users/Royce/Documents", 300, 10, 200000, ".docx")
many("Users/Royce/Documents/Taxes/2025", 40, 1000, 100000, ".pdf")
many("Users/Royce/Documents/Projects/deep/er/still", 30, 10, 5000, ".txt")
many("Users/Royce/Desktop", 25, 10, 80000, ".lnk")
many("Users/Royce/Downloads", 60, 1000, 200000, ".zip")
many("Users/Royce/Pictures/Camera Roll", 80, 20000, 200000, ".jpg")
many("Users/Royce/Music", 15, 100000, 600000, ".mp3")
many("Users/Royce/Videos", 2, 4000000, 7000000, ".mp4")
many("Users/Royce/OneDrive/Documents", 40, 100, 50000, ".xlsx")
many("Users/Royce/source/repos/app/src", 200, 10, 10000, ".rs")
many("Users/Royce/.ssh", 3, 100, 3000, "")
many("Users/Public/Documents", 12, 10, 20000, ".txt")
many("Games/MyGame/data", 100, 10000, 100000, ".pak")
# one file with a name in Windows and one in Documents: it stays, losing the Windows name
mk("Users/Royce/Documents/shared-with-windows.txt", 12345)
os.link(f"{W}/Users/Royce/Documents/shared-with-windows.txt", f"{W}/Windows/System32/shared.txt")
# a big folder index outside Windows too
many("Users/Royce/Documents/Scans", 1200, 10, 3000, ".png")
EOF
  # very fragmented files (an attribute list): one that goes, one that stays
  python3 - "$MNT" <<'EOF'
import os, sys
W = sys.argv[1]
a = os.open(f"{W}/Windows/frag-goes.bin", os.O_WRONLY | os.O_CREAT | os.O_APPEND)
b = os.open(f"{W}/Users/Royce/Documents/frag-stays.bin", os.O_WRONLY | os.O_CREAT | os.O_APPEND)
for i in range(1500):
    for fd in (a, b):
        os.write(fd, os.urandom(4096))
        os.fsync(fd)
os.close(a); os.close(b)
EOF
  # reparse points: a junction-like folder at the top, app links, OneDrive placeholders
  mkdir -p "$MNT/Documents and Settings" "$MNT/Users/Royce/AppData/Local/Microsoft/WindowsApps"
  setfattr -h -n system.ntfs_reparse_data -v 0x1b000080080000000102030405060708 "$MNT/Documents and Settings" 2>/dev/null || echo "  (no reparse point on the folder)"
  for i in $(seq 1 20); do
    : > "$MNT/Users/Royce/AppData/Local/Microsoft/WindowsApps/app$i.exe"
    setfattr -h -n system.ntfs_reparse_data -v 0x1b000080080000000102030405060708 "$MNT/Users/Royce/AppData/Local/Microsoft/WindowsApps/app$i.exe" || true
  done
  for i in $(seq 1 8); do
    : > "$MNT/Users/Royce/OneDrive/Documents/online-$i.docx"
    setfattr -h -n system.ntfs_reparse_data -v 0x1a000090080000000a0b0c0d0e0f1011 "$MNT/Users/Royce/OneDrive/Documents/online-$i.docx" || true
    setfattr -h -n system.ntfs_attrib_be -v 0x00001020 "$MNT/Users/Royce/OneDrive/Documents/online-$i.docx" 2>/dev/null || true
  done
  # object ids (link tracking): many in Windows, some on kept files
  local i
  for i in $(seq 1 60); do
    setfattr -h -n system.ntfs_object_id -v 0x$(printf '%032x' $((0x1000 + i))) "$MNT/Windows/System32/f$((i * 7)).dll" || true
  done
  for i in $(seq 1 10); do
    setfattr -h -n system.ntfs_object_id -v 0x$(printf '%032x' $((0x9000 + i))) "$MNT/Users/Royce/Documents/f$i.docx" || true
  done
  # named streams (downloaded-file marks)
  for i in $(seq 1 5); do setfattr -n user.Zone.Identifier -v "[ZoneTransfer] ZoneId=3" "$MNT/Users/Royce/Downloads/f$i.zip" 2>/dev/null || true; done
}

compress_some() {
  mnt -o compression,streams_interface=xattr || return 1
  mkdir -p "$MNT/Windows/WinSxS/Backup" "$MNT/Users/Royce/Documents/Compressed"
  setfattr -h -v 0x00000800 -n system.ntfs_attrib_be "$MNT/Windows/WinSxS/Backup" 2>/dev/null
  setfattr -h -v 0x00000800 -n system.ntfs_attrib_be "$MNT/Users/Royce/Documents/Compressed" 2>/dev/null
  for i in 1 2 3; do
    yes "compressible windows line $i" | head -c 3000000 > "$MNT/Windows/WinSxS/Backup/z$i.txt"
    yes "compressible kept line $i" | head -c 2000000 > "$MNT/Users/Royce/Documents/Compressed/z$i.txt"
  done
  truncate -s 60M "$MNT/ProgramData/sparse.db"
  printf 'end' | dd of="$MNT/ProgramData/sparse.db" bs=1 seek=$(((60 << 20) - 3)) conv=notrunc status=none
  umnt
  # the page and hibernation files at a realistic size, written by GH.OS.T's driver (ntfs-3g
  # manages about 10 MB/s)
  truncate -s 150M "$IMG.page"; truncate -s 40M "$IMG.hiber"
  "$FSTEST" "$IMG" put "$IMG.page" /pagefile.sys > /dev/null || return 1
  "$FSTEST" "$IMG" put "$IMG.hiber" /hiberfil.sys > /dev/null || return 1
  rm -f "$IMG.page" "$IMG.hiber"
}

KEEP=(/Users/Royce/Desktop /Users/Royce/Documents /Users/Royce/Downloads /Users/Royce/Pictures /Users/Royce/Music /Users/Royce/Videos /Users/Royce/OneDrive /Users/Royce/source /Users/Royce/.ssh /Users/Public/Documents /Games)
# everything else, as GH.OS.T's Windows removal picks it: the top-level Windows items, and
# inside the folders that hold kept ones, their other entries
TOPS=(/Windows "/Program Files" "/Program Files (x86)" /ProgramData /PerfLogs "/System Volume Information" '/$Recycle.Bin' /Recovery "/Documents and Settings" /bootmgr /pagefile.sys /hiberfil.sys /swapfile.sys /Users/Default /Users/Public/Libraries /Users/Royce/AppData /Users/Royce/NTUSER.DAT)

run_remove() {
  local name=$1 size=$2 make=$3 bad=0
  echo "== $name"
  IMG="$RAM/$name.img"; MNT="$RAM/$name.mnt"; mkdir -p "$MNT"
  rm -f "$IMG"
  truncate -s "$size" "$IMG"
  eval "$make" > /dev/null || { echo "  FAIL: can't make the volume"; fails=$((fails + 1)); return; }
  mnt -o streams_interface=xattr || { fails=$((fails + 1)); return; }
  populate
  umnt
  compress_some || { echo "  FAIL: couldn't finish filling the volume"; fails=$((fails + 1)); return; }
  echo "  filled after $SECONDS s"
  mnt -o ro || { fails=$((fails + 1)); return; }
  manifest "$MNT" "${KEEP[@]}" > "$WORK/$name.before"
  local free_before; free_before=$(df -k --output=avail "$MNT" | tail -1)
  local nfiles; nfiles=$(find "$MNT" -type f | wc -l)
  umnt
  echo "  $nfiles files on the volume, $(grep -vc '/\s' "$WORK/$name.before") kept entries"
  "$FSTEST" "$IMG" tree-sizes "${KEEP[@]}" /Windows | tr -d '\r' | awk -F'\t' '{printf "  %-26s %8.1f MiB %6d files %3d online-only\n", $1, $2/1048576, $3, $4}'
  # (anything found before the removal is the test's or the checker's own)
  check_vol "$WORK/$name.check0" " before removing anything" || bad=1
  local t0=$(date +%s%N)
  "$FSTEST" "$IMG" remove-trees "${TOPS[@]}" --keep "${KEEP[@]}" 2>&1 | tr -d '\r' | grep -v '^remove-trees:' | sed 's/^/  /'
  echo "  took $((($(date +%s%N) - t0) / 1000000)) ms"
  if ! ntfsresize --check --no-progress-bar "$IMG" > "$WORK/$name.resize" 2>&1; then
    echo "  FAIL: ntfsresize --check"; sed 's/^/    /' "$WORK/$name.resize" | tail -8; bad=1
  fi
  if ! ntfsfix -n "$IMG" > "$WORK/$name.fix" 2>&1 || grep -qi "bad\|error\|corrupt" "$WORK/$name.fix"; then
    echo "  FAIL: ntfsfix -n"; sed 's/^/    /' "$WORK/$name.fix" | tail -6; bad=1
  fi
  "$FSTEST" "$IMG" label "GHOSTDATA" || bad=1
  [ "$(ntfslabel "$IMG" 2> /dev/null)" = GHOSTDATA ] || { echo "  FAIL: Linux reads another name: $(ntfslabel "$IMG")"; bad=1; }
  check_vol "$WORK/$name.check" "" || bad=1
  if mnt -o ro,streams_interface=xattr; then
    manifest "$MNT" "${KEEP[@]}" > "$WORK/$name.after"
    if ! diff -q "$WORK/$name.before" "$WORK/$name.after" > /dev/null; then
      echo "  FAIL: kept files differ"; diff "$WORK/$name.before" "$WORK/$name.after" | head -6 | sed 's/^/    /'; bad=1
    fi
    local left; left=$(ls -A "$MNT" | tr '\n' ' ')
    echo "  top level now: $left"
    for t in "${TOPS[@]}"; do [ -e "$MNT$t" ] && { echo "  FAIL: $t is still there"; bad=1; }; done
    local links; links=$(stat -c %h "$MNT/Users/Royce/Documents/shared-with-windows.txt" 2>/dev/null)
    [ "$links" = 1 ] || { echo "  FAIL: the shared file has $links links (want 1)"; bad=1; }
    local obj; obj=$(getfattr -h --only-values -n system.ntfs_object_id "$MNT/Users/Royce/Documents/f3.docx" 2>/dev/null | od -An -tx1 | tr -d ' \n' | head -c 32)
    [ -n "$obj" ] || { echo "  FAIL: a kept file lost its object id"; bad=1; }
    local free_after; free_after=$(df -k --output=avail "$MNT" | tail -1)
    echo "  free space: $((free_before / 1024)) MiB -> $((free_after / 1024)) MiB"
    umnt
  else
    bad=1
  fi
  # Linux keeps using it
  if mnt; then
    head -c 30000000 /dev/urandom > "$MNT/after.bin" 2>/dev/null
    mkdir -p "$MNT/new/folder"; for i in $(seq 1 300); do echo "n $i" > "$MNT/new/folder/n$i.txt"; done
    rm -rf "$MNT/Users/Royce/Documents/Scans"
    umnt
    ntfsresize --check --no-progress-bar "$IMG" > /dev/null 2>&1 || { echo "  FAIL: ntfsresize --check after Linux wrote to it"; bad=1; }
    check_vol "$WORK/$name.check2" " after Linux wrote to it" || bad=1
  fi
  [ "$bad" = 0 ] && echo "  ok ($SECONDS s)" || fails=$((fails + 1))
  rm -f "$IMG"
}

run_grow() {
  local name=$1 size=$2 grown=$3 make=$4
  echo "== $name: $size -> $grown"
  IMG="$RAM/$name.img"; MNT="$RAM/$name.mnt"; mkdir -p "$MNT"
  rm -f "$IMG"
  truncate -s "$size" "$IMG"
  eval "$make" > /dev/null || { echo "  FAIL: can't make the volume"; fails=$((fails + 1)); return; }
  mnt || { fails=$((fails + 1)); return; }
  mkdir -p "$MNT/docs"; for i in $(seq 1 400); do head -c $((i * 997)) /dev/urandom > "$MNT/docs/f$i.bin"; done
  manifest "$MNT" / > "$WORK/$name.before"
  local free_before; free_before=$(df -k --output=avail "$MNT" | tail -1)
  umnt
  truncate -s "$grown" "$IMG"
  "$FSTEST" "$IMG" grow "$(stat -c %s "$IMG")" 2>&1 | tr -d '\r' | sed 's/^/  /'
  local bad=0
  ntfsresize --check --no-progress-bar "$IMG" > "$WORK/$name.resize" 2>&1 || { echo "  FAIL: ntfsresize --check"; tail -6 "$WORK/$name.resize" | sed 's/^/    /'; bad=1; }
  { ntfsfix -n "$IMG" > "$WORK/$name.fix" 2>&1 && ! grep -qi "bad\|error\|corrupt" "$WORK/$name.fix"; } || { echo "  FAIL: ntfsfix -n"; tail -6 "$WORK/$name.fix" | sed 's/^/    /'; bad=1; }
  check_vol "$WORK/$name.check" "" || bad=1
  if mnt; then
    manifest "$MNT" / | grep -v '^/\$' > "$WORK/$name.after"
    grep -v '^/\$' "$WORK/$name.before" | diff -q - "$WORK/$name.after" > /dev/null || { echo "  FAIL: files differ after growing"; bad=1; }
    local free_after; free_after=$(df -k --output=avail "$MNT" | tail -1)
    echo "  free space: $((free_before / 1024)) MiB -> $((free_after / 1024)) MiB"
    # the new clusters are free (almost all of what was added)
    local added=$(( ($(stat -c %s "$IMG") - $(numfmt --from=iec "$size")) / 1024 ))
    [ $((free_after - free_before)) -gt $((added * 9 / 10)) ] || { echo "  FAIL: free space grew by less than what was added"; bad=1; }
    head -c 24M /dev/urandom > "$MNT/more.bin" 2>/dev/null || { echo "  FAIL: couldn't write after growing"; bad=1; }
    umnt
    ntfsresize --check --no-progress-bar "$IMG" > /dev/null 2>&1 || { echo "  FAIL: ntfsresize --check after writing"; bad=1; }
    check_vol "$WORK/$name.check2" " after writing" || bad=1
  else
    bad=1
  fi
  [ "$bad" = 0 ] && echo "  ok ($SECONDS s)" || fails=$((fails + 1))
  rm -f "$IMG"
}

ALL="windows-4k windows-512 grow-4k grow-512 grow-64k grow-ghost"
variant() {
  local v=$1
  case $v in
    windows-4k) run_remove $v 2G "mkntfs -F -f -q \"\$IMG\"" ;;
    windows-512) run_remove $v 1600M "mkntfs -F -f -q -c 512 \"\$IMG\"" ;;
    grow-4k) run_grow $v 600M 1700M "mkntfs -F -f -q \"\$IMG\"" ;;
    grow-512) run_grow $v 300M 333M "mkntfs -F -f -q -c 512 \"\$IMG\"" ;;
    grow-64k) run_grow $v 900M 2600M "mkntfs -F -f -q -c 65536 \"\$IMG\"" ;;
    grow-ghost) run_grow $v 500M 1300M "\"$FSTEST\" \"\$IMG\" format ntfs Ghost" ;;
    *) echo "no such variant: $v"; return 1 ;;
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
