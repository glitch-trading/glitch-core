from collections.abc import Callable, Sequence
from dataclasses import dataclass
from decimal import Decimal
from random import Random

import pytest

from glitch.techniques import TECHNIQUES, Batch
from glitch.techniques.lookahead import LookaheadError, check_causal, check_warmup, perturb_future


def test_perturbation_preserves_cutoff_and_changes_each_future_row() -> None:
    rows = (1, 2, 3, 4)
    changed = perturb_future(
        rows, 20, Random(5), lambda row: (row % 100) * 10, lambda row, rng: row + 100 * rng.randrange(1, 10)
    )
    assert changed[:2] == rows[:2]
    assert all(before != after for before, after in zip(rows[2:], changed[2:], strict=True))


def trailing(rows: Sequence[int]) -> list[int]:
    return [sum(rows[max(0, i - 1) : i + 1]) for i in range(len(rows))]


def centred(rows: Sequence[int]) -> list[int]:
    return [sum(rows[max(0, i - 1) : i + 2]) for i in range(len(rows))]


def future_close(rows: Sequence[int]) -> list[int]:
    return [int(right > left) for left, right in zip(rows, rows[1:], strict=False)] + ([0] if rows else [])


@pytest.mark.parametrize("feature", [centred, future_close])
def test_future_leak_canaries(feature: Callable[[Sequence[int]], list[int]]) -> None:
    with pytest.raises(LookaheadError) as failure:
        check_causal(
            "canary",
            feature,
            (1, 2, 3, 4),
            (10, 20, 30, 40),
            lambda row: (row % 100) * 10,
            lambda row, rng: row + 100,
            warmup=1,
            probes=4,
            seed=3,
        )
    assert (failure.value.technique, failure.value.t_ms, failure.value.first_diff) == ("canary", 10, 0)


def test_perturbation_detects_leak_that_truncation_alone_misses() -> None:
    def feature(rows: Sequence[tuple[int, int]]) -> list[int]:
        return [int(any(value > 100 for _, value in rows[index + 1 :])) for index in range(len(rows))]

    rows = ((10, 1), (20, 2), (30, 3), (40, 4))
    assert feature(rows) == [0, 0, 0, 0]
    assert feature(rows[:1]) == [0]
    with pytest.raises(LookaheadError, match="future dependency"):
        check_causal(
            "conditional",
            feature,
            rows,
            (10, 20, 30, 40),
            lambda row: row[0],
            lambda row, rng: (row[0], row[1] + 100),
            warmup=1,
            probes=4,
            seed=3,
        )


def test_causal_rule_is_sensitive_to_visible_data_and_probes_repeat() -> None:
    rows = tuple(range(1, 21))
    times = tuple(row * 10 for row in rows)
    first = check_causal(
        "trailing",
        trailing,
        rows,
        times,
        lambda row: (row % 100) * 10,
        lambda row, rng: row + 100,
        warmup=3,
        probes=6,
        seed=2,
    )
    second = check_causal(
        "trailing",
        trailing,
        rows,
        times,
        lambda row: (row % 100) * 10,
        lambda row, rng: row + 100,
        warmup=3,
        probes=6,
        seed=2,
    )
    assert first == second
    assert {10, 30, 40, 200} <= set(first)
    assert trailing(rows)[2] != trailing((1, 20, *rows[2:]))[2]


def test_warmup_rejects_non_flat_output() -> None:
    with pytest.raises(LookaheadError, match="warm-up"):
        check_warmup("early", (10, 20), (1, 0), 1)


HOUR = 3_600_000


@dataclass(frozen=True)
class Bar:
    end_ms: int
    close: Decimal

    @property
    def high(self) -> Decimal:
        return self.close

    @property
    def low(self) -> Decimal:
        return self.close


@dataclass(frozen=True)
class Funding:
    time_ms: int
    rate: Decimal


type Row = Bar | Funding


def available(row: Row) -> int:
    if isinstance(row, Bar):
        return row.end_ms
    return row.time_ms + 1


def perturb(row: Row, rng: Random) -> Row:
    if isinstance(row, Bar):
        return Bar(row.end_ms, Decimal(rng.randrange(200, 300)))
    return Funding(row.time_ms, Decimal("-0.01"))


@pytest.mark.parametrize(("name", "warmup"), [("breakout_24_12", 24), ("funding_carry_24", 23)])
def test_shipped_hourly_rules(name: str, warmup: int) -> None:
    bars = tuple(Bar((index + 1) * HOUR, Decimal(100 + index)) for index in range(32))
    events = tuple(Funding(index * HOUR, Decimal("0.01")) for index in range(33))
    observations: tuple[Row, ...] = (*bars, *events)
    rows = tuple(sorted(observations, key=available))
    decisions = tuple(bar.end_ms for bar in bars)

    def evaluate(data: Sequence[Row]) -> Sequence[int]:
        batch = Batch(
            tuple(row for row in data if isinstance(row, Bar)), tuple(row for row in data if isinstance(row, Funding))
        )
        return list(TECHNIQUES[name](batch, None))

    assert evaluate(rows)[warmup] != 0
    check_warmup(name, decisions, evaluate(rows), warmup)
    check_causal(name, evaluate, rows, decisions, available, perturb, warmup=warmup, probes=len(bars), seed=7)
