#!/usr/bin/env bash
# NovaX 0.3.0 integration check: NXFS VFS, run-from-file, persistence.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ISO="$ROOT/build/novax.iso"
DISK="$ROOT/build/v03-disk.img"

cargo build --release -p novax_heart
"$ROOT/tools/mkiso.sh"
"$ROOT/tools/mkfs.sh" --image "$DISK" --fresh

run_phase() {
    local phase="$1"
    local ser="$ROOT/build/v03-serial-$phase.sock"
    local ser_log="$ROOT/build/v03-serial-$phase.log"
    local qemu_log="$ROOT/build/v03-qemu-$phase.log"
    rm -f "$ser" "$ser_log" "$qemu_log"

    qemu-system-x86_64 \
        -M q35 \
        -smp 2 \
        -m 512M \
        -display none \
        -serial "unix:$ser,server,nowait" \
        -monitor none \
        -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
        -no-reboot \
        -boot d \
        -cdrom "$ISO" \
        -drive "file=$DISK,format=raw,if=none,id=disk0" \
        -device virtio-blk-pci,drive=disk0,disable-modern=on \
        >"$qemu_log" 2>&1 &
    local qpid=$!

    local rc=0
    python3 "$ROOT/tools/v03_check.py" "$phase" "$ser" "$ser_log" || rc=$?

    kill "$qpid" 2>/dev/null || true
    wait "$qpid" 2>/dev/null || true
    return "$rc"
}

run_phase 1
sleep 1
run_phase 2
echo "V03 TEST PASSED (VFS + run-from-file + persistence)"
