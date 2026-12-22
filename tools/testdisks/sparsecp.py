"""Copy a disk image without its empty parts: only the 1 MiB blocks with data travel.

    python sparsecp.py send disk.img | wsl -u root -- python3 .../sparsecp.py recv /dev/shm/x
    python sparsecp.py send a.img | python sparsecp.py recv b.img

Reading a mostly empty image from D: inside WSL goes through its file bridge, zeros and all;
Windows reads the holes of a sparse file from memory. (`recv` leaves holes where nothing came;
on Windows, mark the target sparse first: fsutil sparse setflag.)
"""
import struct
import sys

B = 1 << 20
if sys.argv[1] == "send":
    out = sys.stdout.buffer
    with open(sys.argv[2], "rb") as f:
        size = f.seek(0, 2)
        f.seek(0)
        out.write(struct.pack("<Q", size))
        off, zero = 0, bytes(B)
        while d := f.read(B):
            if d != zero[: len(d)]:
                out.write(struct.pack("<QI", off, len(d)))
                out.write(d)
            off += len(d)
        out.write(struct.pack("<QI", 0, 0))
    out.flush()
else:
    src = sys.stdin.buffer
    with open(sys.argv[2], "r+b" if len(sys.argv) > 3 else "wb") as f:
        # (not truncate(): on Windows Python extends a file by writing zeros)
        f.seek(struct.unpack("<Q", src.read(8))[0] - 1)
        f.write(b"\0")
        while True:
            off, n = struct.unpack("<QI", src.read(12))
            if n == 0:
                break
            d = src.read(n)
            if len(d) != n:
                sys.exit("cut short")
            f.seek(off)
            f.write(d)
