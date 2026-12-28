//! NovaX shell server.
//!
//! Input path:   serial driver -> shell input endpoint -> line buffer
//! Legacy path:  shell -> init command endpoint (SYS_SEND) -> reply
//! File path:    shell -> VFS endpoint (SYS_CALL) -> NXFS
//! Program path: shell -> VFS read -> SYS_SPAWN_IMAGE -> SYS_WAIT
//!
//! Wiring (capabilities granted by the supervisor at spawn):
//!   cap 0 = Endpoint(init command)   (CAP_WRITE)
//!   cap 1 = Endpoint(shell input)    (CAP_READ)
//!   cap 2 = Endpoint(shell reply)    (CAP_READ)
//!   cap 3 = Endpoint(vfs)            (CAP_WRITE)
//!   cap 4 = Dma(256 KiB)             (CAP_READ | CAP_WRITE) - own buffer
//!   cap 5 = Dma(256 KiB)             (CAP_READ | CAP_WRITE) - grant to run

#![no_std]
#![no_main]

#[path = "../../common/abi.rs"]
mod abi;
#[path = "../../common/vfs_abi.rs"]
mod vfs_abi;

use abi::{write, yield_now};
use vfs_abi::{
    VFS_OK, VFS_OP_CLOSE, VFS_OP_MKDIR, VFS_OP_OPEN, VFS_OP_READ, VFS_OP_READDIR, VFS_OP_STAT,
    VFS_OP_SYNC, VFS_OP_UNLINK, VFS_OP_WRITE, VFS_O_CREAT, VFS_O_RDONLY, VFS_O_TRUNC, VFS_O_WRONLY,
    VFS_REPLY_LEN, VFS_REQUEST_LEN,
};

const CAP_INIT: u64 = 0;
const CAP_IN: u64 = 1;
const CAP_REPLY: u64 = 2;
const CAP_VFS: u64 = 3;
const CAP_DMA: u64 = 4;
const CAP_DMA_GRANT: u64 = 5;

const LINE_MAX: usize = 64;
const OUT_MAX: usize = 160;
const DMA_LEN: usize = 256 * 1024;

#[panic_handler]
fn on_panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

fn write_line(prefix: &[u8], body: &[u8]) {
    let mut out = [0u8; OUT_MAX];
    let mut n = 0;
    for &b in prefix.iter().chain(body.iter()).chain(b"\n".iter()) {
        if n == out.len() {
            break;
        }
        out[n] = b;
        n += 1;
    }
    write(&out[..n]);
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

fn trim(mut s: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = s.split_first() {
        if first == b' ' || first == b'\t' {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = s.split_last() {
        if last == b' ' || last == b'\t' {
            s = rest;
        } else {
            break;
        }
    }
    s
}

/// The VFS protocol takes absolute paths; the shell treats a relative
/// path as relative to `/` (there is no per-process cwd in 0.3.0).
fn normalize<'a>(path: &'a [u8], buf: &'a mut [u8; vfs_abi::VFS_NAME_MAX]) -> Option<&'a [u8]> {
    if path.is_empty() {
        return None;
    }
    if path[0] == b'/' {
        if path.len() <= vfs_abi::VFS_NAME_MAX {
            Some(path)
        } else {
            None
        }
    } else {
        if path.len() + 1 > vfs_abi::VFS_NAME_MAX {
            return None;
        }
        buf[0] = b'/';
        buf[1..1 + path.len()].copy_from_slice(path);
        Some(&buf[..1 + path.len()])
    }
}

fn copy_to_dma(dma: u64, data: &[u8]) {
    // SAFETY: the shell owns a writable 256 KiB DMA window at `dma`.
    unsafe {
        core::ptr::copy_nonoverlapping(data.as_ptr(), dma as *mut u8, data.len());
    }
}

fn dma_slice<'a>(dma: u64, len: usize) -> &'a [u8] {
    // SAFETY: `dma` is the shell's DMA window; the block/VFS wrote `len`
    // bytes into it before this call.
    unsafe { core::slice::from_raw_parts(dma as *const u8, len) }
}

// --- VFS calls --------------------------------------------------------------

const REPLY_NAME_MAX: usize = VFS_REPLY_LEN - 20;

struct VfsReply {
    status: i32,
    value: u64,
    aux: u32,
    name_len: usize,
    name: [u8; REPLY_NAME_MAX],
}

fn vfs_call(req: &[u8; VFS_REQUEST_LEN], data: bool, rights: u32) -> Option<VfsReply> {
    let mut reply = [0u8; VFS_REPLY_LEN];
    let rc = if data {
        abi::call(CAP_VFS, CAP_DMA as u16, rights as u16, req, &mut reply)
    } else {
        abi::call(CAP_VFS, abi::CAP_SLOT_NONE, 0, req, &mut reply)
    };
    if rc == u64::MAX {
        return None;
    }
    let (status, value, aux, name) = vfs_abi::decode_reply(&reply);
    let mut out = VfsReply {
        status,
        value,
        aux,
        name_len: name.len(),
        name: [0u8; REPLY_NAME_MAX],
    };
    for (i, &b) in name.iter().enumerate() {
        out.name[i] = b;
    }
    Some(out)
}

fn vfs_open(path: &[u8], flags: u32) -> Option<u32> {
    let mut pbuf = [0u8; vfs_abi::VFS_NAME_MAX];
    let path = normalize(path, &mut pbuf)?;
    let req = vfs_abi::encode_path(VFS_OP_OPEN, flags, path)?;
    let reply = vfs_call(&req, false, 0)?;
    if reply.status == VFS_OK {
        Some(reply.value as u32)
    } else {
        None
    }
}

fn vfs_close(handle: u32) {
    let req = vfs_abi::encode_simple(VFS_OP_CLOSE, handle, 0, 0, 0);
    let _ = vfs_call(&req, false, 0);
}

fn vfs_stat(path: &[u8]) -> Option<(u64, u32)> {
    let mut pbuf = [0u8; vfs_abi::VFS_NAME_MAX];
    let path = normalize(path, &mut pbuf)?;
    let req = vfs_abi::encode_path(VFS_OP_STAT, 0, path)?;
    let reply = vfs_call(&req, false, 0)?;
    if reply.status == VFS_OK {
        Some((reply.value, reply.aux))
    } else {
        None
    }
}

// --- Commands ---------------------------------------------------------------

fn init_command(line: &[u8]) {
    if abi::send(CAP_INIT, line) == u64::MAX {
        write(b"shell: send to init failed\n");
        return;
    }
    let mut reply = [0u8; LINE_MAX];
    let n = abi::recv(CAP_REPLY, &mut reply);
    if n == u64::MAX || n == 0 {
        write(b"shell: no reply from init\n");
        return;
    }
    write_line(b"shell: result=", &reply[..n as usize]);
}

fn cmd_ls(path: &[u8]) {
    let handle = match vfs_open(path, VFS_O_RDONLY) {
        Some(h) => h,
        None => {
            write(b"shell: ls: not found\n");
            return;
        }
    };
    let mut index = 0u64;
    loop {
        let req = vfs_abi::encode_simple(VFS_OP_READDIR, handle, 0, index, 0);
        let Some(reply) = vfs_call(&req, false, 0) else {
            break;
        };
        if reply.status != VFS_OK {
            break;
        }
        write_line(b"ls: ", &reply.name[..reply.name_len]);
        index += 1;
    }
    vfs_close(handle);
}

fn cmd_cat(path: &[u8], dma: u64) {
    let handle = match vfs_open(path, VFS_O_RDONLY) {
        Some(h) => h,
        None => {
            write(b"shell: cat: not found\n");
            return;
        }
    };
    let mut offset = 0u64;
    loop {
        let req = vfs_abi::encode_simple(VFS_OP_READ, handle, 0, offset, 4096);
        let Some(reply) = vfs_call(&req, true, abi::CAP_READ | abi::CAP_WRITE) else {
            break;
        };
        if reply.status != VFS_OK || reply.value == 0 {
            break;
        }
        let n = reply.value as usize;
        write(dma_slice(dma, n));
        offset += n as u64;
    }
    vfs_close(handle);
}

fn cmd_write(path: &[u8], text: &[u8], dma: u64) {
    let handle = match vfs_open(path, VFS_O_CREAT | VFS_O_TRUNC | VFS_O_WRONLY) {
        Some(h) => h,
        None => {
            write(b"shell: write: cannot create\n");
            return;
        }
    };
    copy_to_dma(dma, text);
    let req = vfs_abi::encode_simple(VFS_OP_WRITE, handle, 0, 0, text.len() as u32);
    let ok = match vfs_call(&req, true, abi::CAP_READ) {
        Some(reply) => reply.status == VFS_OK && reply.value == text.len() as u64,
        None => false,
    };
    vfs_close(handle);
    if ok {
        write(b"write: ok\n");
    } else {
        write(b"shell: write failed\n");
    }
}

fn cmd_mkdir(path: &[u8]) {
    let mut pbuf = [0u8; vfs_abi::VFS_NAME_MAX];
    let Some(path) = normalize(path, &mut pbuf) else {
        write(b"shell: mkdir: bad path\n");
        return;
    };
    let Some(req) = vfs_abi::encode_path(VFS_OP_MKDIR, 0, path) else {
        write(b"shell: mkdir: name too long\n");
        return;
    };
    match vfs_call(&req, false, 0) {
        Some(reply) if reply.status == VFS_OK => write(b"mkdir: ok\n"),
        _ => write(b"shell: mkdir failed\n"),
    };
}

fn cmd_rm(path: &[u8]) {
    let mut pbuf = [0u8; vfs_abi::VFS_NAME_MAX];
    let Some(path) = normalize(path, &mut pbuf) else {
        write(b"shell: rm: bad path\n");
        return;
    };
    let Some(req) = vfs_abi::encode_path(VFS_OP_UNLINK, 0, path) else {
        write(b"shell: rm: name too long\n");
        return;
    };
    match vfs_call(&req, false, 0) {
        Some(reply) if reply.status == VFS_OK => write(b"rm: ok\n"),
        _ => write(b"shell: rm failed\n"),
    };
}

fn cmd_sync() {
    let req = vfs_abi::encode_simple(VFS_OP_SYNC, 0, 0, 0, 0);
    match vfs_call(&req, false, 0) {
        Some(reply) if reply.status == VFS_OK => write(b"sync: done\n"),
        _ => write(b"shell: sync failed\n"),
    };
}

fn cmd_run(path: &[u8], dma: u64) {
    let handle = match vfs_open(path, VFS_O_RDONLY) {
        Some(h) => h,
        None => {
            write(b"shell: run: not found\n");
            return;
        }
    };
    let size = match vfs_stat(path) {
        Some((size, _)) => size,
        None => {
            vfs_close(handle);
            write(b"shell: run: stat failed\n");
            return;
        }
    };
    if size == 0 || size > DMA_LEN as u64 {
        vfs_close(handle);
        write(b"shell: run: image too large\n");
        return;
    }
    let req = vfs_abi::encode_simple(VFS_OP_READ, handle, 0, 0, size as u32);
    let ok = match vfs_call(&req, true, abi::CAP_READ | abi::CAP_WRITE) {
        Some(reply) => reply.status == VFS_OK && reply.value == size,
        None => false,
    };
    vfs_close(handle);
    if !ok {
        write(b"shell: run: read failed\n");
        return;
    }

    let grants = [
        abi::CapGrant {
            src_slot: CAP_VFS as u32,
            rights: abi::CAP_WRITE,
        },
        abi::CapGrant {
            src_slot: CAP_DMA_GRANT as u32,
            rights: abi::CAP_READ | abi::CAP_WRITE,
        },
    ];
    let mut meta = abi::SpawnMeta {
        proc_slot: -1,
        reserved: 0,
    };
    if abi::spawn_image(dma_slice(dma, size as usize), &grants, &mut meta) != 0
        || meta.proc_slot < 0
    {
        write(b"shell: run: spawn failed\n");
        return;
    }

    let mut status = abi::WaitStatus {
        status: 0,
        reason: 0,
        reserved: 0,
    };
    if abi::wait(meta.proc_slot as u64, &mut status) != 0 {
        write(b"shell: run: wait failed\n");
    } else {
        write(b"run: exit status=");
        write_u64(status.status);
        write(b" reason=");
        write_u64(status.reason as u64);
        write(b"\n");
    }
    abi::cap_drop(meta.proc_slot as u64);
}

fn run_command(line: &[u8], dma: u64) {
    write_line(b"shell: > ", line);

    let (cmd, rest) = match line.iter().position(|&b| b == b' ') {
        Some(pos) => (&line[..pos], trim(&line[pos + 1..])),
        None => (line, &b""[..]),
    };

    match cmd {
        b"ls" => cmd_ls(if rest.is_empty() { b"/" } else { rest }),
        b"cat" => cmd_cat(rest, dma),
        b"write" => match rest.iter().position(|&b| b == b' ') {
            Some(pos) => cmd_write(&rest[..pos], trim(&rest[pos + 1..]), dma),
            None => {
                write(b"shell: usage: write <path> <text>\n");
            }
        },
        b"mkdir" => cmd_mkdir(rest),
        b"rm" => cmd_rm(rest),
        b"sync" => cmd_sync(),
        b"run" => cmd_run(rest, dma),
        b"exit" => abi::exit(0),
        _ => init_command(line),
    }
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    let mut result = [0u8; 16];
    if abi::dma_alloc(CAP_DMA, &mut result) != 0 {
        write(b"shell: dma alloc failed\n");
        abi::exit(1);
    }
    let dma = u64::from_le_bytes(result[0..8].try_into().unwrap());

    write(b"shell: ready\n");

    let mut line = [0u8; LINE_MAX];
    let mut len = 0usize;
    let mut byte = [0u8; 1];
    let mut esc_state = 0u8;

    loop {
        let n = abi::recv(CAP_IN, &mut byte);
        if n == u64::MAX || n == 0 {
            yield_now();
            continue;
        }
        let b = byte[0];

        // Drop ANSI escape sequences (arrow/function keys) instead of
        // appending them to the command line.
        if esc_state == 1 {
            if b == b'[' || b == b'O' {
                esc_state = 2;
            } else {
                esc_state = 0;
            }
            continue;
        }
        if esc_state == 2 {
            if (0x40..=0x7e).contains(&b) {
                esc_state = 0;
            }
            continue;
        }

        match b {
            0x1b => esc_state = 1,
            b'\r' | b'\n' => {
                if len > 0 {
                    run_command(&line[..len], dma);
                    len = 0;
                }
            }
            0x7f | 0x08 => {
                // Backspace/Delete: the serial driver already echoed the
                // byte, so just remove the previous character from the line.
                if len > 0 {
                    len -= 1;
                }
            }
            b if b < 0x20 => {}
            b if len < LINE_MAX => {
                line[len] = b;
                len += 1;
            }
            _ => {
                // Line overflow: drop the partial command.
                len = 0;
            }
        }
    }
}
