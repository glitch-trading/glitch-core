from __future__ import annotations

import json
import socket
import struct
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Event
from time import monotonic, sleep

import pytest
from glitch import sandbox
from glitch.sandbox._protocol import MAX_DECISION_BYTES, MAX_INPUT, read_frame, write_frame
from glitch.sandbox._worker import _compound

SNAPSHOT = "a" * 64
DECISION = "b" * 64
SOURCE = 'position("basket").open()'


def plan() -> bytes:
    root = Path(__file__).resolve().parents[2]
    fixture = root / "crates/glitch-engine/fixtures/position-plan-v2/corpus.json"
    data = json.loads(fixture.read_bytes())["valid"]["identities"]["plan"]
    group = data["groups"][0]
    group["key"] = "basket"
    group["legs"] = [leg for leg in group["legs"] if leg["key"] != "btc_b"]
    return json.dumps(data).encode()


@pytest.mark.parametrize(
    ("case", "error"),
    [
        ("ok", None),
        ("noop", None),
        ("source", "compiled source"),
        ("unsupported", "complete version 2"),
        ("decimal", "invalid for the position plan"),
        ("crash", "before returning valid compound output"),
        ("stale", "expected snapshot"),
        ("conflict", "overlapping actions"),
        ("unknown", "invalid for the position plan"),
        ("scalar", "malformed compound"),
        ("timeout", "wall-clock budget"),
        ("oversized", "invalid response"),
        ("truncated", "invalid response"),
    ],
)
def test_compound_host_socket(tmp_path: Path, case: str, error: str | None) -> None:
    path = tmp_path / "runner.sock"
    evaluate = sandbox.evaluate_compound
    with ThreadPoolExecutor(max_workers=1) as tasks:
        result = tasks.submit(
            evaluate,
            SOURCE,
            plan(),
            SNAPSHOT,
            DECISION,
            None,
            cancel=Event(),
            socket_path=path,
            lock_path=tmp_path / "listener.lock",
        )
        with socket.socket(socket.AF_UNIX) as runner:
            deadline = monotonic() + 3

            def check() -> None:
                if monotonic() >= deadline:
                    raise TimeoutError("Test runner timed out")

            while True:
                check()
                try:
                    runner.connect(str(path))
                    break
                except (FileNotFoundError, ConnectionRefusedError):
                    if result.done():
                        result.result()
                    sleep(0.01)

            request = json.loads(read_frame(runner, MAX_INPUT, check))
            assert request == {
                "version": 2,
                "source": SOURCE,
                "snapshot_id": SNAPSHOT,
                "decision_id": DECISION,
                "params": None,
            }
            response = json.loads(_compound(request)[5:])
            if case == "noop":
                response["actions"] = []
            elif case == "source":
                response["source_sha256"] = "0" * 64
            elif case == "unsupported":
                response["target"] = 1
            elif case == "decimal":
                response["actions"][0]["action"] = {
                    "kind": "reduce",
                    "leg_key": "btc_a",
                    "fraction_bps": 1.5,
                }
            elif case == "stale":
                response["snapshot_id"] = "c" * 64
            elif case == "conflict":
                response["actions"] *= 2
            elif case == "unknown":
                response["actions"][0]["group_key"] = "unregistered"

            if case == "oversized":
                runner.sendall(struct.pack("!I", MAX_DECISION_BYTES + 2))
            elif case == "truncated":
                runner.sendall(struct.pack("!I", 12) + b"C{")
            else:
                output = {"scalar": b"S\x00", "timeout": b"T", "crash": b"E"}.get(
                    case, b"C" + json.dumps(response).encode()
                )
                write_frame(runner, output, check)

        if error is not None:
            with pytest.raises(sandbox.SandboxError, match=error):
                result.result()
        elif case == "noop":
            assert json.loads(result.result()) == []
        else:
            assert json.loads(result.result()) == [
                {
                    "id": {
                        "source_sha256": response["source_sha256"],
                        "decision_id": DECISION,
                        "group_key": "basket",
                        "leg_key": None,
                    },
                    "command": {"group_key": "basket", "action": {"kind": "open"}},
                }
            ]
