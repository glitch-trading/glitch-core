from decimal import Decimal

import pytest
from glitch._native import Atr, Ema, RollingZScore, Rsi, SessionVwap

DAY_MS = 86_400_000


def test_indicators_return_the_rust_decimal_values() -> None:
    ema = Ema(3, "mean")
    expanding = Ema(3, "expanding")
    rsi = Rsi(2)
    atr = Atr(2)
    zscore = RollingZScore(2)
    for ts, close in enumerate(["10", "12", "11"]):
        ema.update(ts, close)
        expanding.update(ts, close)
        rsi.update(ts, close)
        atr.update(ts, str(Decimal(close) + 1), str(Decimal(close) - 1), close)
        zscore.update(ts, close)
    vwap = SessionVwap(DAY_MS)
    vwap.update(0, "11", "9", "10", "1")
    vwap.update(1, "12", "9", "12", "2")

    assert ema.value() == "11"
    assert expanding.value() == "11"
    assert Decimal(rsi.value()) == Decimal(100) * 1 / Decimal("1.5")
    assert atr.value() == "2.25"
    assert zscore.value() == "-1"
    assert Decimal(vwap.value()) == (Decimal(30) + 2 * 33) / 9


def test_reads_before_warmup_and_older_timestamps_are_rejected() -> None:
    ema = Ema(3, "mean")
    ema.update(5, "10")
    with pytest.raises(ValueError, match="before warmup"):
        ema.value()
    with pytest.raises(ValueError, match="not after 5"):
        ema.update(5, "11")
    for indicator in (Rsi(1), Atr(1), RollingZScore(2), SessionVwap(DAY_MS)):
        assert not indicator.ready()
        with pytest.raises(ValueError, match="before warmup"):
            indicator.value()


def test_invalid_parameters_and_decimals_are_rejected() -> None:
    with pytest.raises(ValueError, match="seed must be"):
        Ema(3, "median")
    with pytest.raises(ValueError, match="invalid indicator parameter"):
        RollingZScore(1)
    with pytest.raises(ValueError, match="invalid decimal"):
        Rsi(2).update(0, "ten")
