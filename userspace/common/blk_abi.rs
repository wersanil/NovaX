//! Shared block-device ABI for the NovaX virtio-blk server.
//!
//! Requests are 24-byte little-endian records carried by `SYS_CALL`; the
//! data buffer travels as a `Shm` capability attached to the call. `lba`
//! and `count` are expressed in 512-byte sectors.

#![allow(dead_code)] // per-program subsets of the ABI

/// Magic at the start of every block request ("NVBK").
pub const BLK_MAGIC: u32 = 0x4E56_424B;
/// Request/reply sizes.
pub const BLK_REQUEST_LEN: usize = 24;
pub const BLK_REPLY_LEN: usize = 16;
/// Sector size used by the legacy virtio-blk protocol.
pub const SECTOR_SIZE: u64 = 512;

/// Report the device capacity.
pub const BLK_OP_INFO: u32 = 1;
/// Read sectors into the attached buffer.
pub const BLK_OP_READ: u32 = 2;
/// Write sectors from the attached buffer.
pub const BLK_OP_WRITE: u32 = 3;
/// Flush the device write cache.
pub const BLK_OP_FLUSH: u32 = 4;

/// Encode a request into its wire form.
pub fn encode_request(op: u32, lba: u64, count: u32, len: u32, out: &mut [u8; BLK_REQUEST_LEN]) {
    out[0..4].copy_from_slice(&BLK_MAGIC.to_le_bytes());
    out[4..8].copy_from_slice(&op.to_le_bytes());
    out[8..16].copy_from_slice(&lba.to_le_bytes());
    out[16..20].copy_from_slice(&count.to_le_bytes());
    out[20..24].copy_from_slice(&len.to_le_bytes());
}

/// Decode a request; `None` when the magic is wrong or the record is short.
pub fn decode_request(buf: &[u8]) -> Option<(u32, u64, u32, u32)> {
    if buf.len() < BLK_REQUEST_LEN {
        return None;
    }
    let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if magic != BLK_MAGIC {
        return None;
    }
    let op = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let lba = u64::from_le_bytes([
        buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
    ]);
    let count = u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
    let len = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
    Some((op, lba, count, len))
}

/// Encode a reply into its wire form.
pub fn encode_reply(status: i32, bytes: u32, capacity: u64, out: &mut [u8; BLK_REPLY_LEN]) {
    out[0..4].copy_from_slice(&status.to_le_bytes());
    out[4..8].copy_from_slice(&bytes.to_le_bytes());
    out[8..16].copy_from_slice(&capacity.to_le_bytes());
}

/// Decode a reply; missing bytes decode to zero.
pub fn decode_reply(buf: &[u8]) -> (i32, u32, u64) {
    let status = if buf.len() >= 4 {
        i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]])
    } else {
        -1
    };
    let bytes = if buf.len() >= 8 {
        u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]])
    } else {
        0
    };
    let capacity = if buf.len() >= 16 {
        u64::from_le_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ])
    } else {
        0
    };
    (status, bytes, capacity)
}
