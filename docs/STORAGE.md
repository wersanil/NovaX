# NovaX 0.3.0 Storage Protocols

NovaX 0.3.0 keeps storage entirely in ring 3. Heart only discovers the
legacy virtio-blk PCI function and grants bounded `IoPort`, `Dma` and
`Endpoint` capabilities. The `blk` server owns the virtqueue; the `vfs`
server owns NXFS; the `initd` supervisor wires them together with explicit
capability grants.

## Block protocol (`blk_abi.rs`)

Requests are 24-byte little-endian records carried by `SYS_CALL`; the data
buffer travels as a `Shm` capability attached to the call. `lba` and
`count` are in 512-byte sectors.

| Offset | Type | Field |
|--------|------|-------|
| 0 | u32 | magic `0x4E56424B` (`"NVBK"`) |
| 4 | u32 | op |
| 8 | u64 | lba (sector) |
| 16 | u32 | count (sectors) |
| 20 | u32 | len (bytes, must equal `count * 512`) |

| Op | Name | Data cap |
|----|------|----------|
| 1 | `INFO` | none; reply carries capacity in sectors |
| 2 | `READ` | writable (`CAP_READ | CAP_WRITE`); device fills it |
| 3 | `WRITE` | read-only (`CAP_READ`); device reads it |
| 4 | `FLUSH` | none; requires `VIRTIO_BLK_F_FLUSH` if offered |

Reply (16 bytes): `{ status: i32, bytes: u32, capacity: u64 }`.

The driver maps the attached `Shm` capability, reads its physical address
from `MapInfo`, and places that address in the virtio-blk data descriptor.
It polls the used ring, reads the status byte, replies through the
one-shot reply capability, and drops the data capability (`SYS_CAP_DROP`)
so the caller's cspace is not exhausted.

The legacy virtio-blk device uses one queue (`VIRTIO_BLK_T_IN/OUT/FLUSH`),
a 64 KiB contiguous DMA window for descriptors/avail/used and the 16-byte
request header, and the caller's contiguous DMA window for payload data.

## VFS protocol (`vfs_abi.rs`)

Requests are 52-byte little-endian records carried by `SYS_CALL`. The
`abi::call` wrapper prepends the 12-byte capability header, so the total
message is exactly the 64-byte IPC limit. Paths are absolute and at most
20 bytes.

| Offset | Type | Field |
|--------|------|-------|
| 0 | u32 | magic `0x4E565646` (`"NVVF"`) |
| 4 | u32 | op |
| 8 | u32 | handle |
| 12 | u32 | flags |
| 16 | u64 | offset / readdir index |
| 24 | u32 | len |
| 28 | u32 | name_len |
| 32 | u8[20] | name |

Reply (64 bytes): `{ status: i32, value: u64, aux: u32, name_len: u32,
name[44] }`.

| Op | Name | Request | Reply |
|----|------|---------|-------|
| 1 | `OPEN` | path, flags | `value=handle`, `aux=kind` |
| 2 | `READ` | handle, offset, len, writable data cap | `value=bytes` |
| 3 | `WRITE` | handle, offset, len, read-only data cap | `value=bytes` |
| 4 | `CLOSE` | handle | — |
| 5 | `STAT` | path | `value=size`, `aux=kind` |
| 6 | `MKDIR` | path | — |
| 7 | `UNLINK` | path | — |
| 8 | `READDIR` | handle, index in offset | `value=inode`, `aux=kind`, `name` |
| 9 | `SYNC` | — | flushes the block device |

Open flags: `O_RDONLY=0`, `O_WRONLY=1`, `O_RDWR=2`, `O_CREAT=0x40`,
`O_TRUNC=0x200`. Kinds: `1=file`, `2=directory`.

Status codes: `0=OK`, `-1=EINVAL`, `-2=ENOENT`, `-3=ENOSPC`, `-4=EEXIST`,
`-5=ENOTDIR`, `-6=EISDIR`, `-7=EMFILE`, `-8=EIO`, `-9=EBADREQ`,
`-10=ENAMETOOLONG`.

The VFS is single-threaded. For `READ`/`WRITE` it maps the caller's `Shm`
capability at `0x5000_0000`, copies through its own 256 KiB DMA window at
`0x3000_0000`, and drops the capability after replying. Handles are
VFS-local integers (1..63); they are not kernel handles.

The VFS protocol requires absolute paths. The `shell` normalizes a
relative path by prepending `/` (there is no per-process cwd in 0.3.0), so
`mkdir pop` and `mkdir /pop` address the same directory. The shell also
handles Backspace/Delete (`0x7f`/`0x08`) and ignores ANSI escape
sequences from arrow/function keys.

## Capability flow

### Boot wiring

| Program | Caps |
|---------|------|
| `blk` | 0 `IoPort(BAR0)` R/W, 1 `Dma(64 KiB)` R/W, 2 `Endpoint(blk_ep)` R |
| `initd` | 0 `blk_ep` R/W, 1 `vfs_ep` R/W, 2 `init_ep` R/W, 3 `shell_in_ep` R/W, 4 `shell_reply_ep` R/W, 5 `Dma(256 KiB)` R/W, 6 `Notification` R/W/NOTIFY |
| `vfs` | 0 `blk_ep` W, 1 `vfs_ep` R, 2 `Dma(256 KiB)` R/W |
| `init` | 0 `init_ep` R, 1 `shell_reply_ep` W |
| `shell` | 0 `init_ep` W, 1 `shell_in_ep` R, 2 `shell_reply_ep` R, 3 `vfs_ep` W, 4 `Dma(256 KiB)` R/W, 5 `Dma(256 KiB)` R/W |

`initd` spawns `vfs`, `init` and `shell` with `SYS_SPAWN`, binds each
child's exit/fault to its notification, waits with `SYS_WAIT`, drops the
`Process` capability and restarts a dead service (up to five attempts).

### Mount without `/dev`

The kernel creates `blk_ep` and grants it to `blk` (receive) and to
`initd` (grant). `initd` derives a `CAP_WRITE` capability and passes it to
`vfs` at spawn. `vfs` mounts NXFS by calling `INFO`/`READ` on that
endpoint. There is no global device namespace.

### Bulk file I/O

1. `shell` calls `vfs` with `SYS_CALL`, attaching its `DmaMapped`
   capability as the data cap. The kernel converts it to a `Shm` view for
   the receiver.
2. `vfs` maps the `Shm` (`SYS_MAP_SHARED`), reads/writes blocks through
   its own DMA by calling `blk` with `CAP_DMA` attached, copies between
   the DMA and the mapped `Shm`, and drops the caller's capability.
3. `vfs` replies through the one-shot reply capability.

A `Shm` mapping is writable only when the capability carries `CAP_WRITE`.
The kernel keeps one shared window per process; `SYS_MAP_SHARED` replaces
the previous one.

### Run from file

`shell` reads `/bin/hello` into its DMA, calls `SYS_SPAWN_IMAGE` with the
image pointer/length and explicit `CapGrant[]` (VFS write + DMA grant
template), then blocks in `SYS_WAIT` until the child exits. A faulting
child reports `reason=1` and the exception vector in `status` (for
example `status=14` for a page fault).

## Kernel syscalls added in 0.3.0

| # | Syscall | Purpose |
|---|---------|---------|
| 27 | `SPAWN_IMAGE` | Load an ELF image from user memory (≤256 KiB) with explicit grants |
| 28 | `WAIT` | Wait for a `Process` capability and return `{status, reason}` |
| 29 | `CAP_DROP` | Drop a capability and its derivation subtree, releasing resources |

Existing 0.2.0 syscalls are unchanged. `SYS_MAP_SHARED` now honours
`CAP_WRITE` and replaces the caller's previous shared window.
