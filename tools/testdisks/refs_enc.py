"""refs_enc.py <GH.OS.T manifest> < forefst manifest: the forefst manifest with each file GH.OS.T
reports as encrypted (EFS: forefst gives its ciphertext) written the same way, so only its name
and size are compared."""
import sys

enc = set()
for line in open(sys.argv[1], encoding='utf-8'):
    f = line.rstrip('\n').split('\t')
    if len(f) == 3 and f[2] == 'encrypted':
        enc.add((f[0], f[1]))
for line in sys.stdin:
    f = line.rstrip('\n').split('\t')
    if len(f) == 3 and (f[0], f[1]) in enc:
        f[2] = 'encrypted'
    print('\t'.join(f))
