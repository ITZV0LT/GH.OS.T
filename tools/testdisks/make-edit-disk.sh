#!/bin/bash
# A disk to try "Edit partitions" on: ESP, NTFS, exFAT, ext4 and FAT32 partitions with files,
# and some free space (12 GiB, mostly holes). Run in WSL as root.
#   make-edit-disk.sh <image> <manifest prefix>
#   make-edit-disk.sh check <image> <manifest prefix> <name>...   the named partitions' files are
#                     as they were, every filesystem and the partition table are clean
set -u
mk_manifest() {
  (cd "$1" && find . -type f -print0 | sort -z | xargs -0 cksum)
}
if [ "$1" = check ]; then
  IMG=$2 PRE=$3; shift 3
  bad=0; M=/dev/shm/edit.mnt; mkdir -p $M
  sgdisk -v "$IMG" | grep -q "No problems found" && echo "partition table: ok" || { sgdisk -v "$IMG"; bad=1; }
  sgdisk -p "$IMG" | sed -n '/^Number/,$p'
  while read -r n first last _; do
    off=$((first * 512)); len=$(((last - first + 1) * 512))
    L=$(losetup -f --show -o $off --sizelimit $len "$IMG")
    t=$(blkid -o value -s TYPE "$L"); lab=$(blkid -o value -s LABEL "$L")
    case $t in
      vfat) fsck.vfat -n "$L" > /tmp/edit.fsck 2>&1 ;;
      exfat) fsck.exfat -n "$L" > /tmp/edit.fsck 2>&1 ;;
      ntfs) { ntfsfix -n "$L" && ntfsresize --info --force "$L"; } > /tmp/edit.fsck 2>&1 ;;
      ext4) e2fsck -fn "$L" > /tmp/edit.fsck 2>&1 ;;
      hfsplus) fsck.hfsplus -n "$L" > /tmp/edit.fsck 2>&1 ;;
      *) echo "no filesystem" > /tmp/edit.fsck; true ;;
    esac && r=clean || { r="PROBLEMS"; bad=1; tail -5 /tmp/edit.fsck; }
    echo "partition $n: ${t:-nothing} '$lab' $((len >> 20)) MiB: $r"
    for want in "$@"; do
      if [ "$want" = "$lab" ]; then
        if [ "$t" = ntfs ]; then ntfs-3g -o ro "$L" $M; else mount -o ro "$L" $M; fi
        mk_manifest $M > /tmp/edit.now
        umount $M
        cmp -s /tmp/edit.now "$PRE.$lab" && echo "  $lab: $(wc -l < /tmp/edit.now) files unchanged" || { echo "  $lab: FILES CHANGED"; diff /tmp/edit.now "$PRE.$lab" | head; bad=1; }
        found="${found:-} $lab"
      fi
    done
    losetup -d "$L"
  done < <(sgdisk -p "$IMG" | sed -n '/^Number/,$p' | tail -n +2)
  for want in "$@"; do [[ " ${found:-} " == *" $want "* ]] || { echo "$want is missing"; bad=1; }; done
  [ $bad = 0 ] && echo "ALL GOOD" || echo "FAILED"
  exit $bad
fi
IMG=$1 PRE=$2; M=/dev/shm/edit.mnt; mkdir -p $M
rm -f "$IMG"; truncate -s 12G "$IMG"
sgdisk -o -n 1:0:+100M -t 1:EF00 -c 1:"EFI system partition" -n 2:0:+5G -t 2:0700 -c 2:"Basic data partition" \
  -n 3:0:+3G -t 3:0700 -c 3:"Basic data partition" -n 4:0:+1G -t 4:8300 -c 4:"Linux" -n 5:0:+2G -t 5:0700 -c 5:"Basic data partition" "$IMG" > /dev/null
part() { # number mkfs-command label
  local first last
  read -r _ first last _ < <(sgdisk -p "$IMG" | awk -v n=$1 '$1 == n')
  L=$(losetup -f --show -o $((first * 512)) --sizelimit $(((last - first + 1) * 512)) "$IMG")
  eval "$2" > /dev/null 2>&1 || echo "mkfs failed: $2"
  if [[ $2 == *ntfs* ]]; then ntfs-3g "$L" $M; else mount "$L" $M; fi
  python3 - $M $1 <<'PY'
import os, random, sys
root, seed = sys.argv[1], int(sys.argv[2])
r = random.Random(seed)
blob = os.urandom(1 << 20)
names = []
for i in range(260):
    d = f'{root}/folder {i % 9}/inner'
    os.makedirs(d, exist_ok=True)
    n = f'{d}/file number {i}.dat'
    with open(n, 'wb') as f:
        f.write(blob[:r.choice([10, 5000, 90000, 900000])] * r.choice([1, 1, 2]))
    names.append(n)
for n in names[::3]:
    os.remove(n)
PY
  [ -n "$3" ] && mk_manifest $M > "$PRE.$3"
  umount $M; losetup -d "$L"
}
part 1 'mkfs.vfat -F 32 -s 1 -n SYSTEM $L' ''
part 2 'mkfs.ntfs -Q -L Windows $L' Windows
part 3 'mkfs.exfat -L Photos $L' Photos
part 4 'mkfs.ext4 -L OldLinux $L' OldLinux
part 5 'mkfs.vfat -F 32 -n STICK $L' STICK
sgdisk -p "$IMG" | tail -6
