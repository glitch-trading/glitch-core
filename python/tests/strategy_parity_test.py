from __future__ import annotations

from array import array
from collections.abc import Callable
from decimal import Decimal
from pathlib import Path
from random import Random

import pytest
from glitch.sandbox._worker import Candle, Funding, _signals
from glitch.techniques import breakout, funding
from glitch.techniques._inputs import Batch

HOUR_MS = 3_600_000
STRATEGIES = Path(__file__).parents[2] / "crates/glitch-feeds/src/strategies"


def market(seed: int, hours: int = 160, rate: str | None = None) -> Batch:
    rng = Random(seed)
    price = Decimal(100)
    candles = []
    rates = []
    drift = 0
    for n in range(hours):
        open_ = price
        price = max(Decimal(1), price + Decimal(rng.randint(-300, 300)) / 100)
        high = max(open_, price) + Decimal(rng.randint(0, 100)) / 100
        low = max(Decimal("0.5"), min(open_, price) - Decimal(rng.randint(0, 100)) / 100)
        candles.append(Candle(n * HOUR_MS, (n + 1) * HOUR_MS, open_, high, low, price))
        if n % 30 == 0:
            drift = rng.choice([-20, 0, 20])
        value = Decimal(drift + rng.randint(-10, 10)) / 1_000_000
        rates.append(Funding(n * HOUR_MS + 1, value))
    if rate is not None:
        rates[hours // 2] = Funding(rates[hours // 2].time_ms, Decimal(rate))
    return Batch(tuple(candles), tuple(rates), "BTC", "hyperliquid")


@pytest.mark.parametrize("name,targets", [("breakout", breakout.targets), ("funding", funding.targets)])
@pytest.mark.parametrize("seed", range(12))
def test_starter_strategy_matches_technique(name: str, targets: Callable[[Batch, None], array[int]], seed: int) -> None:
    batch = market(seed)
    source = (STRATEGIES / f"{name}.strategy").read_text()
    expected = targets(batch, None)
    assert list(_signals(source, batch, None)) == list(expected)
    assert any(expected) or name == "breakout"


@pytest.mark.parametrize("rate", ["NaN", "sNaN", "Infinity", "-Infinity"])
def test_non_finite_funding_fails_the_same_way(rate: str) -> None:
    batch = market(3, rate=rate)
    source = (STRATEGIES / "funding.strategy").read_text()
    with pytest.raises(ValueError, match="finite"):
        funding.targets(batch, None)
    with pytest.raises(ValueError, match="finite"):
        _signals(source, batch, None)
