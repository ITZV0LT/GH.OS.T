#!/bin/bash
# A pretend Windows PC's disk (6 GiB, GPT) for trying "Replace Windows" and "Remove Windows" in
# QEMU: EFI system partition with a stand-in Windows Boot Manager (tools/fakewin), Microsoft
# reserved, C: (NTFS) with Windows' folders, programs, a page file and one user's files, and a
# recovery partition right after it. Run in WSL as root:
#   make-windows-pc.sh <image> [kept-files manifest]
# The image should be on D: (build/vmtmp) and marked sparse first (fsutil sparse setflag); it's
# put together in memory, so only what's used is written.
set -e
OUT=$1; LIST=${2:-/dev/null}
G="$(cd "$(dirname "$0")/../.." && pwd)"
RAM=/dev/shm/ghost-winpc
MNT=$RAM/mnt; IMG=$RAM/disk; C=$RAM/c
trap 'mountpoint -q $MNT && umount -l $MNT; rm -rf $RAM' EXIT
mkdir -p $MNT
truncate -s 6G $IMG
sgdisk -o \
  -n1:2048:+100M -t1:ef00 -c1:"EFI system partition" \
  -n2:0:+16M -t2:0c01 -c2:"Microsoft reserved partition" \
  -n3:0:-600M -t3:0700 -c3:"Basic data partition" \
  -n4:0:0 -t4:2700 -c4:"Windows Recovery" $IMG > /dev/null
info() { sgdisk -i$1 $IMG | awk -v k="$2" '$0 ~ k {print $3}'; }
P3=$(info 3 "First sector"); P3END=$(info 3 "Last sector"); P4=$(info 4 "First sector"); P4END=$(info 4 "Last sector")
mkfs.vfat -F 32 -s 1 -n SYSTEM --offset 2048 $IMG $((100 * 1024)) > /dev/null
W=$G/tools/fakewin/target/x86_64-unknown-uefi/release/fakewin.efi
E="$IMG@@$((2048 * 512))"
mmd -i $E ::/EFI ::/EFI/Microsoft ::/EFI/Microsoft/Boot ::/EFI/Microsoft/Boot/en-US ::/EFI/Boot
mcopy -i $E $W ::/EFI/Microsoft/Boot/bootmgfw.efi
mcopy -i $E $W ::/EFI/Boot/bootx64.efi
printf 'pretend BCD' | mcopy -i $E - ::/EFI/Microsoft/Boot/BCD
truncate -s $(((P3END - P3 + 1) * 512)) $C
mkntfs -F -f -q -L Windows $C 2> /dev/null
ntfs-3g -o big_writes,streams_interface=xattr $C $MNT
python3 - $MNT "$LIST" <<'PY'
import os, sys, random, zlib
W, listing = sys.argv[1:]
random.seed(11)
kept = []
def mk(path, size, keep=False):
    p = f"{W}/{path}"
    os.makedirs(os.path.dirname(p), exist_ok=True)
    d = random.randbytes(size)
    with open(p, 'wb') as f:
        f.write(d)
    if keep:
        kept.append(f"/{path}\t{size}\t{zlib.crc32(d):08x}")
def many(folder, n, lo, hi, ext, keep=False):
    for i in range(n):
        mk(f"{folder}/f{i}{ext}", random.randint(lo, hi), keep)
mk("Windows/System32/config/SYSTEM", 300000)
mk("Windows/System32/ntoskrnl.exe", 900000)
many("Windows/System32", 1200, 100, 20000, ".dll")
many("Windows/WinSxS/component", 300, 100, 9000, ".manifest")
for i in range(0, 1200, 3):
    os.link(f"{W}/Windows/System32/f{i}.dll", f"{W}/Windows/WinSxS/component/l{i}.dll")
many("Program Files/App", 150, 1000, 200000, ".bin")
many("Program Files (x86)/Old", 60, 1000, 50000, ".dll")
many("ProgramData/Microsoft", 100, 100, 20000, ".dat")
many("System Volume Information", 2, 1000000, 3000000, ".vss")
many("$Recycle.Bin/S-1-5-21-1000", 5, 100, 30000, ".del")
mk("pagefile.sys", 40 << 20)
mk("hiberfil.sys", 8 << 20)
many("Users/Default/AppData", 10, 10, 2000, ".dat")
u = "Users/Royce"
many(f"{u}/AppData/Local/Temp", 200, 10, 30000, ".tmp")
mk(f"{u}/NTUSER.DAT", 700000)
mk(f"{u}/Documents/essay.txt", 5000, True)
many(f"{u}/Documents/Taxes", 30, 1000, 60000, ".pdf", True)
many(f"{u}/Desktop", 6, 100, 4000, ".txt", True)
many(f"{u}/Downloads", 10, 1000, 400000, ".zip", True)
many(f"{u}/Pictures/Holiday", 25, 50000, 300000, ".jpg", True)
many(f"{u}/Music", 5, 100000, 600000, ".mp3", True)
many(f"{u}/Videos", 1, 5000000, 6000000, ".mp4", True)
many(f"{u}/source/app", 20, 100, 5000, ".rs", True)
mk(f"{u}/.ssh/id_ed25519", 400, True)
many(f"{u}/OneDrive", 6, 100, 9000, ".xlsx", True)
many("Users/Public/Documents", 3, 100, 4000, ".txt", True)
many("Games/MyGame", 20, 10000, 300000, ".pak", True)
mk("shopping list.txt", 120, True)
for i in range(3):
    p = f"{W}/{u}/OneDrive/online-{i}.docx"
    open(p, 'w').close()
    os.setxattr(p, 'system.ntfs_reparse_data', bytes.fromhex('1a000090080000000a0b0c0d0e0f1011'))
    os.setxattr(p, 'system.ntfs_attrib_be', bytes.fromhex('00001020'))
os.makedirs(f"{W}/Documents and Settings")
os.setxattr(f"{W}/Documents and Settings", 'system.ntfs_reparse_data', bytes.fromhex('1b000080080000000102030405060708'))
with open(listing, 'w') as f:
    f.write('\n'.join(sorted(kept)) + '\n')
PY
echo "C: $(df -h --output=used,size $MNT | tail -1), $(find $MNT -type f | wc -l) files"
umount $MNT
dd if=$C of=$IMG bs=1M seek=$((P3 * 512)) oflag=seek_bytes conv=notrunc,sparse status=none
rm -f $C
truncate -s $(((P4END - P4 + 1) * 512)) $C
mkntfs -F -f -q -L Recovery $C 2> /dev/null
dd if=$C of=$IMG bs=1M seek=$((P4 * 512)) oflag=seek_bytes conv=notrunc,sparse status=none
truncate -s 6G "$OUT"
dd if=$IMG of="$OUT" bs=1M conv=notrunc,sparse status=none
sync -f "$OUT"
sgdisk -p "$OUT" | tail -5
