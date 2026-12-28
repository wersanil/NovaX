#!/usr/bin/env bash
# Create an NXFS v1 disk image (default: build/disk.img).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
exec python3 "$ROOT/tools/mkfs.py" "$@"
