#!/bin/bash
# Checks the FAT filesystems GH.OS.T wrote to (boot image + test disk partition 1) with Linux fsck.
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
check() { # image partition-number
  local start=$(sgdisk -i "$2" "$1" | awk '/First sector/ {print $3}')
  local end=$(sgdisk -i "$2" "$1" | awk '/Last sector/ {print $3}')
  local loop=$(losetup -f --show -r -o $((start * 512)) --sizelimit $(((end - start + 1) * 512)) "$1")
  echo "== $(basename "$1") partition $2"
  fsck.fat -n ${VERBOSE:+-v} "$loop" | grep -v "^Checking|^Reclaiming|^Starting|^Leaving" | tail -${LINES_SHOWN:-12}
  losetup -d "$loop"
}
check "$ROOT/build/ghost-boot.img" 1
check "$ROOT/build/testdisk.img" 1
