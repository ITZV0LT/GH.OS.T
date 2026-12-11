"""dmg2lzfse.py <in.dmg> <out.dmg>: re-pack a zlib (UDZO) .dmg as LZFSE (ULFO), each chunk
compressed with Apple's reference encoder (the lzfse command), for testing GH.OS.T's reader."""
import base64, re, struct, subprocess, sys, zlib

src = open(sys.argv[1], 'rb').read()
koly = src[-512:]
assert koly[:4] == b'koly'
data_off = struct.unpack_from('>Q', koly, 0x18)[0]
xml_off, xml_len = struct.unpack_from('>QQ', koly, 0xD8)
xml = src[xml_off:xml_off + xml_len].decode()

fork = bytearray()
kinds = {}


def repack(m):
    blob = base64.b64decode(re.sub(r'\s', '', m.group(1)))
    if blob[:4] != b'mish':
        return m.group(0)
    mish = bytearray(blob)
    base = struct.unpack_from('>Q', mish, 0x18)[0]
    struct.pack_into('>Q', mish, 0x18, 0)
    for k in range(struct.unpack_from('>I', mish, 0xC8)[0]):
        c = 0xCC + k * 40
        kind, _, sector, count, off, ln = struct.unpack_from('>IIQQQQ', mish, c)
        data = src[data_off + base + off:data_off + base + off + ln]
        if kind == 0x80000005:
            raw = zlib.decompress(data)
            data = subprocess.run(['lzfse', '-encode'], input=raw, capture_output=True, check=True).stdout
            kind = 0x80000007
        kinds[kind] = kinds.get(kind, 0) + 1
        struct.pack_into('>IIQQQQ', mish, c, kind, 0, sector, count, len(fork), len(data))
        fork.extend(data)
    return '<data>' + base64.b64encode(bytes(mish)).decode() + '</data>'


xml = re.sub(r'<data>(.*?)</data>', repack, xml, flags=re.S)
xb = xml.encode()
k = bytearray(koly)
struct.pack_into('>Q', k, 0x18, 0)
struct.pack_into('>Q', k, 0x20, len(fork))
struct.pack_into('>QQ', k, 0xD8, len(fork), len(xb))
open(sys.argv[2], 'wb').write(bytes(fork) + xb + bytes(k))
print('chunk types:', {hex(a): b for a, b in kinds.items()}, 'size', len(fork) + len(xb) + 512)
