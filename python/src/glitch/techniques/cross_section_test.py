from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, replace
from decimal import Decimal
from random import Random

import pytest

from glitch.techniques.cross_section import (
    Coverage,
    Decision,
    Factor,
    FundingCharge,
    Listing,
    MissingRule,
    PaperResult,
    Params,
    Status,
    Universe,
    coverage,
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


def test_tie_inside_both_buckets_shrinks_them_and_doubles_the_weight() -> None:
    drift = {"AAA": 3, "BBB": 2, "CCC": 2, "DDD": 1}
    four = universe(*(Listing(name, 0) for name in drift))
    decision = decide(panel(drift), four, params(bucket=2), GRID)[2]
    assert decision.status == "rebalance"
    assert decision.weights == (("AAA", Decimal("0.5")), ("DDD", Decimal("-0.5")))


@pytest.mark.parametrize(
    ("build", "message"),
    [
        (lambda: Listing("", 0), "requires an instrument"),
        (lambda: Listing("AAA", 5, 5), "delisting after its listing"),
        (lambda: Universe("", tuple(Listing(name, 0) for name in NAMES), 4), "requires a name"),
        (lambda: Universe("dup", (Listing("AAA", 0),) * 4, 4), "unique instruments"),
        (lambda: Universe("one", tuple(Listing(name, 0) for name in NAMES), 1), "at least two"),
        (lambda: Params("carry", 2, 2, 1, "skip"), "unknown factor"),  # type: ignore[arg-type]
        (lambda: Params("momentum", 2, 2, 1, "fill"), "missing-bar rule"),  # type: ignore[arg-type]
        (lambda: Params("momentum", 0, 2, 1, "skip"), "positive integers"),
        (lambda: Params("momentum", 2, 0, 1, "skip"), "positive integers"),
        (lambda: Params("momentum", 2, 2, 0, "skip"), "positive integers"),
    ],
)
def test_invalid_declarations_reject(build: Callable[[], object], message: str) -> None:
    with pytest.raises(ValueError, match=message):
        build()


def test_grid_must_be_strictly_increasing() -> None:
    with pytest.raises(ValueError, match="strictly increasing"):
        decide(panel(), universe(), params(), (*GRID[:3], GRID[2], *GRID[3:]))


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
        funding=None,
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
    assert result.liquidation is not None and result.liquidation.t_ms == GRID[-1]
    assert not result.live_eligible and not result.funding_modelled
    assert result.fills_at_signal_close


@pytest.mark.parametrize(
    ("field", "value", "message"),
    [
        ("fee_rate", Decimal(-1), "non-negative"),
        ("equity", Decimal(0), "must be positive"),
        ("size_step", Decimal(0), "must be positive"),
        ("quote_step", Decimal(0), "must be positive"),
    ],
)
def test_paper_rejects_invalid_amounts(field: str, value: Decimal, message: str) -> None:
    amounts = {
        "equity": Decimal(1000),
        "fee_rate": Decimal(0),
        "slippage_rate": Decimal(0),
        "size_step": Decimal(1),
        "quote_step": Decimal(1),
    }
    with pytest.raises(ValueError, match=message):
        paper(panel(), (), **(amounts | {field: value}), funding=None)


def test_paper_rejects_a_target_without_an_observed_price() -> None:
    rows = tuple(bar for bar in panel() if bar.instrument != "AAA")
    target = Decision(GRID[0], "rebalance", (("AAA", Decimal("0.5")), ("EEE", Decimal("-0.5"))))
    with pytest.raises(ValueError, match="without an observed price"):
        run_paper(rows, (target,))


def test_paper_stops_when_equity_is_exhausted() -> None:
    book = (("AAA", Decimal("-0.5")), ("BBB", Decimal("0.5")))
    rows = (
        Bar("AAA", GRID[0], Decimal(100)),
        Bar("BBB", GRID[0], Decimal(100)),
        Bar("AAA", GRID[1], Decimal(1000)),
        Bar("BBB", GRID[1], Decimal(100)),
    )
    decisions = (Decision(GRID[0], "rebalance", book), Decision(GRID[1], "rebalance", book))
    with pytest.raises(ValueError, match=f"equity exhausted at {GRID[1]}"):
        run_paper(rows, decisions)


@pytest.mark.parametrize("fee_rate", [Decimal(1), Decimal(2)])
def test_paper_stops_when_costs_exhaust_equity(fee_rate: Decimal) -> None:
    book = (("AAA", Decimal("-0.5")), ("BBB", Decimal("0.5")))
    rows = (Bar("AAA", GRID[0], Decimal(100)), Bar("BBB", GRID[0], Decimal(100)))
    with pytest.raises(ValueError, match=f"equity exhausted at {GRID[0]}"):
        paper(
            rows,
            (Decision(GRID[0], "rebalance", book),),
            equity=Decimal(1000),
            fee_rate=fee_rate,
            slippage_rate=Decimal(0),
            size_step=Decimal(1),
            quote_step=Decimal(1),
            funding=None,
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


@pytest.mark.parametrize("listing", [Listing("AAA", GRID[1]), Listing("AAA", 0, GRID[5])])
def test_bars_outside_a_listing_reject(listing: Listing) -> None:
    listings = (listing, *(Listing(name, 0) for name in NAMES[1:]))
    with pytest.raises(ValueError, match="outside its listing"):
        decide(panel(), universe(*listings), params(), GRID)


def test_open_book_pays_the_exit_cost_at_the_end_of_the_sample() -> None:
    book = (("AAA", Decimal("0.5")), ("BBB", Decimal("-0.5")))
    rows = tuple(Bar(name, t_ms, Decimal(100)) for t_ms in GRID[:2] for name in ("AAA", "BBB"))
    decisions = (Decision(GRID[0], "rebalance", book), Decision(GRID[1], "hold", book))
    result = run_paper(rows, decisions)
    assert result.liquidation is not None
    assert result.liquidation.t_ms == GRID[1]
    assert result.liquidation.turnover == Decimal(1000)
    assert result.liquidation.fee == Decimal("0.45") and result.liquidation.slippage == Decimal("0.1")
    assert result.equity[-1] == Decimal(1000) - 2 * (Decimal("0.45") + Decimal("0.1"))
    flat = run_paper(rows, (*decisions[:1], Decision(GRID[1], "below_minimum", ())))
    assert flat.liquidation is None
    assert flat.equity[-1] == result.equity[-1]
    assert run_paper(rows, ()).liquidation is None


def test_open_book_exits_a_name_without_a_final_bar_at_its_last_close() -> None:
    book = (("AAA", Decimal("0.5")), ("BBB", Decimal("-0.5")))
    rows = (
        Bar("AAA", GRID[0], Decimal(100)),
        Bar("BBB", GRID[0], Decimal(100)),
        Bar("AAA", GRID[1], Decimal(100)),
        Bar("BBB", GRID[1], Decimal(120)),
        Bar("AAA", GRID[2], Decimal(110)),
    )
    decisions = (
        Decision(GRID[0], "rebalance", book),
        Decision(GRID[1], "hold", book),
        Decision(GRID[2], "hold", book),
    )
    result = run_paper(rows, decisions)
    assert result.liquidation is not None and result.liquidation.t_ms == GRID[2]
    assert result.liquidation.turnover == 5 * Decimal(110) + 5 * Decimal(120)
    assert result.liquidation.fee == Decimal("0.5175") and result.liquidation.slippage == Decimal("0.115")
    entry = Decimal("0.45") + Decimal("0.1")
    assert result.equity[-1] == Decimal(1000) - entry - 5 * 20 + 5 * 10 - Decimal("0.6325")


def test_exit_cost_rounds_against_the_trader() -> None:
    book = (("AAA", Decimal("0.5")), ("BBB", Decimal("-0.5")))
    rows = (Bar("AAA", GRID[0], Decimal(1)), Bar("BBB", GRID[0], Decimal(1)))
    result = paper(
        rows,
        (Decision(GRID[0], "rebalance", book),),
        equity=Decimal(10),
        fee_rate=Decimal("0.0011"),
        slippage_rate=Decimal(0),
        size_step=Decimal(1),
        quote_step=Decimal("0.01"),
        funding=None,
    )
    assert result.liquidation is not None
    assert result.liquidation.turnover == Decimal(10)
    assert result.liquidation.fee == Decimal("0.02")
    assert result.equity[-1] == Decimal("9.96")


def test_exit_cost_that_exhausts_equity_rejects() -> None:
    book = (("AAA", Decimal("-0.5")), ("BBB", Decimal("0.5")))
    rows = (Bar("AAA", GRID[0], Decimal(100)), Bar("BBB", GRID[0], Decimal(100)))
    with pytest.raises(ValueError, match=f"equity exhausted at {GRID[0]}"):
        paper(
            rows,
            (Decision(GRID[0], "rebalance", book),),
            equity=Decimal(1000),
            fee_rate=Decimal("0.5"),
            slippage_rate=Decimal(0),
            size_step=Decimal(1),
            quote_step=Decimal(1),
            funding=None,
        )


def test_coverage_counts_statuses_and_flags_a_thin_run() -> None:
    decisions = decide(panel(), universe(), params(), GRID)
    report = coverage(decisions, min_rebalances=5)
    assert report.counts["warmup"] == 2 and report.counts["rebalance"] == 5
    assert sum(report.counts.values()) == len(GRID)
    assert not report.power_limited
    assert coverage(decisions, min_rebalances=6).power_limited
    late = universe(*(Listing(name, 0 if name < "DDD" else GRID[5]) for name in NAMES))
    rows = tuple(bar for bar in panel() if bar.instrument < "DDD" or bar.end_ms >= GRID[5])
    thin = coverage(decide(rows, late, params(), GRID), min_rebalances=3)
    assert thin.counts["below_minimum"] == 3 and thin.counts["rebalance"] == 2
    assert thin.power_limited
    with pytest.raises(TypeError):
        report.counts["rebalance"] = 99  # type: ignore[index]
    assert report.counts["rebalance"] == 5


def test_coverage_copies_and_freezes_caller_counts() -> None:
    counts: dict[Status, int] = {"rebalance": 1}
    report = Coverage(counts, min_rebalances=1)
    counts["rebalance"] = 0
    assert report.counts["rebalance"] == 1 and not report.power_limited


@pytest.mark.parametrize("minimum", [0, -1, True])
def test_coverage_requires_a_positive_declared_minimum(minimum: int) -> None:
    with pytest.raises(ValueError, match="positive integer"):
        coverage((), min_rebalances=minimum)


@dataclass(frozen=True)
class Rate:
    time_ms: int
    rate: Decimal


def hourly(*rates: str) -> tuple[Rate, ...]:
    return tuple(Rate(t_ms, Decimal(rate)) for t_ms, rate in zip(GRID, rates, strict=False))


HELD = (("AAA", Decimal("0.5")), ("BBB", Decimal("-0.5")))
FLAT_ROWS = tuple(Bar(name, t_ms, Decimal(100)) for t_ms in GRID[:3] for name in ("AAA", "BBB"))


def funded(funding: Mapping[str, Sequence[Rate]], *, quote_step: Decimal = Decimal("0.000001")) -> PaperResult:
    decisions = (Decision(GRID[0], "rebalance", HELD), Decision(GRID[1], "hold", HELD), Decision(GRID[2], "hold", HELD))
    return paper(
        FLAT_ROWS,
        decisions,
        equity=Decimal(1000),
        fee_rate=Decimal(0),
        slippage_rate=Decimal(0),
        size_step=Decimal("0.0001"),
        quote_step=quote_step,
        funding=funding,
    )


def test_held_legs_pay_and_receive_funding_after_entry() -> None:
    result = funded({"AAA": hourly("0.5", "0.0001", "0.0001"), "BBB": hourly("0.5", "0.0002", "-0.0001")})
    assert result.funding == (FundingCharge(GRID[1], Decimal("0.05")), FundingCharge(GRID[2], Decimal("-0.1")))
    assert result.funding_modelled
    assert result.equity == (Decimal(1000), Decimal("1000.05"), Decimal("999.95"))


def test_funding_rounds_against_the_trader() -> None:
    paid = funded({"AAA": hourly("0", "0.00002", "0"), "BBB": hourly("0", "0", "0")}, quote_step=Decimal("0.01"))
    received = funded({"AAA": hourly("0", "-0.000018", "0"), "BBB": hourly("0", "0", "0")}, quote_step=Decimal("0.01"))
    assert paid.funding == (FundingCharge(GRID[1], Decimal("-0.01")), FundingCharge(GRID[2], Decimal(0)))
    assert received.funding == (FundingCharge(GRID[1], Decimal(0)), FundingCharge(GRID[2], Decimal(0)))
    below_step = funded({"AAA": hourly("0", "0.0004", "0"), "BBB": hourly("0", "0", "0")}, quote_step=Decimal(1))
    assert below_step.funding == (FundingCharge(GRID[1], Decimal(-1)), FundingCharge(GRID[2], Decimal(0)))


def test_sparse_decisions_pay_every_hourly_event_since_the_previous_decision() -> None:
    times = (GRID[0], GRID[3], GRID[6])
    result = paper(
        tuple(Bar(name, t_ms, Decimal(100)) for t_ms in GRID[:7] for name in ("AAA", "BBB")),
        tuple(Decision(t_ms, "rebalance" if t_ms == times[0] else "hold", HELD) for t_ms in times),
        equity=Decimal(1000),
        fee_rate=Decimal(0),
        slippage_rate=Decimal(0),
        size_step=Decimal("0.0001"),
        quote_step=Decimal("0.000001"),
        funding={
            "AAA": hourly("0.5", "0.0001", "0.0002", "0.0004", "0.0008", "0.0016", "0.0032"),
            "BBB": hourly(*["0"] * 7),
        },
    )
    assert result.funding == (FundingCharge(times[1], Decimal("-0.35")), FundingCharge(times[2], Decimal("-2.8")))
    assert result.equity == (Decimal(1000), Decimal("999.65"), Decimal("996.85"))


MOVING_FUNDING = hourly("0.5", "0.0001", "0.0002", "0.0004")


def moving(rows: Sequence[Bar], aaa: Sequence[Rate] = MOVING_FUNDING) -> PaperResult:
    return paper(
        rows,
        (Decision(GRID[0], "rebalance", HELD), Decision(GRID[3], "hold", HELD)),
        equity=Decimal(1000),
        fee_rate=Decimal(0),
        slippage_rate=Decimal(0),
        size_step=Decimal("0.0001"),
        quote_step=Decimal("0.000001"),
        funding={"AAA": aaa, "BBB": hourly(*["0"] * 4)},
    )


MOVING_ROWS = tuple(
    Bar(name, t_ms, Decimal(100 + 10 * index if name == "AAA" else 100))
    for index, t_ms in enumerate(GRID[:4])
    for name in ("AAA", "BBB")
)


def test_each_funding_event_is_charged_at_the_notional_at_its_own_timestamp() -> None:
    result = moving(MOVING_ROWS)
    per_event = (Decimal(550) * Decimal("0.0001"), Decimal(600) * Decimal("0.0002"), Decimal(650) * Decimal("0.0004"))
    assert per_event == (Decimal("0.055"), Decimal("0.12"), Decimal("0.26"))
    assert result.funding == (FundingCharge(GRID[3], -sum(per_event, Decimal(0))),)
    assert result.equity == (Decimal(1000), Decimal("1149.565"))


def test_missing_close_at_a_funding_event_rejects_instead_of_using_the_window_end() -> None:
    rows = tuple(bar for bar in MOVING_ROWS if (bar.instrument, bar.end_ms) != ("AAA", GRID[2]))
    with pytest.raises(ValueError, match=f"no AAA close at funding event {GRID[2]}"):
        moving(rows)


SKEW = f"funding event {GRID[2] + 1} for AAA is not a bar end_ms; funding event times must exactly equal a bar end_ms"


def skewed(events: Sequence[Rate]) -> tuple[Rate, ...]:
    return tuple(replace(event, time_ms=event.time_ms + 1) if event.time_ms == GRID[2] else event for event in events)


def test_funding_event_one_ms_off_a_bar_end_rejects_with_the_exact_match_rule() -> None:
    with pytest.raises(ValueError, match=SKEW):
        moving(MOVING_ROWS, skewed(MOVING_FUNDING))


def test_skewed_funding_rejects_up_front_when_no_leg_is_held_across_it() -> None:
    with pytest.raises(ValueError, match=SKEW):
        paper(
            FLAT_ROWS,
            (Decision(GRID[0], "below_minimum", ()), Decision(GRID[2], "below_minimum", ())),
            equity=Decimal(1000),
            fee_rate=Decimal(0),
            slippage_rate=Decimal(0),
            size_step=Decimal(1),
            quote_step=Decimal(1),
            funding={"AAA": skewed(hourly("0", "0", "0")), "BBB": hourly("0", "0", "0")},
        )


def test_skewed_final_event_of_a_held_window_rejects_instead_of_going_uncharged() -> None:
    with pytest.raises(ValueError, match=SKEW):
        funded({"AAA": skewed(hourly("0", "0.01", "0.01")), "BBB": hourly("0", "0", "0")})


@pytest.mark.parametrize(
    ("extra", "message"),
    [
        (Bar("AAA", GRID[1], Decimal(0)), "has an invalid close"),
        (Bar("AAA", GRID[1], Decimal("NaN")), "has an invalid close"),
        (Bar("AAA", GRID[1], Decimal(110)), "duplicate bar for AAA"),
    ],
)
def test_paper_rejects_invalid_or_duplicate_closes(extra: Bar, message: str) -> None:
    with pytest.raises(ValueError, match=message):
        moving((*MOVING_ROWS, extra))


def test_flat_book_accrues_no_funding_and_unmodelled_runs_say_so() -> None:
    flat = paper(
        FLAT_ROWS,
        (Decision(GRID[0], "below_minimum", ()),),
        equity=Decimal(1000),
        fee_rate=Decimal(0),
        slippage_rate=Decimal(0),
        size_step=Decimal(1),
        quote_step=Decimal(1),
        funding={},
    )
    assert flat.funding == () and flat.funding_modelled
    assert run_paper(panel(), ()).funding is None


@pytest.mark.parametrize(
    ("funding", "message"),
    [
        ({"AAA": hourly("0", "0", "0")}, "funding for BBB does not cover"),
        ({"AAA": hourly("0", "0", "0"), "BBB": hourly("0", "0")}, "funding for BBB does not cover"),
        ({"AAA": hourly("0", "0", "0"), "BBB": hourly("0", "0", "0")[1:]}, "funding for BBB does not cover"),
        ({"AAA": hourly("0", "0", "0"), "BBB": hourly("0", "0", "0")[::2]}, "one chronologically ordered event"),
        ({"AAA": hourly("0", "NaN", "0"), "BBB": hourly("0", "0", "0")}, "finite rates"),
        ({"AAA": (), "BBB": hourly("0", "0", "0")}, "non-empty"),
        ({"AAA": hourly("0", "0", "0"), "BBB": hourly("0", "0", "0"), "ZZZ": hourly("0", "0", "0")}, "ZZZ has no bars"),
    ],
)
def test_incomplete_or_malformed_funding_rejects(funding: Mapping[str, Sequence[Rate]], message: str) -> None:
    with pytest.raises(ValueError, match=message):
        funded(funding)


@pytest.mark.parametrize("order", [(0, 2, 1), (0, 1, 1)])
def test_paper_rejects_decisions_that_are_not_strictly_increasing(order: tuple[int, ...]) -> None:
    decisions = tuple(Decision(GRID[index], "hold", HELD) for index in order)
    with pytest.raises(ValueError, match="decisions must be strictly increasing in time"):
        paper(
            FLAT_ROWS,
            decisions,
            equity=Decimal(1000),
            fee_rate=Decimal(0),
            slippage_rate=Decimal(0),
            size_step=Decimal("0.0001"),
            quote_step=Decimal("0.000001"),
            funding=None,
        )
