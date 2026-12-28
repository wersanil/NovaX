# NXFS v1 — NovaX Filesystem

NXFS is a small read/write filesystem for NovaX 0.3.0. It is intentionally
simple: fixed-size inodes, direct plus single-indirect data blocks, a
bitmap, and 64-byte directory entries. All integers are little-endian.
Block size is 4096 bytes.

The format is implemented twice: `tools/mkfs.py` creates images and the
ring-3 `vfs` server reads and writes them. `docs/STORAGE.md` describes the
IPC protocols that carry file operations.

## Layout

| Block(s) | Contents |
|----------|----------|
| 0 | Superblock |
| 1..1+`inode_table_blocks` | Inode table (256 × 128 B = 8 blocks) |
| `bitmap_start` | Data-block bitmap (1 block, 32768 data blocks max) |
| `data_start`.. | File and directory data blocks |

## Superblock (block 0)

| Offset | Type | Field |
|--------|------|-------|
| 0 | u32 | magic `0x4E584653` (`"NXFS"`) |
| 4 | u32 | version = 1 |
| 8 | u32 | block_size = 4096 |
| 12 | u32 | total_blocks |
| 16 | u32 | inode_count (256) |
| 20 | u32 | inode_table_start |
| 24 | u32 | inode_table_blocks |
| 28 | u32 | bitmap_start |
| 32 | u32 | bitmap_blocks |
| 36 | u32 | data_start |
| 40 | u32 | root_inode |

The VFS rejects a mount when the magic/version/block size are wrong or
when any table/bitmap/data range lies outside `total_blocks`.

## Inode (128 bytes)

| Offset | Type | Field |
|--------|------|-------|
| 0 | u16 | mode: 0 free, 1 file, 2 directory |
| 2 | u16 | links |
| 4 | u32 | size in bytes |
| 8 | u32[10] | direct block numbers |
| 48 | u32 | single-indirect block number (0 = none) |
| 52..127 | — | reserved |

A single-indirect block holds 1024 u32 block numbers. The maximum file
size is therefore `10 * 4096 + 1024 * 4096 = 4 MiB + 40 KiB`. A directory's
`size` is the length of its entry area (`4096` for one block).

## Directory entry (64 bytes)

| Offset | Type | Field |
|--------|------|-------|
| 0 | u32 | child inode (0 = empty slot) |
| 4 | u8 | type (1 file, 2 directory) |
| 5 | u8 | name length |
| 6 | u16 | reserved |
| 8 | u8[56] | name (not NUL-terminated) |

Names are matched by length and bytes. Directories are not allowed to
contain `.`/`..` entries; paths are resolved from the root inode.

## Data-block bitmap

One bit per data block, indexed by `block - data_start`. A set bit means
the block is allocated. The bitmap covers the first 32768 data blocks
(128 MiB with 4 KiB blocks).

## `tools/mkfs.py`

`tools/mkfs.py` builds a fresh 8 MiB image containing:

- `/readme.txt` — `NovaX NXFS v1`
- `/bin/hello` — the userspace `hello.elf`
- `/bin/crash` — the userspace `crash.elf`

`/data` is created at runtime by the shell test via `MKDIR`.

```bash
./tools/mkfs.sh --image build/disk.img --fresh
```

The script reads `build/user/hello.elf` and `build/user/crash.elf`, which
`kernel/heart/build.rs` copies after compiling the userspace programs.

## Limits and durability

- 256 inodes; 64 entries per directory block; VFS supports up to 16
  directory blocks (1024 entries) but allocates only the initial block.
- One mounted NXFS instance per VFS process.
- No journaling: a power loss during a write can leave the filesystem
  inconsistent. `sync` sends a virtio-blk `FLUSH` to the device.
- The VFS writes data blocks before updating the inode; it does not
  implement ordered metadata logging.
