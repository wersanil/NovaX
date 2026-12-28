#!/usr/bin/env python3
"""NovaX 0.3.0 integration check: VFS file ops, run-from-file, persistence.

Phase 1 writes /data/persist.txt, syncs, reads it back, lists /, runs
/bin/hello from NXFS and checks the exit status plus the legacy echo path.
Phase 2 boots the same disk image again and reads /data/persist.txt.
"""

import select
import socket
import sys
import time


def connect(path: str, timeout: float = 20.0) -> socket.socket:
    deadline = time.time() + timeout
    last: Exception | None = None
    while time.time() < deadline:
        try:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.connect(path)
            s.setblocking(False)
            return s
        except OSError as e:
            last = e
            time.sleep(0.1)
    raise SystemExit(f"cannot connect to {path}: {last}")


def main() -> int:
    phase, ser_path, log_path = sys.argv[1:4]
    ser = connect(ser_path)
    buf = bytearray()

    def pump(seconds: float) -> None:
        end = time.time() + seconds
        while time.time() < end:
            r, _, _ = select.select([ser], [], [], 0.05)
            if not r:
                continue
            try:
                data = ser.recv(8192)
            except BlockingIOError:
                continue
            if not data:
                return
            buf.extend(data)

    def wait_for(needle: bytes, timeout: float) -> bool:
        end = time.time() + timeout
        while time.time() < end:
            if needle in buf:
                return True
            pump(0.1)
        return needle in buf

    def wait_count(needle: bytes, count: int, timeout: float) -> bool:
        end = time.time() + timeout
        while time.time() < end:
            if buf.count(needle) >= count:
                return True
            pump(0.1)
        return buf.count(needle) >= count

    def wait_after(marker: bytes, needle: bytes, timeout: float) -> bool:
        if not wait_for(marker, timeout):
            return False
        end = time.time() + timeout
        while time.time() < end:
            idx = buf.find(marker)
            if idx >= 0 and needle in buf[idx + len(marker):]:
                return True
            pump(0.1)
        idx = buf.find(marker)
        return idx >= 0 and needle in buf[idx + len(marker):]

    failures = []

    if not wait_for(b"shell: ready", 25.0):
        failures.append("shell did not become ready")
    if not wait_for(b"vfs: mounted", 25.0):
        failures.append("VFS did not mount NXFS")

    if phase == "1":
        ser.sendall(b"mkdir /data\n")
        if not wait_for(b"mkdir: ok", 10.0):
            failures.append("mkdir /data failed")

        ser.sendall(b"write /data/persist.txt hello\n")
        if not wait_for(b"write: ok", 10.0):
            failures.append("write /data/persist.txt failed")

        ser.sendall(b"sync\n")
        if not wait_for(b"sync: done", 10.0):
            failures.append("sync failed")

        ser.sendall(b"cat /data/persist.txt\n")
        if not wait_after(b"shell: > cat /data/persist.txt", b"hello", 10.0):
            failures.append("cat /data/persist.txt did not return hello")

        ser.sendall(b"ls /\n")
        for name in (b"ls: readme.txt", b"ls: bin", b"ls: data"):
            if not wait_for(name, 10.0):
                failures.append(f"ls / missing {name.decode()}")

        ser.sendall(b"run /bin/hello\n")
        if not wait_for(b"Hello from ring 3!", 15.0):
            failures.append("run /bin/hello did not print its banner")
        if not wait_for(b"run: exit status=0 reason=0", 15.0):
            failures.append("run /bin/hello did not report exit status 0")

        ser.sendall(b"echo hello\n")
        if not wait_for(b"shell: result=hello", 10.0):
            failures.append("legacy shell -> init echo path regressed")

        ser.sendall(b"run /bin/crash\n")
        if not wait_for(b"crash: faulting now", 15.0):
            failures.append("run /bin/crash did not start")
        if not wait_for(b"run: exit status=14 reason=1", 15.0):
            failures.append("run /bin/crash did not report fault status 14/1")

        ser.sendall(b"exit\n")
        if not wait_for(b"initd: shell died status=0 reason=0", 15.0):
            failures.append("supervisor did not observe shell exit")
        if not wait_count(b"initd: started shell", 2, 15.0):
            failures.append("supervisor did not restart the shell")
        if not wait_count(b"shell: ready", 2, 15.0):
            failures.append("restarted shell did not become ready")
    else:
        ser.sendall(b"cat /data/persist.txt\n")
        if not wait_after(b"shell: > cat /data/persist.txt", b"hello", 10.0):
            failures.append("/data/persist.txt did not survive reboot")

    pump(0.5)
    with open(log_path, "wb") as f:
        f.write(bytes(buf))

    if b"KERNEL PANIC" in bytes(buf):
        failures.append("kernel panic during the run")
    if b"DOUBLE FAULT" in bytes(buf):
        failures.append("double fault during the run")

    text = bytes(buf).decode("utf-8", "replace")
    print(f"--- serial tail (phase {phase}) ---")
    print("\n".join(text.splitlines()[-20:]))
    print("-------------------")

    if failures:
        for f in failures:
            print(f"FAIL: {f}")
        return 1
    if phase == "1":
        print("V03 PHASE 1 PASSED (VFS ops, run-from-file, exit status)")
    else:
        print("V03 PHASE 2 PASSED (persistence after reboot)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
