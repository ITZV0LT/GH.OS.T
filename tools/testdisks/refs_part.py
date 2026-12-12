"""refs_part.py <disk image>: the byte offset of its ReFS partition (from the GPT; 0 when the
image is the volume itself)."""
import struct, sys

f = open(sys.argv[1], 'rb')
f.seek(3)
if f.read(4) == b'ReFS':
    print(0)
    sys.exit()
for ss in (512, 4096):
    f.seek(ss)
    h = f.read(92)
    if h[:8] != b'EFI PART':
        continue
    lba, n, size = struct.unpack_from('<QII', h, 72)
    f.seek(lba * ss)
    t = f.read(n * size)
    for i in range(n):
        first = struct.unpack_from('<Q', t, i * size + 32)[0]
        if first == 0:
            continue
        f.seek(first * ss + 3)
        if f.read(4) == b'ReFS':
            print(first * ss)
            sys.exit()
sys.exit('no ReFS partition')
