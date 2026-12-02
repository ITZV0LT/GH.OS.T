#!/bin/bash
# Builds exFAT and ext2/ext4 test images with Linux tools (run in WSL as root).
set -e
OUT=${1:-/mnt/c/Users/royce/AppData/Local/Temp}
cd /tmp && rm -rf fsrc && mkdir -p "fsrc/Photos/2026 Trip" fsrc/docs
echo "hello from linux" > "fsrc/Read Me.txt"
seq 1 200000 > fsrc/docs/big-numbers.txt
head -c 300000 /dev/urandom > "fsrc/Photos/2026 Trip/beach.raw"
for i in $(seq 1 300); do echo $i > fsrc/docs/file-$i.txt; done
rm -f exfat.img ext4.img ext2.img
truncate -s 64M exfat.img && mkfs.exfat -L GHOSTX exfat.img >/dev/null
mkdir -p /tmp/mnt && mount -o loop exfat.img /tmp/mnt && cp -r fsrc/* /tmp/mnt/ && umount /tmp/mnt
mkfs.ext4 -q -F -L ghost-ext4 -d fsrc ext4.img 64M
mkfs.ext2 -q -F -L ghost-ext2 -d fsrc ext2.img 32M
cp exfat.img ext4.img ext2.img "$OUT/"
echo "created exFAT, ext4, ext2 images in $OUT"
