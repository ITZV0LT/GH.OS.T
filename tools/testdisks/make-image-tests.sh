#!/bin/bash
# Test material for big files and disk images (run in WSL as root):
#   build/bigdisk.img  GPT: 1 exFAT "BIGSRC" holding a 2.3 GB file (past the old 2 GiB limit),
#                           2 NTFS "BIGDST", empty, to copy it to
#   build/images/      small disk images of every kind GH.OS.T attaches: raw GPT, ISO, VHD
#                      (dynamic and fixed), VHDX (dynamic and fixed), and a macOS .dmg if one
#                      was fetched (tools/testdisks: dfvfs hfsplus_zlib.dmg)
set -e
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
QIMG="/mnt/c/Program Files/qemu/qemu-img.exe"
W=/tmp/ghost-imgtest
rm -rf "$W" && mkdir -p "$W/m" "$ROOT/build/images"

# --- the big disk
B="$ROOT/build/bigdisk.img"
rm -f "$B"; truncate -s 5200M "$B"
sgdisk -Z "$B" > /dev/null 2>&1 || true
sgdisk -n 1:2048:+2600M -t 1:0700 -c 1:BIGSRC -n 2:0:0 -t 2:0700 -c 2:BIGDST "$B" > /dev/null
LOOP=$(losetup -f --show -P "$B")
mkfs.exfat -L BIGSRC "${LOOP}p1" > /dev/null
mkntfs -q -F -f -L BIGDST "${LOOP}p2" > /dev/null 2>&1
mount "${LOOP}p1" "$W/m"
head -c 2400000000 /dev/urandom > "$W/m/movie.bin"
md5sum "$W/m/movie.bin" | cut -d' ' -f1 > "$ROOT/build/bigdisk.md5"
echo "a small file" > "$W/m/note.txt"
umount "$W/m"; losetup -d "$LOOP"
echo "big disk: $(cat "$ROOT/build/bigdisk.md5")  movie.bin 2.4 GB"

# --- a small FAT volume with files, as a raw GPT disk, then converted
R="$W/disk.img"
truncate -s 32M "$R"
sgdisk -n 1:2048:0 -t 1:0700 -c 1:IMGDATA "$R" > /dev/null
LOOP=$(losetup -f --show -P "$R")
mkfs.vfat -F 16 -n IMGDATA "${LOOP}p1" > /dev/null
mount "${LOOP}p1" "$W/m"
echo "inside a disk image" > "$W/m/hello.txt"
seq 1 100000 > "$W/m/numbers.txt"
umount "$W/m"; losetup -d "$LOOP"
cp "$R" "$ROOT/build/images/raw-gpt.img"
WR=$(wslpath -w "$R")
for spec in "vpc:dynamic:dynamic.vhd" "vpc:fixed:fixed.vhd" "vhdx:dynamic:dynamic.vhdx" "vhdx:fixed:fixed.vhdx"; do
  IFS=: read fmt sub name <<< "$spec"
  "$QIMG" convert -f raw -O "$fmt" -o subformat=$sub "$WR" "$(wslpath -w "$ROOT/build/images/$name")"
done
# an ISO (2048-byte sectors, ISO 9660)
mkdir -p "$W/iso"; echo "on a CD" > "$W/iso/readme.txt"
genisoimage -quiet -V GHOSTCD -o "$ROOT/build/images/cd.iso" "$W/iso" 2>/dev/null || xorriso -as mkisofs -quiet -V GHOSTCD -o "$ROOT/build/images/cd.iso" "$W/iso" 2>/dev/null || echo "(no ISO tool)"
D=/mnt/c/Users/royce/AppData/Local/Temp/ghost-macimg/hfsplus_zlib.dmg
[ -f "$D" ] && cp "$D" "$ROOT/build/images/mac.dmg"
ls -la "$ROOT/build/images"
