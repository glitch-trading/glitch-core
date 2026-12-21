from collections.abc import Callable
from dataclasses import replace
from decimal import Decimal

import pytest

from glitch.techniques.cross_section import Listing, Universe, coverage, decide
from glitch.techniques.cross_section_test import GRID, NAMES, Bar, hourly, panel, params, run_paper, universe
from glitch.techniques.cross_section_trials import Costs, TrialPlan, Variant, declare, evaluate

COSTS = Costs(Decimal(1000), Decimal("0.00045"), Decimal("0.0001"), Decimal("0.0001"), Decimal("0.000001"))
SMALL = Universe("small", tuple(Listing(name, 0) for name in NAMES[:4]), 4)
GRID_PARAMS = (params(), params(factor="volume"), params(missing="reject"))


def plan(min_rebalances: int = 3) -> TrialPlan:
    return declare((universe(), SMALL), GRID_PARAMS, costs=COSTS, min_rebalances=min_rebalances)


def test_every_universe_and_parameter_variant_is_a_trial() -> None:
    declared = plan()
    ledger = evaluate(declared, panel(), GRID, funding=None)
    assert ledger.n_trials == len(declared.variants) == 6
    assert [trial.variant for trial in ledger.trials] == list(declared.variants)
    assert {trial.outcome for trial in ledger.trials} == {"completed"}
    assert ledger.plan_sha256 == plan().sha256
    assert ledger.live_eligible is False


def test_trial_matches_a_direct_run_on_its_own_universe() -> None:
    trial = evaluate(plan(), panel(), GRID, funding=None).trials[3]
    assert trial.variant == Variant(SMALL, params())
    rows = tuple(bar for bar in panel() if bar.instrument in NAMES[:4])
    decisions = decide(rows, SMALL, params(), GRID)
    assert trial.result == run_paper(rows, decisions)
    assert trial.coverage == coverage(decisions, min_rebalances=3)


def test_rejected_variant_stays_in_the_ledger_with_its_reason() -> None:
    rows = tuple(bar for bar in panel() if (bar.instrument, bar.end_ms) != ("CCC", GRID[4]))
    ledger = evaluate(plan(), rows, GRID, funding=None)
    outcomes = [trial.outcome for trial in ledger.trials]
    assert outcomes == ["completed", "completed", "rejected"] * 2
    rejected = ledger.trials[2]
    assert rejected.result is None and rejected.coverage is None
    assert rejected.reason == f"eligible name missing a bar in the window ending {GRID[4]}"


def test_thin_runs_are_power_limited_not_completed() -> None:
    ledger = evaluate(plan(min_rebalances=6), panel(), GRID, funding=None)
    assert {trial.outcome for trial in ledger.trials} == {"power_limited"}
    late = Universe("late", tuple(Listing(name, GRID[6] if name == "EEE" else 0) for name in NAMES), 5)
    rows = tuple(bar for bar in panel() if bar.instrument != "EEE" or bar.end_ms >= GRID[6])
    thin = evaluate(declare((late,), (params(),), costs=COSTS, min_rebalances=3), rows, GRID, funding=None)
    (trial,) = thin.trials
    assert trial.outcome == "power_limited"
    assert trial.coverage is not None and trial.coverage.counts["below_minimum"] > 0


def test_funding_is_limited_to_each_universe_and_must_cover_held_legs() -> None:
    rates = hourly(*["0.0001"] * len(GRID))
    funded = evaluate(plan(), panel(), GRID, funding={name: rates for name in NAMES})
    assert all(trial.result is not None and trial.result.funding_modelled for trial in funded.trials[:2])
    partial = evaluate(plan(), panel(), GRID, funding={"AAA": rates})
    assert partial.trials[0].outcome == "rejected"
    assert partial.trials[0].reason is not None and partial.trials[0].reason.startswith("funding for EEE")


def test_digest_changes_with_any_declared_input() -> None:
    base = plan().sha256
    wider = Universe("small", (*SMALL.listings, Listing("EEE", 0)), 4)
    assert declare((universe(), wider), GRID_PARAMS, costs=COSTS, min_rebalances=3).sha256 != base
    assert declare((universe(), SMALL), GRID_PARAMS[:2], costs=COSTS, min_rebalances=3).sha256 != base
    assert plan(min_rebalances=4).sha256 != base
    costlier = replace(COSTS, fee_rate=Decimal("0.0005"))
    assert declare((universe(), SMALL), GRID_PARAMS, costs=costlier, min_rebalances=3).sha256 != base


@pytest.mark.parametrize(
    ("build", "message"),
    [
        (lambda: declare((), GRID_PARAMS, costs=COSTS, min_rebalances=3), "unique variants"),
        (lambda: declare((SMALL,), (params(), params()), costs=COSTS, min_rebalances=3), "unique variants"),
        (
            lambda: declare((SMALL, replace(SMALL, min_names=3)), GRID_PARAMS, costs=COSTS, min_rebalances=3),
            "one universe",
        ),
        (lambda: declare((SMALL,), (params(bucket=3),), costs=COSTS, min_rebalances=3), "both buckets"),
        (lambda: declare((SMALL,), GRID_PARAMS, costs=COSTS, min_rebalances=0), "positive integer"),
        (lambda: declare((SMALL,), GRID_PARAMS, costs=COSTS, min_rebalances=True), "positive integer"),
        (lambda: replace(COSTS, fee_rate=Decimal(-1)), "non-negative"),
        (lambda: replace(COSTS, equity=Decimal("NaN")), "non-negative"),
        (lambda: replace(COSTS, quote_step=Decimal(0)), "positive"),
    ],
)
def test_invalid_plans_reject_before_evaluation(build: Callable[[], object], message: str) -> None:
    with pytest.raises(ValueError, match=message):
        build()


def test_bars_outside_every_universe_are_ignored_per_variant() -> None:
    extra = (*panel(), Bar("ZZZ", GRID[0], Decimal(1)))
    assert evaluate(plan(), extra, GRID, funding=None) == evaluate(plan(), panel(), GRID, funding=None)
