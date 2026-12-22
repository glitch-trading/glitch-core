import json
import os
import socket
import struct
from collections.abc import Iterator
from contextlib import contextmanager
from decimal import Decimal
from fcntl import LOCK_EX, LOCK_NB, flock
from pathlib import Path
from threading import Event
from typing import Any

import pytest
from glitch.sandbox import (
    HOUR_MS,
    Bar,
    LookaheadViolation,
    ReplayConfig,
    SandboxCancelled,
    SandboxError,
    _decode,
    _listener_lease,
    _run,
    backtest,
)
from glitch.sandbox._protocol import read_frame

BARS: list[Bar] = [(i * HOUR_MS, "100", "101", "99", "100") for i in range(5)]
CONFIG: ReplayConfig = {
    "initial_cash": "100",
    "exposure": "0.25",
    "min_notional": "10",
    "size_decimals": 2,
    "fee_bps": "10",
    "slippage_bps": "0",
    "credit_funding": True,
}


def test_cancel_before_launch() -> None:
    cancelled = Event()
    cancelled.set()
    with pytest.raises(SandboxCancelled):
        backtest("raise AssertionError", BARS, [], None, cancel=cancelled, **CONFIG)


@pytest.mark.parametrize("output", [b"", b"S", b"S\x02", b"S\x00extra", b"E\xff"])
def test_signal_protocol_rejects_malformed_output(output: bytes) -> None:
    with pytest.raises(SandboxError, match="malformed"):
        _decode(output, 1)


def test_lookahead_violation_unwinds_through_contextmanager() -> None:
    @contextmanager
    def enclosing_trial() -> Iterator[None]:
        yield

    with pytest.raises(LookaheadViolation, match="bar 3 on replay of 6 bars"), enclosing_trial():
        raise LookaheadViolation(6, 3)


def test_missing_transport_fails_closed(tmp_path: Path) -> None:
    with pytest.raises(SandboxError, match="runner unavailable"):
        _run(
            "raise AssertionError",
            BARS,
            [],
            None,
            Event(),
            tmp_path / "missing" / "runner.sock",
            lock_path=tmp_path / "listener.lock",
        )


def test_listener_preserves_unexpected_file(tmp_path: Path) -> None:
    socket_path = tmp_path / "runner.sock"
    socket_path.write_text("existing listener")
    with pytest.raises(SandboxError, match="unexpected listener path"):
        _run("raise AssertionError", BARS, [], None, Event(), socket_path, lock_path=tmp_path / "listener.lock")
    assert socket_path.read_text() == "existing listener"


def test_listener_keeps_active_socket_and_reclaims_orphan(tmp_path: Path) -> None:
    socket_path = tmp_path / "runner.sock"
    lock_path = tmp_path / "listener.lock"
    with _listener_lease(socket_path, lock_path), socket.socket(socket.AF_UNIX) as active:
        active.bind(str(socket_path))
        active.listen()
        with pytest.raises(SandboxError, match="another evaluation owns the listener"):
            _run("raise AssertionError", BARS, [], None, Event(), socket_path, lock_path=lock_path)
        assert socket_path.is_socket()

    assert socket_path.is_socket()
    with _listener_lease(socket_path, lock_path), socket.socket(socket.AF_UNIX) as replacement:
        replacement.bind(str(socket_path))
        replacement.listen()


def test_shared_directory_lock_does_not_block_feeds(tmp_path: Path) -> None:
    shared = tmp_path / "shared"
    shared.mkdir()
    directory = os.open(shared, os.O_RDONLY | os.O_DIRECTORY)
    try:
        flock(directory, LOCK_EX | LOCK_NB)
        socket_path = shared / "runner.sock"
        with _listener_lease(socket_path, tmp_path / "feeds.lock"), socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(socket_path))
            listener.listen()
    finally:
        os.close(directory)


def test_frame_rejects_oversized_declaration_before_reading_body() -> None:
    client, server = socket.socketpair()
    with client, server:
        os.write(client.fileno(), struct.pack("!I", 1024))
        with pytest.raises(ValueError, match="exceeds its budget"):
            read_frame(server, 4, lambda: None)


def _replay(monkeypatch: pytest.MonkeyPatch, source: str, bars: list[Bar]) -> dict[str, Any]:
    from glitch.sandbox import _worker
    from glitch.techniques._inputs import Batch

    def in_process(
        source: str, bars: list[Bar], funding: list[object], params: object, *_: object, **__: object
    ) -> list[int]:
        candles = tuple(_worker.Candle(t, t + HOUR_MS, *map(Decimal, prices)) for t, *prices in bars)
        return list(_worker._signals(source, Batch(candles, (), "BTC", "venue"), params))

    monkeypatch.setattr("glitch.sandbox._run", in_process)
    replay: dict[str, Any] = json.loads(backtest(source, bars, [], None, cancel=Event(), **CONFIG))
    return replay


WICK: list[Bar] = [
    (0, "100", "100.5", "99.5", "100"),
    (HOUR_MS, "100", "100.5", "95", "99.5"),
    (2 * HOUR_MS, "96", "97", "95", "96"),
    (3 * HOUR_MS, "100", "100.5", "99.5", "100"),
]


def test_backtest_fills_intrabar_stop_at_the_level_and_stays_flat(monkeypatch: pytest.MonkeyPatch) -> None:
    replay = _replay(monkeypatch, 'trigger("candle", "1h")\nrisk("stop_loss", 2)\ntarget = 1', WICK)
    assert replay["engine_id"] == "hourly-paper-v3"
    fills = replay["fills"]
    assert isinstance(fills, list)
    assert [(f["time_ms"], f["direction"], Decimal(f["price"]), f["exit"]) for f in fills] == [
        (HOUR_MS, 1, Decimal(100), None),
        (HOUR_MS, -1, Decimal(98), "stop_loss"),
    ]
    assert replay["stop_and_target_bars"] == 0


def test_backtest_counts_bars_touching_stop_and_target(monkeypatch: pytest.MonkeyPatch) -> None:
    bars = [*WICK[:1], (HOUR_MS, "100", "104", "97", "101"), *WICK[2:]]
    source = 'trigger("candle", "1h")\nrisk("stop_loss", 2)\nrisk("take_profit", 3)\ntarget = 1'
    replay = _replay(monkeypatch, source, bars)
    fills = replay["fills"]
    assert isinstance(fills, list)
    assert [(Decimal(f["price"]), f["exit"]) for f in fills[1:]] == [(Decimal(98), "stop_loss")]
    statistics = replay["statistics"]
    assert isinstance(statistics, dict)
    assert replay["stop_and_target_bars"] == statistics["stop_and_target_bars"] == 1


@pytest.mark.parametrize(("target", "limit"), [(1, "take_profit"), (-1, "stop_loss")])
def test_backtest_accepts_limits_at_one_hundred_percent(
    monkeypatch: pytest.MonkeyPatch, target: int, limit: str
) -> None:
    replay = _replay(monkeypatch, f'trigger("candle", "1h")\nrisk("{limit}", 100)\ntarget = {target}', WICK)
    assert replay["engine_id"] == "hourly-paper-v3"
    fills = replay["fills"]
    assert isinstance(fills, list)
    assert [fill["exit"] for fill in fills] == [None, None]


def test_backtest_without_price_limits_keeps_the_close_to_open_ledger(monkeypatch: pytest.MonkeyPatch) -> None:
    replay = _replay(monkeypatch, 'trigger("candle", "1h")\nrisk("max_hold", 1)\ntarget = 1', WICK)
    assert replay["engine_id"] == "hourly-paper-v1"
    assert "stop_and_target_bars" not in replay
    fills = replay["fills"]
    assert isinstance(fills, list)
    assert all(set(fill) == {"time_ms", "direction", "quantity", "price", "fee", "reduce_only"} for fill in fills)
