"""Dump an NTFS volume's system records (0-26) attribute by attribute, for comparing a volume
GH.OS.T formatted with one mkntfs made.

    python3 ntfs_records.py <image> [record...]
    python3 ntfs_records.py <image> data <record> <attr type hex> [name] [bytes]   (raw attribute data)
"""
import struct
import sys

NAMES = {0x10: 'STANDARD_INFORMATION', 0x20: 'ATTRIBUTE_LIST', 0x30: 'FILE_NAME', 0x40: 'OBJECT_ID',
         0x50: 'SECURITY_DESCRIPTOR', 0x60: 'VOLUME_NAME', 0x70: 'VOLUME_INFORMATION', 0x80: 'DATA',
         0x90: 'INDEX_ROOT', 0xA0: 'INDEX_ALLOCATION', 0xB0: 'BITMAP', 0xC0: 'REPARSE_POINT'}


def runs(mp):
    out, p, lcn = [], 0, 0
    while p < len(mp) and mp[p]:
        h = mp[p]; ls, os_ = h & 15, h >> 4
        n = int.from_bytes(mp[p + 1:p + 1 + ls], 'little')
        d = int.from_bytes(mp[p + 1 + ls:p + 1 + ls + os_], 'little', signed=True) if os_ else None
        if d is not None:
            lcn += d
        out.append((lcn if d is not None else None, n))
        p += 1 + ls + os_
    return out


def main():
    f = open(sys.argv[1], 'rb')
    b = f.read(512)
    bps = struct.unpack_from('<H', b, 11)[0]
    spc = b[13] if b[13] < 0x80 else 1 << (256 - b[13])
    cs = bps * spc
    mft = struct.unpack_from('<Q', b, 0x30)[0]
    v = struct.unpack_from('<b', b, 0x40)[0]
    rs = 1 << -v if v < 0 else v * cs
    print('boot: bps %d cs %d sectors %d mft %d mirr %d rec %d idx %d serial %016x' % (
        bps, cs, struct.unpack_from('<Q', b, 0x28)[0], mft, struct.unpack_from('<Q', b, 0x38)[0], rs, b[0x44],
        struct.unpack_from('<Q', b, 0x48)[0]))
    if len(sys.argv) > 2 and sys.argv[2] == 'data':
        n, want, wname = int(sys.argv[3]), int(sys.argv[4], 16), (sys.argv[5] if len(sys.argv) > 5 else '')
        limit = int(sys.argv[6]) if len(sys.argv) > 6 else 1 << 30
        f.seek(mft * cs + n * rs)
        r = bytearray(f.read(rs))
        uo, uc = struct.unpack_from('<HH', r, 4)
        for i in range(1, uc):
            r[i * 512 - 2:i * 512] = r[uo + i * 2:uo + i * 2 + 2]
        p = struct.unpack_from('<H', r, 0x14)[0]
        while True:
            ty, ln = struct.unpack_from('<II', r, p)
            if ty == 0xFFFFFFFF:
                sys.exit('no such attribute')
            a = r[p:p + ln]
            name = a[struct.unpack_from('<H', a, 10)[0]:][:a[9] * 2].decode('utf-16-le')
            if ty == want and name == wname:
                break
            p += ln
        if a[8]:
            size = struct.unpack_from('<Q', a, 0x30)[0]
            data = b''
            for lcn, cnt in runs(a[struct.unpack_from('<H', a, 0x20)[0]:]):
                if lcn is None:
                    data += bytes(cnt * cs)
                else:
                    f.seek(lcn * cs); data += f.read(cnt * cs)
            data = data[:size]
        else:
            vl, vo = struct.unpack_from('<IH', a, 0x10)
            data = bytes(a[vo:vo + vl])
        print(data[:limit].hex())
        return
    which = [int(x) for x in sys.argv[2:]] or range(27)
    for n in which:
        f.seek(mft * cs + n * rs)
        r = bytearray(f.read(rs))
        uo, uc = struct.unpack_from('<HH', r, 4)
        for i in range(1, uc):
            r[i * 512 - 2:i * 512] = r[uo + i * 2:uo + i * 2 + 2]
        seq, links, first, flags, used = struct.unpack_from('<HHHHI', r, 0x10)
        print('rec %d: %s seq %d links %d first 0x%x flags %d used %d nextid %d' % (
            n, r[:4], seq, links, first, flags, used, struct.unpack_from('<H', r, 0x28)[0]))
        p = first
        while p < used - 8:
            ty, ln = struct.unpack_from('<II', r, p)
            if ty == 0xFFFFFFFF or ln == 0:
                break
            a = r[p:p + ln]
            nonres, nlen, noff, aflags, aid = a[8], a[9], struct.unpack_from('<H', a, 10)[0], struct.unpack_from('<H', a, 12)[0], struct.unpack_from('<H', a, 14)[0]
            name = a[noff:noff + nlen * 2].decode('utf-16-le')
            head = '  %s%s len %d id %d flags 0x%x' % (NAMES.get(ty, hex(ty)), ':' + name if name else '', ln, aid, aflags)
            if nonres:
                s, e, mo, cu = struct.unpack_from('<QQHH', a, 0x10)
                al, ds, ins = struct.unpack_from('<QQQ', a, 0x28)
                print(head + ' NONRES vcn %d-%d alloc %d size %d init %d runs %s' % (s, e, al, ds, ins, a[mo:].hex()[:60]))
            else:
                vl, vo, idx = struct.unpack_from('<IHB', a, 0x10)
                val = a[vo:vo + vl]
                print(head + ' RES indexed %d value(%d) %s' % (idx, vl, val.hex()))
            p += ln


main()
