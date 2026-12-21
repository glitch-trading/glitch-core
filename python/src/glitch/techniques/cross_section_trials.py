from __future__ import annotations

import hashlib
import json
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, fields
from decimal import Decimal
from itertools import product
from typing import ClassVar, Literal

from ._inputs import FundingEvent
from .cross_section import Coverage, PaperResult, Params, RankBar, Universe, coverage, decide, paper

type Outcome = Literal["completed", "power_limited", "rejected"]

TECHNIQUE = "cross_section"
VERSION = 1


@dataclass(frozen=True, slots=True)
class Costs:
    equity: Decimal
    fee_rate: Decimal
    slippage_rate: Decimal
    size_step: Decimal
    quote_step: Decimal

    def __post_init__(self) -> None:
        values = (self.equity, self.fee_rate, self.slippage_rate, self.size_step, self.quote_step)
        if any(not isinstance(value, Decimal) or not value.is_finite() or value < 0 for value in values):
            raise ValueError("costs must be finite non-negative decimals")
        if self.equity == 0 or self.size_step == 0 or self.quote_step == 0:
            raise ValueError("equity and precision steps must be positive")


@dataclass(frozen=True, slots=True)
class Variant:
    universe: Universe
    params: Params


@dataclass(frozen=True, slots=True)
class TrialPlan:
    variants: tuple[Variant, ...]
    costs: Costs
    min_rebalances: int

    def __post_init__(self) -> None:
        if not self.variants or len(set(self.variants)) != len(self.variants):
            raise ValueError("trial plan requires unique variants")
        universes = {variant.universe for variant in self.variants}
        if len({universe.name for universe in universes}) != len(universes):
            raise ValueError("each universe name must declare one universe")
        if any(variant.params.bucket * 2 > variant.universe.min_names for variant in self.variants):
            raise ValueError("universe minimum must cover both buckets in every variant")
        if type(self.min_rebalances) is not int or self.min_rebalances < 1:
            raise ValueError("minimum rebalances must be a positive integer")

    @property
    def sha256(self) -> str:
        return hashlib.sha256(_canonical(self).encode()).hexdigest()


def declare(universes: Sequence[Universe], grid: Sequence[Params], *, costs: Costs, min_rebalances: int) -> TrialPlan:
    return TrialPlan(tuple(Variant(u, p) for u, p in product(universes, grid)), costs, min_rebalances)


@dataclass(frozen=True, slots=True)
class Trial:
    variant: Variant
    outcome: Outcome
    coverage: Coverage | None
    result: PaperResult | None
    reason: str | None


@dataclass(frozen=True, slots=True)
class Ledger:
    plan_sha256: str
    trials: tuple[Trial, ...]
    live_eligible: ClassVar[Literal[False]] = False

    @property
    def n_trials(self) -> int:
        return len(self.trials)


def evaluate(
    plan: TrialPlan,
    rows: Sequence[RankBar],
    grid: Sequence[int],
    *,
    funding: Mapping[str, Sequence[FundingEvent]] | None,
) -> Ledger:
    return Ledger(plan.sha256, tuple(_trial(plan, variant, rows, grid, funding) for variant in plan.variants))


def _trial(
    plan: TrialPlan,
    variant: Variant,
    rows: Sequence[RankBar],
    grid: Sequence[int],
    funding: Mapping[str, Sequence[FundingEvent]] | None,
) -> Trial:
    names = {listing.instrument for listing in variant.universe.listings}
    members = tuple(bar for bar in rows if bar.instrument in names)
    try:
        decisions = decide(members, variant.universe, variant.params, grid)
        result = paper(
            members,
            decisions,
            equity=plan.costs.equity,
            fee_rate=plan.costs.fee_rate,
            slippage_rate=plan.costs.slippage_rate,
            size_step=plan.costs.size_step,
            quote_step=plan.costs.quote_step,
            funding=None if funding is None else {name: funding[name] for name in names if name in funding},
        )
    except ValueError as error:
        return Trial(variant, "rejected", None, None, str(error))
    counts = coverage(decisions, min_rebalances=plan.min_rebalances)
    return Trial(variant, "power_limited" if counts.power_limited else "completed", counts, result, None)


def _canonical(plan: TrialPlan) -> str:
    variants = [
        {
            "universe": {
                "name": variant.universe.name,
                "min_names": variant.universe.min_names,
                "listings": [
                    [listing.instrument, listing.listed_ms, listing.delisted_ms]
                    for listing in variant.universe.listings
                ],
            },
            "params": {
                "factor": variant.params.factor,
                "lookback": variant.params.lookback,
                "rebalance_every": variant.params.rebalance_every,
                "bucket": variant.params.bucket,
                "missing": variant.params.missing,
            },
        }
        for variant in plan.variants
    ]
    costs = {field.name: str(getattr(plan.costs, field.name)) for field in fields(Costs)}
    body = {
        "technique": TECHNIQUE,
        "version": VERSION,
        "costs": costs,
        "min_rebalances": plan.min_rebalances,
        "variants": variants,
    }
    return json.dumps(body, sort_keys=True, separators=(",", ":"))
