from __future__ import annotations

import ctypes
import errno
import hashlib
import json
import os
import socket
import subprocess
import sys
from collections.abc import Callable
from functools import partial
from pathlib import Path
from time import monotonic
from unittest.mock import patch

SCMP_ACT_ERRNO = 0x00050000
SCMP_ACT_ALLOW = 0x7FFF0000

probe = Path("/landlock-probe")
sentinel = probe / "sentinel"
sentinel.write_text("test-only input")
assert os.access(probe, os.W_OK)
command = [sys.executable, "-I", "-S", "-B"]
check = """
import errno
import sys
sys.path.insert(0, "/app")
from worker import _restrict
_restrict()
for action in (lambda: open("/landlock-probe/sentinel"), lambda: open("/landlock-probe/marker", "x")):
    try:
        action()
    except OSError as error:
        assert error.errno == errno.EACCES
    else:
        raise AssertionError("Landlock allowed access outside the runtime")
"""
subprocess.run([*command, "-c", check], env={}, timeout=5, check=True)
command.append("/app/worker.py")
payload = [
    "trigger('candle', '1h')\ntarget = 0",
    [[0, "100", "100", "100", "100"]],
    [],
    None,
]
worker = subprocess.run(command, input=json.dumps(payload).encode(), capture_output=True, env={}, timeout=5, check=True)
assert worker.stdout == b"S\x00"
assert list(probe.iterdir()) == [sentinel]


def check_compound_worker() -> None:
    from runner import _container
    from runner._protocol import MAX_DECISION_BYTES, read_frame, write_frame

    snapshot = "a" * 64
    decision = "b" * 64

    def job(source: str) -> bytes:
        request = json.dumps(
            {"version": 2, "source": source, "snapshot_id": snapshot, "decision_id": decision, "params": None}
        ).encode()
        deadline = monotonic() + 15

        def check() -> None:
            if monotonic() >= deadline:
                raise TimeoutError("Compound worker probe timed out")

        client, supervisor = socket.socketpair()
        with client, supervisor:
            client.setblocking(False)
            supervisor.setblocking(False)
            write_frame(client, request, check)
            _container._job(supervisor)
            return read_frame(client, MAX_DECISION_BYTES + 1, check)

    source = 'position("basket").open()'
    result = job(source)
    assert result[:1] == b"C", result
    assert json.loads(result[1:]) == {
        "version": 2,
        "source_sha256": hashlib.sha256(source.encode()).hexdigest(),
        "snapshot_id": snapshot,
        "decision_id": decision,
        "actions": [{"group_key": "basket", "action": {"kind": "open"}}],
    }
    print("ok: restricted worker returned a framed compound decision")

    oversized = """
targets = {("l" * 126) + str(index): 1 for index in range(8)}
for group in range(64):
    position(("g" * 126) + str(group)).rebalance(targets)
"""
    assert job(oversized) == b"E"
    print("ok: restricted worker rejected an oversized compound decision")

    exchange = _container._exchange

    def corrupt(
        remove_header: bool, process: subprocess.Popen[bytes], payload: bytes, limit: int, check: Callable[[], None]
    ) -> bytes:
        raw = exchange(process, payload, limit, check)
        assert raw[:1] == b"C" and raw[5:] == result[1:]
        return raw[5:] if remove_header else raw[:-1]

    for remove_header in (True, False):
        with patch.object(_container, "_exchange", partial(corrupt, remove_header)):
            assert job(source) == b"E"
    print("ok: supervisor rejected unframed and truncated versions of real worker output")

    for attempted_access in ("import socket", "open('/landlock-probe/sentinel')"):
        assert job(f"{source}\n{attempted_access}") == b"E", attempted_access
    print("ok: restricted worker rejected network import and filesystem access in compound jobs")


sys.path.insert(0, "/app")
check_compound_worker()

seccomp = ctypes.CDLL("libseccomp.so.2")
seccomp.seccomp_init.argtypes = [ctypes.c_uint32]
seccomp.seccomp_init.restype = ctypes.c_void_p
seccomp.seccomp_rule_add.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int, ctypes.c_uint]
seccomp.seccomp_syscall_resolve_name.argtypes = [ctypes.c_char_p]
seccomp.seccomp_syscall_resolve_name.restype = ctypes.c_int
seccomp.seccomp_load.argtypes = [ctypes.c_void_p]
seccomp.seccomp_release.argtypes = [ctypes.c_void_p]
context = seccomp.seccomp_init(SCMP_ACT_ALLOW)
assert context
try:
    create = seccomp.seccomp_syscall_resolve_name(b"landlock_create_ruleset")
    assert create >= 0
    assert seccomp.seccomp_rule_add(context, SCMP_ACT_ERRNO | errno.ENOSYS, create, 0) == 0
    assert seccomp.seccomp_load(context) == 0
finally:
    seccomp.seccomp_release(context)
worker = subprocess.run(
    command, input=json.dumps(payload).encode(), capture_output=True, env={}, timeout=5, check=False
)
assert worker.returncode != 0 and not worker.stdout
assert b"Strategy worker requires Landlock ABI 3 or later" in worker.stderr, worker.stderr
