from collections.abc import Mapping, Sequence
from dataclasses import dataclass, replace
from decimal import Decimal
from random import Random

import pytest

from glitch.techniques.cross_section import (
    Decision,
    Factor,
    Listing,
    MissingRule,
    PaperResult,
    Params,
    Universe,
    decide,
    paper,
)
from glitch.techniques.lookahead import check_causal, check_warmup

HOUR = 3_600_000
GRID = tuple((index + 1) * HOUR for index in range(12))
NAMES = ("AAA", "BBB", "CCC", "DDD", "EEE")
DRIFT = {"AAA": 5, "BBB": 3, "CCC": 1, "DDD": -1, "EEE": -3}


@dataclass(frozen=True)
class Bar:
    instrument: str
    end_ms: int
    close: Decimal
    volume: Decimal = Decimal(10)


def universe(*listings: Listing, minimum: int = 4) -> Universe:
    return Universe("fixture", listings or tuple(Listing(name, 0) for name in NAMES), minimum)


def params(factor: Factor = "momentum", bucket: int = 1, missing: MissingRule = "skip") -> Params:
    return Params(factor=factor, lookback=2, rebalance_every=2, bucket=bucket, missing=missing)


def panel(drift: Mapping[str, int] = DRIFT) -> tuple[Bar, ...]:
    return tuple(
        Bar(name, t_ms, Decimal(100 + step * index)) for index, t_ms in enumerate(GRID) for name, step in drift.items()
    )


def statuses(decisions: Sequence[Decision]) -> list[str]:
    return [decision.status for decision in decisions]


def test_momentum_is_neutral_and_long_the_leader() -> None:
    decisions = decide(panel(), universe(), params(), GRID)
    assert statuses(decisions)[:5] == ["warmup", "warmup", "rebalance", "hold", "rebalance"]
    assert decisions[2].weights == (("AAA", Decimal("0.5")), ("EEE", Decimal("-0.5")))
    assert all(sum(weight for _, weight in decision.weights) == 0 for decision in decisions)


def test_volume_sort_ranks_trailing_quote_volume() -> None:
    rows = tuple(replace(bar, close=Decimal(100), volume=Decimal(NAMES.index(bar.instrument) + 1)) for bar in panel())
    decisions = decide(rows, universe(), params(factor="volume"), GRID)
    assert decisions[2].weights == (("AAA", Decimal("-0.5")), ("EEE", Decimal("0.5")))


def test_warmup_and_causality_checks_pass() -> None:
    rows = tuple(sorted(panel(), key=lambda bar: (bar.end_ms, bar.instrument)))
    rules = (universe(), params())

    def evaluate(data: Sequence[Bar]) -> tuple[Decision, ...]:
        latest = max(bar.end_ms for bar in data)
        return decide(data, *rules, tuple(t_ms for t_ms in GRID if t_ms <= latest))

    def perturb(bar: Bar, rng: Random) -> Bar:
        return replace(bar, close=bar.close + rng.randrange(1, 50), volume=bar.volume + 1)

    decisions = evaluate(rows)
    check_warmup("cross_section_momentum", GRID, decisions, 2, is_flat=lambda decision: not decision.weights)
    check_causal(
        "cross_section_momentum", evaluate, rows, GRID, lambda bar: bar.end_ms, perturb, warmup=2, probes=12, seed=4
    )


def test_missing_bar_skips_or_rejects_the_rebalance() -> None:
    rows = tuple(bar for bar in panel() if (bar.instrument, bar.end_ms) != ("CCC", GRID[4]))
    decisions = decide(rows, universe(), params(), GRID)
    assert statuses(decisions)[4:7] == ["skipped_missing", "hold", "skipped_missing"]
    assert decisions[4].weights == decisions[2].weights
    assert decisions[8].status == "rebalance"
    with pytest.raises(ValueError, match="missing a bar"):
        decide(rows, universe(), params(missing="reject"), GRID)


def test_boundary_ties_are_excluded_and_unequal_buckets_skip() -> None:
    tied_top = {"AAA": 5, "BBB": 5, "CCC": 1, "DDD": -1, "EEE": -3}
    assert decide(panel(tied_top), universe(), params(), GRID)[2].status == "skipped_tie"
    paired = {"AAA": 5, "BBB": 5, "CCC": 1, "DDD": -3, "EEE": -3}
    assert decide(panel(paired), universe(), params(), GRID)[2].status == "skipped_tie"
    decision = decide(panel(paired), universe(), params(bucket=2), GRID)[2]
    assert decision.weights == (
        ("AAA", Decimal("0.25")),
        ("BBB", Decimal("0.25")),
        ("DDD", Decimal("-0.25")),
        ("EEE", Decimal("-0.25")),
    )


def test_universe_below_minimum_rejects_or_goes_flat() -> None:
    with pytest.raises(ValueError, match="below its declared minimum"):
        universe(Listing("AAA", 0), Listing("BBB", 0), Listing("CCC", 0))
    with pytest.raises(ValueError, match="cover both buckets"):
        decide(panel(), universe(), params(bucket=3), GRID)
    late = universe(*(Listing(name, 0 if name < "DDD" else GRID[5]) for name in NAMES))
    rows = tuple(bar for bar in panel() if bar.instrument < "DDD" or bar.end_ms >= GRID[5])
    assert statuses(decide(rows, late, params(), GRID))[2:9] == [
        "below_minimum",
        "hold",
        "below_minimum",
        "hold",
        "below_minimum",
        "hold",
        "rebalance",
    ]


def test_delisting_mid_sample_closes_the_book_and_stays_in_history() -> None:
    listings = tuple(Listing(name, 0, GRID[5] if name == "AAA" else None) for name in NAMES)
    rows = tuple(bar for bar in panel() if bar.instrument != "AAA" or bar.end_ms < GRID[5])
    decisions = decide(rows, universe(*listings), params(), GRID)
    assert statuses(decisions)[4:7] == ["rebalance", "delisting", "rebalance"]
    assert decisions[5].weights == ()
    assert decisions[6].weights == (("BBB", Decimal("0.5")), ("EEE", Decimal("-0.5")))
    result = run_paper(rows, decisions)
    exit_trade = next(trade for trade in result.trades if trade.t_ms == GRID[5])
    assert exit_trade.turnover > 0 and exit_trade.fee > 0
    with pytest.raises(ValueError, match="unknown instrument"):
        decide(rows, universe(*listings[1:]), params(), GRID)


def run_paper(rows: Sequence[Bar], decisions: Sequence[Decision]) -> PaperResult:
    return paper(
        rows,
        decisions,
        equity=Decimal(1000),
        fee_rate=Decimal("0.00045"),
        slippage_rate=Decimal("0.0001"),
        size_step=Decimal("0.0001"),
        quote_step=Decimal("0.000001"),
    )


def test_every_rebalance_pays_turnover_fees_and_slippage() -> None:
    rows = panel()
    decisions = decide(rows, universe(), params(), GRID)
    result = run_paper(rows, decisions)
    rebalances = [decision.t_ms for decision in decisions if decision.status == "rebalance"]
    assert [trade.t_ms for trade in result.trades] == rebalances
    assert all(trade.turnover > 0 and trade.fee > 0 and trade.slippage > 0 for trade in result.trades)
    first = result.trades[0]
    assert first.turnover == Decimal("999.9894")
    assert first.fee == Decimal("0.449996")
    assert first.slippage == Decimal("0.099999")
    assert result.equity[2] == Decimal(1000) - first.fee - first.slippage
    assert not result.live_eligible and not result.funding_modelled


def test_paper_rejects_invalid_costs() -> None:
    with pytest.raises(ValueError, match="non-negative"):
        paper(
            panel(),
            (),
            equity=Decimal(1000),
            fee_rate=Decimal(-1),
            slippage_rate=Decimal(0),
            size_step=Decimal(1),
            quote_step=Decimal(1),
        )


@pytest.mark.parametrize(
    ("bar", "message"),
    [
        (Bar("AAA", GRID[0] + 1, Decimal(1)), "off the decision grid"),
        (Bar("AAA", GRID[0], Decimal(0)), "invalid close"),
        (Bar("AAA", GRID[0], Decimal(1), Decimal(-1)), "invalid close or volume"),
        (Bar("AAA", GRID[0], Decimal(100)), "duplicate bar"),
    ],
)
def test_malformed_bars_reject(bar: Bar, message: str) -> None:
    with pytest.raises(ValueError, match=message):
        decide((*panel(), bar), universe(), params(), GRID)
