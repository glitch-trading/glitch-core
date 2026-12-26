import sys
from decimal import Decimal
from pathlib import Path
from subprocess import run
from typing import Any

import pytest
from glitch.indicators import Atr, Ema, IndicatorError, RollingZScore, Rsi, SessionVwap

REFERENCE = Path(__file__).parents[2] / "crates/glitch-indicators/tests/reference.py"
TOLERANCE = Decimal("1E-18")
DAY_MS = 86_400_000


def named(name: str) -> Any:
    builders: dict[str, Any] = {
        "ema_mean_3": lambda: Ema(3, seed="mean"),
        "ema_first_9": lambda: Ema(9, seed="first"),
        "ema_mean_21": lambda: Ema(21, seed="mean"),
        "vwap_day": lambda: SessionVwap(DAY_MS),
        "rsi_14": lambda: Rsi(14),
        "atr_14": lambda: Atr(14),
        "zscore_48": lambda: RollingZScore(48),
    }
    return builders[name]()


def test_binding_matches_the_exact_rational_reference_within_tolerance() -> None:
    lines = run([sys.executable, "-I", str(REFERENCE)], capture_output=True, text=True, check=True).stdout.splitlines()
    active: tuple[str, Any] | None = None
    compared = not_ready = 0
    for line in lines:
        name, ts, high, low, close, volume, expected = line.split("\t")
        if active is None or active[0] != name:
            active = (name, named(name))
        indicator = active[1]
        bar = (Decimal(high), Decimal(low), Decimal(close), Decimal(volume))
        if isinstance(indicator, SessionVwap):
            indicator.update(int(ts), *bar)
        elif isinstance(indicator, Atr):
            indicator.update(int(ts), *bar[:3])
        else:
            indicator.update(int(ts), bar[2])
        if expected == "not_ready":
            assert not indicator.ready, f"{name} at {ts}"
            with pytest.raises(IndicatorError, match="before warmup"):
                indicator.value()
            not_ready += 1
            continue
        assert indicator.ready, f"{name} at {ts}"
        assert abs(indicator.value() - Decimal(expected)) <= TOLERANCE, f"{name} at {ts}"
        compared += 1
    assert compared + not_ready == 7 * 600
    assert compared > 4_000


def test_reading_before_warmup_is_rejected_until_ready_and_after_reset() -> None:
    ema = Ema(2, seed="mean")
    with pytest.raises(IndicatorError, match="before warmup"):
        ema.value()
    ema.update(1, Decimal("10"))
    with pytest.raises(IndicatorError, match="before warmup"):
        ema.value()
    ema.update(2, Decimal("12"))
    assert ema.ready
    assert ema.value() == Decimal("11")
    ema.reset()
    assert not ema.ready
    with pytest.raises(IndicatorError, match="before warmup"):
        ema.value()
    ema.update(1, Decimal("4"))


def test_older_or_repeated_timestamps_are_rejected_without_changing_state() -> None:
    rsi = Rsi(1)
    rsi.update(10, Decimal("1"))
    rsi.update(20, Decimal("2"))
    assert rsi.value() == Decimal("100")
    for ts_ms in (20, 5):
        with pytest.raises(IndicatorError, match=f"update at {ts_ms} is not after 20"):
            rsi.update(ts_ms, Decimal("0"))
    assert rsi.value() == Decimal("100")
    rsi.update(30, Decimal("1"))
    assert rsi.value() == Decimal("0")


def test_invalid_parameters_inputs_and_flat_windows_are_rejected() -> None:
    for build in (
        lambda: Ema(0, seed="mean"),
        lambda: Rsi(-1),
        lambda: RollingZScore(1),
        lambda: RollingZScore(1_000_001),
        lambda: RollingZScore(10**18),
        lambda: SessionVwap(0),
        lambda: Atr(True),
    ):
        with pytest.raises(IndicatorError, match="invalid indicator parameter"):
            build()

    ema: Any = Ema(1, seed="first")
    for ts_ms, value in ((1, 1.5), (1, "1.5"), (1, Decimal("NaN")), (True, Decimal("1")), (1.0, Decimal("1"))):
        with pytest.raises(IndicatorError):
            ema.update(ts_ms, value)
    assert not ema.ready

    vwap = SessionVwap(DAY_MS)
    with pytest.raises(IndicatorError, match="invalid indicator input"):
        vwap.update(1, Decimal("10"), Decimal("9"), Decimal("11"), Decimal("1"))
    with pytest.raises(IndicatorError, match="invalid indicator input"):
        vwap.update(1, Decimal("10"), Decimal("9"), Decimal("9.5"), Decimal("-1"))
    vwap.update(1, Decimal("10"), Decimal("9"), Decimal("9.5"), Decimal("0"))
    assert not vwap.ready
    vwap.update(2, Decimal("12"), Decimal("9"), Decimal("9"), Decimal("2"))
    assert vwap.value() == Decimal("10")

    zscore = RollingZScore(2)
    zscore.update(1, Decimal("3"))
    zscore.update(2, Decimal("3"))
    with pytest.raises(IndicatorError, match="zero deviation"):
        zscore.value()


def test_native_class_rejects_unknown_kinds_and_wrong_arity() -> None:
    from glitch import _native

    loose: Any = Ema
    for build in (lambda: _native.Indicator("sma", 3), lambda: loose(3, seed="last")):
        with pytest.raises(IndicatorError, match="unknown indicator kind"):
            build()
    atr = _native.Indicator("atr", 2)
    with pytest.raises(IndicatorError, match="invalid indicator input"):
        atr.update(1, ["1"])
    with pytest.raises(IndicatorError, match="invalid indicator input"):
        atr.update(1, ["2", "1", "x"])
    assert not atr.ready()
