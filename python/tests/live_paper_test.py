from decimal import Decimal

import pytest
from glitch.sandbox._events import HOUR, MS, Event, read_event
from glitch.sandbox._snapshots import Group, Input, Observation, SettledFunding, Stream, Synchronizer

SIGNAL = Stream("venue-a/BTC-USD", "candle")
QUOTE = Stream("venue-b/BTC-USD", "quote")
OPTIONAL = Stream("venue-c/BTC-USD", "quote")


def candle(hour: int, received: int | None = None) -> Observation:
    end = hour * HOUR
    return Observation(Event(end, "candle", "1h", Decimal(100)), end if received is None else received, hour)


def quote(time: int, received: int | None = None, sequence: int = 1) -> Observation:
    return Observation(
        Event(time, "quote", "", Decimal(100), bid=Decimal(99), ask=Decimal(101)),
        time if received is None else received,
        sequence,
    )


def group(*inputs: Input, name: str = "strategy", max_skew_ns: int = HOUR) -> Group:
    return Group(name, "signal", (Input("signal", SIGNAL, HOUR, 1, HOUR), *inputs), max_skew_ns)


@pytest.mark.parametrize(("age", "reason"), [(MS, None), (2 * MS, "stale")])
def test_freshness_boundary_and_missing_optional(age: int, reason: str | None) -> None:
    session = Synchronizer(
        (
            group(
                Input("quote", QUOTE, HOUR, 1, MS),
                Input("optional", OPTIONAL, HOUR, 1, MS, required=False),
            ),
        )
    )
    session.observe(QUOTE, quote(HOUR - age))
    session.observe(SIGNAL, candle(1))
    result = session.evaluate("strategy", HOUR, HOUR)
    assert result.snapshot.inputs[1].missing == reason
    assert result.snapshot.inputs[2].missing == "missing"
    assert (result.decision_id is None) == (reason is not None)


def test_late_quote_cannot_change_a_decision_or_reopen_a_skip() -> None:
    def replay() -> tuple[object, object]:
        session = Synchronizer((group(Input("quote", QUOTE, HOUR, 1, HOUR)),))
        session.observe(SIGNAL, candle(1))
        skipped = session.evaluate("strategy", HOUR, HOUR)
        assert skipped.snapshot.inputs[1].missing == "missing"
        assert skipped.decision_id is None

        session.observe(QUOTE, quote(HOUR - MS, HOUR + MS))
        assert session.evaluate("strategy", HOUR, HOUR + MS).reason == "duplicate_trigger"
        session.observe(QUOTE, quote(2 * HOUR - MS, sequence=2))
        session.observe(SIGNAL, candle(2))
        accepted = session.evaluate("strategy", 2 * HOUR, 2 * HOUR)
        assert accepted.decision_id is not None
        assert accepted.snapshot.inputs[1].observations == (quote(2 * HOUR - MS, sequence=2),)
        session.observe(QUOTE, quote(2 * HOUR, 2 * HOUR + MS, sequence=3))
        assert session.evaluate("strategy", 2 * HOUR, 2 * HOUR + MS).decision_id is None
        return skipped, accepted

    assert replay() == replay()


def test_gap_is_local_and_recovery_requires_warmup() -> None:
    session = Synchronizer(
        (
            group(Input("quote", QUOTE, 2 * HOUR, 2, HOUR)),
            group(name="independent"),
        )
    )
    session.observe(QUOTE, quote(HOUR - MS))
    session.gap(QUOTE, HOUR)
    assert not session.observe(QUOTE, quote(HOUR))
    assert not session.observe(QUOTE, quote(HOUR - MS, HOUR), snapshot=True)
    session.observe(SIGNAL, candle(1))
    assert session.evaluate("strategy", HOUR, HOUR).snapshot.inputs[1].missing == "gap"
    assert session.evaluate("independent", HOUR, HOUR).decision_id is not None
    assert session.observe(QUOTE, quote(2 * HOUR - MS), snapshot=True)
    session.observe(SIGNAL, candle(2))
    assert session.evaluate("strategy", 2 * HOUR, 2 * HOUR).snapshot.inputs[1].missing == "warmup"
    session.observe(QUOTE, quote(3 * HOUR - MS, sequence=2))
    session.observe(SIGNAL, candle(3))
    assert session.evaluate("strategy", 3 * HOUR, 3 * HOUR).decision_id is not None


def test_shared_feed_rejects_crossed_book_and_deduplicates_per_strategy() -> None:
    shared = Input("quote", QUOTE, HOUR, 1, HOUR)
    second_book = Input("second_book", OPTIONAL, HOUR, 1, HOUR)
    session = Synchronizer((group(shared, second_book, name="basket"), group(shared, name="control")))

    crossed = {"kind": "quote", "time_ns": HOUR - MS, "bid": "101", "ask": "99"}
    with pytest.raises(ValueError, match="ask at or above bid"):
        read_event(crossed)
    assert session.observe(OPTIONAL, quote(HOUR - MS))
    assert session.observe(SIGNAL, candle(1))
    for name in ("basket", "control"):
        result = session.evaluate(name, HOUR, HOUR)
        assert result.snapshot.inputs[1].missing == "missing"
        assert result.decision_id is None

    observed = quote(2 * HOUR - MS, sequence=2)
    assert session.observe(QUOTE, observed)
    assert session.observe(OPTIONAL, observed)
    assert session.observe(SIGNAL, candle(2))
    basket = session.evaluate("basket", 2 * HOUR, 2 * HOUR)
    control = session.evaluate("control", 2 * HOUR, 2 * HOUR)
    assert basket.snapshot.inputs[1].observations == control.snapshot.inputs[1].observations == (observed,)
    assert basket.decision_id is not None
    assert control.decision_id is not None
    assert basket.decision_id != control.decision_id
    for name in ("basket", "control"):
        assert session.evaluate(name, 2 * HOUR, 2 * HOUR).reason == "duplicate_trigger"


def test_skew_boundary_and_optional_stream_cannot_block_required_inputs() -> None:
    def evaluate(age: int) -> bool:
        session = Synchronizer(
            (
                Group(
                    "strategy",
                    "signal",
                    (
                        Input("signal", SIGNAL, HOUR, 1, HOUR),
                        Input("quote", QUOTE, HOUR, 1, HOUR),
                        Input("optional", OPTIONAL, HOUR, 1, HOUR, required=False),
                    ),
                    MS,
                ),
            )
        )
        session.observe(OPTIONAL, quote(HOUR - 3 * MS))
        session.observe(QUOTE, quote(HOUR - age))
        session.observe(SIGNAL, candle(1))
        result = session.evaluate("strategy", HOUR, HOUR)
        assert result.snapshot.inputs[2].missing == "skew"
        return result.decision_id is not None

    assert evaluate(MS)
    assert not evaluate(2 * MS)


def test_watermark_rejects_repeated_sequence_and_out_of_order_provider_time() -> None:
    session = Synchronizer((group(Input("quote", QUOTE, HOUR, 1, HOUR)),))
    observed = quote(HOUR - 3 * MS)
    assert session.observe(QUOTE, observed)
    assert not session.observe(QUOTE, quote(HOUR - 2 * MS))
    assert not session.observe(QUOTE, quote(HOUR - 4 * MS, HOUR - MS, sequence=2))
    session.observe(SIGNAL, candle(1))
    result = session.evaluate("strategy", HOUR, HOUR)
    assert result.snapshot.inputs[1].observations == (observed,)
    with pytest.raises(ValueError, match="nondecreasing"):
        session.observe(QUOTE, quote(HOUR - MS, sequence=3))


def test_uncompleted_candle_is_rejected() -> None:
    with pytest.raises(ValueError, match="source and receipt"):
        candle(1, HOUR - MS)


def test_no_snapshot_when_window_exceeds_buffer_capacity() -> None:
    session = Synchronizer((group(Input("quote", QUOTE, HOUR, 1, HOUR)),))
    for sequence in range(1025):
        assert session.observe(QUOTE, quote(HOUR - 1025 + sequence, sequence=sequence))
    session.observe(SIGNAL, candle(1))
    result = session.evaluate("strategy", HOUR, HOUR)
    assert result.snapshot.inputs[1].missing == "retention"
    assert result.decision_id is None


@pytest.mark.parametrize("delay", [0, MS])
def test_settled_funding_excludes_the_candle_close_boundary(delay: int) -> None:
    stream = Stream("venue-b/BTC-PERP", "funding")

    def replay() -> tuple[str, str]:
        session = Synchronizer((group(Input("settled", stream, HOUR, 1, HOUR)),))
        boundary = Observation(SettledFunding(HOUR, Decimal("-0.001")), HOUR, 2)
        assert session.observe(stream, boundary)
        session.observe(SIGNAL, candle(1))

        skipped = session.evaluate("strategy", HOUR, HOUR + delay)
        assert skipped.reason == "required_input"
        assert skipped.snapshot.inputs[1].missing == "missing"
        assert skipped.decision_id is None

        assert not session.observe(stream, Observation(SettledFunding(HOUR, Decimal("-0.002")), HOUR + MS, 3))
        session.observe(SIGNAL, candle(2))
        accepted = session.evaluate("strategy", 2 * HOUR, 2 * HOUR)
        assert accepted.snapshot.inputs[1].observations == (boundary,)
        assert accepted.decision_id is not None
        return accepted.snapshot.snapshot_id, accepted.decision_id

    assert replay() == replay()


@pytest.mark.parametrize("rate", ["NaN", "Infinity", "1e1000", "1e-1000"])
def test_settled_funding_rejects_invalid_decimal(rate: str) -> None:
    with pytest.raises(ValueError, match="funding rate"):
        SettledFunding(HOUR, Decimal(rate))


def test_late_funding_becomes_visible_only_at_a_later_trigger() -> None:
    stream = Stream("venue-b/BTC-PERP", "funding")
    session = Synchronizer((group(Input("settled", stream, 2 * HOUR, 1, 2 * HOUR), max_skew_ns=HOUR + MS),))
    session.observe(SIGNAL, candle(1))
    skipped = session.evaluate("strategy", HOUR, HOUR)
    assert skipped.reason == "required_input"
    late = Observation(SettledFunding(HOUR - MS, Decimal("0.001")), HOUR + MS, 1)
    assert session.observe(stream, late)
    assert session.evaluate("strategy", HOUR, HOUR + MS).snapshot == skipped.snapshot
    session.observe(SIGNAL, candle(2))
    accepted = session.evaluate("strategy", 2 * HOUR, 2 * HOUR)
    assert accepted.decision_id is not None
    assert accepted.snapshot.inputs[1].observations == (late,)


def test_funding_stream_rejects_price_events() -> None:
    stream = Stream("venue-b/BTC-PERP", "funding")
    session = Synchronizer((group(Input("settled", stream, HOUR, 1, HOUR)),))
    fake = Observation(Event(HOUR, "funding", "", Decimal(100)), HOUR, 1)
    with pytest.raises(ValueError, match="matching its declared stream"):
        session.observe(stream, fake)


@pytest.mark.parametrize(("freshness", "missing"), [(0, "stale"), (HOUR, "gap")])
def test_missing_candle_restarts_only_dependent_warmup(freshness: int, missing: str) -> None:
    secondary = Stream("venue-b/BTC-USD", "candle")
    session = Synchronizer(
        (
            group(Input("secondary", secondary, 3 * HOUR, 2, freshness)),
            group(name="independent"),
        )
    )

    for hour in range(1, 6):
        assert session.observe(SIGNAL, candle(hour))
        if hour != 3:
            assert session.observe(secondary, candle(hour))
        if hour == 4:
            assert not session.observe(secondary, candle(3, 4 * HOUR))
            retry = session.evaluate("strategy", 3 * HOUR, 4 * HOUR)
            assert retry.reason == "duplicate_trigger"
            assert retry.decision_id is None

        decision = session.evaluate("strategy", hour * HOUR, hour * HOUR)
        assert session.evaluate("independent", hour * HOUR, hour * HOUR).decision_id is not None
        if hour in (2, 5):
            assert decision.decision_id is not None
            assert decision.snapshot.inputs[1].observations == (candle(hour - 1), candle(hour))
        else:
            assert decision.decision_id is None
            assert decision.snapshot.inputs[1].missing == (missing if hour == 3 else "warmup")


def test_optional_candle_from_previous_hour_is_not_carried_forward() -> None:
    secondary = Stream("venue-b/BTC-USD", "candle")
    session = Synchronizer((group(Input("secondary", secondary, HOUR, 1, HOUR, required=False)),))
    assert session.observe(secondary, candle(1))
    assert session.observe(SIGNAL, candle(2))

    decision = session.evaluate("strategy", 2 * HOUR, 2 * HOUR)
    assert decision.decision_id is not None
    assert decision.snapshot.inputs[1].missing == "gap"
    assert decision.snapshot.inputs[1].observations == ()


def test_delayed_evaluation_uses_secondary_candles_through_the_trigger_hour() -> None:
    secondary = Stream("venue-b/BTC-USD", "candle")
    session = Synchronizer((group(Input("secondary", secondary, 2 * HOUR, 1, HOUR)),))
    assert session.observe(SIGNAL, candle(1))
    assert session.observe(secondary, candle(1))
    assert session.observe(secondary, candle(2))

    decision = session.evaluate("strategy", HOUR, 2 * HOUR)
    assert decision.decision_id is not None
    assert decision.snapshot.inputs[1].observations == (candle(1),)
