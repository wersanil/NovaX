//! NovaX 0.3.0 supervisor (`initd`).
//!
//! The kernel spawns `initd` with the endpoints, one DMA grant template
//! and one notification. `initd` spawns the software services (VFS, init,
//! shell) with explicit capability grants, binds each child's exit/fault to
//! the notification, and restarts a service after it dies.
//!
//! Wiring:
//!   cap 0 = Endpoint(blk_ep)        R/W
//!   cap 1 = Endpoint(vfs_ep)        R/W
//!   cap 2 = Endpoint(init_ep)       R/W
//!   cap 3 = Endpoint(shell_in_ep)   R/W
//!   cap 4 = Endpoint(shell_reply_ep) R/W
//!   cap 5 = Dma(256 KiB)            R/W
//!   cap 6 = Notification            R/W/NOTIFY

#![no_std]
#![no_main]

#[path = "../../common/abi.rs"]
mod abi;

use abi::write;

const CAP_BLK: u64 = 0;
const CAP_VFS: u64 = 1;
const CAP_INIT: u64 = 2;
const CAP_SHELL_IN: u64 = 3;
const CAP_SHELL_REPLY: u64 = 4;
const CAP_DMA: u64 = 5;
const CAP_NOTIFY: u64 = 6;

const MAX_GRANTS: usize = 6;
const NSVC: usize = 3;
const MAX_RETRIES: u32 = 5;

#[panic_handler]
fn on_panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

const G0: abi::CapGrant = abi::CapGrant {
    src_slot: 0,
    rights: 0,
};

struct Service {
    name: &'static [u8],
    prog: u64,
    grants: [abi::CapGrant; MAX_GRANTS],
    ngrants: usize,
    proc_slot: i32,
    failures: u32,
}

fn mk_service(name: &'static [u8], prog: u64, grants: &[abi::CapGrant]) -> Service {
    let mut arr = [G0; MAX_GRANTS];
    let n = core::cmp::min(grants.len(), MAX_GRANTS);
    for i in 0..n {
        arr[i] = grants[i];
    }
    Service {
        name,
        prog,
        grants: arr,
        ngrants: n,
        proc_slot: -1,
        failures: 0,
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

fn start(svc: &mut Service, index: usize) {
    let mut meta = abi::SpawnMeta {
        proc_slot: -1,
        reserved: 0,
    };
    if abi::spawn(svc.prog, &svc.grants[..svc.ngrants], &mut meta) != 0 || meta.proc_slot < 0 {
        write(b"initd: spawn failed: ");
        write(svc.name);
        write(b"\n");
        svc.proc_slot = -1;
        return;
    }
    svc.proc_slot = meta.proc_slot;
    let exit_badge = 1u64 << (index * 2);
    let fault_badge = 1u64 << (index * 2 + 1);
    if abi::notify_bind(
        CAP_NOTIFY,
        abi::NOTIFY_SRC_EXIT,
        meta.proc_slot as u64,
        exit_badge,
    ) != 0
    {
        write(b"initd: bind exit failed: ");
        write(svc.name);
        write(b"\n");
    }
    if abi::notify_bind(
        CAP_NOTIFY,
        abi::NOTIFY_SRC_FAULT,
        meta.proc_slot as u64,
        fault_badge,
    ) != 0
    {
        write(b"initd: bind fault failed: ");
        write(svc.name);
        write(b"\n");
    }
    write(b"initd: started ");
    write(svc.name);
    write(b"\n");
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    write(b"initd: ready\n");

    let mut services = [
        mk_service(
            b"vfs",
            abi::PROG_VFS,
            &[
                abi::CapGrant {
                    src_slot: CAP_BLK as u32,
                    rights: abi::CAP_WRITE,
                },
                abi::CapGrant {
                    src_slot: CAP_VFS as u32,
                    rights: abi::CAP_READ,
                },
                abi::CapGrant {
                    src_slot: CAP_DMA as u32,
                    rights: abi::CAP_READ | abi::CAP_WRITE,
                },
            ],
        ),
        mk_service(
            b"init",
            abi::PROG_INIT,
            &[
                abi::CapGrant {
                    src_slot: CAP_INIT as u32,
                    rights: abi::CAP_READ,
                },
                abi::CapGrant {
                    src_slot: CAP_SHELL_REPLY as u32,
                    rights: abi::CAP_WRITE,
                },
            ],
        ),
        mk_service(
            b"shell",
            abi::PROG_SHELL,
            &[
                abi::CapGrant {
                    src_slot: CAP_INIT as u32,
                    rights: abi::CAP_WRITE,
                },
                abi::CapGrant {
                    src_slot: CAP_SHELL_IN as u32,
                    rights: abi::CAP_READ,
                },
                abi::CapGrant {
                    src_slot: CAP_SHELL_REPLY as u32,
                    rights: abi::CAP_READ,
                },
                abi::CapGrant {
                    src_slot: CAP_VFS as u32,
                    rights: abi::CAP_WRITE,
                },
                abi::CapGrant {
                    src_slot: CAP_DMA as u32,
                    rights: abi::CAP_READ | abi::CAP_WRITE,
                },
                abi::CapGrant {
                    src_slot: CAP_DMA as u32,
                    rights: abi::CAP_READ | abi::CAP_WRITE,
                },
            ],
        ),
    ];

    for i in 0..NSVC {
        start(&mut services[i], i);
    }

    loop {
        let mask = abi::notify_wait(CAP_NOTIFY);
        if mask == u64::MAX {
            continue;
        }
        for i in 0..NSVC {
            let exit_bit = 1u64 << (i * 2);
            let fault_bit = 1u64 << (i * 2 + 1);
            if mask & (exit_bit | fault_bit) == 0 {
                continue;
            }
            let slot = services[i].proc_slot;
            if slot < 0 {
                continue;
            }
            let mut status = abi::WaitStatus {
                status: 0,
                reason: 0,
                reserved: 0,
            };
            let _ = abi::wait(slot as u64, &mut status);
            write(b"initd: ");
            write(services[i].name);
            write(b" died status=");
            write_u64(status.status);
            write(b" reason=");
            write_u64(status.reason as u64);
            write(b"\n");
            abi::cap_drop(slot as u64);
            services[i].proc_slot = -1;
            services[i].failures += 1;
            if services[i].failures <= MAX_RETRIES {
                start(&mut services[i], i);
            } else {
                write(b"initd: ");
                write(services[i].name);
                write(b" disabled\n");
            }
        }
    }
}
