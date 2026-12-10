#!/bin/bash
# Builds build/fsdisk.img (run in WSL as root): one disk with a partition of every filesystem
# GH.OS.T reads, each holding a few files, for testing in the VM:
#   1 exFAT "CAMERA"   2 NTFS "Windows"   3 ext4 "linux-data"   4 HFS+ "Mac Drive"
#   5 APFS (a macOS-made container, if tools/testdisks has fetched it)   6 NTFS "Asleep" (hibernated)
# Attach it with: tools\run.ps1 -Extra '-drive','id=fsd,format=raw,file=build\fsdisk.img,if=none','-device','nvme,serial=GHOSTFS01,drive=fsd'
set -e
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$ROOT/build/fsdisk.img"
APFS=${APFS_IMAGE:-/mnt/c/Users/royce/AppData/Local/Temp/ghost-macimg/apfs.raw}
W=/tmp/ghost-fsdisk
rm -rf "$W" && mkdir -p "$W/src/Photos" "$W/m"
echo "hello from $(uname -s)" > "$W/src/Read Me.txt"
seq 1 50000 > "$W/src/numbers.txt"
head -c 200000 /dev/urandom > "$W/src/Photos/beach.raw"

part() { # name size-MiB
  truncate -s "$2M" "$W/$1.img"
}
part exfat 40; mkfs.exfat -L CAMERA "$W/exfat.img" > /dev/null
mount -o loop "$W/exfat.img" "$W/m" && cp -r "$W/src/." "$W/m/" && umount "$W/m"
part ntfs 48; mkntfs -q -F -f -L Windows "$W/ntfs.img" > /dev/null 2>&1
ntfs-3g "$W/ntfs.img" "$W/m" && cp -r "$W/src/." "$W/m/" && umount "$W/m"
part ext4 40; mkfs.ext4 -q -F -L linux-data "$W/ext4.img"
mount -o loop "$W/ext4.img" "$W/m" && cp -r "$W/src/." "$W/m/" && umount "$W/m"
part hfs 40; mkfs.hfsplus -v "Mac Drive" "$W/hfs.img" > /dev/null
part asleep 24; mkntfs -q -F -f -L Asleep "$W/asleep.img" > /dev/null 2>&1
ntfs-3g "$W/asleep.img" "$W/m" && printf 'HIBR' > "$W/m/hiberfil.sys" && head -c 8192 /dev/zero >> "$W/m/hiberfil.sys" && echo "Windows is asleep" > "$W/m/note.txt" && umount "$W/m"

# GPT disk: 1 MiB aligned partitions
sizes=(40 48 40 40 8 24)
codes=(0700 0700 8300 AF00 AF0A 0700)
names=(CAMERA Windows linux-data "Mac Drive" "Mac APFS" Asleep)
files=(exfat ntfs ext4 hfs apfs asleep)
total=2
for s in "${sizes[@]}"; do total=$((total + s)); done
rm -f "$OUT"; truncate -s $((total + 1))M "$OUT"
sgdisk -Z "$OUT" > /dev/null 2>&1 || true
start=2048
for i in "${!sizes[@]}"; do
  n=$((i + 1)); len=$((sizes[i] * 2048))
  sgdisk -n "$n:$start:$((start + len - 1))" -t "$n:${codes[i]}" -c "$n:${names[i]}" "$OUT" > /dev/null
  f="$W/${files[i]}.img"
  if [ "${files[i]}" = apfs ]; then f="$APFS"; fi
  [ -f "$f" ] && dd if="$f" of="$OUT" bs=1M seek=$((start / 2048)) conv=notrunc status=none
  start=$((start + len))
done
sgdisk -p "$OUT" | tail -7
echo "built $OUT"
