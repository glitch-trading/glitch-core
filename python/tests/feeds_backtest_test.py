import io
import json
import sys
from datetime import UTC, datetime
from decimal import Decimal
from hashlib import sha256
from pathlib import Path
from typing import Any

import pytest
from glitch.engine import replay_hourly
from glitch.sandbox import HOUR_MS, SandboxError
from glitch.sandbox import _feeds as feeds
from glitch.sandbox._feeds import _load, _metrics


@pytest.fixture
def archive(tmp_path: Path) -> tuple[Path, dict[str, Any]]:
    def row(t: int) -> dict[str, Any]:
        return {"start_ms": t, "end_ms": t + HOUR_MS, "open": "100", "high": "101", "low": "99", "close": "100"}

    path = tmp_path / "hourly.json"
    path.write_text(
        json.dumps(
            {
                "schema_version": 1,
                "network": "mainnet",
                "source": "https://api.hyperliquid.xyz/info",
                "coin": "BTC",
                "interval": "1h",
                "candles": [row(t) for t in range(0, 4 * HOUR_MS, HOUR_MS)],
                "funding": [{"time_ms": t, "rate": "0"} for t in range(0, 4 * HOUR_MS, HOUR_MS)],
            }
        )
    )
    return path, {"path": path.name, "instrument": "BTC"}


def test_filter_and_present_native_replay(archive: tuple[Path, dict[str, Any]]) -> None:
    path, selection = archive
    bars, funding = _load(path.parent, selection, HOUR_MS, 4 * HOUR_MS)
    replay = replay_hourly(
        bars,
        funding,
        [1, 1, 1],
        initial_cash="100",
        exposure="0.25",
        min_notional="10",
        size_decimals=2,
        fee_bps="10",
        slippage_bps="0",
        credit_funding=True,
        statistics=True,
    )
    result = _metrics(bars, json.loads(replay))
    assert result["equity"][0] == {"t": HOUR_MS, "v": 100}
    assert result["equity"][-1] == {"t": 4 * HOUR_MS, "v": 99.952}
    assert result["drawdown"][-1] == {"t": 4 * HOUR_MS, "v": -0.00048}
    assert result["summary"]["net_return"] == -0.00048
    assert result["summary"]["max_drawdown"] == -0.00048
    assert result["summary"]["trades"] == 1
    assert result["closed_pnl"] == [-0.048]
    assert result["fills"][0]["time_ms"] == 2 * HOUR_MS
    assert Decimal(result["fills"][0]["fee"]) == Decimal("0.024")
    assert result["fills"][1]["reduce_only"] is True


def test_reject_gap_and_outside_path(archive: tuple[Path, dict[str, Any]]) -> None:
    path, selection = archive
    dataset = json.loads(path.read_bytes())
    dataset["funding"].pop()
    path.write_text(json.dumps(dataset))
    with pytest.raises(SandboxError, match="one funding observation"):
        _load(path.parent, selection, 0, 4 * HOUR_MS)
    dataset["candles"].pop(1)
    path.write_text(json.dumps(dataset))
    with pytest.raises(SandboxError, match="gap"):
        _load(path.parent, selection, 0, 4 * HOUR_MS)
    outside = path.parent.parent / "outside.json"
    outside.write_bytes(path.read_bytes())
    (path.parent / "escape").symlink_to(outside)
    with pytest.raises(SandboxError, match="inside the archive root"):
        _load(path.parent, selection | {"path": "escape"}, 0, 4 * HOUR_MS)


def test_reject_archive_from_another_source(archive: tuple[Path, dict[str, Any]]) -> None:
    path, selection = archive
    dataset = json.loads(path.read_bytes())
    path.write_text(json.dumps(dataset | {"network": "testnet"}))
    with pytest.raises(SandboxError, match="identity mismatch"):
        _load(path.parent, selection, 0, 4 * HOUR_MS)


def write_spot(root: Path, start: int, days: int) -> Path:
    day_ms = 24 * HOUR_MS
    archive = root / "unused.json"
    for day in range(start, start + days * day_ms, day_ms):
        date = datetime.fromtimestamp(day // 1000, UTC).date()
        stem = f"BTCUSDT-1h-{date}"
        archive = root / f"{stem}.json"
        archive.write_bytes(b'{"schema_version":1}')
        rows = [
            {
                "open_utc_ms": t,
                "available_utc_ms": t + HOUR_MS,
                "open": "100",
                "high": "101",
                "low": "99",
                "close": "100",
            }
            for t in range(day, day + day_ms, HOUR_MS)
        ]
        (root / f"{stem}.provenance.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "symbol": "BTCUSDT",
                    "interval": "1h",
                    "start_utc_ms": day,
                    "end_utc_ms": day + day_ms,
                    "source_kind": "archive",
                    "archive_sha256": sha256(archive.read_bytes()).hexdigest(),
                    "candles": rows,
                }
            )
        )
    return archive


def test_spot_loads_across_days_and_rejects_changed_archive(tmp_path: Path) -> None:
    start = 1_735_689_600_000
    day_ms = 24 * HOUR_MS
    archive = write_spot(tmp_path, start, 2)
    selection = {"path": ".", "instrument": "BTCUSDT", "spot": True}
    midnight = start + day_ms
    bars, funding = _load(tmp_path, selection, midnight - HOUR_MS, midnight + HOUR_MS)
    assert bars == [(midnight - HOUR_MS, "100", "101", "99", "100"), (midnight, "100", "101", "99", "100")]
    assert funding == []
    archive.write_bytes(b"{}")
    with pytest.raises(SandboxError, match="checksum mismatch"):
        _load(tmp_path, selection, midnight - HOUR_MS, midnight + HOUR_MS)


def run_job(
    root: Path, archive: dict[str, Any], start: int, end: int, monkeypatch: pytest.MonkeyPatch
) -> dict[str, Any]:
    seen: list[tuple[str, str] | None] = []

    def fake_backtest(_source: str, bars: list[Any], funding: list[Any], _params: Any, **config: Any) -> str:
        seen.append(config["market"])
        return replay_hourly(
            bars,
            funding,
            [1] * len(bars),
            initial_cash=config["initial_cash"],
            exposure=config["exposure"],
            min_notional=config["min_notional"],
            size_decimals=config["size_decimals"],
            fee_bps=config["fee_bps"],
            slippage_bps=config["slippage_bps"],
            credit_funding=config["credit_funding"],
            statistics=True,
        )

    monkeypatch.setattr(feeds, "backtest", fake_backtest)
    job = root / "job.json"
    job.write_text(
        json.dumps(
            {
                "root": str(root),
                "archive": archive,
                "request": {"start": start, "end": end, "params": None},
                "fee_bps": "4.5",
                "source": "target = 1",
            }
        )
    )
    printed = io.StringIO()
    monkeypatch.setattr(sys, "stdout", printed)
    feeds._main(job)
    report: dict[str, Any] = json.loads(printed.getvalue())
    report["market"] = seen[0] if seen else None
    return report


def test_batch_venue_is_hyperliquid_for_a_hyperliquid_archive(
    archive: tuple[Path, dict[str, Any]], monkeypatch: pytest.MonkeyPatch
) -> None:
    path, selection = archive
    report = run_job(path.parent, selection | {"venue": "hyperliquid"}, HOUR_MS, 4 * HOUR_MS, monkeypatch)
    assert "error" not in report
    assert report["market"] == ("BTC", "hyperliquid")


def test_batch_venue_is_binance_for_a_spot_archive(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    start = 1_735_689_600_000
    write_spot(tmp_path, start, 1)
    selection = {"path": ".", "instrument": "BTCUSDT", "spot": True, "venue": "binance"}
    report = run_job(tmp_path, selection, start, start + 3 * HOUR_MS, monkeypatch)
    assert "error" not in report
    assert report["market"] == ("BTCUSDT", "binance")


@pytest.mark.parametrize(
    "spot,venue",
    [
        (False, None),
        (False, ""),
        (False, "binance"),
        (False, "coinbase"),
        (True, None),
        (True, "hyperliquid"),
        (True, "x"),
    ],
)
def test_reject_unknown_or_mismatched_venue(
    archive: tuple[Path, dict[str, Any]], monkeypatch: pytest.MonkeyPatch, tmp_path: Path, spot: bool, venue: str | None
) -> None:
    path, selection = archive
    start = 1_735_689_600_000
    if spot:
        write_spot(path.parent, start, 1)
        selection = {"path": ".", "instrument": "BTCUSDT", "spot": True}
    selection = selection | ({} if venue is None else {"venue": venue})
    report = run_job(
        path.parent, selection, start if spot else HOUR_MS, start + 3 * HOUR_MS if spot else 4 * HOUR_MS, monkeypatch
    )
    assert report["error"] == "Hourly archive venue does not match its source"
    assert report["market"] is None
