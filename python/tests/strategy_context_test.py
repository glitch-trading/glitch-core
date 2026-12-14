from __future__ import annotations

from array import array
from decimal import Decimal
from pathlib import Path
from threading import Event as Cancel

import pytest
from glitch.sandbox import HOUR_MS, ReplayConfig, SandboxError, backtest
from glitch.sandbox._worker import Candle, _signals
from glitch.techniques._inputs import Batch

BATCH = Batch((Candle(0, 3600000, Decimal(1), Decimal(2), Decimal(1), Decimal(2)),), ())


@pytest.mark.parametrize(
    "statement",
    [
        "import math",
        "import socket as client",
        "from os import path",
        "from glitch import engine",
        "from . import local",
        "if False:\n    import decimal",
        "def helper():\n    import array",
        "class Nested:\n    import sys",
        "from decimal import Decimal as D",
        "from glitch.techniques._inputs import *",
        "loader = __import__",
        "reader = open",
        "evaluate = eval",
        "execute = exec",
        "lookup = getattr",
        "context = globals",
        "info = Batch.__dict__",
        "access = params.format",
    ],
)
def test_rejects_out_of_context_code_before_running_any_statement(statement: str) -> None:
    with pytest.raises(ValueError, match="Strategy line"):
        _signals("raise AssertionError\n" + statement, BATCH, None)


def test_fixed_inputs_and_numeric_helpers() -> None:
    source = """
trigger("candle", "1h")
batch.validate_closes()
values = deque(maxlen=2)
result = array("b")
for candle in batch.candles:
    values.append(candle.close)
    result.append(int(math.isfinite(values[-1]) and values[-1] > Decimal(params["limit"])))
target = result[0]
"""
    assert _signals(source, BATCH, {"limit": "1.5"}) == array("b", [1])


@pytest.mark.parametrize("name", ["breakout", "funding"])
def test_stored_starters_still_run(name: str) -> None:
    path = Path(__file__).parents[2] / "crates/glitch-feeds/src/strategies" / f"{name}.strategy"
    source = path.read_text()
    assert _signals(source, BATCH, None) == array("b", [0])


def test_import_headers_are_rejected() -> None:
    with pytest.raises(ValueError, match="Imports are disabled"):
        _signals("from array import array\nfrom decimal import Decimal\n\n\nsignals = array('b')", BATCH, None)


def test_strategy_must_return_signed_target() -> None:
    with pytest.raises(ValueError, match="Set target"):
        _signals("trigger('candle', '1h')\ntarget = [0]", BATCH, None)


@pytest.mark.parametrize("asset,venue", [("ETH", "hyperliquid"), ("BTC", "other"), (None, None)])
def test_source_filters_reject_unknown_or_missing_market(asset: str | None, venue: str | None) -> None:
    source = """
trigger("candle", "1h")
if batch.asset not in ["BTC", "SOL"]:
    raise ValueError("Asset outside source")
if batch.venue not in ["hyperliquid"]:
    raise ValueError("Venue outside source")
target = 1
"""
    with pytest.raises(ValueError, match="outside source"):
        _signals(source, Batch(BATCH.candles, (), asset, venue), None)
    assert _signals(source, Batch(BATCH.candles, (), "BTC", "hyperliquid"), None) == array("b", [1])


def test_script_can_use_helper_classes() -> None:
    source = """
trigger("candle", "1h")
class Threshold:
    def check(self, value):
        return value > Decimal("1")

helper = Threshold()
target = int(helper.check(candle.close))
"""
    assert _signals(source, BATCH, None) == array("b", [1])
    assert _signals("trigger('candle','1h')\ntarget = 0", BATCH, None) == array("b", [0])


@pytest.mark.parametrize(
    "source",
    [
        "def run(batch, params): return array('b', [1])",
        "if True:\n    def run(): pass",
        "signals = array",
        "signals = 3",
        "class Run:\n    def signal(self, batch, params): return array('b', [1])",
    ],
)
def test_rejects_missing_output(source: str) -> None:
    with pytest.raises(ValueError, match="Set target"):
        _signals("trigger('candle', '1h')\n" + source, BATCH, None)


@pytest.mark.parametrize(
    "statement",
    [
        "match 5:\n    case __builtins__:\n        pass",
        "match [1]:\n    case [*__builtins__]:\n        pass",
        "match {}:\n    case {**__builtins__}:\n        pass",
        "try:\n    pass\nexcept ValueError as __builtins__:\n    pass",
        "def f(__class__):\n    pass",
        "def f(*__class__):\n    pass",
        "def f(**__class__):\n    pass",
        "def f(*, __class__):\n    pass",
        "helper = lambda __class__: 0",
        "values = dict(__class__=1)",
    ],
)
def test_rejects_dunder_binders(statement: str) -> None:
    with pytest.raises(ValueError, match="Strategy line"):
        _signals("trigger('candle', '1h')\n" + statement + "\ntarget = 0", BATCH, None)


@pytest.mark.parametrize(
    "statement",
    [
        "candles.clear()",
        "history.append(1)",
        "batch.candles.sort()",
        "batch.funding.append(1)",
        "batch.funding.extend([1])",
        "candles[0] = 1",
        "batch.funding[0:1] = []",
    ],
)
def test_strategy_cannot_mutate_its_views(statement: str) -> None:
    with pytest.raises((AttributeError, TypeError)):
        _signals("trigger('candle', '1h')\n" + statement + "\ntarget = 0", BATCH, None)


def test_views_stay_readable_and_strategy_collections_stay_writable() -> None:
    source = """
trigger("candle", "1h")
values = list(candles[0:1])
values.append(candles[-1])
copy = sorted(history, key=lambda bar: bar.close)
target = int(len(values) == 2 and len(copy) == 1 and candles.index(candle) == 0 and len(batch.funding) == 0)
"""
    assert _signals(source, BATCH, None) == array("b", [1])


def test_exception_can_be_caught() -> None:
    source = """
trigger("candle", "1h")
try:
    raise ValueError("bad")
except Exception:
    target = 1
"""
    assert _signals(source, BATCH, None) == array("b", [1])


CONFIG: ReplayConfig = {
    "initial_cash": "100",
    "exposure": "0.25",
    "min_notional": "10",
    "size_decimals": 2,
    "fee_bps": "10",
    "slippage_bps": "0",
    "credit_funding": True,
}
LEGACY = """from array import array


class Breakout:
    def signal(self, batch, params):
        return array("b", [0] * len(batch.candles))
"""


def test_legacy_class_strategy_gets_a_specific_error() -> None:
    with pytest.raises(ValueError, match="trigger.*assign target"):
        _signals(LEGACY, BATCH, None)
    bars = [(n * HOUR_MS, "1", "1", "1", "1") for n in range(2)]
    with pytest.raises(SandboxError, match="trigger.*assign target"):
        backtest(LEGACY, bars, [], None, cancel=Cancel(), **CONFIG)
