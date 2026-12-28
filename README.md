<p align="center">
  <img src="docs/assets/logo.png" alt="NovaX Logo" width="420">
</p>

<h1 align="center">NovaX</h1>

<p align="center">
  <b>Multicore Capability-Based Microkernel OS in Pure Rust</b><br>
  <code>#![no_std]</code> · <code>x86_64</code> · GPLv3 License · Part of <b>FreeMind Soft</b>
</p>

<p align="center">
  <a href="https://github.com"><img alt="no_std" src="https://img.shields.io/badge/no__std-100%25-22d3ee?style=flat-square&labelColor=0b0f14"></a>
  <a href="https://github.com"><img alt="x86_64" src="https://img.shields.io/badge/arch-x86__64-22d3ee?style=flat-square&labelColor=0b0f14"></a>
  <a href="LICENSE"><img alt="GPLv3" src="https://img.shields.io/badge/license-GPLv3-22d3ee?style=flat-square&labelColor=0b0f14"></a>
  <a href="https://github.com"><img alt="FreeMind Soft" src="https://img.shields.io/badge/FreeMind_Soft-project-39ff14?style=flat-square&labelColor=0b0f14"></a>
</p>

<p align="center"><sub>v0.3.0 · Storage, Process Lifecycle &amp; Supervisor · <a href="docs/ARCHITECTURE.md">Architecture</a></sub></p>

---

## // 00 — PHILOSOPHY

NovaX keeps the kernel small and authority explicit.

- **No root.** There is no superuser, no `sudo`, no ambient authority. A server can touch only what its 16-slot capability space grants.
- **Capabilities, not names.** There are no global handles, no `/dev` namespace, no implicit access. Every syscall is checked against `cspace`.
- **Drivers are servers.** Serial, keyboard, shell, init and the virtio-net driver run in ring 3 and speak capability-checked IPC.
- **Zero bloat.** No libc, no VFS/filesystem, no ACPI, no network stack in ring 0. `Heart` routes; userspace decides.

The result is a small multicore microkernel that is easy to audit and hard to accidentally over-privilege.

## // 01 — ARCHITECTURE

```
+----------------------------------------------------------------------+
| RING 3 - SERVERS                                                     |
|                                                                      |
|  serial   kbd   fb   net   blk        vfs        initd   init  shell  |
|  COM1     PS/2  GOP  virtio virtio     NXFS       spawn/  cmd   line   |
|  IRQ4     IRQ1       -net  -blk        file ops   wait    reply files  |
|     \      |     |      |      |          |          |       |     |   |
|      +-----+-----+------+------+----------+----------+-------+-----+   |
|                     capability-checked IPC + notifications            |
+-------------------------------|--------------------------------------+
                                | syscall / message
+-------------------------------|--------------------------------------+
| RING 0 - HEART                                                       |
|                                                                      |
|  paging  SMP  scheduler  IPC  capabilities  IRQ routing  ELF loader  |
|                                                                      |
|  no drivers  no filesystem  no block protocol  no policy  no root    |
+----------------------------------------------------------------------+
```

`Heart` owns only what cannot safely live in userspace: physical frames,
4-level paging, per-CPU scheduling, endpoint IPC, capability checks and
IRQ routing. Everything else is a ring-3 server.

### Capability space

```
cspace[16] = { kind, rights, cdt_node }

  Endpoint(id)       message queue
  Irq(n)             legacy ISA line
  IoPort(base,len)   bounded port window
  Dma(len)           bounded DMA window
  Mmio(paddr,len)    physical MMIO window
  Notification(id)   async event mask
  Reply(id)          one-shot call reply
  Process(tid)       child handle (tid stays kernel-private)
  Shm(phys,len)      read-only shared buffer

  CAP_READ | CAP_WRITE | CAP_NOTIFY
```

Every derived capability has a node in a static derivation tree, so
`SYS_CAP_REVOKE` can transitively revoke children and unmap their MMIO,
DMA and shared windows.

A capability is the only way to reach a kernel object. There is no root
capability, no inheritance by name and no global port table.

## // 02 — QUICK START

### Dependencies

- Rust nightly `nightly-2025-06-01` (pinned by `rust-toolchain.toml`)
- target `x86_64-unknown-none`
- `xorriso`
- `qemu-system-x86_64`
- `git`, `make` and a C compiler (used by `tools/fetch_limine.sh`)

```bash
rustup toolchain install nightly-2025-06-01 \
  --component rust-src \
  --component llvm-tools-preview \
  --component rustfmt \
  --component clippy \
  --target x86_64-unknown-none
```

Debian/Ubuntu package names:

```bash
sudo apt install xorriso qemu-system-x86 build-essential git
```

### Build and boot

```bash
git clone https://github.com/wersanil/NovaX.git
cd novax

./tools/fetch_limine.sh
cargo build --release -p novax_heart
./tools/mkfs.sh --image build/disk.img --fresh
./tools/mkiso.sh
./tools/qemu_run.sh
```

`qemu_run.sh` boots `build/novax.iso` with q35, 2 CPUs, a legacy
virtio-net device and a legacy virtio-blk disk backed by `build/disk.img`.
The disk holds an NXFS v1 filesystem with `/readme.txt`, `/bin/hello` and
`/bin/crash`; the kernel and all storage services still run without any
built-in filesystem.

In the shell, Backspace/Delete edit the current line and ANSI escape
sequences from arrow/function keys are ignored. File paths may be absolute
(`/data/x`) or root-relative (`data/x`); the shell prepends `/`.

### Checks

| Script | What it proves |
|--------|----------------|
| `./tools/test.sh` | kernel self-tests; success is QEMU exit 33 |
| `./tools/m6_test.sh` | COM1 IRQ4 + PS/2 IRQ1 through IPC |
| `./tools/m7_test.sh` | `shell -> init -> shell`, `echo hello` |
| `./tools/m8_test.sh` | 2 CPUs, workers on cpu0/cpu1, M5–M7 regressions |
| `./tools/m9_test.sh` | virtio-net ARP + ICMP ping, M5–M8 regressions |
| `./tools/v02_test.sh` | v0.2 mint/revoke, reply-cap, notification, respawn |
| `./tools/v03_test.sh` | NXFS VFS, file ops, run-from-file, supervisor respawn, persistence after reboot |

```bash
./tools/test.sh
./tools/m6_test.sh
./tools/m7_test.sh
./tools/m8_test.sh
./tools/m9_test.sh
./tools/v02_test.sh
./tools/v03_test.sh
```

## // 03 — REFERENCE BOOT LOG

Trimmed QEMU output from the M9 run (2 CPUs, virtio-net, ICMP ping):

```text
NovaX booting...
hhdm offset: 0xffff800000000000
memmap entries: 18
frames total: 130862, free: 130341
heap:  1024 KiB @ 0xffffffff90000000
ioapic: id=0, version=0x20, entries=24
lapic: bsp id=0, virt=0xffffffffb0000000
smp: 2 cpu(s) reported by limine
Milestone 5: OK
Milestone 6: userspace drivers spawned
Milestone 7: init + shell spawned
pci: virtio-net 1af4:1000 io=0xc040+0x20 irq=11
Milestone 9: virtio-net driver spawned
smp: cpu1 online
Milestone 8: smp online (2 of 2 cpu(s))
smp: worker A running on cpu 0
smp: worker B running on cpu 1
net: mac 52:54:00:12:34:56
net: link up
net: arp reply from 10.0.2.2
net: ping 10.0.2.2 seq=1 ok
net: ping 10.0.2.2 seq=2 ok
net: ping 10.0.2.2 seq=3 ok
net: ping 10.0.2.2 ok
```

## // 04 — REPOSITORY MAP

```
kernel/heart/      ring-0 microkernel: paging, SMP, scheduler, IPC, caps
kernel/memory/     frame allocator + 4-level paging (standalone no_std crate)
userspace/         ring-3 servers + common/abi.rs
tools/             Limine fetch, ISO build, QEMU checks
docs/              architecture notes and assets
```

Deep dive: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## // 05 — WHAT'S NEW IN v0.3.0

v0.3.0 adds userspace storage, process lifecycle and a service
supervisor. The v0.2.0 ABI is unchanged; new calls continue at syscall 27.

- **Userspace virtio-blk** — a ring-3 driver (`blk`) owns the legacy
  virtqueue, supports `INFO`/`READ`/`WRITE`/`FLUSH` over `SYS_CALL`, and
  uses only granted `IoPort`, `Dma` and `Endpoint` capabilities. The
  kernel only discovers the PCI function.
- **NXFS v1 + VFS** — a small read/write filesystem (4 KiB blocks, fixed
  inodes, directories) implemented by the `vfs` server. Mounting is
  passing a block-device endpoint capability; there is no global `/dev`.
  See `docs/NXFS.md` and `docs/STORAGE.md`.
- **Bulk file I/O** — `Shm` mappings honour `CAP_WRITE`, and
  `SYS_MAP_SHARED` replaces the caller's previous window. Servers map a
  caller's `DmaMapped` buffer, copy through their own DMA, and release
  the capability with `SYS_CAP_DROP`.
- **Process lifecycle** — `SYS_SPAWN_IMAGE` loads an ELF from memory
  (≤256 KiB); `SYS_WAIT` blocks on a `Process` capability and returns
  `{status, reason}` (exit code or fault vector). `SYS_CAP_DROP` releases
  a capability and its CDT subtree with targeted DMA/Shm cleanup.
- **Supervisor (`initd`)** — spawns `vfs`, `init` and `shell` with
  explicit grants, observes exit/fault through notifications + `SYS_WAIT`,
  and restarts dead services.
- **Shell file commands** — `ls`, `cat`, `write`, `mkdir`, `rm`, `sync`,
  `run` (spawns an ELF read from NXFS and prints its exit status), `exit`.
- **Persistence** — `tools/v03_test.sh` writes a file, syncs, reboots the
  same disk image and reads it back.
- **Contiguous DMA + CDT cleanup** — the frame allocator provides
  physically contiguous runs for legacy virtio, and capability cleanup
  frees only the matching DMA/Shm window.

## // 06 — STATUS

v0.3.0 is a working research kernel, not a general-purpose OS.

- Graphics runs over the boot-time GOP/VBE linear framebuffer via userspace/fb (no runtime modesetting or 2D/3D hardware acceleration yet).
- Legacy virtio only; net and block drivers poll the used ring (no MSI-X).
- Networking is ARP + ICMP only; no DHCP, UDP or TCP.
- Storage is NXFS v1 on one virtio-blk device: no journaling, one mount, absolute paths, one VFS endpoint as the authority over the tree; `sync` flushes the device.
- Process model: `SYS_SPAWN` for embedded services and `SYS_SPAWN_IMAGE` for ELFs from files; `SYS_WAIT` reports exit code or fault vector. No fork/exec, ACPI or SMAP/SMEP.
- Fixed limits: 16 caps per thread, 64-byte messages, 1024-message queues, 8 CPUs, one DMA/shared/MMIO window per process, 256 CDT nodes, 64 VFS handles.

These are deliberate scope choices for an auditable core, not hidden
shortcuts. The full list lives in the architecture document.

## // 07 — FREEMIND SOFT

> **FreeMind Soft** — systems software, low-level engineering, open source.

- Author: [GitHub profile](https://github.com/wersanil) <!-- TODO: replace with the author profile URL -->
- Telegram: [FreeMind Soft Telegram](https://t.me/freemind_soft) <!-- TODO: replace with the channel URL -->

## // 08 — LICENSE

NovaX is released under the GNU General Public License v3.0.
See [LICENSE](LICENSE).

---

<p align="center"><sub>NovaX v0.3.0 · FreeMind Soft · small kernel, explicit authority</sub></p>
