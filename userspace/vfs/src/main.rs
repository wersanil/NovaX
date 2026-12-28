//! NovaX NXFS VFS server.
//!
//! Capabilities granted by the kernel (Phase 3 wiring; the supervisor
//! grants the same set later):
//!   cap 0 = Endpoint(blk_ep)  (CAP_WRITE)  - block device calls
//!   cap 1 = Endpoint(vfs_ep)  (CAP_READ)   - client requests
//!   cap 2 = Dma { 256 KiB }   (CAP_READ | CAP_WRITE) - block I/O buffer
//!
//! Requests are 64-byte `SYS_CALL` records. READ/WRITE attach the caller's
//! buffer as a `Shm` capability; the VFS maps it, copies through its own
//! DMA, and drops the capability. All metadata and the directory namespace
//! stay in ring 3.

#![no_std]
#![no_main]

#[path = "../../common/abi.rs"]
mod abi;
#[path = "../../common/blk_abi.rs"]
mod blk_abi;
#[path = "../../common/vfs_abi.rs"]
mod vfs_abi;

use abi::write;
use blk_abi::{BLK_OP_FLUSH, BLK_OP_INFO, BLK_OP_READ, BLK_OP_WRITE};
use vfs_abi::{
    VfsRequest, VFS_EBADREQ, VFS_EEXIST, VFS_EINVAL, VFS_EIO, VFS_EISDIR, VFS_EMFILE, VFS_ENOENT,
    VFS_ENOSPC, VFS_ENOTDIR, VFS_KIND_DIR, VFS_KIND_FILE, VFS_OK, VFS_OP_CLOSE, VFS_OP_MKDIR,
    VFS_OP_OPEN, VFS_OP_READ, VFS_OP_READDIR, VFS_OP_STAT, VFS_OP_SYNC, VFS_OP_UNLINK,
    VFS_OP_WRITE, VFS_O_CREAT, VFS_O_TRUNC, VFS_REPLY_LEN, VFS_REQUEST_LEN,
};

#[panic_handler]
fn on_panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

const CAP_BLK: u64 = 0;
const CAP_VFS: u64 = 1;
const CAP_DMA: u64 = 2;

const NXFS_MAGIC: u32 = 0x4E58_4653;
const BLOCK: u64 = 4096;
const SECTORS_PER_BLOCK: u32 = 8;
const INODE_SIZE: u64 = 128;
const DIRECT_BLOCKS: usize = 10;
const DIRENT_SIZE: usize = 64;
const DIRENT_NAME_MAX: usize = 56;
const MAX_HANDLES: usize = 64;
const MAX_DIR_BLOCKS: usize = 16;
const MODE_FREE: u16 = 0;
const MODE_FILE: u16 = 1;
const MODE_DIR: u16 = 2;

#[derive(Clone, Copy, Default)]
struct Superblock {
    total_blocks: u32,
    inode_count: u32,
    inode_table_start: u32,
    inode_table_blocks: u32,
    bitmap_start: u32,
    bitmap_blocks: u32,
    data_start: u32,
    root_inode: u32,
}

#[derive(Clone, Copy)]
struct Inode {
    mode: u16,
    size: u32,
    direct: [u32; DIRECT_BLOCKS],
    indirect: u32,
}

impl Inode {
    const fn empty() -> Self {
        Self {
            mode: MODE_FREE,
            size: 0,
            direct: [0; DIRECT_BLOCKS],
            indirect: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct Handle {
    used: bool,
    inode: u32,
    flags: u32,
    kind: u32,
}

impl Handle {
    const fn empty() -> Self {
        Self {
            used: false,
            inode: 0,
            flags: 0,
            kind: 0,
        }
    }
}

struct Vfs {
    dma_virt: u64,
    sb: Superblock,
    handles: [Handle; MAX_HANDLES],
}

fn rd_u8(ptr: u64) -> u8 {
    // SAFETY: `ptr` points into the VFS's own DMA or a mapped shared buffer.
    unsafe { core::ptr::read_unaligned(ptr as *const u8) }
}
fn rd_u16(ptr: u64) -> u16 {
    // SAFETY: same as `rd_u8`.
    unsafe { core::ptr::read_unaligned(ptr as *const u16) }
}
fn rd_u32(ptr: u64) -> u32 {
    // SAFETY: same as `rd_u8`.
    unsafe { core::ptr::read_unaligned(ptr as *const u32) }
}
fn wr_u8(ptr: u64, value: u8) {
    // SAFETY: same as `rd_u8`, but the mapping is writable.
    unsafe { core::ptr::write_unaligned(ptr as *mut u8, value) }
}
fn wr_u16(ptr: u64, value: u16) {
    // SAFETY: same as `wr_u8`.
    unsafe { core::ptr::write_unaligned(ptr as *mut u16, value) }
}
fn wr_u32(ptr: u64, value: u32) {
    // SAFETY: same as `wr_u8`.
    unsafe { core::ptr::write_unaligned(ptr as *mut u32, value) }
}
fn copy_bytes(dst: u64, src: u64, len: usize) {
    // SAFETY: both ranges are live user mappings for this call.
    unsafe { core::ptr::copy_nonoverlapping(src as *const u8, dst as *mut u8, len) }
}

fn split_parent(path: &[u8]) -> Option<(&[u8], &[u8])> {
    if path.len() < 2 || path[0] != b'/' {
        return None;
    }
    let mut end = path.len();
    while end > 1 && path[end - 1] == b'/' {
        end -= 1;
    }
    let name_start = path[..end].iter().rposition(|&b| b == b'/')? + 1;
    if name_start >= end {
        return None;
    }
    let parent = if name_start == 1 {
        &path[..1]
    } else {
        &path[..name_start - 1]
    };
    Some((parent, &path[name_start..end]))
}

impl Vfs {
    // --- Block device ------------------------------------------------------

    fn blk_call(&mut self, op: u32, lba: u64, count: u32, len: u32, data: bool) -> (i32, u32, u64) {
        let mut req = [0u8; blk_abi::BLK_REQUEST_LEN];
        blk_abi::encode_request(op, lba, count, len, &mut req);
        let mut reply = [0u8; blk_abi::BLK_REPLY_LEN];
        let rc = if data {
            let rights = if op == BLK_OP_READ {
                abi::CAP_READ | abi::CAP_WRITE
            } else {
                abi::CAP_READ
            };
            abi::call(CAP_BLK, CAP_DMA as u16, rights as u16, &req, &mut reply)
        } else {
            abi::call(CAP_BLK, abi::CAP_SLOT_NONE, 0, &req, &mut reply)
        };
        if rc == u64::MAX {
            return (VFS_EIO, 0, 0);
        }
        blk_abi::decode_reply(&reply)
    }

    fn read_block(&mut self, block: u32) -> bool {
        let (status, bytes, _) = self.blk_call(
            BLK_OP_READ,
            block as u64 * SECTORS_PER_BLOCK as u64,
            SECTORS_PER_BLOCK,
            BLOCK as u32,
            true,
        );
        status == 0 && bytes == BLOCK as u32
    }

    fn write_block(&mut self, block: u32) -> bool {
        let (status, bytes, _) = self.blk_call(
            BLK_OP_WRITE,
            block as u64 * SECTORS_PER_BLOCK as u64,
            SECTORS_PER_BLOCK,
            BLOCK as u32,
            true,
        );
        status == 0 && bytes == BLOCK as u32
    }

    fn flush(&mut self) -> bool {
        let (status, _, _) = self.blk_call(BLK_OP_FLUSH, 0, 0, 0, false);
        status == 0
    }

    fn zero_block(&mut self, block: u32) -> bool {
        // SAFETY: the DMA window is a writable mapping of at least one block.
        unsafe { core::ptr::write_bytes(self.dma_virt as *mut u8, 0, BLOCK as usize) };
        self.write_block(block)
    }

    // --- Inodes ------------------------------------------------------------

    fn read_inode(&mut self, idx: u32) -> Option<Inode> {
        if idx >= self.sb.inode_count {
            return None;
        }
        let byte = idx as u64 * INODE_SIZE;
        let block = self.sb.inode_table_start as u64 + byte / BLOCK;
        let off = byte % BLOCK;
        if !self.read_block(block as u32) {
            return None;
        }
        let base = self.dma_virt + off;
        let mut inode = Inode {
            mode: rd_u16(base),
            size: rd_u32(base + 4),
            direct: [0; DIRECT_BLOCKS],
            indirect: rd_u32(base + 8 + DIRECT_BLOCKS as u64 * 4),
        };
        for (i, slot) in inode.direct.iter_mut().enumerate() {
            *slot = rd_u32(base + 8 + i as u64 * 4);
        }
        Some(inode)
    }

    fn write_inode(&mut self, idx: u32, inode: &Inode) -> bool {
        if idx >= self.sb.inode_count {
            return false;
        }
        let byte = idx as u64 * INODE_SIZE;
        let block = self.sb.inode_table_start as u64 + byte / BLOCK;
        let off = byte % BLOCK;
        if !self.read_block(block as u32) {
            return false;
        }
        let base = self.dma_virt + off;
        wr_u16(base, inode.mode);
        wr_u16(base + 2, 1);
        wr_u32(base + 4, inode.size);
        for (i, &slot) in inode.direct.iter().enumerate() {
            wr_u32(base + 8 + i as u64 * 4, slot);
        }
        wr_u32(base + 8 + DIRECT_BLOCKS as u64 * 4, inode.indirect);
        self.write_block(block as u32)
    }

    fn alloc_inode(&mut self, mode: u16) -> Option<u32> {
        for idx in 1..self.sb.inode_count {
            let inode = self.read_inode(idx)?;
            if inode.mode != MODE_FREE {
                continue;
            }
            let mut new = Inode {
                mode,
                ..Inode::empty()
            };
            if mode == MODE_DIR {
                let block = self.alloc_block()?;
                if !self.zero_block(block) {
                    return None;
                }
                new.direct[0] = block;
                new.size = BLOCK as u32;
            }
            if !self.write_inode(idx, &new) {
                return None;
            }
            return Some(idx);
        }
        None
    }

    // --- Data blocks -------------------------------------------------------

    fn alloc_block(&mut self) -> Option<u32> {
        let data_blocks = self.sb.total_blocks.saturating_sub(self.sb.data_start);
        let bits = (self.sb.bitmap_blocks as u64) * BLOCK * 8;
        if data_blocks as u64 > bits {
            return None;
        }
        if !self.read_block(self.sb.bitmap_start) {
            return None;
        }
        for idx in 0..data_blocks as u64 {
            let base = self.dma_virt + idx / 8;
            let bit = 1u8 << (idx % 8);
            if rd_u8(base) & bit == 0 {
                wr_u8(base, rd_u8(base) | bit);
                let block = self.sb.data_start + idx as u32;
                if !self.write_block(self.sb.bitmap_start) {
                    return None;
                }
                return Some(block);
            }
        }
        None
    }

    fn free_block(&mut self, block: u32) -> bool {
        if block < self.sb.data_start || block >= self.sb.total_blocks {
            return true;
        }
        let idx = (block - self.sb.data_start) as u64;
        if !self.read_block(self.sb.bitmap_start) {
            return false;
        }
        let base = self.dma_virt + idx / 8;
        let bit = 1u8 << (idx % 8);
        wr_u8(base, rd_u8(base) & !bit);
        self.write_block(self.sb.bitmap_start)
    }

    fn inode_block(&mut self, inode: &Inode, index: u64) -> Option<u32> {
        if index < DIRECT_BLOCKS as u64 {
            let block = inode.direct[index as usize];
            return if block == 0 { None } else { Some(block) };
        }
        if inode.indirect == 0 {
            return None;
        }
        let rel = index - DIRECT_BLOCKS as u64;
        if rel >= BLOCK / 4 {
            return None;
        }
        if !self.read_block(inode.indirect) {
            return None;
        }
        let block = rd_u32(self.dma_virt + rel * 4);
        if block == 0 {
            None
        } else {
            Some(block)
        }
    }

    fn set_inode_block(&mut self, inode: &mut Inode, index: u64, block: u32) -> bool {
        if index < DIRECT_BLOCKS as u64 {
            inode.direct[index as usize] = block;
            return true;
        }
        let rel = index - DIRECT_BLOCKS as u64;
        if rel >= BLOCK / 4 {
            return false;
        }
        if inode.indirect == 0 {
            let Some(indirect) = self.alloc_block() else {
                return false;
            };
            if !self.zero_block(indirect) {
                return false;
            }
            inode.indirect = indirect;
        }
        if !self.read_block(inode.indirect) {
            return false;
        }
        wr_u32(self.dma_virt + rel * 4, block);
        self.write_block(inode.indirect)
    }

    fn free_inode_blocks(&mut self, inode: &mut Inode) -> bool {
        let mut ok = true;
        for slot in inode.direct.iter_mut() {
            if *slot != 0 {
                ok &= self.free_block(*slot);
                *slot = 0;
            }
        }
        if inode.indirect != 0 {
            if self.read_block(inode.indirect) {
                for i in 0..(BLOCK / 4) {
                    let block = rd_u32(self.dma_virt + i * 4);
                    if block != 0 {
                        ok &= self.free_block(block);
                    }
                }
            }
            ok &= self.free_block(inode.indirect);
            inode.indirect = 0;
        }
        inode.size = 0;
        ok
    }

    // --- Directories -------------------------------------------------------

    fn dir_blocks(&mut self, dir: u32) -> Option<([u32; MAX_DIR_BLOCKS], usize)> {
        let inode = self.read_inode(dir)?;
        if inode.mode != MODE_DIR {
            return None;
        }
        let count = (inode.size as u64).div_ceil(BLOCK) as usize;
        if count == 0 || count > MAX_DIR_BLOCKS {
            return None;
        }
        let mut blocks = [0u32; MAX_DIR_BLOCKS];
        for (i, slot) in blocks.iter_mut().take(count).enumerate() {
            *slot = self.inode_block(&inode, i as u64)?;
        }
        Some((blocks, count))
    }

    fn find_child(&mut self, dir: u32, name: &[u8]) -> Option<u32> {
        let (blocks, count) = self.dir_blocks(dir)?;
        for &block in blocks.iter().take(count) {
            if !self.read_block(block) {
                return None;
            }
            for slot in 0..(BLOCK as usize / DIRENT_SIZE) {
                let base = self.dma_virt + (slot * DIRENT_SIZE) as u64;
                let inode = rd_u32(base);
                if inode == 0 {
                    continue;
                }
                let name_len = rd_u8(base + 5) as usize;
                if name_len != name.len() || name_len > DIRENT_NAME_MAX {
                    continue;
                }
                let mut equal = true;
                for (i, &want) in name.iter().enumerate() {
                    if rd_u8(base + 8 + i as u64) != want {
                        equal = false;
                        break;
                    }
                }
                if equal {
                    return Some(inode);
                }
            }
        }
        None
    }

    fn dir_entry(
        &mut self,
        dir: u32,
        index: u32,
    ) -> Option<(u32, u32, [u8; DIRENT_NAME_MAX], usize)> {
        let (blocks, count) = self.dir_blocks(dir)?;
        let mut seen = 0u32;
        for &block in blocks.iter().take(count) {
            if !self.read_block(block) {
                return None;
            }
            for slot in 0..(BLOCK as usize / DIRENT_SIZE) {
                let base = self.dma_virt + (slot * DIRENT_SIZE) as u64;
                let inode = rd_u32(base);
                if inode == 0 {
                    continue;
                }
                if seen == index {
                    let kind = if rd_u8(base + 4) == MODE_DIR as u8 {
                        VFS_KIND_DIR
                    } else {
                        VFS_KIND_FILE
                    };
                    let name_len = core::cmp::min(rd_u8(base + 5) as usize, DIRENT_NAME_MAX);
                    let mut name = [0u8; DIRENT_NAME_MAX];
                    for (i, byte) in name.iter_mut().take(name_len).enumerate() {
                        *byte = rd_u8(base + 8 + i as u64);
                    }
                    return Some((inode, kind, name, name_len));
                }
                seen += 1;
            }
        }
        None
    }

    fn dir_add_entry(&mut self, dir: u32, name: &[u8], child: u32, kind: u16) -> bool {
        if name.len() > DIRENT_NAME_MAX {
            return false;
        }
        let Some((blocks, count)) = self.dir_blocks(dir) else {
            return false;
        };
        for &block in blocks.iter().take(count) {
            if !self.read_block(block) {
                return false;
            }
            for slot in 0..(BLOCK as usize / DIRENT_SIZE) {
                let base = self.dma_virt + (slot * DIRENT_SIZE) as u64;
                if rd_u32(base) != 0 {
                    continue;
                }
                wr_u32(base, child);
                wr_u8(base + 4, kind as u8);
                wr_u8(base + 5, name.len() as u8);
                for (i, &byte) in name.iter().enumerate() {
                    wr_u8(base + 8 + i as u64, byte);
                }
                return self.write_block(block);
            }
        }
        false
    }

    fn dir_remove_entry(&mut self, dir: u32, name: &[u8]) -> bool {
        let Some((blocks, count)) = self.dir_blocks(dir) else {
            return false;
        };
        for &block in blocks.iter().take(count) {
            if !self.read_block(block) {
                return false;
            }
            for slot in 0..(BLOCK as usize / DIRENT_SIZE) {
                let base = self.dma_virt + (slot * DIRENT_SIZE) as u64;
                let inode = rd_u32(base);
                if inode == 0 {
                    continue;
                }
                let name_len = rd_u8(base + 5) as usize;
                if name_len != name.len() {
                    continue;
                }
                let mut equal = true;
                for (i, &want) in name.iter().enumerate() {
                    if rd_u8(base + 8 + i as u64) != want {
                        equal = false;
                        break;
                    }
                }
                if equal {
                    // SAFETY: one 64-byte directory entry inside the DMA.
                    unsafe { core::ptr::write_bytes(base as *mut u8, 0, DIRENT_SIZE) };
                    return self.write_block(block);
                }
            }
        }
        false
    }

    fn dir_is_empty(&mut self, dir: u32) -> bool {
        let Some((blocks, count)) = self.dir_blocks(dir) else {
            return true;
        };
        for &block in blocks.iter().take(count) {
            if !self.read_block(block) {
                return false;
            }
            for slot in 0..(BLOCK as usize / DIRENT_SIZE) {
                if rd_u32(self.dma_virt + (slot * DIRENT_SIZE) as u64) != 0 {
                    return false;
                }
            }
        }
        true
    }

    // --- Paths -------------------------------------------------------------

    fn resolve(&mut self, path: &[u8]) -> Option<(u32, Inode)> {
        if path.is_empty() || path[0] != b'/' {
            return None;
        }
        let mut inode_idx = self.sb.root_inode;
        let mut inode = self.read_inode(inode_idx)?;
        let mut i = 0usize;
        while i < path.len() {
            while i < path.len() && path[i] == b'/' {
                i += 1;
            }
            if i >= path.len() {
                break;
            }
            let start = i;
            while i < path.len() && path[i] != b'/' {
                i += 1;
            }
            if inode.mode != MODE_DIR {
                return None;
            }
            let child = self.find_child(inode_idx, &path[start..i])?;
            inode_idx = child;
            inode = self.read_inode(inode_idx)?;
        }
        Some((inode_idx, inode))
    }

    fn create_entry(&mut self, parent: u32, name: &[u8], mode: u16) -> Option<u32> {
        if self.find_child(parent, name).is_some() {
            return None;
        }
        let inode_idx = self.alloc_inode(mode)?;
        if !self.dir_add_entry(parent, name, inode_idx, mode) {
            if let Some(mut inode) = self.read_inode(inode_idx) {
                let _ = self.free_inode_blocks(&mut inode);
                inode.mode = MODE_FREE;
                let _ = self.write_inode(inode_idx, &inode);
            }
            return None;
        }
        Some(inode_idx)
    }

    // --- File data ---------------------------------------------------------

    fn file_read(&mut self, inode: &Inode, mut offset: u64, len: u32, dst: u64) -> bool {
        let mut done = 0u64;
        while done < len as u64 {
            let block_index = offset / BLOCK;
            let block_off = offset % BLOCK;
            let Some(block) = self.inode_block(inode, block_index) else {
                return false;
            };
            if !self.read_block(block) {
                return false;
            }
            let n = core::cmp::min(BLOCK - block_off, len as u64 - done) as usize;
            copy_bytes(dst + done, self.dma_virt + block_off, n);
            done += n as u64;
            offset += n as u64;
        }
        true
    }

    fn file_write(&mut self, inode: &mut Inode, mut offset: u64, len: u32, src: u64) -> bool {
        let mut done = 0u64;
        while done < len as u64 {
            let block_index = offset / BLOCK;
            let block_off = offset % BLOCK;
            let n = core::cmp::min(BLOCK - block_off, len as u64 - done);
            let block = match self.inode_block(inode, block_index) {
                Some(block) => block,
                None => {
                    let Some(block) = self.alloc_block() else {
                        return false;
                    };
                    if !self.zero_block(block) {
                        return false;
                    }
                    if !self.set_inode_block(inode, block_index, block) {
                        return false;
                    }
                    block
                }
            };
            if block_off != 0 || n != BLOCK {
                if !self.read_block(block) {
                    return false;
                }
            }
            copy_bytes(self.dma_virt + block_off, src + done, n as usize);
            if !self.write_block(block) {
                return false;
            }
            done += n;
            offset += n;
        }
        if inode.size < offset as u32 {
            inode.size = offset as u32;
        }
        true
    }

    // --- Handles -----------------------------------------------------------

    fn handle(&self, id: u32) -> Option<Handle> {
        if id == 0 || id as usize >= MAX_HANDLES {
            return None;
        }
        let handle = self.handles[id as usize];
        if handle.used {
            Some(handle)
        } else {
            None
        }
    }

    fn alloc_handle(&mut self, inode: u32, flags: u32, kind: u32) -> Option<u32> {
        for (i, slot) in self.handles.iter_mut().enumerate().skip(1) {
            if !slot.used {
                *slot = Handle {
                    used: true,
                    inode,
                    flags,
                    kind,
                };
                return Some(i as u32);
            }
        }
        None
    }

    // --- Operations --------------------------------------------------------

    fn do_open(&mut self, path: &[u8], flags: u32) -> (i32, u64, u32) {
        if let Some((inode_idx, mut inode)) = self.resolve(path) {
            if flags & VFS_O_TRUNC != 0 && inode.mode == MODE_FILE {
                if !self.free_inode_blocks(&mut inode) || !self.write_inode(inode_idx, &inode) {
                    return (VFS_EIO, 0, 0);
                }
            }
            let kind = if inode.mode == MODE_DIR {
                VFS_KIND_DIR
            } else {
                VFS_KIND_FILE
            };
            return match self.alloc_handle(inode_idx, flags, kind) {
                Some(handle) => (VFS_OK, handle as u64, kind),
                None => (VFS_EMFILE, 0, 0),
            };
        }
        if flags & VFS_O_CREAT == 0 {
            return (VFS_ENOENT, 0, 0);
        }
        let Some((parent_path, name)) = split_parent(path) else {
            return (VFS_EINVAL, 0, 0);
        };
        let Some((parent_idx, parent)) = self.resolve(parent_path) else {
            return (VFS_ENOENT, 0, 0);
        };
        if parent.mode != MODE_DIR {
            return (VFS_ENOTDIR, 0, 0);
        }
        let Some(inode_idx) = self.create_entry(parent_idx, name, MODE_FILE) else {
            return (VFS_ENOSPC, 0, 0);
        };
        match self.alloc_handle(inode_idx, flags, VFS_KIND_FILE) {
            Some(handle) => (VFS_OK, handle as u64, VFS_KIND_FILE),
            None => (VFS_EMFILE, 0, 0),
        }
    }

    fn do_stat(&mut self, path: &[u8]) -> (i32, u64, u32) {
        match self.resolve(path) {
            Some((_, inode)) => {
                let kind = if inode.mode == MODE_DIR {
                    VFS_KIND_DIR
                } else {
                    VFS_KIND_FILE
                };
                (VFS_OK, inode.size as u64, kind)
            }
            None => (VFS_ENOENT, 0, 0),
        }
    }

    fn do_mkdir(&mut self, path: &[u8]) -> i32 {
        if self.resolve(path).is_some() {
            return VFS_EEXIST;
        }
        let Some((parent_path, name)) = split_parent(path) else {
            return VFS_EINVAL;
        };
        let Some((parent_idx, parent)) = self.resolve(parent_path) else {
            return VFS_ENOENT;
        };
        if parent.mode != MODE_DIR {
            return VFS_ENOTDIR;
        }
        match self.create_entry(parent_idx, name, MODE_DIR) {
            Some(_) => VFS_OK,
            None => VFS_ENOSPC,
        }
    }

    fn do_unlink(&mut self, path: &[u8]) -> i32 {
        let Some((parent_path, name)) = split_parent(path) else {
            return VFS_EINVAL;
        };
        let Some((parent_idx, parent)) = self.resolve(parent_path) else {
            return VFS_ENOENT;
        };
        if parent.mode != MODE_DIR {
            return VFS_ENOTDIR;
        }
        let Some(child_idx) = self.find_child(parent_idx, name) else {
            return VFS_ENOENT;
        };
        let Some(mut child) = self.read_inode(child_idx) else {
            return VFS_EIO;
        };
        if child.mode == MODE_DIR && !self.dir_is_empty(child_idx) {
            return VFS_EISDIR;
        }
        if !self.free_inode_blocks(&mut child) {
            return VFS_EIO;
        }
        if !self.dir_remove_entry(parent_idx, name) {
            return VFS_EIO;
        }
        child.mode = MODE_FREE;
        if !self.write_inode(child_idx, &child) {
            return VFS_EIO;
        }
        VFS_OK
    }

    fn do_read(&mut self, handle: u32, offset: u64, len: u32, data_slot: i32) -> (i32, u32) {
        let Some(h) = self.handle(handle) else {
            return (VFS_EINVAL, 0);
        };
        if h.kind != VFS_KIND_FILE {
            return (VFS_EISDIR, 0);
        }
        let Some(inode) = self.read_inode(h.inode) else {
            return (VFS_EIO, 0);
        };
        if offset >= inode.size as u64 {
            return (VFS_OK, 0);
        }
        let want = core::cmp::min(len as u64, inode.size as u64 - offset) as u32;
        if data_slot < 0 {
            return (VFS_EBADREQ, 0);
        }
        let mut info = abi::MapInfo {
            virt: 0,
            phys: 0,
            len: 0,
        };
        if abi::map_shared(data_slot as u64, &mut info) != 0 || info.len < want as u64 {
            return (VFS_EIO, 0);
        }
        if !self.file_read(&inode, offset, want, info.virt) {
            return (VFS_EIO, 0);
        }
        (VFS_OK, want)
    }

    fn do_write(&mut self, handle: u32, offset: u64, len: u32, data_slot: i32) -> (i32, u32) {
        let Some(h) = self.handle(handle) else {
            return (VFS_EINVAL, 0);
        };
        if h.kind != VFS_KIND_FILE {
            return (VFS_EISDIR, 0);
        }
        let Some(mut inode) = self.read_inode(h.inode) else {
            return (VFS_EIO, 0);
        };
        if data_slot < 0 {
            return (VFS_EBADREQ, 0);
        }
        let mut info = abi::MapInfo {
            virt: 0,
            phys: 0,
            len: 0,
        };
        if abi::map_shared(data_slot as u64, &mut info) != 0 || info.len < len as u64 {
            return (VFS_EIO, 0);
        }
        if !self.file_write(&mut inode, offset, len, info.virt) {
            return (VFS_ENOSPC, 0);
        }
        if !self.write_inode(h.inode, &inode) {
            return (VFS_EIO, 0);
        }
        (VFS_OK, len)
    }

    fn do_readdir(
        &mut self,
        handle: u32,
        index: u32,
    ) -> (i32, u64, u32, [u8; DIRENT_NAME_MAX], usize) {
        let Some(h) = self.handle(handle) else {
            return (VFS_EINVAL, 0, 0, [0; DIRENT_NAME_MAX], 0);
        };
        if h.kind != VFS_KIND_DIR {
            return (VFS_ENOTDIR, 0, 0, [0; DIRENT_NAME_MAX], 0);
        }
        match self.dir_entry(h.inode, index) {
            Some((inode, kind, name, len)) => (VFS_OK, inode as u64, kind, name, len),
            None => (VFS_ENOENT, 0, 0, [0; DIRENT_NAME_MAX], 0),
        }
    }

    fn do_close(&mut self, handle: u32) -> i32 {
        if let Some(slot) = self.handles.get_mut(handle as usize) {
            if slot.used {
                *slot = Handle::empty();
                return VFS_OK;
            }
        }
        VFS_EINVAL
    }

    // --- Mount -------------------------------------------------------------

    fn mount(&mut self) -> bool {
        let (status, _, _) = self.blk_call(BLK_OP_INFO, 0, 0, 0, false);
        if status != 0 {
            return false;
        }
        if !self.read_block(0) {
            return false;
        }
        let base = self.dma_virt;
        if rd_u32(base) != NXFS_MAGIC || rd_u32(base + 4) != 1 || rd_u32(base + 8) != BLOCK as u32 {
            return false;
        }
        self.sb = Superblock {
            total_blocks: rd_u32(base + 12),
            inode_count: rd_u32(base + 16),
            inode_table_start: rd_u32(base + 20),
            inode_table_blocks: rd_u32(base + 24),
            bitmap_start: rd_u32(base + 28),
            bitmap_blocks: rd_u32(base + 32),
            data_start: rd_u32(base + 36),
            root_inode: rd_u32(base + 40),
        };
        if self.sb.total_blocks == 0
            || self.sb.inode_count <= 1
            || self.sb.root_inode >= self.sb.inode_count
            || self.sb.inode_table_start as u64 + self.sb.inode_table_blocks as u64
                > self.sb.total_blocks as u64
            || self.sb.bitmap_start as u64 + self.sb.bitmap_blocks as u64
                > self.sb.total_blocks as u64
            || self.sb.data_start >= self.sb.total_blocks
        {
            return false;
        }
        true
    }

    fn dispatch(&mut self, req: &VfsRequest, data_slot: i32, reply: &mut [u8; VFS_REPLY_LEN]) {
        match req.op {
            VFS_OP_OPEN => {
                let (status, value, kind) = self.do_open(req.name, req.flags);
                vfs_abi::encode_reply(status, value, kind, &[], reply);
            }
            VFS_OP_READ => {
                let (status, bytes) = self.do_read(req.handle, req.offset, req.len, data_slot);
                vfs_abi::encode_reply(status, bytes as u64, 0, &[], reply);
            }
            VFS_OP_WRITE => {
                let (status, bytes) = self.do_write(req.handle, req.offset, req.len, data_slot);
                vfs_abi::encode_reply(status, bytes as u64, 0, &[], reply);
            }
            VFS_OP_CLOSE => {
                let status = self.do_close(req.handle);
                vfs_abi::encode_reply(status, 0, 0, &[], reply);
            }
            VFS_OP_STAT => {
                let (status, size, kind) = self.do_stat(req.name);
                vfs_abi::encode_reply(status, size, kind, &[], reply);
            }
            VFS_OP_MKDIR => {
                let status = self.do_mkdir(req.name);
                vfs_abi::encode_reply(status, 0, 0, &[], reply);
            }
            VFS_OP_UNLINK => {
                let status = self.do_unlink(req.name);
                vfs_abi::encode_reply(status, 0, 0, &[], reply);
            }
            VFS_OP_READDIR => {
                let (status, inode, kind, name, len) =
                    self.do_readdir(req.handle, req.offset as u32);
                vfs_abi::encode_reply(status, inode, kind, &name[..len], reply);
            }
            VFS_OP_SYNC => {
                let status = if self.flush() { VFS_OK } else { VFS_EIO };
                vfs_abi::encode_reply(status, 0, 0, &[], reply);
            }
            _ => vfs_abi::encode_reply(VFS_EBADREQ, 0, 0, &[], reply),
        }
    }
}

fn write_u64(mut value: u64) {
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    if value == 0 {
        write(b"0");
        return;
    }
    while value > 0 {
        i -= 1;
        digits[i] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    write(&digits[i..]);
}

fn fail(message: &[u8]) -> ! {
    write(message);
    abi::exit(1)
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    write(b"vfs: starting\n");

    let mut result = [0u8; 16];
    if abi::dma_alloc(CAP_DMA, &mut result) != 0 {
        fail(b"vfs: dma alloc failed\n");
    }
    let dma_virt = u64::from_le_bytes(result[0..8].try_into().unwrap());

    let mut vfs = Vfs {
        dma_virt,
        sb: Superblock::default(),
        handles: [Handle::empty(); MAX_HANDLES],
    };
    if !vfs.mount() {
        fail(b"vfs: mount failed\n");
    }
    write(b"vfs: mounted NXFS blocks=");
    write_u64(vfs.sb.total_blocks as u64);
    write(b" inodes=");
    write_u64(vfs.sb.inode_count as u64);
    write(b"\n");

    loop {
        let mut req = [0u8; VFS_REQUEST_LEN];
        let mut meta = abi::RecvMeta::empty();
        let n = abi::recv_cap(CAP_VFS, &mut req, &mut meta);
        if n == u64::MAX {
            continue;
        }
        let data_slot = meta.cap_slot;
        let reply_slot = meta.reply_slot;
        if reply_slot < 0 {
            if data_slot >= 0 {
                abi::cap_drop(data_slot as u64);
            }
            continue;
        }

        let mut reply = [0u8; VFS_REPLY_LEN];
        match vfs_abi::decode_request(&req[..n as usize]) {
            Some(parsed) => vfs.dispatch(&parsed, data_slot, &mut reply),
            None => vfs_abi::encode_reply(VFS_EBADREQ, 0, 0, &[], &mut reply),
        }
        abi::reply(reply_slot as u64, &reply);
        if data_slot >= 0 {
            abi::cap_drop(data_slot as u64);
        }
    }
}
