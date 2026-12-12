#!/bin/bash
# Cross-checks GH.OS.T's ReFS reader against forefst (an independent ReFS reader) on the ReFS
# test-disk corpus (zenodo.org/records/24747110, CC BY 4.0): disks Windows formatted and used,
# ReFS 3.4 to 3.14. Run in WSL with the corpus extracted (sparse) under $REFS and forefst
# cloned at $FOREFST:
#
#   zstd -dc refs-main.tar.zst | tar -xSf -        (in $REFS; also refs-secondary*.tar.zst)
#   git clone https://github.com/xbqt/forefst $(dirname $FOREFST)
#   refs-test.sh [image.raw ...]                   (default: every image under $REFS)
#
# For each image: every file's size and CRC32 (forefst's from `forefst extract`, cached next to
# the corpus in oracle/) and every entry's modified time must match.
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
FSTEST="$ROOT/tools/fstest/target/release/fstest.exe"
REFS=${REFS:-/root/refs}
export FOREFST=${FOREFST:-/root/forefst/forefst.py}
export WSLENV=GHOST_OFFSET
mkdir -p "$REFS/oracle"
fail=0
IMAGES=${*:-$(find "$REFS" -name '*.raw' | sort)}
for img in $IMAGES; do
  n=$(basename "$img" .raw)
  if ! export GHOST_OFFSET=$(python3 "$ROOT/tools/testdisks/refs_part.py" "$img" 2>/dev/null); then
    echo "== $n: not ReFS, skipped"; continue
  fi
  o="$REFS/oracle/$n.txt"
  [ -s "$o" ] || python3 "$ROOT/tools/testdisks/refs_oracle.py" "$img" "$o" > /dev/null
  w=$(wslpath -w "$img")
  info=$("$FSTEST" "$w" info 2>&1 | tr -d '\r')
  echo "== $n: $info"
  "$FSTEST" "$w" manifest 2>&1 | tr -d '\r' | sort > "$REFS/ghost.txt"
  "$FSTEST" "$w" times 2>&1 | tr -d '\r' | sort > "$REFS/ghost-times.txt"
  # files forefst itself couldn't extract can't be compared
  # EFS-encrypted files: forefst gives their ciphertext, GH.OS.T says "encrypted" (only the
  # owner's Windows account can decrypt them); the same name and size is what can be compared
  grep -v 'forefst-failed$' "$o" | python3 "$ROOT/tools/testdisks/refs_enc.py" "$REFS/ghost.txt" > "$REFS/ref.txt"
  encrypted=$(grep -c 'encrypted$' "$REFS/ref.txt")
  skipped=$(grep -c 'forefst-failed$' "$o")
  grep -v -F -f <(grep 'forefst-failed$' "$o" | cut -f1 | sed 's/$/\t/') "$REFS/ghost.txt" > "$REFS/ghost-cmp.txt"
  if diff "$REFS/ref.txt" "$REFS/ghost-cmp.txt" > "$REFS/diff.txt"; then
    note=""; [ "$skipped" -gt 0 ] && note=", $skipped that forefst could not extract left out"
    [ "$encrypted" -gt 0 ] && note="$note, $encrypted encrypted (EFS) compared by size"
    echo "   same files and contents ($(wc -l < "$REFS/ref.txt") entries$note)"
  else
    echo "   DIFFERENT ($(grep -c '^[<>]' "$REFS/diff.txt") lines):"; head -10 "$REFS/diff.txt" | sed 's/^/     /'; fail=1
  fi
  if diff "$o.times" "$REFS/ghost-times.txt" > "$REFS/diff.txt"; then
    echo "   same modified times"
  else
    echo "   TIMES DIFFER ($(grep -c '^[<>]' "$REFS/diff.txt") lines):"; head -6 "$REFS/diff.txt" | sed 's/^/     /'; fail=1
  fi
done
[ $fail -eq 0 ] && echo "== ReFS: PASSED" || { echo "== ReFS: FAILED"; exit 1; }
