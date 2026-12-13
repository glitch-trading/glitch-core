import json
from decimal import Decimal
from threading import Event

from glitch.sandbox import HOUR_MS, backtest

source = """trigger('candle', '1h')
target = 1
"""
bars = [(i * HOUR_MS, "100", "101", "99", "100") for i in range(5)]
result = json.loads(
    backtest(
        source,
        bars,
        [],
        None,
        cancel=Event(),
        initial_cash="100",
        exposure="0.25",
        min_notional="10",
        size_decimals=2,
        fee_bps="10",
        slippage_bps="0",
        credit_funding=True,
    )
)
assert result["live_eligible"] is False
assert result["statistics"]["trades"] == 1
assert [Decimal(pnl) for pnl in result["statistics"]["closed_pnl"]] == [Decimal("-0.048")]
assert result["fills"][0]["time_ms"] == HOUR_MS
assert Decimal(result["fills"][0]["fee"]) == Decimal("0.024")
