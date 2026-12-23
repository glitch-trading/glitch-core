from __future__ import annotations

import hashlib
import json
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, fields, is_dataclass
from decimal import Decimal
from itertools import product
from typing import ClassVar, Literal

from ._inputs import FundingEvent
from .cross_section import (
    Coverage,
    PaperResult,
    Params,
    RankBar,
    Universe,
    _validate_funding,
    coverage,
    decide,
    paper,
)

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
    grid: tuple[int, ...]
    # keep: funded plans need a complete panel; a missing bar raises even for missing="skip"
    funded: bool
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
        if not self.grid or any(type(t_ms) is not int for t_ms in self.grid):
            raise ValueError("decision grid must be non-empty integer timestamps")
        if any(right <= left for left, right in zip(self.grid, self.grid[1:], strict=False)):
            raise ValueError("decision grid must be strictly increasing")
        if type(self.funded) is not bool:
            raise ValueError("funding mode must be declared as a boolean")
        if type(self.min_rebalances) is not int or self.min_rebalances < 1:
            raise ValueError("minimum rebalances must be a positive integer")

    @property
    def sha256(self) -> str:
        return hashlib.sha256(_canonical(self).encode()).hexdigest()


def declare(
    universes: Sequence[Universe],
    params: Sequence[Params],
    *,
    grid: Sequence[int],
    funded: bool,
    costs: Costs,
    min_rebalances: int,
) -> TrialPlan:
    variants = tuple(Variant(u, p) for u, p in product(universes, params))
    return TrialPlan(variants, tuple(grid), funded, costs, min_rebalances)


@dataclass(frozen=True, slots=True)
class Evaluated:
    variant: Variant
    coverage: Coverage
    result: PaperResult

    @property
    def outcome(self) -> Literal["completed", "power_limited"]:
        return "power_limited" if self.coverage.power_limited else "completed"


@dataclass(frozen=True, slots=True)
class Rejected:
    variant: Variant
    reason: str
    outcome: ClassVar[Literal["rejected"]] = "rejected"


type Trial = Evaluated | Rejected


@dataclass(frozen=True, slots=True)
class Ledger:
    plan: TrialPlan
    trials: tuple[Trial, ...]
    live_eligible: ClassVar[Literal[False]] = False

    def __post_init__(self) -> None:
        if tuple(trial.variant for trial in self.trials) != self.plan.variants:
            raise ValueError("ledger must hold one trial per declared variant in plan order")

    @property
    def plan_sha256(self) -> str:
        return self.plan.sha256

    @property
    def n_trials(self) -> int:
        return len(self.plan.variants)


def evaluate(
    plan: TrialPlan, rows: Sequence[RankBar], *, funding: Mapping[str, Sequence[FundingEvent]] | None
) -> Ledger:
    if (funding is not None) != plan.funded:
        raise ValueError("funding input must match the declared funding mode")
    declared = {listing.instrument for variant in plan.variants for listing in variant.universe.listings}
    observed = _observed(rows, declared, set(plan.grid))
    if funding is not None:
        _validate_funding(funding, rows)
        if unfunded := sorted(declared - funding.keys()):
            raise ValueError(f"no funding series for {', '.join(unfunded)}")
        for name, events in funding.items():
            for event in events:
                if event.time_ms > plan.grid[0] and (name, event.time_ms) not in observed:
                    raise ValueError(f"no {name} close at funding event {event.time_ms}")
    return Ledger(plan, tuple(_trial(plan, variant, rows, funding) for variant in plan.variants))


def _trial(
    plan: TrialPlan,
    variant: Variant,
    rows: Sequence[RankBar],
    funding: Mapping[str, Sequence[FundingEvent]] | None,
) -> Trial:
    names = {listing.instrument for listing in variant.universe.listings}
    members = tuple(bar for bar in rows if bar.instrument in names)
    try:
        decisions = decide(members, variant.universe, variant.params, plan.grid)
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
        return Rejected(variant, str(error))
    return Evaluated(variant, coverage(decisions, min_rebalances=plan.min_rebalances), result)


def _observed(rows: Sequence[RankBar], declared: set[str], grid: set[int]) -> set[tuple[str, int]]:
    observed: set[tuple[str, int]] = set()
    for bar in rows:
        if bar.instrument not in declared:
            raise ValueError(f"unknown instrument {bar.instrument}")
        if bar.end_ms not in grid:
            raise ValueError(f"bar for {bar.instrument} at {bar.end_ms} is off the decision grid")
        if not bar.close.is_finite() or bar.close <= 0 or not bar.volume.is_finite() or bar.volume < 0:
            raise ValueError(f"bar for {bar.instrument} at {bar.end_ms} has an invalid close or volume")
        if (bar.instrument, bar.end_ms) in observed:
            raise ValueError(f"duplicate bar for {bar.instrument} at {bar.end_ms}")
        observed.add((bar.instrument, bar.end_ms))
    return observed


def _canonical(plan: TrialPlan) -> str:
    body = {"technique": TECHNIQUE, "version": VERSION, "plan": _encode(plan)}
    return json.dumps(body, sort_keys=True, separators=(",", ":"))


def _encode(value: object) -> object:
    if is_dataclass(value) and not isinstance(value, type):
        return {field.name: _encode(getattr(value, field.name)) for field in fields(value)}
    if isinstance(value, tuple):
        return [_encode(item) for item in value]
    if isinstance(value, Decimal):
        return str(value)
    if value is None or isinstance(value, str | int):
        return value
    raise TypeError(f"cannot encode {type(value).__name__} in a trial plan digest")
