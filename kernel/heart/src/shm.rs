//! Shared buffers.
//!
//! A [`crate::ipc::CapKind::Shm`] capability is derived from an allocated
//! DMA buffer and maps the same physical frames into another process at a
//! fixed user virtual address. A mapping is writable only when the
//! capability carries `CAP_WRITE`; a new mapping replaces the caller's
//! previous one (NovaX keeps one shared window per process).
//!
//! Revoking the capability unmaps the window from its holder.

use novax_memory::{PageTableRef, FRAME_SIZE, NO_EXEC, PRESENT, USER, WRITABLE};

use crate::ipc::{Capability, CAP_READ, CAP_WRITE};
use crate::sched::ThreadId;
use crate::{memory_mut, sched};
use spin::Mutex;

/// Fixed user virtual address of the shared-buffer window.
pub const SHM_VIRT_BASE: u64 = 0x0000_5000_0000;
/// Upper bound on one shared window.
pub const MAX_SHM_LEN: u64 = 1024 * FRAME_SIZE;

/// Why a shared mapping failed.
#[derive(Debug)]
pub enum ShmError {
    /// Kernel threads have no address space.
    NotUserThread,
    /// Zero-length, too large or unaligned-in-a-bad-way request.
    BadLength,
    /// A page in the window was already mapped.
    MapFailed,
    /// The result structure could not be written.
    BadOutPtr,
}

#[derive(Clone, Copy)]
struct ShmMap {
    owner: ThreadId,
    pml4: u64,
    phys: u64,
    len: u64,
}

static MAPS: Mutex<[Option<ShmMap>; 16]> = Mutex::new([None; 16]);

/// Map the shared buffer into the calling process and write
/// `{virt, phys, len}` (three little-endian `u64`s) to `out_ptr`.
///
/// `writable` is true only when the capability carried `CAP_WRITE`.
/// A new mapping replaces the caller's previous shared window.
pub fn map_for_current(phys: u64, len: u64, out_ptr: u64, writable: bool) -> Result<(), ShmError> {
    if len == 0 || len > MAX_SHM_LEN || phys == 0 {
        return Err(ShmError::BadLength);
    }
    let pml4 = sched::current_pml4_phys();
    if pml4 == 0 {
        return Err(ShmError::NotUserThread);
    }
    if !crate::syscall::user_range_ok(out_ptr, 24, true) {
        return Err(ShmError::BadOutPtr);
    }
    let owner = sched::current_id();

    // One shared window per process: replace whatever was mapped before.
    unmap_for(owner, pml4);

    let pages = len.div_ceil(FRAME_SIZE);
    memory_mut(|m| {
        let hhdm = m.frames.hhdm();
        let mut paging = PageTableRef::from_phys(pml4, hhdm);
        let mut flags = PRESENT | USER | NO_EXEC;
        if writable {
            flags |= WRITABLE;
        }
        for i in 0..pages {
            let va = SHM_VIRT_BASE + i * FRAME_SIZE;
            let pa = (phys & !(FRAME_SIZE - 1)) + i * FRAME_SIZE;
            if paging.map(va, pa, flags, &mut m.frames).is_err() {
                for j in 0..i {
                    let _ = paging.unmap(SHM_VIRT_BASE + j * FRAME_SIZE, &mut m.frames);
                }
                return Err(ShmError::MapFailed);
            }
        }
        Ok::<(), ShmError>(())
    })?;

    let mut slot = MAPS.lock();
    let Some(entry) = slot.iter_mut().find(|m| m.is_none()) else {
        return Err(ShmError::MapFailed);
    };
    *entry = Some(ShmMap {
        owner,
        pml4,
        phys,
        len,
    });
    drop(slot);

    let mut result = [0u8; 24];
    result[0..8].copy_from_slice(&SHM_VIRT_BASE.to_le_bytes());
    result[8..16].copy_from_slice(&phys.to_le_bytes());
    result[16..24].copy_from_slice(&len.to_le_bytes());
    crate::syscall::copy_to_user(out_ptr, &result).map_err(|_| ShmError::BadOutPtr)?;

    Ok(())
}

/// Unmap every shared window owned by `owner`.
pub fn unmap_for(owner: ThreadId, _pml4: u64) {
    let mut removed = [None; 16];
    {
        let mut maps = MAPS.lock();
        for slot in maps.iter_mut() {
            if let Some(m) = *slot {
                if m.owner == owner {
                    *slot = None;
                    if let Some(free) = removed.iter_mut().find(|r| r.is_none()) {
                        *free = Some(m);
                    }
                }
            }
        }
    }
    for m in removed.into_iter().flatten() {
        unmap_window(m.pml4, m.len);
        crate::arch::x86_64::flush_tlb_remote(owner, m.pml4);
    }
}

/// Unmap the window owned by `owner` that maps `phys`; no-op when it is not
/// currently mapped. Used by `SYS_CAP_DROP` and CDT revocation.
pub fn unmap_phys(owner: ThreadId, _pml4: u64, phys: u64, _len: u64) {
    let record = {
        let mut maps = MAPS.lock();
        let mut found = None;
        for slot in maps.iter_mut() {
            if let Some(m) = *slot {
                if m.owner == owner && m.phys == phys {
                    found = Some(m);
                    *slot = None;
                    break;
                }
            }
        }
        found
    };
    let Some(m) = record else {
        return;
    };
    unmap_window(m.pml4, m.len);
    crate::arch::x86_64::flush_tlb_remote(owner, m.pml4);
}

fn unmap_window(pml4: u64, len: u64) {
    let pages = len.div_ceil(FRAME_SIZE);
    memory_mut(|mem| {
        let hhdm = mem.frames.hhdm();
        let mut paging = PageTableRef::from_phys(pml4, hhdm);
        for i in 0..pages {
            let _ = paging.unmap(SHM_VIRT_BASE + i * FRAME_SIZE, &mut mem.frames);
        }
    });
}

/// Map a capability's shared buffer. Rejects non-`Shm` kinds and caps
/// without `CAP_READ`; `CAP_WRITE` makes the mapping writable.
pub fn map_cap(cap: Capability, out_ptr: u64) -> Result<(), ShmError> {
    match cap.kind {
        crate::ipc::CapKind::Shm { phys, len } => {
            if cap.rights & CAP_READ == 0 {
                return Err(ShmError::BadLength);
            }
            map_for_current(phys, len as u64, out_ptr, cap.rights & CAP_WRITE != 0)
        }
        _ => Err(ShmError::BadLength),
    }
}
