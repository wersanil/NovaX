//! NovaX crash-test program: faults in ring 3 so the supervisor/shell can
//! observe the fault notification and the `SYS_WAIT` fault status.

#![no_std]
#![no_main]

#[path = "../../common/abi.rs"]
mod abi;

#[panic_handler]
fn on_panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    abi::write(b"crash: faulting now\n");
    // SAFETY: intentional invalid user write; the kernel terminates this
    // process with a page fault (vector 14).
    unsafe {
        core::ptr::write_volatile(0xdead_0000 as *mut u64, 1);
    }
    abi::exit(1)
}
