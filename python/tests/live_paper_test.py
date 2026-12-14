from decimal import Decimal

import pytest
from glitch.sandbox._events import HOUR, MS, Event
from glitch.sandbox._snapshots import Group, Input, Observation, Stream, Synchronizer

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


def group(*inputs: Input, name: str = "strategy") -> Group:
    return Group(name, "signal", (Input("signal", SIGNAL, HOUR, 1, HOUR), *inputs), HOUR)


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
