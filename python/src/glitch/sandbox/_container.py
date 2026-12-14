from __future__ import annotations

import ctypes
import json
import os
import select
import selectors
import signal
import socket
import stat
import subprocess
import sys
from collections.abc import Callable
from pathlib import Path
from time import monotonic, sleep
from types import FrameType

from ._protocol import MAX_BARS, MAX_INPUT, SOCKET_PATH, WALL_SECONDS, market_identity, read_frame, write_frame

PR_SET_DUMPABLE = 4


class JobTimeout(Exception):
    pass


class InvalidSignals(Exception):
    pass


def _evaluate(payload: bytes, count: int, check: Callable[[], None]) -> bytes:
    with subprocess.Popen(
        [sys.executable, "-I", "-S", "-B", "/app/worker.py"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env={},
        cwd="/app",
        close_fds=True,
    ) as process:
        try:
            output = _exchange(process, payload, count + 1, check)
        finally:
            if process.poll() is None:
                process.kill()
        if process.returncode != 0:
            raise InvalidSignals
    if len(output) != count + 1 or output[:1] != b"S" or any(value not in (0, 1, 2, 255) for value in output[1:]):
        raise InvalidSignals
    return output


def _exchange(process: subprocess.Popen[bytes], payload: bytes, expected: int, check: Callable[[], None]) -> bytes:
    assert process.stdin is not None and process.stdout is not None
    stdin, stdout = process.stdin, process.stdout
    pending = memoryview(payload)
    output = bytearray()
    with selectors.DefaultSelector() as selector:
        for pipe, event in ((stdin, selectors.EVENT_WRITE), (stdout, selectors.EVENT_READ)):
            os.set_blocking(pipe.fileno(), False)
            selector.register(pipe, event)
        while selector.get_map() or process.poll() is None:
            check()
            for key, _ in selector.select(0.05):
                if key.fileobj is stdin:
                    try:
                        pending = pending[os.write(key.fd, pending[:65536]) :]
                    except BlockingIOError:
                        continue
                    except BrokenPipeError:
                        pending = pending[:0]
                    if not pending:
                        selector.unregister(stdin)
                        stdin.close()
                else:
                    chunk = os.read(key.fd, expected + 1 - len(output))
                    if not chunk:
                        selector.unregister(stdout)
                    output.extend(chunk)
                    if len(output) > expected:
                        raise InvalidSignals
    return bytes(output)


def _job(conn: socket.socket) -> None:
    deadline = monotonic() + WALL_SECONDS - 0.25

    def check_time() -> None:
        if monotonic() >= deadline:
            raise JobTimeout

    def check_worker() -> None:
        check_time()
        if select.select([conn], [], [], 0)[0]:
            raise EOFError("job lease closed")

    try:
        payload = read_frame(conn, MAX_INPUT, check_time)
        job = json.loads(payload)
        if not isinstance(job, list) or not 4 <= len(job) <= 5:
            raise ValueError("Expected source, bars, funding, parameters and optional market")
        source, bars, funding, _, *extra = job
        if not isinstance(source, str) or not isinstance(bars, list) or not isinstance(funding, list):
            raise ValueError("Expected source text and arrays of bars and funding")
        market_identity(extra)
        count = len(bars)
        if not 1 <= count <= MAX_BARS or len(funding) > MAX_BARS or len(source) > 65536:
            raise ValueError("job input exceeds its budget")
        output = _evaluate(payload, count, check_worker)
    except JobTimeout:
        deadline += 0.1
        write_frame(conn, b"T", check_time)
        return
    except (InvalidSignals, ValueError, TypeError, IndexError, KeyError, RecursionError):
        output = b"E"
    write_frame(conn, output, check_time)


def _verify_runtime(cgroup: Path, interfaces: Path, queues: Path) -> None:
    for name, expected in {
        "memory.max": ("134217728",),
        "memory.swap.max": ("0",),
        "pids.max": ("16",),
        "cpu.max": ("100000", "100000"),
    }.items():
        if tuple((cgroup / name).read_text().split()) != expected:
            raise RuntimeError(f"Strategy runner requires the configured {name} limit")
    if {entry.name for entry in interfaces.iterdir()} != {"lo"}:
        raise RuntimeError("Strategy runner requires loopback-only networking")
    try:
        mount = queues.stat()
    except FileNotFoundError:
        return
    if not stat.S_ISDIR(mount.st_mode) or not os.statvfs(queues).f_flag & os.ST_RDONLY:
        raise RuntimeError("Strategy runner requires a read-only /dev/mqueue")


def _stop(signum: int, frame: FrameType | None) -> None:
    raise SystemExit(0)


def main() -> None:
    if os.getpid() != 1:
        raise RuntimeError("Strategy runner must be PID 1 in its private PID namespace")
    signal.signal(signal.SIGTERM, _stop)
    signal.signal(signal.SIGINT, _stop)
    started = monotonic()
    _verify_runtime(Path("/sys/fs/cgroup"), Path("/sys/class/net"), Path("/dev/mqueue"))
    if not os.statvfs("/tmp").f_flag & os.ST_RDONLY:
        raise RuntimeError("Strategy runner requires a read-only /tmp")
    # Workers run as the same non-root UID. Hide the trusted parent's memory
    # and descriptors, including the job socket, from /proc and ptrace.
    if ctypes.CDLL(None).prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) != 0:
        raise RuntimeError("Could not protect the runner supervisor")
    with socket.socket(socket.AF_UNIX) as conn:
        while True:
            try:
                conn.connect(SOCKET_PATH)
                break
            except (FileNotFoundError, ConnectionRefusedError):
                sleep(0.1)
        conn.setblocking(False)
        try:
            _job(conn)
        except (EOFError, OSError, JobTimeout):
            pass
    # Docker resets restart backoff once a container has run for ten seconds.
    # No worker or job socket survives this wait.
    sleep(max(0, 10.1 - (monotonic() - started)))


if __name__ == "__main__":
    main()
