#!/usr/bin/env bash
# NovaX v0.2 integration check: capability lifecycle + notifications.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SER="$ROOT/build/v02-serial.sock"
SER_LOG="$ROOT/build/v02-serial.log"
QEMU_LOG="$ROOT/build/v02-qemu.log"

cargo build --release -p novax_heart
"$ROOT/tools/mkiso.sh"
[ -f "$ROOT/build/disk.img" ] || "$ROOT/tools/mkfs.sh" --image "$ROOT/build/disk.img"

rm -f "$SER" "$SER_LOG" "$QEMU_LOG"

qemu-system-x86_64 \
    -M q35 \
    -smp 2 \
    -m 512M \
    -display none \
    -serial "unix:$SER,server,nowait" \
    -monitor none \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    -no-reboot \
    -boot d \
    -cdrom "$ROOT/build/novax.iso" \
    -drive "file=$ROOT/build/disk.img,format=raw,if=none,id=disk0" \
    -device virtio-blk-pci,drive=disk0,disable-modern=on \
    >"$QEMU_LOG" 2>&1 &
QPID=$!

cleanup() {
    kill "$QPID" 2>/dev/null || true
    wait "$QPID" 2>/dev/null || true
}
trap cleanup EXIT

python3 "$ROOT/tools/v02_check.py" "$SER" "$SER_LOG"
