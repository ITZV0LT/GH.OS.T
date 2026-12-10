"""List every file of an HFS+ or APFS image the way `fstest manifest` does, using libyal's
independent readers (pyfshfs, pyfsapfs): path<TAB>size<TAB>crc32, folders as path/<TAB>-<TAB>-.

    python3 yal_manifest.py hfsplus|apfs <image>
"""
import sys
import unicodedata
import zlib

# what GH.OS.T hides at the root of a Mac volume
HIDDEN = {'\0\0\0\0HFS+ Private Data', '␀␀␀␀HFS+ Private Data', '.HFS+ Private Directory Data\r', '.journal', '.journal_info_block'}


def walk(entry, base, out):
    for i in range(entry.number_of_sub_file_entries):
        e = entry.get_sub_file_entry(i)
        name = unicodedata.normalize('NFC', e.name)
        if base == '' and name in HIDDEN:
            continue
        p = f'{base}/{name}'
        if (e.file_mode or 0) & 0xF000 == 0x4000:
            out.append(f'{p}/\t-\t-')
            walk(e, p, out)
        elif (e.file_mode or 0) & 0xF000 == 0xA000:
            # a symlink's data is its target path (libyal won't read() it)
            data = (e.symbolic_link_target or '').encode('utf-8')
            out.append(f'{p}\t{len(data)}\t{zlib.crc32(data) & 0xffffffff:08x}')
        else:
            data = e.read() if e.size else b''
            out.append(f'{p}\t{len(data)}\t{zlib.crc32(data) & 0xffffffff:08x}')


def main():
    kind, image = sys.argv[1], sys.argv[2]
    out = []
    if kind == 'hfsplus':
        import pyfshfs
        v = pyfshfs.volume()
        v.open(image)
        walk(v.get_root_directory(), '', out)
    else:
        import pyfsapfs
        c = pyfsapfs.container()
        c.open(image)
        vols = [c.get_volume(i) for i in range(c.number_of_volumes)]
        for v in vols:
            # one volume: its files at the root; several: a folder per volume (as GH.OS.T shows)
            base = '' if len(vols) == 1 else f'/{v.name}'
            if base:
                out.append(f'{base}/\t-\t-')
            walk(v.get_root_directory(), base, out)
    for line in sorted(out):
        print(line)


main()
