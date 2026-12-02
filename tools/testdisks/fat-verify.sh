#!/bin/bash
# Verifies images after GH.OS.T wrote to them.
cd ${1:-/mnt/c/Users/royce/AppData/Local/Temp}
for i in f16 f12; do echo "== $i"; fsck.fat -n $i.img | tail -1; MTOOLS_SKIP_CHECK=1 mtype -i $i.img '::/Deep Folder/written by ghost.md' | head -1; done
