#!/bin/bash
# Checks a disk made by make-windows-pc.sh after Windows was removed from it (run in WSL as
# root):  check-windows-gone.sh <image> <kept manifest> [home|place]
#   home   "Replace Windows": the user's folders are in \GHOST\home
#   place  "Remove Windows" on a drive GH.OS.T doesn't live on: they are where they were
# The image is best a copy in memory (sparsecp.py): reading it from D: in WSL is slow.
IMG=$1; LIST=$2; MODE=${3:-home}
G="$(cd "$(dirname "$0")/../.." && pwd)"
FSTEST="$G/tools/fstest/target/x86_64-unknown-linux-musl/release/fstest"
RAM=/dev/shm/ghost-wingone; MNT=$RAM/mnt; C=$RAM/c
trap 'mountpoint -q $MNT && umount -l $MNT; rm -rf $RAM' EXIT
mkdir -p $MNT; bad=0
fail() { echo "FAIL: $*"; bad=1; }
sgdisk -p "$IMG" | sed -n '/^Number/,$p'
sgdisk -v "$IMG" | grep -qi "no problems found" || fail "the partition table: $(sgdisk -v "$IMG" | tail -3)"
sgdisk -p "$IMG" | grep -qE " (2700|0C01) " && fail "a recovery or reserved partition is left"
P=$(sgdisk -p "$IMG" | awk '/0700/ {print $1; exit}')
info() { sgdisk -i$1 "$IMG" | awk -v k="$2" '$0 ~ k {print $3}'; }
S=$(info $P "First sector"); E=$(info $P "Last sector")
echo "EFI system partition:"; mdir -/ -b -i "$IMG@@1048576" :: | sed 's/^/  /'
mdir -b -i "$IMG@@1048576" ::/EFI/Microsoft > /dev/null 2>&1 && fail "\\EFI\\Microsoft is still there"
if [ $MODE = home ]; then
  mcopy -n -i "$IMG@@1048576" ::/EFI/GHOST/ghost.efi $RAM/a && mcopy -n -i "$IMG@@1048576" ::/EFI/BOOT/BOOTX64.EFI $RAM/b && cmp $RAM/a $RAM/b || fail "the fallback loader isn't GH.OS.T"
  mtype -i "$IMG@@1048576" ::/GHOST/install.cfg | sed 's/^/  /'
fi
truncate -s $(((E - S + 1) * 512)) $C
dd if="$IMG" of=$C bs=1M skip=$((S * 512)) count=$(((E - S + 1) * 512)) iflag=skip_bytes,count_bytes conv=notrunc,sparse status=none
VS=$(ntfsinfo -m $C 2> /dev/null | awk '/Volume Size in Clusters/ {print $NF}')
echo "C: partition $(((E - S + 1) / 2048)) MiB, filesystem $((VS / 256)) MiB"
[ $((VS / 256)) -ge $(((E - S + 1) / 2048 - 1)) ] || fail "the filesystem doesn't fill its partition"
vol() {
  ntfsresize --check --no-progress-bar $C > $RAM/r 2>&1 || { fail "ntfsresize --check $1"; tail -5 $RAM/r; }
  ntfsfix -n $C > $RAM/r 2>&1 && ! grep -qi "bad\|error\|corrupt" $RAM/r || { fail "ntfsfix $1"; tail -5 $RAM/r; }
  $FSTEST $C check > $RAM/r 2>&1 || { fail "fstest check $1"; head -8 $RAM/r; }
}
vol "after the removal"
ntfs-3g -o big_writes $C $MNT || fail "Linux can't mount it"
echo "top of the drive: $(ls -A $MNT | tr '\n' ' ')"
echo "home: $(ls -A $MNT/GHOST/home 2> /dev/null | tr '\n' ' ')"
python3 - $MNT "$LIST" $MODE <<'PY' || bad=1
import os, sys, zlib
W, listing, mode = sys.argv[1:]
std = ("Desktop", "Documents", "Downloads", "Pictures", "Music", "Videos")
def where(p):
    if mode == 'place' or not p.startswith('/Users/'):
        return p
    _, _, user, rest = p.split('/', 3)
    if user == 'Royce' and rest.split('/')[0] in std:
        return f'/GHOST/home/{rest}'
    return f'/GHOST/home/From Windows/{user}/{rest}'
n = bad = 0
want = set()
for l in open(listing):
    path, size, crc = l.rstrip('\n').split('\t')
    want.add(where(path)); n += 1
    try:
        d = open(W + where(path), 'rb').read()
        if len(d) != int(size) or f'{zlib.crc32(d):08x}' != crc:
            print('FAIL: changed:', where(path)); bad += 1
    except OSError as e:
        print('FAIL: missing:', where(path), e.strerror); bad += 1
print(f'{n - bad} of {n} kept files are there and unchanged')
extra = [p for d, _, fs in os.walk(W) for f in fs for p in [os.path.join(d, f)[len(W):]] if p not in want and not p.startswith(('/GHOST/config', '/GHOST/logs', '/GHOST/home')) and 'online-' not in p]
print('other files left on the drive:', extra[:10] or 'none')
sys.exit(bad > 0 or len(extra) > 0)
PY
head -c 20000000 /dev/urandom > $MNT/linux.bin && mkdir $MNT/new && for i in $(seq 1 100); do echo $i > $MNT/new/$i; done
sync -f $MNT; umount $MNT
vol "after Linux wrote to it"
[ $bad = 0 ] && echo "all checks passed" || echo "FAILED"
exit $bad
