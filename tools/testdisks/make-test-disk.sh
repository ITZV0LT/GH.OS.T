#!/bin/bash
# Builds build/testdisk.img: a 256 MiB GPT disk with FAT32, exFAT and ext4 partitions full of
# sample files. tools/run.ps1 attaches it to the VM as an NVMe SSD.
# Run inside WSL (as root):  bash tools/testdisks/make-test-disk.sh
set -e
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IMG="$ROOT/build/testdisk.img"
mkdir -p "$ROOT/build"
cd /tmp && rm -rf tdsrc && mkdir -p "tdsrc/Photos/2026 Trip" tdsrc/Docs
echo "This file lives on a test disk created by Linux." > "tdsrc/Hello from Linux.txt"
seq 1 50000 > tdsrc/Docs/numbers.txt
for i in $(seq 1 40); do echo "note $i" > "tdsrc/Docs/note $i.txt"; done
head -c 200000 /dev/urandom > "tdsrc/Photos/2026 Trip/beach.raw"

rm -f "$IMG" && truncate -s 256M "$IMG"
sgdisk -Z "$IMG" >/dev/null
sgdisk -n1:2048:+80M -t1:0700 -c1:"USB-STICK" \
       -n2:0:+80M -t2:0700 -c2:"CAMERA" \
       -n3:0:0 -t3:8300 -c3:"linux-home" "$IMG" >/dev/null

part() { # start_sector size_sectors
  sgdisk -i "$1" "$IMG" | awk -v f="$2" '$0 ~ f {print $3}'
}
loop_for() {
  local start=$(sgdisk -i "$1" "$IMG" | awk '/First sector/ {print $3}')
  local end=$(sgdisk -i "$1" "$IMG" | awk '/Last sector/ {print $3}')
  losetup -f --show -o $((start * 512)) --sizelimit $(((end - start + 1) * 512)) "$IMG"
}

L1=$(loop_for 1); mkfs.vfat -F 32 -n USBSTICK "$L1" >/dev/null
mkdir -p /tmp/td && mount "$L1" /tmp/td && cp -r tdsrc/* /tmp/td/ && umount /tmp/td; losetup -d "$L1"
L2=$(loop_for 2); mkfs.exfat -L CAMERA "$L2" >/dev/null
mount "$L2" /tmp/td && cp -r tdsrc/* /tmp/td/ && umount /tmp/td; losetup -d "$L2"
L3=$(loop_for 3); mkfs.ext4 -q -F -L linux-home -d tdsrc "$L3"; losetup -d "$L3"
echo "created $IMG (GPT: FAT32 USBSTICK, exFAT CAMERA, ext4 linux-home)"
