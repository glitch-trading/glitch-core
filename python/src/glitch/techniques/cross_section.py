from __future__ import annotations

from collections import Counter
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from decimal import ROUND_DOWN, ROUND_FLOOR, ROUND_UP, Context, Decimal, Inexact, localcontext
from types import MappingProxyType
from typing import ClassVar, Literal, Protocol

from ._inputs import FundingEvent, consecutive_hours

type Factor = Literal["momentum", "volume"]
type MissingRule = Literal["skip", "reject"]
type Status = Literal["warmup", "rebalance", "hold", "skipped_missing", "skipped_tie", "below_minimum", "delisting"]
type Weights = tuple[tuple[str, Decimal], ...]

WEIGHT_STEP = Decimal("0.00000001")
_TRADING: frozenset[Status] = frozenset({"rebalance", "below_minimum", "delisting"})


class RankBar(Protocol):
    @property
    def instrument(self) -> str: ...

    @property
    def end_ms(self) -> int: ...

    @property
    def close(self) -> Decimal: ...

    @property
    def volume(self) -> Decimal: ...


@dataclass(frozen=True, slots=True)
class Listing:
    instrument: str
    listed_ms: int
    delisted_ms: int | None = None

    def __post_init__(self) -> None:
        if not self.instrument or (self.delisted_ms is not None and self.delisted_ms <= self.listed_ms):
            raise ValueError("listing requires an instrument and a delisting after its listing")


@dataclass(frozen=True, slots=True)
class Universe:
    name: str
    listings: tuple[Listing, ...]
    min_names: int

    def __post_init__(self) -> None:
        names = [listing.instrument for listing in self.listings]
        if not self.name or len(set(names)) != len(names):
            raise ValueError("universe requires a name and unique instruments")
        if type(self.min_names) is not int or self.min_names < 2:
            raise ValueError("universe minimum must be at least two names")
        if len(names) < self.min_names:
            raise ValueError(
                f"universe {self.name} has {len(names)} names, below its declared minimum {self.min_names}"
            )


@dataclass(frozen=True, slots=True)
class Params:
    factor: Factor
    lookback: int
    rebalance_every: int
    bucket: int
    missing: MissingRule

    def __post_init__(self) -> None:
        if self.factor not in ("momentum", "volume") or self.missing not in ("skip", "reject"):
            raise ValueError("unknown factor or missing-bar rule")
        if any(type(value) is not int or value < 1 for value in (self.lookback, self.rebalance_every, self.bucket)):
            raise ValueError("lookback, rebalance interval and bucket must be positive integers")


@dataclass(frozen=True, slots=True)
class Decision:
    t_ms: int
    status: Status
    weights: Weights


def decide(rows: Sequence[RankBar], universe: Universe, params: Params, grid: Sequence[int]) -> tuple[Decision, ...]:
    if params.bucket * 2 > universe.min_names:
        raise ValueError("universe minimum must cover both buckets")
    if any(right <= left for left, right in zip(grid, grid[1:], strict=False)):
        raise ValueError("decision grid must be strictly increasing")
    bars = _index(rows, universe, set(grid))
    listings = {listing.instrument: listing for listing in universe.listings}
    decisions: list[Decision] = []
    book: Weights = ()
    for index, t_ms in enumerate(grid):
        if index < params.lookback:
            decisions.append(Decision(t_ms, "warmup", ()))
            continue
        status: Status = "hold"
        if any(_delisted(listings[name], t_ms) for name, _ in book):
            book, status = (), "delisting"
        elif (index - params.lookback) % params.rebalance_every == 0:
            window = grid[index - params.lookback : index + 1]
            eligible = [
                name
                for name, listing in listings.items()
                if listing.listed_ms <= window[0] and not _delisted(listing, t_ms)
            ]
            if len(eligible) < universe.min_names:
                book, status = (), "below_minimum"
            elif any((name, time) not in bars for name in eligible for time in window):
                if params.missing == "reject":
                    raise ValueError(f"eligible name missing a bar in the window ending {t_ms}")
                status = "skipped_missing"
            else:
                scores = {name: _score(params.factor, [bars[name, time] for time in window]) for name in eligible}
                ranked = _book(scores, params.bucket)
                if ranked is None:
                    status = "skipped_tie"
                else:
                    book, status = ranked, "rebalance"
        decisions.append(Decision(t_ms, status, book))
    return tuple(decisions)


@dataclass(frozen=True, slots=True)
class Coverage:
    counts: Mapping[Status, int]
    min_rebalances: int

    def __post_init__(self) -> None:
        object.__setattr__(self, "counts", MappingProxyType(dict(self.counts)))

    @property
    def power_limited(self) -> bool:
        return self.counts.get("rebalance", 0) < self.min_rebalances


def coverage(decisions: Sequence[Decision], *, min_rebalances: int) -> Coverage:
    if type(min_rebalances) is not int or min_rebalances < 1:
        raise ValueError("minimum rebalances must be a positive integer")
    return Coverage(Counter(decision.status for decision in decisions), min_rebalances)


@dataclass(frozen=True, slots=True)
class Trade:
    t_ms: int
    turnover: Decimal
    fee: Decimal
    slippage: Decimal


@dataclass(frozen=True, slots=True)
class FundingCharge:
    t_ms: int
    amount: Decimal


@dataclass(frozen=True, slots=True)
class PaperResult:
    trades: tuple[Trade, ...]
    equity: tuple[Decimal, ...]
    liquidation: Trade | None
    funding: tuple[FundingCharge, ...] | None
    fills_at_signal_close: ClassVar[Literal[True]] = True
    live_eligible: ClassVar[Literal[False]] = False

    @property
    def funding_modelled(self) -> bool:
        return self.funding is not None


def paper(
    rows: Sequence[RankBar],
    decisions: Sequence[Decision],
    *,
    equity: Decimal,
    fee_rate: Decimal,
    slippage_rate: Decimal,
    size_step: Decimal,
    quote_step: Decimal,
    funding: Mapping[str, Sequence[FundingEvent]] | None,
) -> PaperResult:
    for value in (equity, fee_rate, slippage_rate, size_step, quote_step):
        if not value.is_finite() or value < 0:
            raise ValueError("paper amounts must be finite and non-negative")
    if equity == 0 or size_step == 0 or quote_step == 0:
        raise ValueError("equity and precision steps must be positive")
    if any(right.t_ms <= left.t_ms for left, right in zip(decisions, decisions[1:], strict=False)):
        raise ValueError("decisions must be strictly increasing in time")
    if funding is not None:
        _validate_funding(funding, rows)
    closes = _closes(rows)
    last: dict[str, Decimal] = {}
    held: dict[str, Decimal] = {}
    trades: list[Trade] = []
    curve: list[Decimal] = []
    charges: list[FundingCharge] = []
    previous = 0
    with localcontext(Context(prec=60, traps=[Inexact])):
        for decision in decisions:
            for name in {name for name, _ in decision.weights} | held.keys():
                price = closes.get((name, decision.t_ms))
                if price is not None:
                    if name in held:
                        equity += held[name] * (price - last[name])
                    last[name] = price
            if funding is not None and held:
                charge = _accrue(funding, held, closes, previous, decision.t_ms, quote_step)
                equity += charge.amount
                charges.append(charge)
            if equity <= 0:
                raise ValueError(f"equity exhausted at {decision.t_ms}")
            if decision.status in _TRADING:
                if any(name not in last for name, _ in decision.weights):
                    raise ValueError(f"target weight without an observed price at {decision.t_ms}")
                target = {
                    name: _divide(weight * equity, last[name], size_step, ROUND_DOWN)
                    for name, weight in decision.weights
                }
                trade = _resize(decision.t_ms, held, target, last, fee_rate, slippage_rate, quote_step)
                equity -= trade.fee + trade.slippage
                if equity <= 0:
                    raise ValueError(f"equity exhausted at {decision.t_ms}")
                trades.append(trade)
                held = {name: quantity for name, quantity in target.items() if quantity}
            curve.append(equity)
            previous = decision.t_ms
        liquidation = None
        if held:
            liquidation = _resize(decisions[-1].t_ms, held, {}, last, fee_rate, slippage_rate, quote_step)
            equity -= liquidation.fee + liquidation.slippage
            if equity <= 0:
                raise ValueError(f"equity exhausted at {liquidation.t_ms}")
            curve[-1] = equity
    return PaperResult(tuple(trades), tuple(curve), liquidation, None if funding is None else tuple(charges))


def _validate_funding(funding: Mapping[str, Sequence[FundingEvent]], rows: Sequence[RankBar]) -> None:
    ends = {bar.end_ms for bar in rows}
    instruments = {bar.instrument for bar in rows}
    for name, events in funding.items():
        if name not in instruments:
            raise ValueError(f"funding for {name} has no bars")
        if not events or any(not event.rate.is_finite() for event in events):
            raise ValueError(f"funding for {name} must be non-empty with finite rates")
        if not consecutive_hours(events):
            raise ValueError(f"funding for {name} must contain one chronologically ordered event per consecutive hour")
        skewed = next((event.time_ms for event in events if event.time_ms not in ends), None)
        if skewed is not None:
            raise ValueError(
                f"funding event {skewed} for {name} is not a bar end_ms; "
                "funding event times must exactly equal a bar end_ms"
            )


def _closes(rows: Sequence[RankBar]) -> dict[tuple[str, int], Decimal]:
    closes: dict[tuple[str, int], Decimal] = {}
    for bar in rows:
        if not bar.close.is_finite() or bar.close <= 0:
            raise ValueError(f"bar for {bar.instrument} at {bar.end_ms} has an invalid close")
        if (bar.instrument, bar.end_ms) in closes:
            raise ValueError(f"duplicate bar for {bar.instrument} at {bar.end_ms}")
        closes[bar.instrument, bar.end_ms] = bar.close
    return closes


def _accrue(
    series: Mapping[str, Sequence[FundingEvent]],
    held: Mapping[str, Decimal],
    closes: Mapping[tuple[str, int], Decimal],
    start_ms: int,
    end_ms: int,
    quote_step: Decimal,
) -> FundingCharge:
    amount = Decimal(0)
    for name, quantity in held.items():
        events = series.get(name)
        if events is None or events[0].time_ms > start_ms or events[-1].time_ms < end_ms:
            raise ValueError(f"funding for {name} does not cover {start_ms} to {end_ms}")
        for event in events:
            if start_ms < event.time_ms <= end_ms:
                price = closes.get((name, event.time_ms))
                if price is None:
                    raise ValueError(
                        f"no {name} close at funding event {event.time_ms}; "
                        "funding event times must exactly equal a bar end_ms"
                    )
                amount -= quantity * price * event.rate
    return FundingCharge(end_ms, _divide(amount, Decimal(1), quote_step, ROUND_FLOOR))


def _resize(
    t_ms: int,
    held: Mapping[str, Decimal],
    target: Mapping[str, Decimal],
    last: Mapping[str, Decimal],
    fee_rate: Decimal,
    slippage_rate: Decimal,
    quote_step: Decimal,
) -> Trade:
    turnover = sum(
        (
            abs(target.get(name, Decimal(0)) - held.get(name, Decimal(0))) * last[name]
            for name in target.keys() | held.keys()
        ),
        Decimal(0),
    )
    fee = _divide(turnover * fee_rate, Decimal(1), quote_step, ROUND_UP)
    slippage = _divide(turnover * slippage_rate, Decimal(1), quote_step, ROUND_UP)
    return Trade(t_ms, turnover, fee, slippage)


def _index(rows: Sequence[RankBar], universe: Universe, grid: set[int]) -> dict[tuple[str, int], RankBar]:
    listings = {listing.instrument: listing for listing in universe.listings}
    bars: dict[tuple[str, int], RankBar] = {}
    for bar in rows:
        listing = listings.get(bar.instrument)
        if listing is None:
            raise ValueError(f"unknown instrument {bar.instrument}")
        if bar.end_ms < listing.listed_ms or _delisted(listing, bar.end_ms):
            raise ValueError(f"bar for {bar.instrument} at {bar.end_ms} is outside its listing")
        if bar.end_ms not in grid:
            raise ValueError(f"bar for {bar.instrument} at {bar.end_ms} is off the decision grid")
        if not bar.close.is_finite() or bar.close <= 0 or not bar.volume.is_finite() or bar.volume < 0:
            raise ValueError(f"bar for {bar.instrument} at {bar.end_ms} has an invalid close or volume")
        if (bar.instrument, bar.end_ms) in bars:
            raise ValueError(f"duplicate bar for {bar.instrument} at {bar.end_ms}")
        bars[bar.instrument, bar.end_ms] = bar
    return bars


def _delisted(listing: Listing, t_ms: int) -> bool:
    return listing.delisted_ms is not None and listing.delisted_ms <= t_ms


def _score(factor: Factor, window: Sequence[RankBar]) -> Decimal:
    with localcontext(Context(prec=60)):
        if factor == "momentum":
            return window[-1].close / window[0].close
        return sum((bar.close * bar.volume for bar in window[1:]), Decimal(0))


def _book(scores: Mapping[str, Decimal], bucket: int) -> Weights | None:
    ranked = sorted(scores.items(), key=lambda item: (-item[1], item[0]))
    top_cut, bottom_cut = ranked[bucket - 1][1], ranked[-bucket][1]
    rest_top = {score for _, score in ranked[bucket:]}
    rest_bottom = {score for _, score in ranked[:-bucket]}
    longs = [name for name, score in ranked[:bucket] if not (score == top_cut and top_cut in rest_top)]
    shorts = [name for name, score in ranked[-bucket:] if not (score == bottom_cut and bottom_cut in rest_bottom)]
    if not longs or len(longs) != len(shorts):
        return None
    weight = _divide(Decimal(1), Decimal(2 * len(longs)), WEIGHT_STEP, ROUND_DOWN)
    return tuple(sorted([(name, weight) for name in longs] + [(name, -weight) for name in shorts]))


def _divide(numerator: Decimal, denominator: Decimal, step: Decimal, rounding: str) -> Decimal:
    with localcontext(Context(prec=60)):
        return (numerator / denominator).quantize(step, rounding)
