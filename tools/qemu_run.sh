#!/usr/bin/env bash
# Boot novax.iso in QEMU, serial multiplexed into the terminal.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ISO="$ROOT/build/novax.iso"
[ -f "$ISO" ] || { echo "run tools/mkiso.sh first" >&2; exit 1; }

[ -f "$ROOT/build/disk.img" ] || "$ROOT/tools/mkfs.sh" --image "$ROOT/build/disk.img"

exec qemu-system-x86_64 \
    -M q35 \
    -smp 2 \
    -m 512M \
    -nographic \
    -no-reboot \
    -no-shutdown \
    -boot d \
    -cdrom "$ISO" \
    -drive "file=$ROOT/build/disk.img,format=raw,if=none,id=disk0" \
    -device virtio-blk-pci,drive=disk0,disable-modern=on \
    -netdev user,id=n0 \
    -device virtio-net-pci,netdev=n0,disable-modern=on \
    "$@"