import os
import select
import socket
import struct
from collections.abc import Callable

HOUR_MS = 3_600_000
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
