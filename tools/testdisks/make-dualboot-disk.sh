#!/bin/bash
# Builds build/dualboot.img: a GPT disk with an existing "Windows" partition (4 GiB, with files)
# and 4 GiB of unallocated space, for testing "Install alongside". Prints the partition checksum.
# Usage (WSL, as root):  bash tools/testdisks/make-dualboot-disk.sh [check]
set -e
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IMG="$ROOT/build/dualboot.img"
sum_part1() {
  local start=$(sgdisk -i 1 "$IMG" | awk '/First sector/ {print $3}')
  local end=$(sgdisk -i 1 "$IMG" | awk '/Last sector/ {print $3}')
  dd if="$IMG" bs=512 skip=$start count=$((end - start + 1)) status=none | md5sum | cut -d' ' -f1
}
if [ "$1" = "check" ]; then
  echo "partition table:"; sgdisk -p "$IMG" | tail -n +8
  sgdisk -v "$IMG" | tail -2
  echo "existing partition checksum now: $(sum_part1)"
  exit 0
fi
[ -f "$IMG" ] || { echo "create the sparse file first: ghostimg blank build/dualboot.img 8192"; exit 1; }
sgdisk -Z "$IMG" >/dev/null
sgdisk -n1:2048:+4G -t1:0700 -c1:"Basic data partition" "$IMG" >/dev/null
start=$(sgdisk -i 1 "$IMG" | awk '/First sector/ {print $3}')
end=$(sgdisk -i 1 "$IMG" | awk '/Last sector/ {print $3}')
L=$(losetup -f --show -o $((start * 512)) --sizelimit $(((end - start + 1) * 512)) "$IMG")
mkfs.vfat -F 32 -n WINDOWS "$L" >/dev/null
mkdir -p /tmp/dbm && mount "$L" /tmp/dbm && mkdir -p /tmp/dbm/Users/me && echo "precious data" > /tmp/dbm/Users/me/thesis.txt && umount /tmp/dbm
losetup -d "$L"
echo "created $IMG"
echo "existing partition checksum: $(sum_part1)"
