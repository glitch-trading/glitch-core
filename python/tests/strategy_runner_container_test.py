import json
import os
import socket
import struct
import subprocess
import sys
from pathlib import Path
from time import monotonic

import pytest
from glitch.sandbox._container import InvalidSignals, _exchange, _job, _verify_runtime
from glitch.sandbox._protocol import read_frame, write_frame


@pytest.mark.parametrize(
    "body",
    [
        b'["draft", [], [], null]',
        b'["draft", [1], []]',
        b'["draft", [1], [], null, ["BTC", "venue"], null]',
        b'["draft", "bar", [], null]',
        b'[{"draft": 1}, [1], [], null]',
        b'["draft", [1], {}, null]',
        b'{"draft": 0, "bar": 0, "funding": 0, "params": 0}',
        b'{"version":2,"version":2,"source":"","params":null,"snapshot_id":"'
        + b"a" * 64
        + b'","decision_id":"'
        + b"b" * 64
        + b'"}',
        b'{"version":3,"source":"","params":null,"snapshot_id":"'
        + b"a" * 64
        + b'","decision_id":"'
        + b"b" * 64
        + b'"}',
        b'{"version":2,"source":"","snapshot_id":"","decision_id":"","params":null}',
    ],
)
def test_job_rejects_malformed_input_without_running_worker(body: bytes, monkeypatch: pytest.MonkeyPatch) -> None:
    from glitch.sandbox import _container

    def unexpected_worker(*args: object) -> bytes:
        pytest.fail("malformed request reached the worker")

    monkeypatch.setattr(_container, "_evaluate", unexpected_worker)
    client, runner = socket.socketpair()

    def check() -> None:
        assert monotonic() < deadline

    with client, runner:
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


@pytest.mark.parametrize(
    ("worker_output", "status", "reply"),
    [(b"S\x01", 0, b"S\x01"), (b"S", 0, b"E"), (b"S", 7, b"E"), (b"S\x01", 7, b"E")],
)
def test_job_publishes_only_complete_successful_worker_output(
    worker_output: bytes, status: int, reply: bytes, monkeypatch: pytest.MonkeyPatch
) -> None:
    launch = subprocess.Popen

    def fixture_worker(_command: list[str], **_kwargs: object) -> subprocess.Popen[bytes]:
        script = f"import os; os.read(0, 4096); os.write(1, {worker_output!r}); os._exit({status})"
        return launch(
            [sys.executable, "-I", "-S", "-B", "-c", script],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env={},
        )

    monkeypatch.setattr(subprocess, "Popen", fixture_worker)
    client, runner = socket.socketpair()

    def check() -> None:
        assert monotonic() < deadline

    with client, runner:
        body = b'["draft", [1], [], null]'
        os.write(client.fileno(), struct.pack("!I", len(body)) + body)
        _job(runner)
        deadline = monotonic() + 1
        assert read_frame(client, 2, check) == reply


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


@pytest.mark.parametrize(
    ("worker_output", "status", "hang", "expected"),
    [
        (b"C\x00\x00\x00\x02{}", 0, False, b"C{}"),
        (b"C\x00\x00\x00\x03{}", 0, False, b"E"),
        (b"C\x00\x00\x00\x02{}", 7, False, b"E"),
        (b"S\x01", 0, False, b"E"),
        (b"C\x00\x00\x00\x02{}", 0, True, b"T"),
    ],
)
def test_compound_job_publishes_only_complete_successful_response(
    worker_output: bytes, status: int, hang: bool, expected: bytes, monkeypatch: pytest.MonkeyPatch
) -> None:
    from glitch.sandbox import _container

    popen = subprocess.Popen

    def launch(*args: object, **kwargs: object) -> subprocess.Popen[bytes]:
        finish = "import time; time.sleep(10)" if hang else f"sys.exit({status})"
        return popen(
            [
                sys.executable,
                "-c",
                f"import sys; sys.stdin.buffer.read(); sys.stdout.buffer.write({worker_output!r}); "
                f"sys.stdout.buffer.flush(); {finish}",
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
        )

    monkeypatch.setattr(subprocess, "Popen", launch)
    if hang:
        monkeypatch.setattr(_container, "WALL_SECONDS", 0.75)
    payload = json.dumps(
        {
            "version": 2,
            "source": "",
            "params": None,
            "snapshot_id": "a" * 64,
            "decision_id": "b" * 64,
        }
    ).encode()
    client, runner = socket.socketpair()
    with client, runner:
        write_frame(client, payload, lambda: None)
        _job(runner)
        assert read_frame(client, 64, lambda: None) == expected
