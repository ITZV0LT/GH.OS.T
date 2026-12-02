#!/bin/bash
# Creates FAT12/FAT16 images with Linux tools (run inside WSL). Used to cross-test GH.OS.T's FAT driver.
set -e
OUT=${1:-/mnt/c/Users/royce/AppData/Local/Temp}
cd /tmp && rm -rf fatsrc f16.img f12.img && mkdir -p "fatsrc/Deep Folder/Sub"
echo 'made on linux' > 'fatsrc/Long Name From Linux.txt'
seq 1 20000 > 'fatsrc/Deep Folder/Sub/numbers.txt'
mkfs.vfat -C -F 16 -n LINUX16 f16.img 32768 >/dev/null
mkfs.vfat -C -F 12 -n FLOPPY f12.img 1440 >/dev/null
for i in f16 f12; do MTOOLS_SKIP_CHECK=1 mcopy -s -i $i.img fatsrc/* ::/; done
cp f16.img f12.img "$OUT/"
echo "created FAT16 + FAT12 images in $OUT"
