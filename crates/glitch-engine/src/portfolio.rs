use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;
use std::sync::Mutex;

use glitch_num::{Dec, NumError};
use glitch_risk::gap_stress::{self, GapBudget, GapError, GapRequest, Leg, Side};
use glitch_risk::paper_reservations::Admission;

use crate::position_plan::{InstrumentId, Product};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Account,
    Venue {
        venue: String,
        network: String,
    },
    Instrument(InstrumentId),
    Asset {
        asset: String,
        instruments: BTreeSet<InstrumentId>,
    },
    Strategy(String),
    Group {
        strategy: String,
        group: String,
    },
    Leg {
        strategy: String,
        group: String,
        leg: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    Gross,
    Net,
    Margin,
    CommittedCash,
    PendingGross,
}

#[derive(Clone, Debug)]
pub struct Limit {
    pub scope: Scope,
    pub metric: Metric,
    pub maximum: Dec,
}

#[derive(Clone, Debug)]
pub struct Exposure {
    pub instrument: InstrumentId,
    pub strategy: String,
    pub group: String,
    pub leg: String,
    pub quantity: Dec,
    pub margin: Dec,
    pub committed_cash: Dec,
}

#[derive(Clone, Debug)]
pub struct PendingExposure {
    pub exposure: Exposure,
    // keep: A sell limit is a lower bound and can understate pending notional.
    pub fill_price_ceiling: Dec,
}

#[derive(Clone, Debug)]
pub struct Valuation {
    pub quote_price: Dec,
    pub quote_to_account_fx: Option<Dec>,
    pub observed_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnhedgedState {
    Hedged,
    Since(u64),
    Unknown,
}

#[derive(Clone, Debug)]
pub struct UnhedgedLimit {
    pub strategy: String,
    pub group: String,
    pub maximum_ms: u64,
    pub state: UnhedgedState,
}

#[derive(Debug)]
pub struct LimitBreach {
    pub limit: Limit,
    pub current: Dec,
    pub delta: Dec,
}

#[derive(Debug, thiserror::Error)]
pub enum Rejection {
    #[error(
        "expected a valid observation window, nonempty asset scopes, and nonnegative limits including account gross"
    )]
    InvalidPolicy,
    #[error("expected attributed exposure with nonnegative margin and committed cash")]
    InvalidExposure,
    #[error("account observation window expired or has not started")]
    StaleAccount,
    #[error("missing quote for {0:?}")]
    MissingQuote(Box<InstrumentId>),
    #[error("missing FX conversion for {0:?}")]
    MissingFx(Box<InstrumentId>),
    #[error("stale or invalid valuation for {0:?}")]
    InvalidValuation(Box<InstrumentId>),
    #[error("expected a positive pending fill price ceiling for {0:?}")]
    InvalidFillPrice(Box<InstrumentId>),
    #[error("expected a named group, positive duration, and start no later than the snapshot")]
    InvalidUnhedgedPolicy,
    #[error("unknown hedge state for strategy {strategy:?}, group {group:?}")]
    UnknownHedgeState { strategy: String, group: String },
    #[error(
        "unhedged for {elapsed_ms} ms (limit {maximum_ms} ms) for strategy {strategy:?}, group {group:?}"
    )]
    UnhedgedDuration {
        strategy: String,
        group: String,
        maximum_ms: u64,
        elapsed_ms: u64,
    },
    #[error("account reservation state is unavailable")]
    Unavailable,
    #[error("this book has a gap budget; reserve with a gap request")]
    GapRequestRequired,
    #[error("a gap budget needs a book without positions or open orders; they carry no gap hold")]
    UnseededGapBudget,
    #[error("gap stress rejected the increase: {0:?}")]
    Gap(GapError),
    #[error("proposed exposure exceeds {:?}", .0.limit)]
    LimitExceeded(Box<LimitBreach>),
    #[error(transparent)]
    Decimal(#[from] NumError),
}

impl From<GapError> for Rejection {
    fn from(error: GapError) -> Self {
        Self::Gap(error)
    }
}

// keep: Two books for the same custody account can admit conflicting reservations.
pub struct AccountBook {
    window: RangeInclusive<u64>,
    valuations: BTreeMap<InstrumentId, Valuation>,
    confirmed: Vec<Exposure>,
    pending: Mutex<Reservations>,
    limits: Vec<Limit>,
    unhedged_limits: Vec<UnhedgedLimit>,
    gap: Option<GapBudget>,
}

impl AccountBook {
    pub fn new(
        window: RangeInclusive<u64>,
        valuations: BTreeMap<InstrumentId, Valuation>,
        confirmed: Vec<Exposure>,
        open_orders: Vec<PendingExposure>,
        limits: Vec<Limit>,
    ) -> Result<Self, Rejection> {
        let zero = Dec::parse("0")?;
        if window.is_empty()
            || limits.iter().any(|limit| {
                limit.maximum.compare(&zero).is_lt()
                    || matches!(&limit.scope, Scope::Asset { asset, instruments }
                            if asset.trim().is_empty() || instruments.is_empty())
            })
            || !limits
                .iter()
                .any(|limit| limit.scope == Scope::Account && limit.metric == Metric::Gross)
        {
            return Err(Rejection::InvalidPolicy);
        }
        Ok(Self {
            window,
            valuations,
            confirmed,
            pending: Mutex::new(Reservations {
                rows: open_orders,
                admitted: BTreeMap::new(),
            }),
            limits,
            unhedged_limits: Vec::new(),
            gap: None,
        })
    }

    // keep: Timing evidence must belong to this snapshot and preserve the original onset across snapshots.
    pub fn with_unhedged_limits(mut self, limits: Vec<UnhedgedLimit>) -> Result<Self, Rejection> {
        if limits.iter().any(|limit| {
            limit.strategy.trim().is_empty()
                || limit.group.trim().is_empty()
                || limit.maximum_ms == 0
                || matches!(limit.state, UnhedgedState::Since(start) if start > *self.window.start())
        }) {
            return Err(Rejection::InvalidUnhedgedPolicy);
        }
        self.unhedged_limits.extend(limits);
        Ok(self)
    }

    pub fn with_gap_budget(mut self, budget: GapBudget) -> Result<Self, Rejection> {
        let pending = self.pending.get_mut().map_err(|_| Rejection::Unavailable)?;
        if !self.confirmed.is_empty() || !pending.rows.is_empty() {
            return Err(Rejection::UnseededGapBudget);
        }
        self.gap = Some(budget);
        Ok(self)
    }

    pub fn check_unhedged(&self, now_ms: u64) -> Result<(), Rejection> {
        if !self.window.contains(&now_ms) {
            return Err(Rejection::StaleAccount);
        }
        for limit in &self.unhedged_limits {
            match limit.state {
                UnhedgedState::Hedged => {}
                UnhedgedState::Unknown => {
                    return Err(Rejection::UnknownHedgeState {
                        strategy: limit.strategy.clone(),
                        group: limit.group.clone(),
                    });
                }
                UnhedgedState::Since(start) => {
                    let elapsed_ms = now_ms - start;
                    if elapsed_ms >= limit.maximum_ms {
                        return Err(Rejection::UnhedgedDuration {
                            strategy: limit.strategy.clone(),
                            group: limit.group.clone(),
                            maximum_ms: limit.maximum_ms,
                            elapsed_ms,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    pub fn reserve(&self, now_ms: u64, proposed: Vec<PendingExposure>) -> Result<(), Rejection> {
        if self.gap.is_some() {
            return Err(Rejection::GapRequestRequired);
        }
        let mut pending = self.pending.lock().map_err(|_| Rejection::Unavailable)?;
        self.check(&pending.rows, now_ms, &proposed)?;
        pending.rows.extend(proposed);
        Ok(())
    }

    // keep: Both checks run under the exposure lock; a rejection from either leaves neither a gap hold nor pending exposure.
    // keep: A replayed id adds no exposure because its first admission already did; it must repeat that exposure.
    pub fn reserve_with_gap(
        &self,
        now_ms: u64,
        proposed: Vec<PendingExposure>,
        id: u64,
        request: &GapRequest,
    ) -> Result<Admission, Rejection> {
        let gap = self.gap.as_ref().ok_or(Rejection::InvalidPolicy)?;
        if proposed.iter().any(|row| {
            row.exposure.strategy != request.strategy || row.exposure.group != request.group
        }) {
            return Err(Rejection::InvalidExposure);
        }
        let mut pending = self.pending.lock().map_err(|_| Rejection::Unavailable)?;
        if let Some(admitted) = pending.admitted.get(&id)
            && !same_exposures(admitted, &proposed)
        {
            return Err(GapError::Conflict.into());
        }
        let admission = gap.reserve_with(id, request, now_ms, || {
            let additions = self.check(&pending.rows, now_ms, &proposed)?;
            bind_legs(&additions, &request.legs)
        })?;
        if admission == Admission::Reserved {
            pending.admitted.insert(id, proposed.clone());
            pending.rows.extend(proposed);
        }
        Ok(admission)
    }

    fn check<'a>(
        &self,
        pending: &[PendingExposure],
        now_ms: u64,
        proposed: &'a [PendingExposure],
    ) -> Result<Vec<Priced<'a>>, Rejection> {
        self.check_unhedged(now_ms)?;
        if proposed.is_empty() {
            return Err(Rejection::InvalidExposure);
        }
        let zero = Dec::parse("0")?;
        let confirmed = self.price(self.confirmed.iter().map(|row| (row, None)), now_ms, zero)?;
        let existing = self.price(pending.iter().map(pending_price), now_ms, zero)?;
        let additions = self.price(proposed.iter().map(pending_price), now_ms, zero)?;
        for limit in &self.limits {
            let current = usage(limit, &confirmed, existing.iter(), zero)?;
            let projected = usage(limit, &confirmed, existing.iter().chain(&additions), zero)?;
            if projected.compare(&limit.maximum).is_gt() {
                return Err(Rejection::LimitExceeded(Box::new(LimitBreach {
                    limit: limit.clone(),
                    current,
                    delta: projected.checked_sub(&current)?,
                })));
            }
        }
        Ok(additions)
    }

    fn price<'a>(
        &self,
        exposures: impl Iterator<Item = (&'a Exposure, Option<Dec>)>,
        now_ms: u64,
        zero: Dec,
    ) -> Result<Vec<Priced<'a>>, Rejection> {
        exposures
            .map(|(exposure, fill_price_ceiling)| {
                if exposure.strategy.is_empty()
                    || exposure.group.is_empty()
                    || exposure.leg.is_empty()
                    || exposure.margin.compare(&zero).is_lt()
                    || exposure.committed_cash.compare(&zero).is_lt()
                {
                    return Err(Rejection::InvalidExposure);
                }
                let id = &exposure.instrument;
                let quote = self
                    .valuations
                    .get(id)
                    .ok_or_else(|| Rejection::MissingQuote(Box::new(id.clone())))?;
                let fx = quote
                    .quote_to_account_fx
                    .ok_or_else(|| Rejection::MissingFx(Box::new(id.clone())))?;
                if !self.window.contains(&quote.observed_ms)
                    || quote.observed_ms > now_ms
                    || quote.quote_price.compare(&zero).is_le()
                    || fx.compare(&zero).is_le()
                {
                    return Err(Rejection::InvalidValuation(Box::new(id.clone())));
                }
                let price = match fill_price_ceiling {
                    Some(ceiling) if ceiling.compare(&zero).is_le() => {
                        return Err(Rejection::InvalidFillPrice(Box::new(id.clone())));
                    }
                    Some(ceiling) if ceiling.compare(&quote.quote_price).is_gt() => ceiling,
                    _ => quote.quote_price,
                };
                let signed = exposure.quantity.checked_mul(&price)?.checked_mul(&fx)?;
                Ok(Priced {
                    exposure,
                    signed,
                    gross: absolute(signed, zero)?,
                })
            })
            .collect()
    }
}

fn pending_price(row: &PendingExposure) -> (&Exposure, Option<Dec>) {
    (&row.exposure, Some(row.fill_price_ceiling))
}

struct Reservations {
    rows: Vec<PendingExposure>,
    admitted: BTreeMap<u64, Vec<PendingExposure>>,
}

// keep: Each gap leg must state the side and product of its row, with notional at least the row's priced gross.
fn bind_legs(additions: &[Priced<'_>], legs: &[Leg]) -> Result<(), Rejection> {
    let zero = Dec::parse("0")?;
    let bound = additions.len() == legs.len()
        && additions.iter().zip(legs).all(|(row, leg)| {
            let product = match row.exposure.instrument.product {
                Product::Spot {} => gap_stress::Product::Spot,
                Product::Perpetual {} => gap_stress::Product::Perpetual,
                Product::Future { .. } | Product::Binary { .. } => return false,
            };
            let side = match row.signed.compare(&zero) {
                std::cmp::Ordering::Less => Side::Short,
                std::cmp::Ordering::Greater => Side::Long,
                std::cmp::Ordering::Equal => return false,
            };
            matches!(leg, Leg::Linear { product: leg_product, side: leg_side, notional, .. }
                if *leg_product == product && *leg_side == side && notional.compare(&row.gross).is_ge())
        });
    if bound {
        Ok(())
    } else {
        Err(Rejection::InvalidExposure)
    }
}

fn same_exposures(first: &[PendingExposure], second: &[PendingExposure]) -> bool {
    let same = |left: &Dec, right: &Dec| left.compare(right).is_eq();
    first.len() == second.len()
        && first.iter().zip(second).all(|(left, right)| {
            let (one, other) = (&left.exposure, &right.exposure);
            one.instrument == other.instrument
                && one.strategy == other.strategy
                && one.group == other.group
                && one.leg == other.leg
                && same(&one.quantity, &other.quantity)
                && same(&one.margin, &other.margin)
                && same(&one.committed_cash, &other.committed_cash)
                && same(&left.fill_price_ceiling, &right.fill_price_ceiling)
        })
}

struct Priced<'a> {
    exposure: &'a Exposure,
    signed: Dec,
    gross: Dec,
}

fn usage<'a>(
    limit: &Limit,
    confirmed: &'a [Priced<'a>],
    pending: impl Iterator<Item = &'a Priced<'a>>,
    zero: Dec,
) -> Result<Dec, NumError> {
    let confirmed = confirmed
        .iter()
        .filter(|row| matches_scope(&limit.scope, row.exposure));
    let pending = pending.filter(|row| matches_scope(&limit.scope, row.exposure));
    if limit.metric == Metric::PendingGross {
        return pending
            .map(|row| row.gross)
            .try_fold(zero, |sum, value| sum.checked_add(&value));
    }
    if limit.metric == Metric::Net {
        return worst_case_net(confirmed, pending, zero);
    }
    confirmed.chain(pending).try_fold(zero, |sum, row| {
        let value = match limit.metric {
            Metric::Gross | Metric::Net | Metric::PendingGross => row.gross,
            Metric::Margin => row.exposure.margin,
            Metric::CommittedCash => row.exposure.committed_cash,
        };
        sum.checked_add(&value)
    })
}

fn worst_case_net<'a>(
    confirmed: impl Iterator<Item = &'a Priced<'a>>,
    pending: impl Iterator<Item = &'a Priced<'a>>,
    zero: Dec,
) -> Result<Dec, NumError> {
    let mut ranges = BTreeMap::new();
    for row in confirmed {
        let (low, high) = ranges
            .entry(&row.exposure.instrument)
            .or_insert((zero, zero));
        *low = low.checked_add(&row.signed)?;
        *high = high.checked_add(&row.signed)?;
    }
    for row in pending {
        let (low, high) = ranges
            .entry(&row.exposure.instrument)
            .or_insert((zero, zero));
        let bound = if row.signed.compare(&zero).is_lt() {
            low
        } else {
            high
        };
        *bound = bound.checked_add(&row.signed)?;
    }
    ranges.into_values().try_fold(zero, |sum, (low, high)| {
        let low = absolute(low, zero)?;
        let high = absolute(high, zero)?;
        sum.checked_add(if low.compare(&high).is_gt() {
            &low
        } else {
            &high
        })
    })
}

fn absolute(value: Dec, zero: Dec) -> Result<Dec, NumError> {
    if value.compare(&zero).is_lt() {
        return zero.checked_sub(&value);
    }
    Ok(value)
}

fn matches_scope(scope: &Scope, row: &Exposure) -> bool {
    match scope {
        Scope::Account => true,
        Scope::Venue { venue, network } => {
            row.instrument.venue == *venue && row.instrument.network == *network
        }
        Scope::Instrument(id) => row.instrument == *id,
        Scope::Asset { instruments, .. } => instruments.contains(&row.instrument),
        Scope::Strategy(strategy) => row.strategy == *strategy,
        Scope::Group { strategy, group } => row.strategy == *strategy && row.group == *group,
        Scope::Leg {
            strategy,
            group,
            leg,
        } => row.strategy == *strategy && row.group == *group && row.leg == *leg,
    }
}
