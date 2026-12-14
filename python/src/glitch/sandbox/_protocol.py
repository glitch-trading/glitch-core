import json
import os
import select
import socket
import struct
from collections.abc import Callable

HOUR_MS = 3_600_000
COMPOUND_VERSION = 2
COMPOUND_TAG = b"C"
COMPOUND_HEADER = struct.Struct("!cI")
MAX_DECISION_BYTES = 64 * 1024
MAX_ACTIONS = 64
MAX_BARS = 10_000
MAX_INPUT = 4 * 1024 * 1024
WALL_SECONDS = 12.0
START_SECONDS = 13.0
SOCKET_PATH = "/run/glitch-runner/runner.sock"


def receive(conn: socket.socket, size: int, check: Callable[[], None]) -> bytes:
    data = bytearray()
    while len(data) < size:
        check()
        if select.select([conn], [], [], 0.05)[0]:
            try:
                chunk = os.read(conn.fileno(), min(65536, size - len(data)))
            except BlockingIOError:
                continue
            if not chunk:
                raise EOFError("runner connection closed")
            data.extend(chunk)
    return bytes(data)


def read_frame(conn: socket.socket, limit: int, check: Callable[[], None]) -> bytes:
    (size,) = struct.unpack("!I", receive(conn, 4, check))
    if size > limit:
        raise ValueError("runner message exceeds its budget")
    return receive(conn, size, check)


def write_frame(conn: socket.socket, data: bytes, check: Callable[[], None]) -> None:
    pending = memoryview(struct.pack("!I", len(data)) + data)
    while pending:
        check()
        if select.select([], [conn], [], 0.05)[1]:
            try:
                written = os.write(conn.fileno(), pending[:65536])
            except BlockingIOError:
                continue
            if not written:
                raise EOFError("runner connection closed")
            pending = pending[written:]


def market_identity(extra: list[object]) -> tuple[str | None, str | None]:
    if not extra:
        return None, None
    if len(extra) == 1 and isinstance(extra[0], list) and len(extra[0]) == 2:
        asset, venue = extra[0]
        if all(isinstance(value, str) and 1 <= len(value) <= 80 and value.isprintable() for value in (asset, venue)):
            return asset, venue
    raise ValueError("Expected one asset and venue")


def _unique_fields(pairs: list[tuple[str, object]]) -> dict[str, object]:
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("Expected distinct compound job fields")
    return fields


def read_job(payload: bytes) -> object:
    text = payload.decode("utf-8")
    if text.lstrip().startswith("{"):
        return json.loads(text, object_pairs_hook=_unique_fields)
    return json.loads(text)


def compound_job(job: object) -> tuple[str, str, str, object]:
    if not isinstance(job, dict) or job.keys() != {"version", "source", "snapshot_id", "decision_id", "params"}:
        raise ValueError("Expected version, source, snapshot_id, decision_id and params")
    version, source, snapshot, decision = (job[key] for key in ("version", "source", "snapshot_id", "decision_id"))
    if type(version) is not int or version != COMPOUND_VERSION:
        raise ValueError("Expected compound job version 2")
    if not isinstance(source, str) or len(source.encode()) > 65536:
        raise ValueError("Expected at most 65536 UTF-8 bytes of source")
    if (
        not isinstance(snapshot, str)
        or not isinstance(decision, str)
        or not all(
            len(value) == 64 and all(char in "0123456789abcdef" for char in value) for value in (snapshot, decision)
        )
    ):
        raise ValueError("Expected lowercase snapshot and decision digests")
    return source, snapshot, decision, job["params"]
