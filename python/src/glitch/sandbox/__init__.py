from __future__ import annotations

import ast
import json
import os
import select
import socket
import stat
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from fcntl import LOCK_EX, LOCK_NB, flock
from pathlib import Path
from threading import Event
from time import monotonic
from typing import NotRequired, TypedDict, Unpack

from glitch.engine import replay_hourly

from ._events import declarations, read_event, reject_legacy_format
from ._events import trigger as trigger
from ._protocol import (
    COMPOUND_TAG,
    COMPOUND_VERSION,
    MAX_BARS,
    MAX_DECISION_BYTES,
    MAX_INPUT,
    SOCKET_PATH,
    START_SECONDS,
    WALL_SECONDS,
    compound_job,
    market_identity,
    read_frame,
    write_frame,
)
from ._protocol import (
    HOUR_MS as HOUR_MS,
)

type Bar = tuple[int, str, str, str, str]
type Funding = tuple[int, str]
type Json = None | bool | int | float | str | list[Json] | dict[str, Json]

_LISTENER_LOCK = Path("/var/lib/glitch/strategy-runner.lock")


class SandboxError(RuntimeError): ...


class SandboxCancelled(SandboxError): ...


@dataclass
class LookaheadViolation(SandboxError):
    prefix_bars: int
    mismatch_bar: int

    def __str__(self) -> str:
        return f"Lookahead check failed at bar {self.mismatch_bar} on replay of {self.prefix_bars} bars"


class ReplayConfig(TypedDict):
    initial_cash: str
    exposure: str
    min_notional: str
    size_decimals: int
    fee_bps: str
    slippage_bps: str
    credit_funding: bool
    paper_models_json: NotRequired[str]
    margin_json: NotRequired[str]


def _check_deadline(cancel: Event, deadline: float) -> None:
    if cancel.is_set():
        raise SandboxCancelled("Strategy run cancelled")
    if monotonic() >= deadline:
        raise SandboxError("Strategy exceeded its wall-clock budget")


def _reject_legacy(source: str) -> None:
    try:
        tree = ast.parse(source)
    except (SyntaxError, ValueError, RecursionError):
        return
    try:
        reject_legacy_format(tree)
    except ValueError as error:
        raise SandboxError(str(error)) from error


def _prefixes(count: int) -> list[int]:
    return sorted(size for size in {max(1, count // 4), count // 2, count * 3 // 4, count - 1} if 0 < size < count)


def _decode(output: bytes, count: int) -> list[int]:
    if len(output) != count + 1 or output[:1] != b"S" or any(value not in (0, 1, 255) for value in output[1:]):
        raise SandboxError("Strategy returned malformed signals")
    return [-1 if value == 255 else value for value in output[1:]]


@contextmanager
def _listener_lease(socket_path: Path, lock_path: Path = _LISTENER_LOCK) -> Iterator[None]:
    # Keep a stable inode in the feeds-only volume. Read-only mounts still
    # permit flock, so the shared socket volume cannot hold this lease.
    lock = os.open(lock_path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    try:
        if not stat.S_ISREG(os.fstat(lock).st_mode):
            raise SandboxError("Strategy runner unavailable: unexpected listener lock")
        try:
            flock(lock, LOCK_EX | LOCK_NB)
        except BlockingIOError as error:
            raise SandboxError("Strategy runner unavailable: another evaluation owns the listener") from error
        try:
            mode = socket_path.lstat().st_mode
        except FileNotFoundError:
            pass
        else:
            if not stat.S_ISSOCK(mode):
                raise SandboxError("Strategy runner unavailable: unexpected listener path")
            socket_path.unlink()
        yield
    finally:
        os.close(lock)


def _exchange_job(
    source: str,
    bars: list[Bar] | list[dict[str, object]],
    funding: list[Funding],
    params: Json,
    cancel: Event,
    socket_path: Path,
    *,
    lock_path: Path = _LISTENER_LOCK,
    market: tuple[str, str] | None = None,
) -> bytes:
    if cancel.is_set():
        raise SandboxCancelled("Strategy run cancelled")
    _reject_legacy(source)
    job: list[object] = [source, bars, funding, params]
    if market is not None:
        job.append(market)
    output = _exchange_frame(job, len(bars) + 1, cancel, socket_path, lock_path)
    if output == b"E":
        raise SandboxError("Strategy failed before returning valid signals")
    return output


def _exchange_frame(job: object, limit: int, cancel: Event, socket_path: Path, lock_path: Path) -> bytes:
    try:
        payload = json.dumps(job, allow_nan=False).encode("ascii")
    except (ValueError, TypeError, RecursionError) as error:
        raise SandboxError("Strategy input must be JSON serializable") from error
    if len(payload) > MAX_INPUT:
        raise SandboxError("Strategy exceeded its input budget")

    try:
        with _listener_lease(socket_path, lock_path), socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(socket_path))
            bound = True
            try:
                listener.listen(1)
                start_deadline = monotonic() + START_SECONDS
                while not select.select([listener], [], [], 0.05)[0]:
                    if cancel.is_set():
                        raise SandboxCancelled("Strategy run cancelled")
                    if monotonic() >= start_deadline:
                        raise SandboxError("Strategy runner unavailable: no container connected")
                with listener.accept()[0] as conn:
                    conn.setblocking(False)
                    socket_path.unlink()
                    bound = False
                    deadline = monotonic() + WALL_SECONDS

                    def check() -> None:
                        _check_deadline(cancel, deadline)

                    write_frame(conn, payload, check)
                    output = read_frame(conn, limit, check)
            finally:
                if bound:
                    socket_path.unlink()
    except (OSError, EOFError, ValueError) as error:
        raise SandboxError("Strategy runner unavailable or returned an invalid response") from error
    if output == b"T":
        raise SandboxError("Strategy exceeded its wall-clock budget")
    return output


def evaluate_compound(
    source: str,
    plan_json: bytes,
    snapshot_id: str,
    decision_id: str,
    params: Json,
    *,
    cancel: Event,
    socket_path: Path = Path(SOCKET_PATH),
    lock_path: Path = _LISTENER_LOCK,
) -> str:
    """Evaluate against a host-pinned plan and return Rust-validated intents as JSON."""
    from glitch._native import validate_compound_decision

    if cancel.is_set():
        raise SandboxCancelled("Strategy run cancelled")
    job = {
        "version": COMPOUND_VERSION,
        "source": source,
        "snapshot_id": snapshot_id,
        "decision_id": decision_id,
        "params": params,
    }
    try:
        compound_job(job)
    except ValueError as error:
        raise SandboxError(str(error)) from error
    output = _exchange_frame(job, MAX_DECISION_BYTES + len(COMPOUND_TAG), cancel, socket_path, lock_path)
    if output == b"E":
        raise SandboxError("Strategy failed before returning valid compound output")
    if not output.startswith(COMPOUND_TAG):
        raise SandboxError("Strategy returned malformed compound output")
    try:
        intents = validate_compound_decision(output[len(COMPOUND_TAG) :], plan_json, source, snapshot_id, decision_id)
    except ValueError as error:
        raise SandboxError(str(error)) from error
    if cancel.is_set():
        raise SandboxCancelled("Strategy run cancelled")
    return intents


def _run(
    source: str,
    bars: list[Bar],
    funding: list[Funding],
    params: Json,
    cancel: Event,
    socket_path: Path,
    *,
    lock_path: Path = _LISTENER_LOCK,
    market: tuple[str, str] | None = None,
) -> list[int]:
    output = _exchange_job(source, bars, funding, params, cancel, socket_path, lock_path=lock_path, market=market)
    return _decode(output, len(bars))


def _decode_events(output: bytes, count: int) -> list[int | None]:
    if len(output) != count + 1 or output[:1] != b"S" or any(v not in (0, 1, 2, 255) for v in output[1:]):
        raise SandboxError("Strategy returned malformed event decisions")
    return [None if v == 2 else -1 if v == 255 else v for v in output[1:]]


def evaluate_events(
    source: str,
    events: list[dict[str, object]],
    params: Json,
    *,
    market: tuple[str, str],
    cancel: Event,
    socket_path: Path = Path(SOCKET_PATH),
    lock_path: Path = _LISTENER_LOCK,
) -> list[int | None]:
    if not 1 <= len(events) <= MAX_BARS or len(source) > 65536:
        raise SandboxError("Expected a bounded strategy and 1 to 10000 events")
    try:
        market_identity([list(market)])
        previous = -1
        for row in events:
            event = read_event(row)
            if event.time_ns < previous:
                raise SandboxError("Expected chronological events")
            previous = event.time_ns
    except ValueError as error:
        raise SandboxError(f"Invalid strategy input: {error}") from error

    def run(rows: list[dict[str, object]]) -> list[int | None]:
        output = _exchange_job(source, rows, [], params, cancel, socket_path, lock_path=lock_path, market=market)
        return _decode_events(output, len(rows))

    decisions = run(events)
    for prefix in _prefixes(len(events)):
        truncated = run(events[:prefix])
        for index, (actual, expected) in enumerate(zip(truncated, decisions[:prefix], strict=True)):
            if actual != expected:
                raise LookaheadViolation(prefix, index)
    if cancel.is_set():
        raise SandboxCancelled("Strategy run cancelled")
    return decisions


def backtest(
    source: str,
    bars: list[Bar],
    funding: list[Funding],
    params: Json,
    *,
    cancel: Event,
    socket_path: Path = Path(SOCKET_PATH),
    market: tuple[str, str] | None = None,
    **config: Unpack[ReplayConfig],
) -> str:
    if not 2 <= len(bars) <= MAX_BARS or len(funding) > MAX_BARS or len(source) > 65536:
        raise SandboxError("Strategy input falls outside the supported size limits")
    signals = _run(source, bars, funding, params, cancel, socket_path, market=market)
    count = len(bars)
    for prefix in _prefixes(count):
        end = bars[prefix - 1][0] + HOUR_MS
        truncated = _run(
            source, bars[:prefix], [row for row in funding if row[0] < end], params, cancel, socket_path, market=market
        )
        for index, (actual, expected) in enumerate(zip(truncated, signals[:prefix], strict=True)):
            if actual != expected:
                raise LookaheadViolation(prefix, index)
    if cancel.is_set():
        raise SandboxCancelled("Strategy run cancelled")
    levels = declarations(ast.parse(source))[1].exit_levels()
    if levels:
        models = json.loads(config.get("paper_models_json", "{}"))
        if "exit_limits" in models:
            raise SandboxError("Declare stop_loss and take_profit in the strategy, not in paper models")
        config["paper_models_json"] = json.dumps({**models, "exit_limits": levels}, separators=(",", ":"))
    return replay_hourly(bars, funding, signals, statistics=True, **config)
