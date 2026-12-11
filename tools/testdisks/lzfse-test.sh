#!/bin/bash
# Checks GH.OS.T's LZFSE and LZVN decoders against Apple's open-source reference encoder, and its
# reading of macOS-compressed files (decmpfs) built from them (run in WSL; needs gcc, git, python3).
#   1. A corpus of files (text, binary, random, zeros, sizes around the encoder's thresholds)
#      goes through the reference LZFSE encoder and the LZVN one; GH.OS.T must unpack each
#      exactly.
#   2. decmpfs files of every method GH.OS.T reads (zlib, LZVN, LZFSE, stored, all zeros; in
#      the attribute or in the resource fork, including pieces kept uncompressed) must read back
#      exactly, whole and in random ranges.
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FSTEST="$ROOT/tools/fstest/target/release/fstest.exe"
WORK=/tmp/ghost-lzfse
WWORK=/mnt/c/Users/royce/AppData/Local/Temp/ghost-lzfse
mkdir -p "$WORK" "$WWORK"
fail=0
export FSTEST
win() { wslpath -w "$1"; }

# Apple's reference code (github.com/lzfse/lzfse), with a front end for its LZVN encoder
if [ ! -x "$WORK/ref" ]; then
  [ -d "$WORK/src" ] || git clone -q --depth 1 https://github.com/lzfse/lzfse "$WORK/src"
  cat > "$WORK/ref.c" <<'EOF'
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "lzfse.h"
#include "lzfse_internal.h"
/* ref lzfse|lzvn <in> <out>: compress a file with the reference encoders */
int main(int argc, char **argv) {
  FILE *f = fopen(argv[2], "rb"); fseek(f, 0, SEEK_END); long n = ftell(f); rewind(f);
  unsigned char *src = malloc(n + 1), *dst = malloc(n * 2 + 4096);
  if (fread(src, 1, n, f) != (size_t)n) return 1;
  fclose(f);
  size_t out;
  if (!strcmp(argv[1], "lzvn")) {
    void *work = malloc(lzvn_encode_scratch_size());
    out = lzvn_encode_buffer(dst, n * 2 + 4096, src, n, work);
  } else {
    void *work = malloc(lzfse_encode_scratch_size());
    out = lzfse_encode_buffer(dst, n * 2 + 4096, src, n, work);
  }
  if (out == 0 && n > 0) return 2;
  f = fopen(argv[3], "wb"); fwrite(dst, 1, out, f); fclose(f);
  return 0;
}
EOF
  gcc -O2 -I"$WORK/src/src" -o "$WORK/ref" "$WORK/ref.c" $(ls "$WORK"/src/src/lzfse_*.c "$WORK"/src/src/lzvn_*.c | grep -v lzfse_main) || exit 1
fi

echo "== LZFSE and LZVN streams"
rm -rf "$WORK/corpus"; mkdir -p "$WORK/corpus"
C=$WORK/corpus
seq 1 300000 > "$C/numbers.txt"
head -c 1 /dev/urandom > "$C/one-byte"
: > "$C/empty"
for n in 100 4095 4096 4097 20000 65536 70000 1000000; do head -c $n /dev/urandom > "$C/random-$n"; done
for n in 4095 4097 65536 5000000; do head -c $n /dev/zero > "$C/zeros-$n"; done
cp /usr/bin/bash "$C/bash.bin"
cp /usr/bin/python3 "$C/python3.bin" 2>/dev/null || cp "$(readlink -f /usr/bin/python3)" "$C/python3.bin"
python3 -c "
import random
random.seed(7)
words = open('/usr/share/dict/words').read().split() if __import__('os').path.exists('/usr/share/dict/words') else ['alpha','beta','gamma','delta','ghost','apple','file','system']
open('$C/prose.txt','w').write(' '.join(random.choice(words) for _ in range(800000)))
# long-distance repeats (LZVN's 16-bit distances) and short ones mixed with noise
b = bytearray()
blk = bytes(random.getrandbits(8) for _ in range(30000))
for i in range(40):
    b += blk[random.randrange(0, 20000):][:random.randrange(100, 9000)] + bytes(random.getrandbits(8) for _ in range(random.randrange(0, 300)))
open('$C/far-repeats.bin','wb').write(bytes(b))
"
for f in "$C"/*; do
  name=$(basename "$f")
  for kind in lzfse lzvn; do
    "$WORK/ref" $kind "$f" "$WWORK/$name.$kind" || { echo "  $name: the reference $kind encoder failed"; continue; }
    if [ $kind = lzfse ]; then
      "$FSTEST" "$(win "$WWORK/$name.$kind")" unlzfse "$(win "$WWORK/$name.out")" > "$WORK/err.txt" 2>&1
    else
      "$FSTEST" "$(win "$WWORK/$name.$kind")" unlzvn "$(win "$WWORK/$name.out")" "$(stat -c %s "$f")" > "$WORK/err.txt" 2>&1
    fi
    if cmp -s "$f" "$WWORK/$name.out"; then ok="ok"; else ok="DIFFERENT ($(tr -d '\r' < "$WORK/err.txt"))"; fail=1; fi
    printf '  %-18s %-5s %9d -> %9d bytes  %s\n' "$name" $kind "$(stat -c %s "$f")" "$(stat -c %s "$WWORK/$name.$kind")" "$ok"
  done
done

echo "== macOS-compressed files (decmpfs)"
python3 - "$WORK" "$WWORK" <<'EOF'
import os, random, struct, subprocess, sys, zlib
work, wwork = sys.argv[1], sys.argv[2]
ref = f'{work}/ref'
def enc(kind, data):
    open(f'{work}/piece', 'wb').write(data)
    subprocess.run([ref, kind, f'{work}/piece', f'{work}/piece.out'], check=True)
    return open(f'{work}/piece.out', 'rb').read()
def piece(method, data, raw=False):
    if method in (3, 4): return b'\xff' + data if raw else zlib.compress(data)
    if method in (7, 8): return b'\x06' + data if raw else enc('lzvn', data)
    if method in (11, 12): return b'\xff' + data if raw else enc('lzfse', data)
    if method == 10: return b'\xcc' + data
def header(method, size, inline=b''):
    return b'fpmc' + struct.pack('<IQ', method, size) + inline
def rsrc(method, chunks):
    if method == 4:
        # resource fork header, then (at its data offset) length, count and (offset, length)
        table = b''
        body = b''
        start = 4 + 8 * len(chunks)
        for c in chunks:
            table += struct.pack('<II', start + len(body), len(c))
            body += c
        data = struct.pack('<I', len(chunks)) + table + body
        return struct.pack('>IIII', 0x100, 0x100 + 4 + len(data), len(data) + 4, 0x32) + bytes(0x100 - 16) + struct.pack('>I', len(data)) + data + bytes(50)
    offs = [4 * (len(chunks) + 1)]
    for c in chunks:
        offs.append(offs[-1] + len(c))
    return struct.pack(f'<{len(offs)}I', *offs) + b''.join(chunks)
random.seed(3)
text = ''.join(f'line {i} of a compressed file\n' for i in range(40000)).encode()
cases = []
for method in (3, 7, 11):
    for name, data in (('small text', text[:3000]), ('small random', os.urandom(2000))):
        cases.append((f'{method} inline, {name}', header(method, len(data), piece(method, data)), None, data))
    cases.append((f'{method} inline, stored', header(method, 500, piece(method, text[:500], raw=True)), None, text[:500]))
for method in (4, 8, 10, 12):
    for name, data in (('text', text), ('one piece', text[:1000]), ('exact pieces', text[:131072]), ('random', os.urandom(200000))):
        chunks = [data[i:i + 65536] for i in range(0, len(data), 65536)]
        # every third piece kept uncompressed, as macOS does when compressing doesn't help
        ps = [piece(method, c, raw=(i % 3 == 2)) for i, c in enumerate(chunks)]
        cases.append((f'{method} resource fork, {name}', header(method, len(data)), rsrc(method, ps), data))
cases.append(('1 inline, stored', header(1, 300, text[:300]), None, text[:300]))
cases.append(('5 all zeros', header(5, 100000, struct.pack('<III', 1, 0, 0)), None, bytes(100000)))
win = lambda p: subprocess.run(['wslpath', '-w', p], capture_output=True, text=True).stdout.strip()
fstest = os.environ.get('FSTEST')
bad = 0
for name, h, r, data in cases:
    open(f'{wwork}/h', 'wb').write(h)
    if r is not None:
        open(f'{wwork}/r', 'wb').write(r)
    rarg = win(f'{wwork}/r') if r is not None else '-'
    results = []
    ranges = [(0, len(data) + 10)] + [(random.randrange(0, max(1, len(data))), random.randrange(1, 150000)) for _ in range(4)]
    for off, n in ranges:
        p = subprocess.run([fstest, win(f'{wwork}/h'), 'decmpfs', rarg, win(f'{wwork}/out'), str(off), str(n)], capture_output=True, text=True)
        got = open(f'{wwork}/out', 'rb').read() if p.returncode == 0 else None
        results.append(got == data[off:off + n])
        if got != data[off:off + n] and p.returncode != 0:
            results[-1] = p.stderr.strip()
    ok = all(x is True for x in results)
    bad += not ok
    print(f'  {name:36} {len(data):7} bytes  {"ok (whole and 4 ranges)" if ok else "WRONG " + str(results)}')
sys.exit(1 if bad else 0)
EOF
[ $? -eq 0 ] || fail=1
rm -rf "$WWORK"
[ $fail -eq 0 ] && echo "== LZFSE/LZVN: PASSED" || { echo "== LZFSE/LZVN: FAILED"; exit 1; }
