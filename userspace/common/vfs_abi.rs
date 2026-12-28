//! Shared NXFS/VFS ABI.
//!
//! A request is a 64-byte little-endian record carried by `SYS_CALL`.
//! `READ`/`WRITE` attach the caller's buffer as a `Shm` capability; all
//! other operations only carry metadata. Paths are absolute and at most
//! [`VFS_NAME_MAX`] bytes.

#![allow(dead_code)] // per-program subsets of the ABI

/// Magic at the start of every VFS request ("NVVF").
pub const VFS_MAGIC: u32 = 0x4E56_5646;
/// `SYS_CALL` reserves 12 bytes for the capability header, so the request
/// payload must fit in the remaining 52 bytes of a 64-byte message.
pub const VFS_REQUEST_LEN: usize = 52;
pub const VFS_REPLY_LEN: usize = 64;
pub const VFS_NAME_MAX: usize = 20;

pub const VFS_OP_OPEN: u32 = 1;
pub const VFS_OP_READ: u32 = 2;
pub const VFS_OP_WRITE: u32 = 3;
pub const VFS_OP_CLOSE: u32 = 4;
pub const VFS_OP_STAT: u32 = 5;
pub const VFS_OP_MKDIR: u32 = 6;
pub const VFS_OP_UNLINK: u32 = 7;
pub const VFS_OP_READDIR: u32 = 8;
pub const VFS_OP_SYNC: u32 = 9;

pub const VFS_KIND_FILE: u32 = 1;
pub const VFS_KIND_DIR: u32 = 2;

pub const VFS_O_RDONLY: u32 = 0;
pub const VFS_O_WRONLY: u32 = 1;
pub const VFS_O_RDWR: u32 = 2;
pub const VFS_O_CREAT: u32 = 0x40;
pub const VFS_O_TRUNC: u32 = 0x200;

pub const VFS_OK: i32 = 0;
pub const VFS_EINVAL: i32 = -1;
pub const VFS_ENOENT: i32 = -2;
pub const VFS_ENOSPC: i32 = -3;
pub const VFS_EEXIST: i32 = -4;
pub const VFS_ENOTDIR: i32 = -5;
pub const VFS_EISDIR: i32 = -6;
pub const VFS_EMFILE: i32 = -7;
pub const VFS_EIO: i32 = -8;
pub const VFS_EBADREQ: i32 = -9;
pub const VFS_ENAMETOOLONG: i32 = -10;

/// Encode an operation that carries no path or data.
pub fn encode_simple(
    op: u32,
    handle: u32,
    flags: u32,
    offset: u64,
    len: u32,
) -> [u8; VFS_REQUEST_LEN] {
    let mut out = [0u8; VFS_REQUEST_LEN];
    out[0..4].copy_from_slice(&VFS_MAGIC.to_le_bytes());
    out[4..8].copy_from_slice(&op.to_le_bytes());
    out[8..12].copy_from_slice(&handle.to_le_bytes());
    out[12..16].copy_from_slice(&flags.to_le_bytes());
    out[16..24].copy_from_slice(&offset.to_le_bytes());
    out[24..28].copy_from_slice(&len.to_le_bytes());
    out
}

/// Encode an operation that carries a path.
pub fn encode_path(op: u32, flags: u32, path: &[u8]) -> Option<[u8; VFS_REQUEST_LEN]> {
    if path.len() > VFS_NAME_MAX {
        return None;
    }
    let mut out = encode_simple(op, 0, flags, 0, 0);
    out[28..32].copy_from_slice(&(path.len() as u32).to_le_bytes());
    out[32..32 + path.len()].copy_from_slice(path);
    Some(out)
}

/// Decoded request fields.
pub struct VfsRequest<'a> {
    pub op: u32,
    pub handle: u32,
    pub flags: u32,
    pub offset: u64,
    pub len: u32,
    pub name: &'a [u8],
}

pub fn decode_request(buf: &[u8]) -> Option<VfsRequest<'_>> {
    if buf.len() < VFS_REQUEST_LEN {
        return None;
    }
    let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if magic != VFS_MAGIC {
        return None;
    }
    let op = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let handle = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let flags = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
    let offset = u64::from_le_bytes([
        buf[16], buf[17], buf[18], buf[19], buf[20], buf[21], buf[22], buf[23],
    ]);
    let len = u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]);
    let name_len = u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]) as usize;
    if name_len > VFS_NAME_MAX || 32 + name_len > buf.len() {
        return None;
    }
    Some(VfsRequest {
        op,
        handle,
        flags,
        offset,
        len,
        name: &buf[32..32 + name_len],
    })
}

/// Encode a reply. `name` is optional (used by READDIR).
pub fn encode_reply(status: i32, value: u64, aux: u32, name: &[u8], out: &mut [u8; VFS_REPLY_LEN]) {
    out.fill(0);
    out[0..4].copy_from_slice(&status.to_le_bytes());
    out[4..12].copy_from_slice(&value.to_le_bytes());
    out[12..16].copy_from_slice(&aux.to_le_bytes());
    let n = core::cmp::min(name.len(), VFS_REPLY_LEN - 20);
    out[16..20].copy_from_slice(&(n as u32).to_le_bytes());
    out[20..20 + n].copy_from_slice(&name[..n]);
}

/// Decode a reply; returns `(status, value, aux, name)`.
pub fn decode_reply(buf: &[u8]) -> (i32, u64, u32, &[u8]) {
    if buf.len() < 20 {
        return (VFS_EIO, 0, 0, &[]);
    }
    let status = i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let value = u64::from_le_bytes([
        buf[4], buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11],
    ]);
    let aux = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
    let name_len = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]) as usize;
    let name_len = core::cmp::min(name_len, buf.len().saturating_sub(20));
    (status, value, aux, &buf[20..20 + name_len])
}
