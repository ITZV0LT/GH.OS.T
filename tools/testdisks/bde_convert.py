"""Re-encrypt a BitLocker test volume with another method, for testing.

    python3 bde_convert.py <in.raw> <plain.img> <password> <method> <out.raw> [internal] [suspend]

<plain.img> is the volume decrypted (by libbde). <method> is 0x8002..0x8005 (AES-CBC 128/256,
XTS-AES 128/256). The volume master key is found with <password>; a new full-volume key is made
and sealed with it, the metadata says the new method, and every encrypted sector is encrypted
again. The recovery-password protector is re-sealed under a new recovery password, printed on
the last line, so recovery keys can be tested too. The result must decrypt with libbde exactly
as the original did: that checks this script, and GH.OS.T's reading of XTS against libbde.

"internal" makes it look like an internal drive's volume (a -FVE-FS- boot sector) instead of a
BitLocker To Go stick; "suspend" adds the clear key Windows stores while BitLocker is suspended.
"""
import hashlib
import os
import struct
import sys

from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
from cryptography.hazmat.primitives.ciphers.aead import AESCCM

TOGO = bytes.fromhex('3bd66749292ed84a8399f6a339e3d001')


def entries(buf):
    out, off = [], 0
    while off + 8 <= len(buf):
        size, ty, vt, ver = struct.unpack_from('<HHHH', buf, off)
        if size < 8 or off + size > len(buf):
            break
        out.append([ty, vt, ver, bytearray(buf[off + 8:off + size])])
        off += size
    return out


def pack(es):
    return b''.join(struct.pack('<HHHH', 8 + len(d), ty, vt, ver) + bytes(d) for ty, vt, ver, d in es)


def stretch(start, salt):
    st = bytearray(88)
    st[32:64] = start
    st[64:80] = salt
    for i in range(0x100000):
        st[80:88] = struct.pack('<Q', i)
        st[:32] = hashlib.sha256(st).digest()
    return bytes(st[:32])


def ccm_open(key, data):
    nonce, mac, ct = data[:12], data[12:28], data[28:]
    return AESCCM(key, tag_length=16).decrypt(bytes(nonce), bytes(ct) + bytes(mac), None)


def ccm_seal(key, nonce, plain):
    out = AESCCM(key, tag_length=16).encrypt(bytes(nonce), plain, None)
    return bytes(nonce) + out[-16:] + out[:-16]


def key_entry(method, key):
    return struct.pack('<HHHHI', 12 + len(key), 0, 1, 1, method) + key


def main():
    src, plain, password, method, dst = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4], 0), sys.argv[5]
    flags = sys.argv[6:]
    raw = bytearray(open(src, 'rb').read())
    pt = open(plain, 'rb').read()
    bs = raw[:512]
    at = 0xB0 if bs[3:11] == b'-FVE-FS-' else 0x1B8
    assert at == 0xB0 or bs[0x1A8:0x1B8] == TOGO
    blocks = struct.unpack_from('<QQQ', bs, at)
    b0 = blocks[0]
    hdr = raw[b0:b0 + 64]
    msize = struct.unpack_from('<I', raw, b0 + 64)[0]
    meta = bytearray(raw[b0 + 64:b0 + 64 + msize])
    old_method = struct.unpack_from('<H', meta, 36)[0]
    enc_size = struct.unpack_from('<Q', hdr, 16)[0]
    hoff = struct.unpack_from('<Q', hdr, 56)[0]
    hsize = struct.unpack_from('<I', hdr, 28)[0] * 512
    es = entries(meta[48:])
    # the volume master key, from the password
    u = password.encode('utf-16-le')
    start = hashlib.sha256(hashlib.sha256(u).digest()).digest()
    vmk = None
    for e in es:
        if e[0] == 2 and e[1] == 8 and struct.unpack_from('<H', e[3], 26)[0] == 0x2000:
            props = entries(e[3][28:])
            salt = next(p[3][4:20] for p in props if p[1] == 3)
            k = stretch(start, bytes(salt))
            d = next(ccm_open(k, p[3]) for p in props if p[1] == 5)
            vmk = d[12:struct.unpack_from('<H', d, 0)[0]]
    assert vmk and len(vmk) == 32, 'password did not open the VMK'
    # a recovery password: 8 groups, each a multiple of 11
    groups = [int.from_bytes(os.urandom(2), 'little') for _ in range(8)]
    recovery = '-'.join('%06d' % (g * 11) for g in groups)
    rkey = b''.join(struct.pack('<H', g) for g in groups)
    rstart = hashlib.sha256(rkey).digest()
    counter = struct.unpack_from('<I', meta, 32)[0]
    for e in es:
        if e[0] == 2 and e[1] == 8 and struct.unpack_from('<H', e[3], 26)[0] == 0x0800:
            props = entries(e[3][28:])
            salt = next(p[3][4:20] for p in props if p[1] == 3)
            k = stretch(rstart, bytes(salt))
            for p in props:
                if p[1] == 5:
                    p[3] = bytearray(ccm_seal(k, p[3][:12], key_entry(0x2000, vmk)))
            e[3] = e[3][:28] + pack(props)
    # a new full-volume key
    klen = {0x8002: 16, 0x8003: 32, 0x8004: 32, 0x8005: 64}[method]
    fvek = os.urandom(klen)
    for e in es:
        if e[0] == 3 and e[1] == 5:
            e[3] = bytearray(ccm_seal(vmk, e[3][:12], key_entry(method, fvek)))
    if 'suspend' in flags:
        clear = os.urandom(32)
        props = [[0, 1, 1, bytearray(struct.pack('<I', 0x2000) + clear)],
                 [0, 5, 1, bytearray(ccm_seal(clear, os.urandom(12), key_entry(0x2000, vmk)))]]
        data = os.urandom(16) + bytes(8) + struct.pack('<HH', 0, 0x0000) + pack(props)
        es.insert(0, [2, 8, 1, bytearray(data)])
    body = pack(es)
    meta = bytearray(meta[:48]) + body
    struct.pack_into('<I', meta, 0, len(meta))
    struct.pack_into('<I', meta, 12, len(meta))
    struct.pack_into('<H', meta, 36, method)
    struct.pack_into('<I', meta, 32, counter)
    for b in blocks:
        raw[b + 64:b + 64 + 0x10000 - 64] = bytes(0x10000 - 64)
        raw[b + 64:b + 64 + len(meta)] = meta

    def place(off):
        if any(b and b <= off < b + 0x10000 for b in blocks):
            return None
        if off < hsize:
            return hoff + off
        if hsize and hoff <= off < hoff + hsize:
            return None
        return off if off < enc_size else None

    def encrypt(phys, sector):
        if method in (0x8004, 0x8005):
            tweak = struct.pack('<Q', phys // 512) + bytes(8)
            e = Cipher(algorithms.AES(fvek), modes.XTS(tweak)).encryptor()
        else:
            ivc = Cipher(algorithms.AES(fvek), modes.ECB()).encryptor()
            iv = ivc.update(struct.pack('<Q', phys) + bytes(8))
            e = Cipher(algorithms.AES(fvek), modes.CBC(iv)).encryptor()
        return e.update(sector) + e.finalize()

    for off in range(0, len(pt), 512):
        phys = place(off)
        if phys is None:
            continue
        raw[phys:phys + 512] = encrypt(phys, pt[off:off + 512])
    if 'internal' in flags:
        raw[3:11] = b'-FVE-FS-'
        raw[0xA0:0xB0] = TOGO
        struct.pack_into('<QQQ', raw, 0xB0, *blocks)
        raw[0x1A8:0x1D0] = bytes(0x28)
    open(dst, 'wb').write(raw)
    print('from 0x%04x to 0x%04x; recovery password:' % (old_method, method))
    print(recovery)


main()
