use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;
use std::sync::{Mutex, PoisonError};

use glitch_num::{Dec, NumError};
use glitch_risk::gap_stress::{self, GapBudget, GapError, GapRequest, Leg, Side, Volatility};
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

// keep: A venue trigger order attributed to one leg; `quantity` is signed opposite to the row it protects.
// keep: `venue_order_id` is unique per snapshot, so a duplicated row cannot cover two positions.
#[derive(Clone, Debug)]
pub struct RestingStop {
    pub venue_order_id: String,
    pub instrument: InstrumentId,
    pub strategy: String,
    pub group: String,
    pub leg: String,
    pub quantity: Dec,
    pub trigger_price: Dec,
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

#[derive(Debug)]
pub struct SpotSellBreach {
    pub instrument: InstrumentId,
    pub held: Dec,
    pub committed: Dec,
    pub requested: Dec,
}

#[derive(Debug, thiserror::Error)]
pub enum Rejection {
    #[error(
        "expected a named account, a valid observation window, nonempty asset scopes, resting stops with unique venue order ids and positive triggers, and nonnegative limits including account gross"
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
    #[error("another live book already holds this custody account")]
    AccountInUse,
    #[error("gap stress supports spot and perpetual rows only, not {0:?}")]
    UnsupportedGapLeg(Box<InstrumentId>),
    #[error(
        "spot sell of {:?} for {:?} exceeds the held {:?} less {:?} already pending sale",
        .0.requested, .0.instrument, .0.held, .0.committed
    )]
    SpotSellExceedsHeld(Box<SpotSellBreach>),
    #[error("declared stop for {0:?} has no unused resting stop that covers it")]
    UnboundStop(Box<InstrumentId>),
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

// keep: Every book claims its custody account, so two live books can never admit conflicting reservations.
pub struct AccountBook {
    window: RangeInclusive<u64>,
    valuations: BTreeMap<InstrumentId, Valuation>,
    confirmed: Vec<Exposure>,
    pending: Mutex<Reservations>,
    limits: Vec<Limit>,
    unhedged_limits: Vec<UnhedgedLimit>,
    gap: Option<GapState>,
    _claim: AccountClaim,
}

// keep: The budget and `resting_stops` live for one snapshot; `held_stops` lists confirmed rows then open orders, and `None` holds full notional.
pub struct GapPolicy {
    pub budget: GapBudget,
    pub volatility: BTreeMap<InstrumentId, Volatility>,
    pub held_stops: Vec<Option<Dec>>,
    pub resting_stops: Vec<RestingStop>,
    pub now_ms: u64,
}

struct GapState {
    budget: GapBudget,
    volatility: BTreeMap<InstrumentId, Volatility>,
    resting_stops: Vec<RestingStop>,
}

impl AccountBook {
    pub fn new(
        account: String,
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
            _claim: AccountClaim::new(account)?,
            window,
            valuations,
            confirmed,
            pending: Mutex::new(Reservations {
                rows: open_orders,
                admitted: BTreeMap::new(),
                bound_stops: BTreeSet::new(),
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

    // keep: Seed every position and open order so a rebuilt snapshot keeps the gap held by earlier fills; flat rows hold nothing.
    pub fn with_gap_budget(mut self, policy: GapPolicy) -> Result<Self, Rejection> {
        if !self.window.contains(&policy.now_ms) {
            return Err(Rejection::StaleAccount);
        }
        let zero = Dec::parse("0")?;
        let mut order_ids = BTreeSet::new();
        if policy.resting_stops.iter().any(|order| {
            order.trigger_price.compare(&zero).is_le()
                || order.venue_order_id.trim().is_empty()
                || !order_ids.insert(order.venue_order_id.trim())
        }) {
            return Err(Rejection::InvalidPolicy);
        }
        let mut pending = self.pending.lock().map_err(|_| Rejection::Unavailable)?;
        let held = self.confirmed.iter().map(|row| (row, None));
        let held = self.price(
            held.chain(pending.rows.iter().map(pending_price)),
            policy.now_ms,
            zero,
        )?;
        if held.len() != policy.held_stops.len() {
            return Err(Rejection::InvalidExposure);
        }
        let mut bound = BTreeSet::new();
        let mut groups: BTreeMap<_, (Vec<_>, Vec<_>)> = BTreeMap::new();
        for (row, stop) in held.into_iter().zip(policy.held_stops) {
            if row.gross.compare(&zero).is_eq() {
                continue;
            }
            let key = (row.exposure.strategy.clone(), row.exposure.group.clone());
            let (rows, stops) = groups.entry(key).or_default();
            rows.push(row);
            stops.push(stop);
        }
        for ((strategy, group), (rows, stops)) in groups {
            let legs = gap_legs(&rows, &stops, &policy.volatility)?;
            bind_stops(&rows, &stops, &policy.resting_stops, &mut bound)?;
            if legs.is_empty() {
                continue;
            }
            let request = GapRequest {
                strategy,
                group,
                legs,
            };
            policy.budget.seed(&request, policy.now_ms)?;
        }
        pending.bound_stops = bound;
        drop(pending);
        self.gap = Some(GapState {
            budget: policy.budget,
            volatility: policy.volatility,
            resting_stops: policy.resting_stops,
        });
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
    // keep: The book derives each leg from its priced row and its own volatility feed; each declared stop must bind to an unused resting stop.
    // keep: A request of only spot sells has no gap leg; the exposure check caps it at the held quantity.
    pub fn reserve_with_gap(
        &self,
        now_ms: u64,
        proposed: Vec<PendingExposure>,
        id: u64,
        stops: &[Option<Dec>],
    ) -> Result<Admission, Rejection> {
        let gap = self.gap.as_ref().ok_or(Rejection::InvalidPolicy)?;
        let first = &proposed.first().ok_or(Rejection::InvalidExposure)?.exposure;
        if proposed.len() != stops.len()
            || proposed.iter().any(|row| {
                row.exposure.strategy != first.strategy || row.exposure.group != first.group
            })
        {
            return Err(Rejection::InvalidExposure);
        }
        let mut pending = self.pending.lock().map_err(|_| Rejection::Unavailable)?;
        let replay = pending.admitted.get(&id);
        if replay.is_some_and(|admitted| !same_exposures(admitted, &proposed)) {
            return Err(GapError::Conflict.into());
        }
        let replay = replay.is_some();
        let priced = self.price(proposed.iter().map(pending_price), now_ms, Dec::parse("0")?)?;
        let legs = gap_legs(&priced, stops, &gap.volatility)?;
        // keep: A replay already consumed its stops; the gap ledger still rejects it if the declared stops changed.
        let mut bound = pending.bound_stops.clone();
        if !replay {
            bind_stops(&priced, stops, &gap.resting_stops, &mut bound)?;
        }
        let admission = if legs.is_empty() {
            if replay {
                return Ok(Admission::Replay);
            }
            self.check(&pending.rows, now_ms, &proposed)?;
            Admission::Reserved
        } else {
            let request = GapRequest {
                strategy: first.strategy.clone(),
                group: first.group.clone(),
                legs,
            };
            gap.budget.reserve_with(id, &request, now_ms, || {
                self.check(&pending.rows, now_ms, &proposed)
            })?
        };
        if admission == Admission::Reserved {
            pending.bound_stops = bound;
            pending.admitted.insert(id, proposed.clone());
            pending.rows.extend(proposed);
        }
        Ok(admission)
    }

    fn check(
        &self,
        pending: &[PendingExposure],
        now_ms: u64,
        proposed: &[PendingExposure],
    ) -> Result<(), Rejection> {
        self.check_unhedged(now_ms)?;
        if proposed.is_empty() {
            return Err(Rejection::InvalidExposure);
        }
        let zero = Dec::parse("0")?;
        let confirmed = self.price(self.confirmed.iter().map(|row| (row, None)), now_ms, zero)?;
        let existing = self.price(pending.iter().map(pending_price), now_ms, zero)?;
        let additions = self.price(proposed.iter().map(pending_price), now_ms, zero)?;
        check_spot_sells(&confirmed, &existing, &additions, zero)?;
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
        Ok(())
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
                // keep: A sell can fill at its limit below the quote, so a short's stop distance is measured from the lower price.
                let stop_reference = match fill_price_ceiling {
                    Some(limit)
                        if exposure.quantity.compare(&zero).is_lt()
                            && limit.compare(&quote.quote_price).is_lt() =>
                    {
                        limit
                    }
                    _ => price,
                };
                Ok(Priced {
                    exposure,
                    signed,
                    gross: absolute(signed, zero)?,
                    quote: quote.quote_price,
                    stop_reference,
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
    bound_stops: BTreeSet<usize>,
}

static CLAIMED_ACCOUNTS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

// keep: One live book per custody account in this process; the claim ends when its book drops.
// keep: Venue addresses are case-insensitive hex, so the claim key is trimmed and lowercased; distinct names may only collide, never split.
struct AccountClaim(String);

impl AccountClaim {
    fn new(account: String) -> Result<Self, Rejection> {
        let account = account.trim().to_ascii_lowercase();
        if account.is_empty() {
            return Err(Rejection::InvalidPolicy);
        }
        let mut claimed = CLAIMED_ACCOUNTS
            .lock()
            .map_err(|_| Rejection::Unavailable)?;
        if !claimed.insert(account.clone()) {
            return Err(Rejection::AccountInUse);
        }
        Ok(Self(account))
    }
}

impl Drop for AccountClaim {
    // keep: Release even from a poisoned registry; keeping the claim would block the account for the process lifetime.
    fn drop(&mut self) {
        CLAIMED_ACCOUNTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

// keep: A spot sell only lowers loss, so it has no leg; a future or binary row is rejected rather than approximated.
fn gap_legs(
    rows: &[Priced<'_>],
    stops: &[Option<Dec>],
    volatility: &BTreeMap<InstrumentId, Volatility>,
) -> Result<Vec<Leg>, Rejection> {
    let zero = Dec::parse("0")?;
    let mut legs = Vec::new();
    for (row, stop) in rows.iter().zip(stops) {
        let id = &row.exposure.instrument;
        let side = if row.signed.compare(&zero).is_lt() {
            Side::Short
        } else {
            Side::Long
        };
        let product = match (&id.product, side) {
            (Product::Spot {}, Side::Short) => continue,
            (Product::Spot {}, Side::Long) => gap_stress::Product::Spot,
            (Product::Perpetual {}, _) => gap_stress::Product::Perpetual,
            _ => return Err(Rejection::UnsupportedGapLeg(Box::new(id.clone()))),
        };
        legs.push(Leg::Linear {
            product,
            side,
            notional: row.gross,
            stop: *stop,
            volatility: volatility.get(id).cloned(),
            max_loss: None,
        });
    }
    Ok(legs)
}

// keep: Spot cannot go short: proposed sells plus sells already pending must fit inside the confirmed holding.
fn check_spot_sells(
    confirmed: &[Priced<'_>],
    pending: &[Priced<'_>],
    proposed: &[Priced<'_>],
    zero: Dec,
) -> Result<(), Rejection> {
    let sold = |rows: &[Priced<'_>], id: &InstrumentId| {
        rows.iter()
            .filter(|row| row.exposure.instrument == *id && row.signed.compare(&zero).is_lt())
            .try_fold(zero, |sum, row| sum.checked_sub(&row.exposure.quantity))
    };
    for row in proposed {
        let id = &row.exposure.instrument;
        if !matches!(id.product, Product::Spot {}) || row.signed.compare(&zero).is_ge() {
            continue;
        }
        let held = confirmed
            .iter()
            .filter(|row| row.exposure.instrument == *id)
            .try_fold(zero, |sum, row| sum.checked_add(&row.exposure.quantity))?;
        let (committed, requested) = (sold(pending, id)?, sold(proposed, id)?);
        if committed.checked_add(&requested)?.compare(&held).is_gt() {
            return Err(Rejection::SpotSellExceedsHeld(Box::new(SpotSellBreach {
                instrument: id.clone(),
                held,
                committed,
                requested,
            })));
        }
    }
    Ok(())
}

// keep: Each declared stop needs its own resting stop on the same leg that closes the whole row on the loss side, no further than the declared distance.
fn bind_stops(
    rows: &[Priced<'_>],
    stops: &[Option<Dec>],
    resting: &[RestingStop],
    bound: &mut BTreeSet<usize>,
) -> Result<(), Rejection> {
    let zero = Dec::parse("0")?;
    let one = Dec::parse("1")?;
    for (row, stop) in rows.iter().zip(stops) {
        let Some(stop) = stop else { continue };
        let exposure = row.exposure;
        let long = exposure.quantity.compare(&zero).is_gt();
        let distance = if long {
            one.checked_sub(stop)?
        } else {
            one.checked_add(stop)?
        };
        let farthest = row.stop_reference.checked_mul(&distance)?;
        let mut found = None;
        for (index, order) in resting.iter().enumerate() {
            if bound.contains(&index)
                || order.instrument != exposure.instrument
                || (&order.strategy, &order.group, &order.leg)
                    != (&exposure.strategy, &exposure.group, &exposure.leg)
            {
                continue;
            }
            let remainder = order.quantity.checked_add(&exposure.quantity)?;
            // keep: The loss side is bounded by the quote, not the fill limit; a trigger past the mark is a take-profit.
            let trigger = &order.trigger_price;
            let fits = if long {
                remainder.compare(&zero).is_le()
                    && trigger.compare(&farthest).is_ge()
                    && trigger.compare(&row.quote).is_le()
            } else {
                remainder.compare(&zero).is_ge()
                    && trigger.compare(&farthest).is_le()
                    && trigger.compare(&row.quote).is_ge()
            };
            if fits {
                found = Some(index);
                break;
            }
        }
        let index =
            found.ok_or_else(|| Rejection::UnboundStop(Box::new(exposure.instrument.clone())))?;
        bound.insert(index);
    }
    Ok(())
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
    quote: Dec,
    stop_reference: Dec,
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
