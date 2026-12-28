//! NovaX virtio-blk server (legacy virtio 0.9, transitional PCI device).
//!
//! The kernel hands us three capabilities:
//!   cap 0 = IoPort { BAR0 window }  (CAP_READ | CAP_WRITE)
//!   cap 1 = Dma { 64 KiB }          (CAP_READ | CAP_WRITE)
//!   cap 2 = Endpoint(blk_ep)        (CAP_READ)
//!
//! The driver owns the virtqueue and the request header/status. Block data
//! lives in the caller's DMA buffer, transferred as a `Shm` capability with
//! each `SYS_CALL`; the driver maps it, programs the descriptor with its
//! physical address, and drops the capability after the request.

#![no_std]
#![no_main]

use core::sync::atomic::{fence, Ordering};

#[path = "../../common/abi.rs"]
mod abi;
#[path = "../../common/blk_abi.rs"]
mod blk_abi;

use abi::{write, yield_now};
use blk_abi::{BLK_OP_FLUSH, BLK_OP_INFO, BLK_OP_READ, BLK_OP_WRITE};

#[panic_handler]
fn on_panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

const CAP_IO: u64 = 0;
const CAP_DMA: u64 = 1;
const CAP_EP: u64 = 2;

// --- Legacy virtio PCI register offsets (BAR0) ------------------------------

const REG_HOST_FEATURES: u64 = 0x00;
const REG_GUEST_FEATURES: u64 = 0x04;
const REG_QUEUE_PFN: u64 = 0x08;
const REG_QUEUE_SIZE: u64 = 0x0C;
const REG_QUEUE_SELECT: u64 = 0x0E;
const REG_QUEUE_NOTIFY: u64 = 0x10;
const REG_STATUS: u64 = 0x12;
const REG_DEVICE_CFG: u64 = 0x14;

const STATUS_ACK: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;

/// Device feature bit: the device supports an explicit cache flush.
const FEATURE_FLUSH: u32 = 1 << 9;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;

// --- Virtqueue --------------------------------------------------------------

const VRING_DESC_F_NEXT: u16 = 1;
const VRING_DESC_F_WRITE: u16 = 2;

const PAGE: u64 = 4096;
const DMA_SIZE: u32 = 64 * 1024;
const MAX_QSIZE: usize = 256;
const HDR_OFFSET: u64 = 16 * 1024;
const STATUS_OFFSET: u64 = HDR_OFFSET + 16;
const WAIT_SPINS: u32 = 20_000_000;
const YIELD_INTERVAL: u32 = 100_000;

// --- Capability-checked port I/O -------------------------------------------

fn inb(offset: u64) -> u8 {
    abi::inb(CAP_IO, offset) as u8
}
fn outb(offset: u64, value: u8) {
    abi::outb(CAP_IO, offset, value as u64);
}
fn inw(offset: u64) -> u16 {
    abi::inw(CAP_IO, offset) as u16
}
fn outw(offset: u64, value: u16) {
    abi::outw(CAP_IO, offset, value as u64);
}
fn inl(offset: u64) -> u32 {
    abi::inl(CAP_IO, offset) as u32
}
fn outl(offset: u64, value: u32) {
    abi::outl(CAP_IO, offset, value as u64);
}

fn device_status() -> u8 {
    inb(REG_STATUS)
}
fn set_status(value: u8) {
    outb(REG_STATUS, value);
}

fn align_up(value: u64, align: u64) -> u64 {
    (value + align - 1) & !(align - 1)
}

// --- Virtqueue memory layout ------------------------------------------------

#[derive(Clone, Copy)]
struct Layout {
    dma_virt: u64,
    dma_phys: u64,
    qsize: usize,
    desc: u64,
    avail: u64,
    used: u64,
    hdr: u64,
    status: u64,
}

impl Layout {
    fn new(dma_virt: u64, dma_phys: u64, qsize: usize) -> Option<Self> {
        if qsize < 3 || qsize > MAX_QSIZE {
            return None;
        }
        let desc = dma_virt;
        let avail = desc + 16 * qsize as u64;
        let used = desc + align_up(16 * qsize as u64 + 4 + 2 * qsize as u64, PAGE);
        let hdr = dma_virt + HDR_OFFSET;
        let status = dma_virt + STATUS_OFFSET;
        if status + 1 > dma_virt + DMA_SIZE as u64 {
            return None;
        }
        Some(Self {
            dma_virt,
            dma_phys,
            qsize,
            desc,
            avail,
            used,
            hdr,
            status,
        })
    }

    fn phys(&self, virt: u64) -> u64 {
        self.dma_phys + (virt - self.dma_virt)
    }
}

// WHY unsafe (all ring helpers): the device writes the used ring while we
// read it. Volatile accesses plus the fences at publish/observe points are
// the contract; addresses come from our own DMA window.

fn desc_set(base: u64, index: usize, addr: u64, len: u32, flags: u16, next: u16) {
    let p = base + (index * 16) as u64;
    // WHY unsafe: `p..p+16` is one descriptor inside the DMA window.
    unsafe {
        core::ptr::write_volatile(p as *mut u64, addr);
        core::ptr::write_volatile((p + 8) as *mut u32, len);
        core::ptr::write_volatile((p + 12) as *mut u16, flags);
        core::ptr::write_volatile((p + 14) as *mut u16, next);
    }
}

fn avail_idx(base: u64) -> u16 {
    // WHY unsafe: ring header inside our DMA window.
    unsafe { core::ptr::read_volatile((base + 2) as *const u16) }
}

fn avail_push(base: u64, qsize: usize, desc: u16) {
    let idx = avail_idx(base);
    let slot = (idx as usize) % qsize;
    // WHY unsafe: ring slot inside our DMA window.
    unsafe {
        core::ptr::write_volatile((base + 4 + (slot * 2) as u64) as *mut u16, desc);
    }
    fence(Ordering::SeqCst);
    // WHY unsafe: same as above, publishing the new index.
    unsafe {
        core::ptr::write_volatile((base + 2) as *mut u16, idx.wrapping_add(1));
    }
    fence(Ordering::SeqCst);
}

fn used_idx(base: u64) -> u16 {
    // WHY unsafe: ring header inside our DMA window.
    unsafe { core::ptr::read_volatile((base + 2) as *const u16) }
}

fn used_elem(base: u64, qsize: usize, idx: u16) -> (u16, u32) {
    let slot = (idx as usize) % qsize;
    let p = base + 4 + (slot * 8) as u64;
    // WHY unsafe: used-ring element written by the device.
    unsafe {
        let id = core::ptr::read_volatile(p as *const u32) as u16;
        let len = core::ptr::read_volatile((p + 4) as *const u32);
        (id, len)
    }
}

// --- Driver -----------------------------------------------------------------

struct Blk {
    layout: Layout,
    capacity: u64,
    flush: bool,
    last_used: u16,
}

impl Blk {
    fn init(dma_virt: u64, dma_phys: u64) -> Option<Self> {
        set_status(0);
        let mut spins = 0u32;
        while device_status() != 0 && spins < 10_000 {
            spins += 1;
        }
        if device_status() != 0 {
            return None;
        }

        set_status(STATUS_ACK);
        set_status(STATUS_ACK | STATUS_DRIVER);

        let host = inl(REG_HOST_FEATURES);
        let guest = host & FEATURE_FLUSH;
        outl(REG_GUEST_FEATURES, guest);

        set_status(STATUS_ACK | STATUS_DRIVER | STATUS_FEATURES_OK);
        if device_status() & STATUS_FEATURES_OK == 0 {
            return None;
        }

        outw(REG_QUEUE_SELECT, 0);
        let qsize = inw(REG_QUEUE_SIZE) as usize;
        let layout = Layout::new(dma_virt, dma_phys, qsize)?;

        outl(REG_QUEUE_PFN, (layout.phys(layout.desc) >> 12) as u32);

        let lo = inl(REG_DEVICE_CFG);
        let hi = inl(REG_DEVICE_CFG + 4);
        let capacity = ((hi as u64) << 32) | lo as u64;

        set_status(STATUS_ACK | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK);

        Some(Self {
            layout,
            capacity,
            flush: guest & FEATURE_FLUSH != 0,
            last_used: 0,
        })
    }

    /// Submit one request. `data_phys`/`data_len` are zero for FLUSH.
    fn request(&mut self, type_: u32, lba: u64, data_phys: u64, data_len: u32) -> bool {
        let layout = self.layout;
        // Header.
        // WHY unsafe: `hdr` is 16 bytes inside our DMA window.
        unsafe {
            core::ptr::write_volatile(layout.hdr as *mut u32, type_);
            core::ptr::write_volatile((layout.hdr + 4) as *mut u32, 0);
            core::ptr::write_volatile((layout.hdr + 8) as *mut u64, lba);
            core::ptr::write_volatile(layout.status as *mut u8, 0xFF);
        }
        fence(Ordering::SeqCst);

        let hdr_phys = layout.phys(layout.hdr);
        let status_phys = layout.phys(layout.status);
        desc_set(layout.desc, 0, hdr_phys, 16, VRING_DESC_F_NEXT, 1);
        if data_len > 0 {
            let flags = VRING_DESC_F_NEXT
                | if type_ == VIRTIO_BLK_T_IN {
                    VRING_DESC_F_WRITE
                } else {
                    0
                };
            desc_set(layout.desc, 1, data_phys, data_len, flags, 2);
            desc_set(layout.desc, 2, status_phys, 1, VRING_DESC_F_WRITE, 0);
        } else {
            desc_set(layout.desc, 1, status_phys, 1, VRING_DESC_F_WRITE, 0);
        }
        fence(Ordering::SeqCst);
        avail_push(layout.avail, layout.qsize, 0);
        outw(REG_QUEUE_NOTIFY, 0);

        let start = self.last_used;
        for spin in 0..WAIT_SPINS {
            if used_idx(layout.used) != start {
                fence(Ordering::SeqCst);
                let (_id, _len) = used_elem(layout.used, layout.qsize, start);
                self.last_used = start.wrapping_add(1);
                // WHY unsafe: status byte written by the device.
                let status = unsafe { core::ptr::read_volatile(layout.status as *const u8) };
                return status == 0;
            }
            if spin % YIELD_INTERVAL == YIELD_INTERVAL - 1 {
                yield_now();
            }
            core::hint::spin_loop();
        }
        false
    }
}

// --- Console helpers --------------------------------------------------------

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

// --- Entry point ------------------------------------------------------------

#[no_mangle]
pub extern "C" fn _start() -> ! {
    write(b"blk: virtio-blk driver starting\n");

    let mut result = [0u8; 16];
    if abi::dma_alloc(CAP_DMA, &mut result) != 0 {
        fail(b"blk: dma alloc failed\n");
    }
    let dma_virt = u64::from_le_bytes(result[0..8].try_into().unwrap());
    let dma_phys = u64::from_le_bytes(result[8..16].try_into().unwrap());

    let mut blk = match Blk::init(dma_virt, dma_phys) {
        Some(blk) => blk,
        None => fail(b"blk: virtio init failed\n"),
    };
    write(b"blk: ready sectors=");
    write_u64(blk.capacity);
    write(if blk.flush {
        b" flush=1\n"
    } else {
        b" flush=0\n"
    });

    loop {
        let mut req = [0u8; 64];
        let mut meta = abi::RecvMeta::empty();
        let n = abi::recv_cap(CAP_EP, &mut req, &mut meta);
        if n == u64::MAX {
            continue;
        }
        let data_slot = meta.cap_slot;
        let reply_slot = meta.reply_slot;
        let mut reply = [0u8; blk_abi::BLK_REPLY_LEN];

        let parsed = blk_abi::decode_request(&req[..n as usize]);
        if reply_slot < 0 {
            if data_slot >= 0 {
                abi::cap_drop(data_slot as u64);
            }
            continue;
        }

        let Some((op, lba, count, len)) = parsed else {
            blk_abi::encode_reply(-1, 0, blk.capacity, &mut reply);
            abi::reply(reply_slot as u64, &reply);
            if data_slot >= 0 {
                abi::cap_drop(data_slot as u64);
            }
            continue;
        };

        match op {
            BLK_OP_INFO => {
                blk_abi::encode_reply(0, 0, blk.capacity, &mut reply);
            }
            BLK_OP_READ | BLK_OP_WRITE => {
                if data_slot < 0 || count == 0 || count as u64 * blk_abi::SECTOR_SIZE != len as u64
                {
                    blk_abi::encode_reply(-1, 0, blk.capacity, &mut reply);
                } else {
                    let mut info = abi::MapInfo {
                        virt: 0,
                        phys: 0,
                        len: 0,
                    };
                    if abi::map_shared(data_slot as u64, &mut info) != 0 || info.len < len as u64 {
                        blk_abi::encode_reply(-1, 0, blk.capacity, &mut reply);
                    } else {
                        let type_ = if op == BLK_OP_READ {
                            VIRTIO_BLK_T_IN
                        } else {
                            VIRTIO_BLK_T_OUT
                        };
                        let ok = blk.request(type_, lba, info.phys, len);
                        blk_abi::encode_reply(
                            if ok { 0 } else { -1 },
                            if ok { len } else { 0 },
                            blk.capacity,
                            &mut reply,
                        );
                    }
                }
                if data_slot >= 0 {
                    abi::cap_drop(data_slot as u64);
                }
            }
            BLK_OP_FLUSH => {
                let ok = if blk.flush {
                    blk.request(VIRTIO_BLK_T_FLUSH, 0, 0, 0)
                } else {
                    true
                };
                blk_abi::encode_reply(if ok { 0 } else { -1 }, 0, blk.capacity, &mut reply);
                if data_slot >= 0 {
                    abi::cap_drop(data_slot as u64);
                }
            }
            _ => {
                blk_abi::encode_reply(-1, 0, blk.capacity, &mut reply);
                if data_slot >= 0 {
                    abi::cap_drop(data_slot as u64);
                }
            }
        }

        abi::reply(reply_slot as u64, &reply);
    }
}
