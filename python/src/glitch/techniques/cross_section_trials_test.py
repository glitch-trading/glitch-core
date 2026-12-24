from collections.abc import Callable, Mapping, Sequence
from dataclasses import replace
from decimal import Decimal

import pytest

from glitch.techniques._inputs import FundingEvent
from glitch.techniques.cross_section import Listing, Universe, coverage, decide
from glitch.techniques.cross_section_test import (
    GRID,
    HOUR,
    NAMES,
    Bar,
    Rate,
    hourly,
    panel,
    params,
    run_paper,
    universe,
)
from glitch.techniques.cross_section_trials import (
    Costs,
    Evaluated,
    Ledger,
    Rejected,
    TrialPlan,
    Variant,
    declare,
    evaluate,
)

COSTS = Costs(Decimal(1000), Decimal("0.00045"), Decimal("0.0001"), Decimal("0.0001"), Decimal("0.000001"))
SMALL = Universe("small", tuple(Listing(name, 0) for name in NAMES[:4]), 4)
GRID_PARAMS = (params(), params(factor="volume"), params(missing="reject"))
FUNDING = {name: hourly(*["0.0001"] * len(GRID)) for name in NAMES}
GAP = tuple(bar for bar in panel() if (bar.instrument, bar.end_ms) != ("AAA", GRID[5]))


def plan(min_rebalances: int = 3, *, funded: bool = False) -> TrialPlan:
    return declare(
        (universe(), SMALL), GRID_PARAMS, grid=GRID, funded=funded, costs=COSTS, min_rebalances=min_rebalances
    )


def test_every_universe_and_parameter_variant_is_a_trial() -> None:
    declared = plan()
    ledger = evaluate(declared, panel(), funding=None)
    assert ledger.n_trials == len(declared.variants) == 6
    assert [trial.variant for trial in ledger.trials] == list(declared.variants)
    assert {trial.outcome for trial in ledger.trials} == {"completed"}
    assert ledger.plan_sha256 == plan().sha256
    assert ledger.live_eligible is False


def test_trial_matches_a_direct_run_on_its_own_universe() -> None:
    trial = evaluate(plan(), panel(), funding=None).trials[3]
    assert isinstance(trial, Evaluated)
    assert trial.variant == Variant(SMALL, params())
    rows = tuple(bar for bar in panel() if bar.instrument in NAMES[:4])
    decisions = decide(rows, SMALL, params(), GRID)
    assert trial.result == run_paper(rows, decisions)
    assert trial.coverage == coverage(decisions, min_rebalances=3)


def test_rejected_variant_stays_in_the_ledger_with_its_reason() -> None:
    rows = tuple(bar for bar in panel() if (bar.instrument, bar.end_ms) != ("CCC", GRID[4]))
    ledger = evaluate(plan(), rows, funding=None)
    outcomes = [trial.outcome for trial in ledger.trials]
    assert outcomes == ["completed", "completed", "rejected"] * 2
    rejected = ledger.trials[2]
    assert isinstance(rejected, Rejected)
    assert rejected.reason == f"eligible name missing a bar in the window ending {GRID[4]}"


def test_thin_runs_are_power_limited_not_completed() -> None:
    ledger = evaluate(plan(min_rebalances=6), panel(), funding=None)
    assert {trial.outcome for trial in ledger.trials} == {"power_limited"}
    late = Universe("late", tuple(Listing(name, GRID[6] if name == "EEE" else 0) for name in NAMES), 5)
    rows = tuple(bar for bar in panel() if bar.instrument != "EEE" or bar.end_ms >= GRID[6])
    thin_plan = declare((late,), (params(),), grid=GRID, funded=False, costs=COSTS, min_rebalances=3)
    (trial,) = evaluate(thin_plan, rows, funding=None).trials
    assert isinstance(trial, Evaluated) and trial.outcome == "power_limited"
    assert trial.coverage.counts["below_minimum"] > 0


def test_funding_is_limited_to_each_universe() -> None:
    funded = evaluate(plan(funded=True), panel(), funding=FUNDING)
    assert all(isinstance(trial, Evaluated) and trial.result.funding_modelled for trial in funded.trials[:2])


def test_funding_at_the_first_grid_time_needs_no_close() -> None:
    rows = tuple(bar for bar in panel() if (bar.instrument, bar.end_ms) != ("AAA", GRID[0]))
    ledger = evaluate(plan(funded=True), rows, funding=FUNDING)
    assert len(ledger.trials) == 6


@pytest.mark.parametrize(
    ("declared", "funding", "rows", "message"),
    [
        (plan(), FUNDING, panel(), "declared funding mode"),
        (plan(funded=True), None, panel(), "declared funding mode"),
        (plan(funded=True), {"AAA": ()}, panel(), "non-empty"),
        (plan(funded=True), {"ZZZ": hourly("0.0001")}, panel(), "no bars"),
        (plan(funded=True), {"AAA": FUNDING["AAA"]}, panel(), "no funding series for BBB, CCC, DDD, EEE"),
        (plan(funded=True), FUNDING, GAP, f"no AAA close at funding event {GRID[5]}"),
        (
            plan(funded=True),
            dict.fromkeys(NAMES, (*FUNDING["AAA"], Rate(GRID[-1] + HOUR, Decimal("0.0001")))),
            panel(),
            f"funding event {GRID[-1] + HOUR} for AAA is not a bar end_ms",
        ),
        (plan(), None, (*panel(), Bar("AAA", GRID[2], Decimal(1))), f"duplicate bar for AAA at {GRID[2]}"),
        (plan(funded=True), FUNDING, (*panel(), Bar("AAA", GRID[2], Decimal(1))), "duplicate bar"),
        (plan(), None, (*panel(), Bar("AAA", GRID[2], Decimal(0))), f"bar for AAA at {GRID[2]} has an invalid"),
        (plan(), None, (*panel(), Bar("AAA", GRID[2], Decimal(1), Decimal(-1))), "invalid close or volume"),
        (
            plan(),
            None,
            (*panel(), Bar("AAA", GRID[2] + 1, Decimal(1))),
            f"bar for AAA at {GRID[2] + 1} is off the decision grid",
        ),
        (plan(funded=True), FUNDING, (*panel(), Bar("AAA", GRID[2] + 1, Decimal(1))), "off the decision grid"),
        (plan(), None, (*panel(), Bar("ZZZ", GRID[0], Decimal(1))), "unknown instrument ZZZ"),
    ],
)
def test_caller_errors_raise_before_any_trial(
    declared: TrialPlan, funding: Mapping[str, Sequence[FundingEvent]] | None, rows: Sequence[Bar], message: str
) -> None:
    with pytest.raises(ValueError, match=message):
        evaluate(declared, rows, funding=funding)


def test_ledger_must_hold_every_declared_variant_in_order() -> None:
    ledger = evaluate(plan(), panel(), funding=None)
    assert ledger.n_trials == 6
    for trials in (ledger.trials[:1], (), ledger.trials[::-1]):
        with pytest.raises(ValueError, match="one trial per declared variant"):
            replace(ledger, trials=trials)
    with pytest.raises(ValueError, match="one trial per declared variant"):
        Ledger(plan(), ())


def test_digest_changes_with_any_declared_input() -> None:
    base = plan()
    wider = Universe("small", (*SMALL.listings, Listing("EEE", 0)), 4)
    delisted = Universe("small", (*SMALL.listings[:3], Listing(NAMES[3], 0, GRID[-1])), 4)
    changed = (
        replace(
            base, variants=tuple(Variant(wider if v.universe == SMALL else v.universe, v.params) for v in base.variants)
        ),
        replace(
            base,
            variants=tuple(Variant(delisted if v.universe == SMALL else v.universe, v.params) for v in base.variants),
        ),
        replace(base, variants=base.variants[:4]),
        replace(base, variants=tuple(replace(v, params=replace(v.params, lookback=3)) for v in base.variants)),
        replace(base, grid=GRID[:-3]),
        replace(base, funded=True),
        replace(base, min_rebalances=4),
        replace(base, costs=replace(COSTS, fee_rate=Decimal("0.0005"))),
    )
    digests = {base.sha256, *(other.sha256 for other in changed)}
    assert len(digests) == len(changed) + 1
    shorter = tuple(bar for bar in panel() if bar.end_ms in GRID[:-3])
    assert evaluate(base, panel(), funding=None).plan_sha256 != evaluate(changed[4], shorter, funding=None).plan_sha256


@pytest.mark.parametrize(
    ("build", "message"),
    [
        (lambda: replace(plan(), variants=()), "unique variants"),
        (lambda: replace(plan(), variants=(Variant(SMALL, params()),) * 2), "unique variants"),
        (
            lambda: replace(
                plan(), variants=(Variant(SMALL, params()), Variant(replace(SMALL, min_names=3), params()))
            ),
            "one universe",
        ),
        (lambda: replace(plan(), variants=(Variant(SMALL, params(bucket=3)),)), "both buckets"),
        (lambda: replace(plan(), grid=()), "non-empty integer"),
        (lambda: replace(plan(), grid=(GRID[0], Decimal(GRID[1]))), "non-empty integer"),  # type: ignore[arg-type]
        (lambda: replace(plan(), grid=(GRID[1], GRID[0])), "strictly increasing"),
        (lambda: replace(plan(), grid=(GRID[0], GRID[0])), "strictly increasing"),
        (lambda: replace(plan(), funded=1), "boolean"),  # type: ignore[arg-type]
        (lambda: plan(min_rebalances=0), "positive integer"),
        (lambda: plan(min_rebalances=True), "positive integer"),
        (lambda: replace(COSTS, fee_rate=Decimal(-1)), "non-negative"),
        (lambda: replace(COSTS, equity=Decimal("NaN")), "non-negative"),
        (lambda: replace(COSTS, quote_step=Decimal(0)), "positive"),
    ],
)
def test_invalid_plans_reject_before_evaluation(build: Callable[[], object], message: str) -> None:
    with pytest.raises(ValueError, match=message):
        build()
