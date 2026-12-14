import os
import socket
import struct
import subprocess
import sys
from pathlib import Path
from time import monotonic

import pytest
from glitch.sandbox._container import InvalidSignals, _exchange, _job, _verify_runtime
from glitch.sandbox._protocol import read_frame


def test_job_rejects_malformed_input_without_running_worker() -> None:
    client, runner = socket.socketpair()

    def check() -> None:
        assert monotonic() < deadline

    with client, runner:
        body = b'["draft", [], [], null]'
        os.write(client.fileno(), struct.pack("!I", len(body)) + body)
        _job(runner)
        deadline = monotonic() + 1
        assert read_frame(client, 1, check) == b"E"


def test_exchange_rejects_extra_worker_bytes() -> None:
    deadline = monotonic() + 2

    def check() -> None:
        assert monotonic() < deadline, "timed out draining worker output"

    with subprocess.Popen(
        [sys.executable, "-I", "-c", "import os; os.read(0, 1); os.write(1, b'123')"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
    ) as worker:
        with pytest.raises(InvalidSignals):
            _exchange(worker, b"input", 2, check)


@pytest.fixture
def runner_paths(tmp_path: Path) -> tuple[Path, Path, Path]:
    cgroup, interfaces, queues = (tmp_path / name for name in ("cgroup", "interfaces", "mqueue"))
    cgroup.mkdir()
    interfaces.mkdir()
    (interfaces / "lo").touch()
    for name, value in {
        "memory.max": "134217728",
        "memory.swap.max": "0",
        "pids.max": "16",
        "cpu.max": "100000 100000",
    }.items():
        (cgroup / name).write_text(value + "\n")
    return cgroup, interfaces, queues


@pytest.mark.parametrize(
    ("limit", "value"),
    [
        ("memory.max", "max"),
        ("memory.swap.max", "4096"),
        ("pids.max", "17"),
        ("cpu.max", "max 100000"),
    ],
)
def test_runner_rejects_unverified_limit(runner_paths: tuple[Path, Path, Path], limit: str, value: str) -> None:
    _verify_runtime(*runner_paths)
    (runner_paths[0] / limit).write_text(value)
    with pytest.raises(RuntimeError, match=rf"configured {limit} limit"):
        _verify_runtime(*runner_paths)


def test_runner_rejects_missing_limit(runner_paths: tuple[Path, Path, Path]) -> None:
    (runner_paths[0] / "memory.max").unlink()
    with pytest.raises(FileNotFoundError):
        _verify_runtime(*runner_paths)


def test_runner_rejects_other_network_interfaces(runner_paths: tuple[Path, Path, Path]) -> None:
    (runner_paths[1] / "eth0").touch()
    with pytest.raises(RuntimeError, match="loopback-only"):
        _verify_runtime(*runner_paths)


def test_runner_rejects_writable_queue_mount(runner_paths: tuple[Path, Path, Path]) -> None:
    runner_paths[2].mkdir()
    with pytest.raises(RuntimeError, match="read-only /dev/mqueue"):
        _verify_runtime(*runner_paths)


def test_hung_worker_returns_wall_clock_timeout(monkeypatch: pytest.MonkeyPatch) -> None:
    from collections.abc import Callable

    from glitch.sandbox import _container

    def blocked_worker(payload: bytes, count: int, check: Callable[[], None]) -> bytes:
        with subprocess.Popen(
            [sys.executable, "-I", "-c", "import time; time.sleep(3)"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
        ) as child:
            try:
                return _exchange(child, payload, count + 1, check)
            finally:
                child.kill()

    monkeypatch.setattr(_container, "WALL_SECONDS", 0.45)
    monkeypatch.setattr(_container, "_evaluate", blocked_worker)
    client, runner = socket.socketpair()
    with client, runner:
        body = b'["draft", [1], [], null]'
        client.sendall(struct.pack("!I", len(body)) + body)
        _job(runner)
        client.settimeout(1)
        assert client.recv(5) == struct.pack("!I", 1) + b"T"


@pytest.mark.parametrize("extra", [[[]], [["BTC"]], [["", "venue"]], [["BTC", 1]], [["BTC", "venue"], {}]])
def test_reject_invalid_market_identity(extra: list[object]) -> None:
    from glitch.sandbox._protocol import market_identity

    with pytest.raises(ValueError, match="asset and venue"):
        market_identity(extra)
