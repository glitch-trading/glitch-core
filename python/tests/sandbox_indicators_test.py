import random
from array import array
from collections.abc import Callable, Iterator
from decimal import ROUND_UP, Decimal, Inexact, Rounded, getcontext, localcontext
from typing import Any

import pytest
from glitch import indicators as rust
from glitch.sandbox import _indicators as sandbox
from glitch.sandbox._worker import Candle, _signals
from glitch.techniques._inputs import Batch

DAY_MS = 86_400_000
HOUR_MS = 3_600_000

BUILDERS: dict[str, Callable[[Any], Any]] = {
    "ema_mean_1": lambda m: m.Ema(1, seed="mean"),
    "ema_mean_3": lambda m: m.Ema(3, seed="mean"),
    "ema_first_3": lambda m: m.Ema(3, seed="first"),
    "ema_mean_21": lambda m: m.Ema(21, seed="mean"),
    "ema_first_7": lambda m: m.Ema(7, seed="first"),
    "vwap_day": lambda m: m.SessionVwap(DAY_MS),
    "vwap_hour": lambda m: m.SessionVwap(HOUR_MS),
    "rsi_1": lambda m: m.Rsi(1),
    "rsi_14": lambda m: m.Rsi(14),
    "atr_1": lambda m: m.Atr(1),
    "atr_14": lambda m: m.Atr(14),
    "zscore_2": lambda m: m.RollingZScore(2),
    "zscore_48": lambda m: m.RollingZScore(48),
}


def series(seed: int) -> Iterator[tuple[int, Decimal, Decimal, Decimal, Decimal]]:
    rng = random.Random(seed)
    scale = rng.choice([0, 2, 8, 30])
    close = rng.randrange(10**6, 10**8)
    ts_ms = rng.randrange(-3, 3) * DAY_MS - 20 * 180_000
    for index in range(700):
        ts_ms += rng.choice([1, 180_000, 180_000, 3_600_000])
        if index % 61 >= 55:
            move = 0
        else:
            move = rng.randrange(-close // 200, close // 200 + 1)
        close = max(1, close + move)
        high = close + rng.randrange(close // 100 + 1)
        low = max(0, close - rng.randrange(close // 100 + 1))
        volume = rng.randrange(0, 10**9) if index % 7 else 0
        yield (
            ts_ms,
            Decimal(high).scaleb(-scale),
            Decimal(low).scaleb(-scale),
            Decimal(close).scaleb(-scale),
            Decimal(volume).scaleb(-rng.randrange(0, 12)),
        )


def feed(indicator: Any, ts_ms: int, bar: tuple[Decimal, ...]) -> str:
    try:
        if isinstance(indicator, (rust.SessionVwap, sandbox.SessionVwap)):
            indicator.update(ts_ms, *bar)
        elif isinstance(indicator, (rust.Atr, sandbox.Atr)):
            indicator.update(ts_ms, *bar[:3])
        else:
            indicator.update(ts_ms, bar[2])
    except ValueError as error:
        return f"update: {error}"
    try:
        return f"{indicator.ready} {indicator.value()}"
    except ValueError as error:
        return f"{indicator.ready} {error}"


@pytest.mark.parametrize("name", BUILDERS)
@pytest.mark.parametrize("seed", range(6))
def test_sandbox_indicators_return_the_rust_values_exactly(name: str, seed: int) -> None:
    native, ported = BUILDERS[name](rust), BUILDERS[name](sandbox)
    observed = []
    for index, (ts_ms, *bar) in enumerate(series(seed)):
        if index == 350:
            native.reset()
            ported.reset()
        if index % 113 == 112:
            ts_ms -= 1
        expected = feed(native, ts_ms, tuple(bar))
        assert feed(ported, ts_ms, tuple(bar)) == expected, f"{name} seed {seed} bar {index}"
        observed.append(expected)
    assert sum(line.startswith("True ") and "warmup" not in line for line in observed) > 300


def test_sandbox_rejections_match_the_rust_binding() -> None:
    cases: list[Callable[[Any], object]] = [
        lambda m: m.Ema(0, seed="mean"),
        lambda m: m.Ema(3, seed="last"),
        lambda m: m.Rsi(-1),
        lambda m: m.Atr(True),
        lambda m: m.RollingZScore(1),
        lambda m: m.RollingZScore(1_000_001),
        lambda m: m.RollingZScore(10**18),
        lambda m: m.RollingZScore(2**64),
        lambda m: m.SessionVwap(0),
        lambda m: m.SessionVwap(2**63),
        lambda m: m.Ema(1, seed="first").update(2**63, Decimal(1)),
        lambda m: m.Ema(1, seed="first").update(-(2**63) - 1, Decimal(1)),
        lambda m: m.Atr(1).update(2**64, *[Decimal(1)] * 3),
        lambda m: m.Ema(1, seed="first").update(1, 1.5),
        lambda m: m.Ema(1, seed="first").update(1, Decimal("NaN")),
        lambda m: m.Ema(1, seed="first").update(1.0, Decimal(1)),
        lambda m: m.Ema(2, seed="mean").value(),
        lambda m: m.SessionVwap(DAY_MS).update(1, Decimal(10), Decimal(9), Decimal(11), Decimal(1)),
        lambda m: m.SessionVwap(DAY_MS).update(1, Decimal(10), Decimal(9), Decimal(9), Decimal(-1)),
        lambda m: m.Atr(2).update(1, Decimal(10), Decimal(9.5), Decimal(9)),
        lambda m: m.Rsi(2).update(1, Decimal("1" * 97)),
        lambda m: (lambda ema: (ema.update(10, Decimal(1)), ema.update(10, Decimal("NaN"))))(m.Ema(1, seed="first")),
        lambda m: (lambda rsi: (rsi.update(10, Decimal(1)), rsi.update(5, Decimal("1" * 97))))(m.Rsi(1)),
        lambda m: (lambda atr: (atr.update(10, *[Decimal(1)] * 3), atr.update(10, Decimal(1), Decimal(2), Decimal(1))))(
            m.Atr(1)
        ),
        lambda m: (lambda z: (z.update(10, Decimal(1)), z.update(10, 1)))(m.RollingZScore(2)),
        lambda m: (lambda v: (v.update(10, *[Decimal(1)] * 4), v.update(9, *[Decimal("Infinity")] * 4)))(
            m.SessionVwap(DAY_MS)
        ),
    ]
    for index, case in enumerate(cases):
        with pytest.raises(rust.IndicatorError) as native:
            case(rust)
        with pytest.raises(sandbox.IndicatorError) as ported:
            case(sandbox)
        assert str(ported.value) == str(native.value), index


def test_rejected_updates_leave_sandbox_state_unchanged() -> None:
    rsi = sandbox.Rsi(1)
    rsi.update(10, Decimal(1))
    rsi.update(20, Decimal(2))
    for ts_ms, close in ((20, Decimal(0)), (5, Decimal(0)), (30, Decimal("Infinity"))):
        with pytest.raises(sandbox.IndicatorError):
            rsi.update(ts_ms, close)
    assert rsi.value() == Decimal(100)
    rsi.update(30, Decimal(1))
    assert rsi.value() == Decimal(0)


BARS = [(index * HOUR_MS, 100 + index % 5 * 3 - index % 3, index % 4) for index in range(40)]
STRATEGY = """
trigger("candle", "1h")
if "ema" not in state:
    state["ema"] = Ema(5, seed="mean")
    state["vwap"] = SessionVwap(86400000)
    state["rsi"] = Rsi(6)
    state["atr"] = Atr(6)
    state["zscore"] = RollingZScore(8)
ts_ms = candle.end_ms
state["ema"].update(ts_ms, candle.close)
state["vwap"].update(ts_ms, candle.high, candle.low, candle.close, Decimal(params["volume"][i]))
state["rsi"].update(ts_ms, candle.close)
state["atr"].update(ts_ms, candle.high, candle.low, candle.close)
state["zscore"].update(ts_ms, candle.close)
for key in ["ema", "vwap", "rsi", "atr", "zscore"]:
    expected = params[key][i]
    if state[key].ready:
        if str(state[key].value()) != expected:
            raise AssertionError(key + " " + str(state[key].value()) + " " + expected)
    elif expected != "":
        raise AssertionError(key + " not ready")
target = 0
if state["zscore"].ready and state["zscore"].value() < 0:
    target = 1
"""


def strategy_inputs() -> tuple[Batch, dict[str, list[str]]]:
    candles = tuple(
        Candle(start, start + HOUR_MS, Decimal(close), Decimal(close + 2), Decimal(close - 1), Decimal(close))
        for start, close, _ in BARS
    )
    built: dict[str, Any] = {
        "ema": rust.Ema(5, seed="mean"),
        "vwap": rust.SessionVwap(DAY_MS),
        "rsi": rust.Rsi(6),
        "atr": rust.Atr(6),
        "zscore": rust.RollingZScore(8),
    }
    params: dict[str, list[str]] = {key: [] for key in built} | {"volume": [str(volume) for *_, volume in BARS]}
    for candle, (*_, volume) in zip(candles, BARS, strict=True):
        ts_ms = candle.end_ms
        built["ema"].update(ts_ms, candle.close)
        built["vwap"].update(ts_ms, candle.high, candle.low, candle.close, Decimal(volume))
        built["rsi"].update(ts_ms, candle.close)
        built["atr"].update(ts_ms, candle.high, candle.low, candle.close)
        built["zscore"].update(ts_ms, candle.close)
        for key, indicator in built.items():
            params[key].append(str(indicator.value()) if indicator.ready else "")
    return Batch(candles, ()), params


def test_sandbox_strategy_reads_the_rust_values() -> None:
    batch, params = strategy_inputs()
    result = _signals(STRATEGY, batch, params)
    assert len(result) == len(BARS)
    assert all(params[key][-1] for key in ("ema", "vwap", "rsi", "atr", "zscore"))
    assert result.count(1) > 0
    mutated = params | {"ema": [*params["ema"][:-1], params["ema"][-1] + "1"]}
    with pytest.raises(AssertionError, match="ema"):
        _signals(STRATEGY, batch, mutated)


def test_sandbox_strategy_cannot_read_before_warmup_or_reach_internals() -> None:
    batch, _ = strategy_inputs()
    early = (
        'trigger("candle", "1h")\n'
        'ema = Ema(3, seed="mean")\n'
        "ema.update(candle.end_ms, candle.close)\n"
        "target = int(ema.value() > 0)\n"
    )
    with pytest.raises(sandbox.IndicatorError, match="before warmup"):
        _signals(early, batch, None)
    caught = early.replace(
        "target = int(ema.value() > 0)", "target = 0\ntry:\n    ema.value()\nexcept ValueError:\n    target = 1"
    )
    assert _signals(caught, batch, None) == array("b", [1] * len(BARS))
    for statement in (
        "ema._value",
        "ema._clock._last",
        "ema.update.__self__",
        "ema.update.__func__",
        "ema.update.__func__.__globals__",
        "Ema.__init__",
        "ema.value.__globals__",
        "Decimal(1).getcontext",
        "math.getcontext",
    ):
        with pytest.raises(ValueError, match="Strategy line"):
            _signals(early.replace("target = int(ema.value() > 0)", f"probe = {statement}\ntarget = 0"), batch, None)

    for handler in ("error.__traceback__", "error.__context__", "error.__cause__"):
        probe = caught.replace("    target = 1", f"    target = 1\n    probe = {handler}").replace(
            "except ValueError:", "except ValueError as error:"
        )
        with pytest.raises(ValueError, match="Strategy line"):
            _signals(probe, batch, None)
    with pytest.raises(NameError, match="getcontext"):
        _signals(early.replace("target = int(ema.value() > 0)", "probe = getcontext()\ntarget = 0"), batch, None)


HOSTILE: list[Callable[[Any], Any]] = [
    lambda m: m.Ema(1, seed="first").update(1, Decimal("1E+999999999")),
    lambda m: (lambda rsi: (rsi.update(1, Decimal(0)), rsi.update(2, Decimal("-1E+999999999"))))(m.Rsi(1)),
    lambda m: m.Atr(1).update(1, Decimal("9.99E+999999"), Decimal("-9.99E+999999"), Decimal(0)),
    lambda m: m.SessionVwap(DAY_MS).update(1, *[Decimal("9E+999990")] * 4),
]


@pytest.mark.parametrize("index", range(len(HOSTILE)))
def test_overflow_is_an_indicator_error_like_rust(index: int) -> None:
    with pytest.raises(rust.IndicatorError) as native:
        HOSTILE[index](rust)
    with pytest.raises(sandbox.IndicatorError) as ported:
        HOSTILE[index](sandbox)
    assert str(ported.value) == str(native.value) == "indicator arithmetic: Overflow"


@pytest.mark.parametrize(
    "close", ["1E-999999999", "1E+999999", "1E-999990", "1.000000000000000000000000000000000001E+999998"]
)
def test_extreme_exponents_match_rust(close: str) -> None:
    for name in ("ema_mean_3", "ema_first_3", "rsi_1", "atr_1", "zscore_2", "vwap_day"):
        native, ported = BUILDERS[name](rust), BUILDERS[name](sandbox)
        for ts_ms, value in enumerate([Decimal(close), Decimal(close) * 2, Decimal(close), Decimal(1), Decimal(close)]):
            bar = (value, value, value, value)
            assert feed(ported, ts_ms, bar) == feed(native, ts_ms, bar), (name, close, ts_ms)


def test_overflow_leaves_sandbox_state_unchanged() -> None:
    ema = sandbox.Ema(2, seed="mean")
    ema.update(1, Decimal("9.99E+999999"))
    with pytest.raises(sandbox.IndicatorError, match="Overflow"):
        ema.update(2, Decimal("9.99E+999999"))
    assert not ema.ready
    ema.update(2, Decimal("-9.99E+999999"))
    assert ema.value() == 0


def test_largest_window_does_not_preallocate() -> None:
    zscore = sandbox.RollingZScore(1_000_000)
    zscore.update(1, Decimal(1))
    assert not zscore.ready
    with pytest.raises(sandbox.IndicatorError, match="invalid indicator parameter"):
        sandbox.RollingZScore(1 << 63)


def test_sandbox_values_ignore_and_keep_the_global_decimal_context() -> None:
    before = getcontext().copy()
    expected = [feed(BUILDERS[name](sandbox), 1, (Decimal(3), Decimal(1), Decimal(2), Decimal(7))) for name in BUILDERS]
    bars = list(series(0))
    native = BUILDERS["zscore_48"](rust)
    series_expected = [feed(native, ts, tuple(bar)) for ts, *bar in bars]
    hostile_context = getcontext().copy()
    hostile_context.prec, hostile_context.rounding = 3, ROUND_UP
    hostile_context.traps[Inexact] = hostile_context.traps[Rounded] = True
    with localcontext(hostile_context):
        hostile = [
            feed(BUILDERS[name](sandbox), 1, (Decimal(3), Decimal(1), Decimal(2), Decimal(7))) for name in BUILDERS
        ]
        zscore = BUILDERS["zscore_48"](sandbox)
        assert [feed(zscore, ts, tuple(bar)) for ts, *bar in bars] == series_expected
    assert hostile == expected
    after = getcontext()
    assert (after.prec, after.rounding, after.Emin, after.Emax, after.traps) == (
        before.prec,
        before.rounding,
        before.Emin,
        before.Emax,
        before.traps,
    )
