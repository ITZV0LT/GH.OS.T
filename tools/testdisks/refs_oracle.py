"""refs_oracle.py <image> <out>: what forefst (github.com/xbqt/forefst, an independent ReFS reader)
sees on a ReFS image, in `fstest manifest`'s format: path<TAB>size<TAB>crc32, folders as
path/<TAB>-<TAB>-, plus a second file <out>.times with path<TAB>modified (Unix seconds).

Needs FOREFST=/path/to/forefst.py. Each file's bytes come from `forefst extract` (one run per
file, so a big volume takes a while)."""
import calendar, json, os, subprocess, sys, tempfile, time, zlib

forefst = os.environ.get('FOREFST', '/root/forefst/forefst.py')
img, out = sys.argv[1], sys.argv[2]
tmp = tempfile.mktemp(suffix='.jsonl')
subprocess.run(['python3', forefst, img, 'files', '--jsonl', tmp, '-q'], check=True, capture_output=True)
rows = [json.loads(l) for l in open(tmp)]
os.unlink(tmp)


def unix(t):
    # 2026-05-16T16:55:20.9805996Z
    if not t:
        return 0
    return calendar.timegm(time.strptime(t[:19], '%Y-%m-%dT%H:%M:%S'))


lines, times, failed = [], [], 0
for r in rows:
    p = '/' + r['FullPath']
    times.append(f"{p}\t{unix(r['Modified'])}")
    if r['IsDirectory']:
        lines.append(f'{p}/\t-\t-')
        continue
    if r['FileSize'] == 0:
        lines.append(f'{p}\t0\t{0:08x}')
        continue
    x = subprocess.run(['python3', forefst, img, 'extract', p], capture_output=True)
    if x.returncode not in (0, 2) or len(x.stdout) != r['FileSize']:
        failed += 1
        lines.append(f"{p}\t{r['FileSize']}\tforefst-failed")
        continue
    lines.append(f'{p}\t{len(x.stdout)}\t{zlib.crc32(x.stdout) & 0xffffffff:08x}')
open(out, 'w').write('\n'.join(sorted(lines)) + '\n')
open(out + '.times', 'w').write('\n'.join(sorted(times)) + '\n')
print(f'{img}: {len(rows)} entries, {failed} forefst could not extract')
