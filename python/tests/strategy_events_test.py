from decimal import Decimal
from threading import Event as Cancel

import pytest
from glitch.sandbox import LookaheadViolation, SandboxError, evaluate_events, trigger
from glitch.sandbox._events import HOUR, MINUTE, MS, Event, clock_ticks, read_event
from glitch.sandbox._worker import Candle, _signals
from glitch.techniques._inputs import Batch

EMPTY = Batch((), (), "BTC", "venue")


def execute(source: str, events: list[Event]) -> list[int]:
    return list(_signals(source, EMPTY, None, events))


def test_order_status_and_trade_filter_do_not_fire_on_unrelated_events() -> None:
    events = [
        read_event(dict(kind="order", status=status, price="105", time_ns=t, order_id="abc"))
        for t, status in enumerate(["accepted", "partial", "filled", "cancelled"])
    ]
    events.extend(
        [
            read_event(dict(kind="trade", side="buy", price="107", time_ns=5, size="1.2")),
            read_event(dict(kind="trade", side="sell", price="101", time_ns=5, size="2")),
            read_event(dict(kind="quote", bid="100", ask="104", time_ns=6)),
        ]
    )
    assert execute('trigger("order", "filled")\ntarget = int(event.order_id == "abc")', events) == [2, 2, 1, 2, 2, 2, 2]
    assert execute('trigger("trade", "sell")\ntarget = -int(event.size == 2)', events) == [2, 2, 2, 2, 2, -1, 2]
    assert execute('trigger("quote", "any")\ntarget = int(event.price == 102)', events) == [2, 2, 2, 2, 2, 2, 1]


def test_warmup_and_state_only_include_prior_matches_and_equal_timestamps_keep_order() -> None:
    source = """trigger("trade", "buy", 1)
assert len(history) == i + 1
state["n"] = state.get("n", 0) + 1
target = int(event.price > history[i - 1].price and state["n"] == 1)
"""
    events = [
        Event(t, "trade", side, Decimal(p))
        for t, side, p in [(1, "buy", 1), (1, "sell", 9), (1, "buy", 2), (2, "buy", 3)]
    ]
    assert execute(source, events) == [2, 2, 1, 0]
    assert execute(source, events) == [2, 2, 1, 0]
    with pytest.raises(ValueError, match="chronological"):
        execute(source, events[::-1])


def test_clock_is_independent_of_candles_and_deduplicates_ticks() -> None:
    schedule = trigger("cron", "*/15 9-10 * * 1,4")
    assert list(clock_ticks(schedule, 9 * HOUR, 10 * HOUR)) == [9 * HOUR + n * MINUTE for n in (0, 15, 30, 45)]
    assert list(clock_ticks(trigger("interval", "2"), 1, 5 * MS)) == [2 * MS, 4 * MS]
    times = [MS, 2 * MS, 2 * MS, 4 * MS, 9 * HOUR]
    events = [Event(t, "clock", "", Decimal(1)) for t in times]
    assert execute('trigger("interval","2")\ntarget = 1', events) == [2, 1, 2, 1, 1]
    assert execute('trigger("cron","0 9 * * 1-5")\ntarget = -1', events) == [2, 2, 2, 2, -1]
    with pytest.raises(ValueError):
        list(clock_ticks(trigger("trade", "any"), 0, 1))


def test_hourly_replay_holds_target_between_boundaries_and_rejects_unavailable_inputs() -> None:
    bars = tuple(Candle(n * 3600000, (n + 1) * 3600000, *([Decimal(1)] * 4)) for n in range(4))
    batch = Batch(bars, ())
    assert list(_signals('trigger("cron","0 */2 * * *")\ntarget = 1 if i == 0 else -1', batch, None)) == [0, 1, 1, -1]
    for source in ['trigger("trade","any")', 'trigger("cron","30 9 * * *")', 'trigger("candle","1m")']:
        with pytest.raises(ValueError, match="event stream"):
            _signals(source + "\ntarget = 1", batch, None)


@pytest.mark.parametrize("side", [1, -1])
def test_price_and_elapsed_risk_limits(side: int) -> None:
    def check(rule: str, change: str, expected: list[int]) -> None:
        source = f'trigger("candle", "1h")\n{rule}\ntarget = {side} if i != 3 else 0'
        events = [
            Event(n * HOUR, "candle", "1h", Decimal(str(price)), opening=Decimal(100))
            for n, price in enumerate([110, 100 + side * Decimal(change), 100, 100, 100])
        ]
        assert execute(source, events) == expected

    check('risk("stop_loss", 2.5)', "-2.5", [side, 0, 0, 0, side])
    check('risk("stop_loss", 2.5)', "-2.4", [side, side, side, 0, side])
    check('risk("take_profit", 5)', "5", [side, 0, 0, 0, side])
    check('risk("max_hold", 2)', "0", [side, side, 0, 0, side])
    check('risk("max_hold", 2)\nrisk("take_profit", 5)', "5", [side, 0, 0, 0, side])


def test_hourly_limits_use_the_bar_range_on_every_bar() -> None:
    flat, wick = ("100", "100.5", "99.5", "100"), ("100", "100.5", "95", "99.5")

    def batch(*prices: tuple[str, ...]) -> Batch:
        return Batch(tuple(Candle(n * 3600000, (n + 1) * 3600000, *map(Decimal, p)) for n, p in enumerate(prices)), ())

    candle = 'trigger("candle", "1h")\nrisk("stop_loss", 2)\nassert position == 0 or i == 0\ntarget = 1'
    assert list(_signals(candle, batch(flat, wick, flat, flat), None)) == [1, 0, 0, 0]
    clock = 'trigger("cron", "0 */2 * * *")\nrisk("stop_loss", 2)\ntarget = 0 if i == 1 else 1'
    assert list(_signals(clock, batch(flat, flat, wick, flat, flat, flat), None)) == [0, 1, 0, 0, 0, 1]


@pytest.mark.parametrize(
    "source",
    [
        "",
        'trigger("order","unknown")',
        'trigger("quote","any",True)',
        'trigger("interval","0")',
        'trigger("cron","60 * * * *")',
        'trigger("cron","* * *")',
        'trigger("cron","*/0 * * * *")',
        'trigger("cron","x * * * *")',
        'trigger("trade", params)',
        'trigger("trade","any")\ntrigger("trade","any")',
        'trigger("trade","any")\nrisk("max_hold",0)',
        'trigger("trade","any")\nrisk("stop_loss",1)\nrisk("stop_loss",2)',
    ],
)
def test_reject_invalid_declarations(source: str) -> None:
    with pytest.raises(ValueError):
        execute(source + "\ntarget = 1", [Event(0, "trade", "buy", Decimal(1))])


@pytest.mark.parametrize(
    "row",
    [
        {"kind": "quote", "bid": "2", "ask": "1"},
        {"kind": "clock", "price": "NaN"},
        {"kind": "clock", "price": "0"},
        {"kind": "order", "price": "1", "status": "unknown", "order_id": "x"},
        {"kind": "trade", "price": "1", "side": "buy", "size": "1", "extra": 1},
        {"kind": "candle", "frame": "1s", "open": "1", "high": "2", "low": "1", "price": "3"},
        {"kind": "invalid"},
    ],
)
def test_reject_invalid_event(row: dict[str, object]) -> None:
    with pytest.raises(ValueError):
        read_event({"time_ns": 1, **row})


def test_invalid_jobs_never_reach_worker() -> None:
    clock: dict[str, object] = dict(time_ns=1, kind="clock", price="1")
    cases: list[list[dict[str, object]]] = [
        [],
        [dict(time_ns=2, kind="clock", price="1"), dict(time_ns=1, kind="clock", price="1")],
        [{**clock, "price": "NaN"}],
        [{**clock, "extra": 1}],
        [{"kind": "clock", "price": "1"}],
        [{**clock, "time_ns": -1}],
    ]
    for events in cases:
        with pytest.raises(SandboxError):
            evaluate_events("target = 1", events, None, market=("BTC", "venue"), cancel=Cancel())
    with pytest.raises(SandboxError):
        evaluate_events("target = 1", [clock], None, market=("", "venue"), cancel=Cancel())


def test_history_is_append_only_and_hides_future_events() -> None:
    source = """trigger("trade", "any")
assert len(history) == i + 1 and len(candles) == i + 1 and len(batch.candles) == i + 1
assert history[-1] is event
try:
    history[i + 1]
except IndexError:
    target = 1
else:
    raise AssertionError("future event visible")
"""
    events = [Event(t, "trade", "buy", Decimal(p)) for t, p in enumerate([1, 2, 3, 4])]
    assert execute(source, events) == [1, 1, 1, 1]
    with pytest.raises(AttributeError):
        execute('trigger("trade", "any")\nhistory.append(event)\ntarget = 0', events)


def test_filtered_candle_stream_uses_matching_frames_and_skips_warmup() -> None:
    rows = [
        read_event(dict(kind="candle", time_ns=n * MINUTE, frame=frame, open="100", high="106", low="99", price=price))
        for n, frame, price in [(1, "1m", "101"), (2, "1s", "105"), (3, "1m", "103")]
    ]
    source = 'trigger("candle", "1m", 1)\ntarget = int(candle.close > candles[i - 1].close)'
    assert execute(source, rows) == [2, 2, 1]


def clock_rows(count: int) -> list[dict[str, object]]:
    return [{"time_ns": n, "kind": "clock", "price": "1"} for n in range(count)]


def test_sdk_distinguishes_skips_from_flat_and_rejects_bad_output(monkeypatch: pytest.MonkeyPatch) -> None:
    from glitch import sandbox

    source = 'trigger("interval", "1")\ntarget = 0'
    response = b"S\x02\x00\x01\xff"

    def exchange(source: str, rows: list[dict[str, object]], *args: object, **kwargs: object) -> bytes:
        return response[: len(rows) + 1]

    monkeypatch.setattr(sandbox, "_exchange_job", exchange)
    assert evaluate_events(source, clock_rows(4), None, market=("BTC", "venue"), cancel=Cancel()) == [None, 0, 1, -1]
    response = b"S\x02\x00\x01\x03"
    with pytest.raises(SandboxError, match="malformed"):
        evaluate_events(source, clock_rows(4), None, market=("BTC", "venue"), cancel=Cancel())


def test_event_replay_rejects_decisions_that_change_with_later_events(monkeypatch: pytest.MonkeyPatch) -> None:
    from glitch import sandbox

    def exchange(source: str, rows: list[dict[str, object]], *args: object, **kwargs: object) -> bytes:
        return b"S" + bytes([1 if len(rows) == 8 else 0] * len(rows))

    monkeypatch.setattr(sandbox, "_exchange_job", exchange)
    with pytest.raises(LookaheadViolation) as caught:
        evaluate_events("target = 1", clock_rows(8), None, market=("BTC", "venue"), cancel=Cancel())
    assert (caught.value.prefix_bars, caught.value.mismatch_bar) == (2, 0)


def test_single_event_needs_no_replay(monkeypatch: pytest.MonkeyPatch) -> None:
    from glitch import sandbox

    calls: list[int] = []

    def exchange(source: str, rows: list[dict[str, object]], *args: object, **kwargs: object) -> bytes:
        calls.append(len(rows))
        return b"S\x01"

    monkeypatch.setattr(sandbox, "_exchange_job", exchange)
    assert evaluate_events("target = 1", clock_rows(1), None, market=("BTC", "venue"), cancel=Cancel()) == [1]
    assert calls == [1]


def test_legacy_class_strategy_is_rejected_before_reaching_the_runner() -> None:
    legacy = "class Test:\n    def signal(self, batch, params):\n        return []\n"
    with pytest.raises(SandboxError, match="trigger.*assign target"):
        evaluate_events(legacy, clock_rows(2), None, market=("BTC", "venue"), cancel=Cancel())
