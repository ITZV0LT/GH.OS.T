"""Damage an exFAT image in known ways, for testing GH.OS.T's check and repair.

    python3 exfat_damage.py <image> dirty       set "not removed safely"
    python3 exfat_damage.py <image> bitmap N    free N used clusters, mark N free ones used
    python3 exfat_damage.py <image> checksum    break the first file entry set's checksum
    python3 exfat_damage.py <image> crosslink   point a second file at the first one's clusters
"""
import struct
import sys


def main():
    path, mode = sys.argv[1], sys.argv[2]
    f = open(path, 'r+b')
    b = f.read(512)
    bps = 1 << b[108]
    cb = bps << b[109]
    fat_off = struct.unpack_from('<I', b, 80)[0] * bps
    heap = struct.unpack_from('<I', b, 88)[0] * bps
    clusters = struct.unpack_from('<I', b, 92)[0]
    root = struct.unpack_from('<I', b, 96)[0]

    def coff(c):
        return heap + (c - 2) * cb

    def fat(c):
        f.seek(fat_off + c * 4)
        return struct.unpack('<I', f.read(4))[0]

    # the root folder, by its FAT chain
    chain, c = [], root
    while 2 <= c < clusters + 2 and len(chain) < 1000:
        chain.append(c)
        c = fat(c)
    raw = b''
    for c in chain:
        f.seek(coff(c))
        raw += f.read(cb)
    entries = [raw[i:i + 32] for i in range(0, len(raw), 32)]
    bm = next(e for e in entries if e[0] == 0x81)
    bm_first, bm_len = struct.unpack_from('<I', bm, 20)[0], struct.unpack_from('<Q', bm, 24)[0]
    sets = [i for i, e in enumerate(entries) if e[0] == 0x85]

    def entry_off(i):
        return coff(chain[i * 32 // cb]) + (i * 32) % cb

    if mode == 'dirty':
        flags = struct.unpack_from('<H', b, 106)[0] | 2
        f.seek(106)
        f.write(struct.pack('<H', flags))
    elif mode == 'bitmap':
        n = int(sys.argv[3])
        f.seek(coff(bm_first))
        bmp = bytearray(f.read(bm_len))
        used = [i for i in range(clusters) if bmp[i // 8] >> (i % 8) & 1]
        free = [i for i in range(clusters) if not bmp[i // 8] >> (i % 8) & 1]
        # the last used clusters (file data, not the bitmap or up-case table at the start)
        for i in used[-n:]:
            bmp[i // 8] &= ~(1 << (i % 8))
        for i in free[len(free) // 2:len(free) // 2 + n]:
            bmp[i // 8] |= 1 << (i % 8)
        f.seek(coff(bm_first))
        f.write(bmp)
    elif mode == 'checksum':
        off = entry_off(sets[0]) + 2
        f.seek(off)
        v = struct.unpack('<H', f.read(2))[0]
        f.seek(off)
        f.write(struct.pack('<H', v ^ 0x5A5A))
    elif mode == 'crosslink':
        # the second file's stream entry gets the first one's cluster (checksum fixed up, so
        # only the sharing is wrong)
        a, z = sets[0], sets[1]
        first = struct.unpack_from('<I', entries[a + 1], 20)[0]
        st = bytearray(entries[z + 1])
        struct.pack_into('<I', st, 20, first)
        f.seek(entry_off(z + 1))
        f.write(st)
        sec = entries[z][1]
        whole = bytearray(b''.join(entries[z:z + 1 + sec]))
        whole[32:64] = st
        s = 0
        for k, byte in enumerate(whole):
            if k in (2, 3):
                continue
            s = ((s >> 1) | ((s & 1) << 15)) + byte & 0xFFFF
        f.seek(entry_off(z) + 2)
        f.write(struct.pack('<H', s))
    else:
        sys.exit('unknown mode ' + mode)
    f.close()


main()
