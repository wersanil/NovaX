#!/usr/bin/env python3
"""Create a NovaX NXFS v1 disk image.

Layout (little-endian, 4 KiB blocks):
  block 0            superblock
  blocks 1..8        inode table (256 * 128 bytes)
  block 9            data-block bitmap
  blocks 10..        data blocks

The image contains /readme.txt, /bin and /bin/hello. `/bin/hello` is the
userspace `hello.elf` produced by `kernel/heart/build.rs` (build/user/).
"""

import argparse
import os
import struct
import sys

BLOCK = 4096
MAGIC = 0x4E584653  # "NXFS"
VERSION = 1
INODE_COUNT = 256
INODE_SIZE = 128
INODE_TABLE_START = 1
INODE_TABLE_BLOCKS = (INODE_COUNT * INODE_SIZE + BLOCK - 1) // BLOCK
BITMAP_START = INODE_TABLE_START + INODE_TABLE_BLOCKS
BITMAP_BLOCKS = 1
DATA_START = BITMAP_START + BITMAP_BLOCKS
ROOT_INODE = 1
MODE_FREE = 0
MODE_FILE = 1
MODE_DIR = 2
DIRENT_SIZE = 64
DIRENT_NAME_MAX = 56
DIRECT_BLOCKS = 10
INDIRECT_ENTRIES = BLOCK // 4


class Image:
    def __init__(self, size_bytes: int):
        if size_bytes % BLOCK:
            raise SystemExit("image size must be a multiple of 4096")
        self.data = bytearray(size_bytes)
        self.total_blocks = size_bytes // BLOCK
        if self.total_blocks <= DATA_START + 8:
            raise SystemExit("image is too small")
        self.inodes = [bytearray(INODE_SIZE) for _ in range(INODE_COUNT)]
        self.bitmap = bytearray(BLOCK)

    def block_off(self, block: int) -> int:
        return block * BLOCK

    def alloc_block(self) -> int:
        for idx in range(self.total_blocks - DATA_START):
            byte = idx // 8
            bit = 1 << (idx % 8)
            if not (self.bitmap[byte] & bit):
                self.bitmap[byte] |= bit
                return DATA_START + idx
        raise SystemExit("out of data blocks")

    def free_block(self, block: int) -> None:
        if block < DATA_START:
            return
        idx = block - DATA_START
        self.bitmap[idx // 8] &= ~(1 << (idx % 8))

    def set_inode(self, idx: int, mode: int, size: int, direct, indirect=0, links=1) -> None:
        if len(direct) > DIRECT_BLOCKS:
            raise SystemExit("too many direct blocks")
        raw = bytearray(INODE_SIZE)
        struct.pack_into("<HHI", raw, 0, mode, links, size)
        for i, block in enumerate(direct):
            struct.pack_into("<I", raw, 8 + i * 4, block)
        struct.pack_into("<I", raw, 8 + DIRECT_BLOCKS * 4, indirect)
        self.inodes[idx] = raw

    def alloc_inode(self, mode: int, size: int, direct, indirect=0) -> int:
        for idx in range(1, INODE_COUNT):
            if struct.unpack_from("<H", self.inodes[idx], 0)[0] == MODE_FREE:
                self.set_inode(idx, mode, size, direct, indirect)
                return idx
        raise SystemExit("out of inodes")

    def write_file(self, data: bytes) -> int:
        chunks = [data[i : i + BLOCK] for i in range(0, len(data), BLOCK)]
        if not chunks:
            chunks = [b""]
        direct = []
        indirect = 0
        if len(chunks) > DIRECT_BLOCKS + INDIRECT_ENTRIES:
            raise SystemExit("file too large for NXFS v1")
        for i, chunk in enumerate(chunks):
            block = self.alloc_block()
            payload = chunk + bytes(BLOCK - len(chunk))
            self.data[self.block_off(block) : self.block_off(block) + BLOCK] = payload
            if i < DIRECT_BLOCKS:
                direct.append(block)
            else:
                if indirect == 0:
                    indirect = self.alloc_block()
                    self.data[self.block_off(indirect) : self.block_off(indirect) + BLOCK] = bytes(BLOCK)
                struct.pack_into("<I", self.data, self.block_off(indirect) + (i - DIRECT_BLOCKS) * 4, block)
        return self.alloc_inode(MODE_FILE, len(data), direct, indirect)

    def make_dir(self) -> int:
        block = self.alloc_block()
        self.data[self.block_off(block) : self.block_off(block) + BLOCK] = bytes(BLOCK)
        return self.alloc_inode(MODE_DIR, BLOCK, [block])

    def add_entry(self, dir_inode: int, name: bytes, child_inode: int, kind: int) -> None:
        if len(name) > DIRENT_NAME_MAX:
            raise SystemExit("directory name too long")
        inode = self.inodes[dir_inode]
        size = struct.unpack_from("<I", inode, 4)[0]
        if size == 0:
            size = BLOCK
        for slot in range(size // DIRENT_SIZE):
            block = self.dir_block(dir_inode, slot)
            off = self.block_off(block) + (slot % (BLOCK // DIRENT_SIZE)) * DIRENT_SIZE
            if struct.unpack_from("<I", self.data, off)[0] == 0:
                raw = bytearray(DIRENT_SIZE)
                struct.pack_into("<IBBH", raw, 0, child_inode, kind, len(name), 0)
                raw[8 : 8 + len(name)] = name
                self.data[off : off + DIRENT_SIZE] = raw
                return
        raise SystemExit("directory is full")

    def dir_block(self, dir_inode: int, slot: int) -> int:
        inode = self.inodes[dir_inode]
        block_index = slot // (BLOCK // DIRENT_SIZE)
        if block_index >= DIRECT_BLOCKS:
            raise SystemExit("directory too large")
        block = struct.unpack_from("<I", inode, 8 + block_index * 4)[0]
        if block == 0:
            raise SystemExit("directory has no data block")
        return block

    def finish(self) -> None:
        struct.pack_into(
            "<IIIIIIIIIII",
            self.data,
            0,
            MAGIC,
            VERSION,
            BLOCK,
            self.total_blocks,
            INODE_COUNT,
            INODE_TABLE_START,
            INODE_TABLE_BLOCKS,
            BITMAP_START,
            BITMAP_BLOCKS,
            DATA_START,
            ROOT_INODE,
        )
        for idx, inode in enumerate(self.inodes):
            off = self.block_off(INODE_TABLE_START) + idx * INODE_SIZE
            self.data[off : off + INODE_SIZE] = inode
        off = self.block_off(BITMAP_START)
        self.data[off : off + BLOCK] = self.bitmap


def build(size_mib: int, hello: bytes, crash: bytes) -> Image:
    img = Image(size_mib * 1024 * 1024)
    root = img.make_dir()
    assert root == ROOT_INODE
    readme = img.write_file(b"NovaX NXFS v1\n")
    img.add_entry(root, b"readme.txt", readme, MODE_FILE)
    bindir = img.make_dir()
    img.add_entry(root, b"bin", bindir, MODE_DIR)
    hello_inode = img.write_file(hello)
    img.add_entry(bindir, b"hello", hello_inode, MODE_FILE)
    crash_inode = img.write_file(crash)
    img.add_entry(bindir, b"crash", crash_inode, MODE_FILE)
    img.finish()
    return img


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--image", required=True)
    parser.add_argument("--size-mib", type=int, default=8)
    parser.add_argument("--hello", default="build/user/hello.elf")
    parser.add_argument("--crash", default="build/user/crash.elf")
    parser.add_argument("--fresh", action="store_true")
    args = parser.parse_args()

    if os.path.exists(args.image) and not args.fresh:
        print(f"mkfs: {args.image} already exists (use --fresh to recreate)")
        return 0
    for path in (args.hello, args.crash):
        if not os.path.exists(path):
            raise SystemExit(f"missing {path}; build the kernel first")
    hello = open(args.hello, "rb").read()
    crash = open(args.crash, "rb").read()
    img = build(args.size_mib, hello, crash)
    with open(args.image, "wb") as f:
        f.write(img.data)
    print(
        f"mkfs: {args.image} ({args.size_mib} MiB, "
        f"hello {len(hello)} bytes, crash {len(crash)} bytes)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
