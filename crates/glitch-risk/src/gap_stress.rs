// keep: This is a gap model, not a guaranteed maximum loss; a real gap can exceed any declared multiple.
// keep: Sum legs evaluated alone so no hedge offsets another leg, filled or not.

use std::collections::BTreeMap;
use std::sync::Mutex;

use glitch_num::{Dec, NumError, RoundingMode};

use crate::paper::ewma_variance;
use crate::paper_reservations::Admission;

const QUANTUM: i32 = -24;

pub const DEFAULT_GAP_SIGMAS: &str = "3";
// keep: The id binds the estimator's lambda and version; any change needs a new id.
// keep: Paper sizing has its own lambda, so retuning sizing cannot change sigma under this id.
pub const DEFAULT_ESTIMATOR: &str = "ewma-lambda-0.94-v1";
pub const DEFAULT_ESTIMATOR_LAMBDA: &str = "0.94";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GapError {
    InvalidScenario,
    InvalidLimit,
    InvalidLeg(usize),
    MissingVolatility(usize),
    InvalidVolatility,
    StaleVolatility(usize),
    Exceeded(Box<GapRejection>),
    Conflict,
    UnknownDecision,
    Unverified(u64),
    Arithmetic,
    Unavailable,
}

impl From<NumError> for GapError {
    fn from(_: NumError) -> Self {
        Self::Arithmetic
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Scope {
    Strategy(String),
    Group(String),
    Account,
}

#[derive(Clone, Debug)]
pub struct GapRejection {
    pub scenario: String,
    pub estimator: String,
    pub gap_sigmas: Dec,
    pub scope: Scope,
    pub max_gap_loss_pct: Dec,
    pub limit: Dec,
    pub current: Dec,
    pub computed: Dec,
}

impl PartialEq for GapRejection {
    fn eq(&self, other: &Self) -> bool {
        self.scenario == other.scenario
            && self.estimator == other.estimator
            && self.scope == other.scope
            && [
                (self.gap_sigmas, other.gap_sigmas),
                (self.max_gap_loss_pct, other.max_gap_loss_pct),
                (self.limit, other.limit),
                (self.current, other.current),
                (self.computed, other.computed),
            ]
            .iter()
            .all(|(left, right)| left.compare(right).is_eq())
    }
}

impl Eq for GapRejection {}

#[derive(Clone, Debug)]
pub struct GapScenario {
    version: String,
    estimator: String,
    gap_sigmas: Dec,
    max_volatility_age_ms: u64,
}

impl GapScenario {
    pub fn new(
        version: &str,
        estimator: &str,
        gap_sigmas: Dec,
        max_volatility_age_ms: u64,
    ) -> Result<Self, GapError> {
        if version.trim().is_empty()
            || estimator.trim().is_empty()
            || !gap_sigmas.compare(&zero()?).is_gt()
            || max_volatility_age_ms == 0
        {
            return Err(GapError::InvalidScenario);
        }
        Ok(Self {
            version: version.into(),
            estimator: estimator.into(),
            gap_sigmas,
            max_volatility_age_ms,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Volatility {
    pub sigma: Dec,
    pub estimator: String,
    pub as_of_ms: u64,
}

#[derive(Clone, Debug)]
pub struct PeriodReturn {
    pub value: Dec,
    pub closed_ms: u64,
}

impl Volatility {
    // keep: Use completed returns only; a return closing after the decision fails closed instead of being dropped.
    pub fn ewma(
        seed_variance: Dec,
        returns: &[PeriodReturn],
        now_ms: u64,
    ) -> Result<Self, GapError> {
        let last = returns.last().ok_or(GapError::InvalidVolatility)?;
        let ordered = returns
            .iter()
            .zip(returns.iter().skip(1))
            .all(|(earlier, later)| earlier.closed_ms < later.closed_ms);
        if !ordered || last.closed_ms > now_ms {
            return Err(GapError::InvalidVolatility);
        }
        let values: Vec<Dec> = returns.iter().map(|sample| sample.value).collect();
        let lambda = Dec::parse(DEFAULT_ESTIMATOR_LAMBDA)?;
        let variance =
            ewma_variance(lambda, seed_variance, &values).map_err(|error| match error {
                NumError::InvalidFinancialValue => GapError::InvalidVolatility,
                other => other.into(),
            })?;
        if !variance.compare(&zero()?).is_gt() {
            return Err(GapError::InvalidVolatility);
        }
        Ok(Self {
            sigma: variance.sqrt_ceil(QUANTUM)?,
            estimator: DEFAULT_ESTIMATOR.into(),
            as_of_ms: last.closed_ms,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Long,
    Short,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Product {
    Spot,
    Perpetual,
}

#[derive(Clone, Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "short-lived request input; boxing would only add indirection"
)]
pub enum Leg {
    Linear {
        product: Product,
        side: Side,
        notional: Dec,
        stop: Option<Dec>,
        volatility: Option<Volatility>,
        max_loss: Option<Dec>,
    },
    Binary {
        max_loss: Dec,
    },
}

impl GapScenario {
    pub fn group_loss(&self, legs: &[Leg], now_ms: u64) -> Result<Dec, GapError> {
        if legs.is_empty() {
            return Err(GapError::InvalidLeg(0));
        }
        legs.iter()
            .enumerate()
            .try_fold(zero()?, |total, (index, leg)| {
                Ok(total.checked_add(&self.leg_loss(index, leg, now_ms)?)?)
            })
    }

    fn leg_loss(&self, index: usize, leg: &Leg, now_ms: u64) -> Result<Dec, GapError> {
        let zero = zero()?;
        let invalid = GapError::InvalidLeg(index);
        match leg {
            // keep: A binary loss is bounded by its premium plus fees, so a gap adds nothing.
            Leg::Binary { max_loss } => {
                if !max_loss.compare(&zero).is_gt() {
                    return Err(invalid);
                }
                Ok(max_loss.quantize(QUANTUM, RoundingMode::Ceiling)?)
            }
            Leg::Linear {
                product,
                side,
                notional,
                stop,
                volatility,
                max_loss,
            } => {
                if !notional.compare(&zero).is_gt()
                    || (*product == Product::Spot && *side == Side::Short)
                    || max_loss.is_some_and(|cap| !cap.compare(&zero).is_gt())
                {
                    return Err(invalid);
                }
                let full = notional.quantize(QUANTUM, RoundingMode::Ceiling)?;
                // keep: Measure an unstopped leg at full notional; never assume a stop that was not declared.
                let mut loss = match stop {
                    None => full,
                    Some(stop) => self.stopped_loss(index, notional, stop, volatility, now_ms)?,
                };
                // keep: A declared cap only lowers the result after the stop inputs pass, so it never waives volatility checks.
                let caps = [(*side == Side::Long).then_some(full), *max_loss];
                for cap in caps.into_iter().flatten() {
                    let cap = cap.quantize(QUANTUM, RoundingMode::Ceiling)?;
                    if loss.compare(&cap).is_gt() {
                        loss = cap;
                    }
                }
                Ok(loss)
            }
        }
    }

    fn stopped_loss(
        &self,
        index: usize,
        notional: &Dec,
        stop: &Dec,
        volatility: &Option<Volatility>,
        now_ms: u64,
    ) -> Result<Dec, GapError> {
        if !stop.compare(&zero()?).is_gt() || !stop.compare(&Dec::parse("1")?).is_lt() {
            return Err(GapError::InvalidLeg(index));
        }
        let sigma = self.fresh_sigma(index, volatility.as_ref(), now_ms)?;
        let gap = self
            .gap_sigmas
            .mul_round(&sigma, QUANTUM, RoundingMode::Ceiling)?;
        Ok(notional.mul_round(&stop.checked_add(&gap)?, QUANTUM, RoundingMode::Ceiling)?)
    }

    fn fresh_sigma(
        &self,
        index: usize,
        volatility: Option<&Volatility>,
        now_ms: u64,
    ) -> Result<Dec, GapError> {
        let volatility = volatility.ok_or(GapError::MissingVolatility(index))?;
        if volatility.estimator != self.estimator || !volatility.sigma.compare(&zero()?).is_gt() {
            return Err(GapError::MissingVolatility(index));
        }
        let fresh = now_ms
            .checked_sub(volatility.as_of_ms)
            .is_some_and(|age| age <= self.max_volatility_age_ms);
        if !fresh {
            return Err(GapError::StaleVolatility(index));
        }
        Ok(volatility.sigma)
    }
}

#[derive(Clone, Debug)]
pub struct GapLimits {
    pub account_pct: Dec,
    pub strategy_pct: BTreeMap<String, Dec>,
    pub group_pct: BTreeMap<String, Dec>,
}

#[derive(Clone, Debug)]
pub struct GapRequest {
    pub strategy: String,
    pub group: String,
    pub legs: Vec<Leg>,
}

// keep: `request` stays as submitted for replay checks; `legs` carries the latest revalued volatility.
struct Reservation {
    request: GapRequest,
    legs: Vec<Leg>,
    outcome: Result<Dec, GapError>,
    released: bool,
    verified: bool,
}

// keep: Seeded holds are exposure the account already carries; they have no id to replay, revalue or release.
#[derive(Default)]
struct Ledger {
    decisions: BTreeMap<u64, Reservation>,
    seeded: Vec<Reservation>,
}

// keep: Use one budget per custody account and serialize check and reserve under one lock.
// keep: The ledger keeps every id, released or rejected, so retries replay; a budget lives for one session.
pub struct GapBudget {
    scenario: GapScenario,
    equity: Dec,
    limits: GapLimits,
    ledger: Mutex<Ledger>,
}

impl GapBudget {
    pub fn new(scenario: GapScenario, equity: Dec, limits: GapLimits) -> Result<Self, GapError> {
        if !equity.compare(&zero()?).is_gt() {
            return Err(GapError::InvalidLimit);
        }
        let (zero, hundred) = (zero()?, Dec::parse("100")?);
        let all_valid = std::iter::once(&limits.account_pct)
            .chain(limits.strategy_pct.values())
            .chain(limits.group_pct.values())
            .all(|pct| pct.compare(&zero).is_gt() && !pct.compare(&hundred).is_gt());
        if !all_valid {
            return Err(GapError::InvalidLimit);
        }
        Ok(Self {
            scenario,
            equity,
            limits,
            ledger: Mutex::new(Ledger::default()),
        })
    }

    pub fn preview(&self, request: &GapRequest, now_ms: u64) -> Result<Dec, GapError> {
        let ledger = self.ledger.lock().map_err(|_| GapError::Unavailable)?;
        self.admit(&ledger, request, now_ms)
    }

    // keep: Record every outcome so a retry replays its original result instead of re-evaluating.
    pub fn reserve(
        &self,
        id: u64,
        request: &GapRequest,
        now_ms: u64,
    ) -> Result<Admission, GapError> {
        self.reserve_with(id, request, now_ms, || Ok(()))
    }

    // keep: `also` runs under this lock after the gap check passes; its rejection records nothing, so neither budget holds.
    pub fn reserve_with<E: From<GapError>>(
        &self,
        id: u64,
        request: &GapRequest,
        now_ms: u64,
        also: impl FnOnce() -> Result<(), E>,
    ) -> Result<Admission, E> {
        let mut ledger = self.ledger.lock().map_err(|_| GapError::Unavailable)?;
        if let Some(decision) = ledger.decisions.get(&id) {
            if !same_request(&decision.request, request) {
                return Err(GapError::Conflict.into());
            }
            return Ok(decision.outcome.clone().map(|_| Admission::Replay)?);
        }
        let outcome = self.admit(&ledger, request, now_ms);
        if outcome.is_ok() {
            also()?;
        }
        ledger.decisions.insert(
            id,
            Reservation {
                request: request.clone(),
                legs: request.legs.clone(),
                outcome: outcome.clone(),
                released: false,
                verified: true,
            },
        );
        Ok(outcome.map(|_| Admission::Reserved)?)
    }

    // keep: A seed is held even above the limits because the exposure already exists; it only blocks later increases.
    pub fn seed(&self, request: &GapRequest, now_ms: u64) -> Result<Dec, GapError> {
        let mut ledger = self.ledger.lock().map_err(|_| GapError::Unavailable)?;
        let computed = self.scenario.group_loss(&request.legs, now_ms)?;
        ledger.seeded.push(Reservation {
            request: request.clone(),
            legs: request.legs.clone(),
            outcome: Ok(computed),
            released: false,
            verified: true,
        });
        Ok(computed)
    }

    pub fn revalue(
        &self,
        id: u64,
        volatility: &[Option<Volatility>],
        now_ms: u64,
    ) -> Result<Dec, GapError> {
        let mut ledger = self.ledger.lock().map_err(|_| GapError::Unavailable)?;
        let held = ledger
            .decisions
            .get(&id)
            .filter(|decision| decision.outcome.is_ok() && !decision.released)
            .ok_or(GapError::UnknownDecision)?;
        if volatility.len() != held.legs.len() {
            return Err(GapError::Conflict);
        }
        let (request, mut legs) = (held.request.clone(), held.legs.clone());
        for (index, (leg, update)) in legs.iter_mut().zip(volatility).enumerate() {
            match leg {
                Leg::Linear { volatility, .. } => volatility.clone_from(update),
                Leg::Binary { .. } if update.is_some() => return Err(GapError::InvalidLeg(index)),
                Leg::Binary { .. } => {}
            }
        }
        let valued = self.scenario.group_loss(&legs, now_ms);
        let breach = match &valued {
            Ok(computed) => self.check(&ledger, &request, computed, Some(id)),
            Err(_) => Ok(()),
        };
        let decision = ledger
            .decisions
            .get_mut(&id)
            .ok_or(GapError::UnknownDecision)?;
        // keep: A failed revalue keeps the last hold but marks it unverified until a revalue succeeds.
        decision.verified = valued.is_ok();
        let computed = valued?;
        decision.legs = legs;
        decision.outcome = Ok(computed);
        breach.map(|()| computed)
    }

    pub fn release(&self, id: u64) -> Result<(), GapError> {
        let mut ledger = self.ledger.lock().map_err(|_| GapError::Unavailable)?;
        let decision = ledger
            .decisions
            .get_mut(&id)
            .filter(|decision| decision.outcome.is_ok())
            .ok_or(GapError::UnknownDecision)?;
        decision.released = true;
        Ok(())
    }

    fn admit(&self, ledger: &Ledger, request: &GapRequest, now_ms: u64) -> Result<Dec, GapError> {
        // keep: Every hold is in the account scope, so any unverified hold blocks every increase.
        if let Some((id, _)) = ledger
            .decisions
            .iter()
            .find(|(_, decision)| !decision.released && !decision.verified)
        {
            return Err(GapError::Unverified(*id));
        }
        let computed = self.scenario.group_loss(&request.legs, now_ms)?;
        self.check(ledger, request, &computed, None)?;
        Ok(computed)
    }

    fn check(
        &self,
        ledger: &Ledger,
        request: &GapRequest,
        computed: &Dec,
        exclude: Option<u64>,
    ) -> Result<(), GapError> {
        let scopes = [
            (
                Scope::Strategy(request.strategy.clone()),
                self.limits.strategy_pct.get(&request.strategy),
            ),
            (
                Scope::Group(request.group.clone()),
                self.limits.group_pct.get(&request.group),
            ),
            (Scope::Account, Some(&self.limits.account_pct)),
        ];
        let hundred = Dec::parse("100")?;
        for (scope, pct) in scopes {
            let pct = pct.ok_or(GapError::InvalidLimit)?;
            let limit = self
                .equity
                .mul_round(pct, QUANTUM, RoundingMode::Floor)?
                .div_round(&hundred, QUANTUM, RoundingMode::Floor)?;
            let current = ledger
                .decisions
                .iter()
                .filter(|(id, _)| Some(**id) != exclude)
                .map(|(_, decision)| decision)
                .chain(&ledger.seeded)
                .filter(|decision| !decision.released && in_scope(&scope, decision))
                .filter_map(|decision| decision.outcome.as_ref().ok())
                .try_fold(zero()?, |total, held| total.checked_add(held))?;
            if current.checked_add(computed)?.compare(&limit).is_gt() {
                return Err(GapError::Exceeded(Box::new(GapRejection {
                    scenario: self.scenario.version.clone(),
                    estimator: self.scenario.estimator.clone(),
                    gap_sigmas: self.scenario.gap_sigmas,
                    scope,
                    max_gap_loss_pct: *pct,
                    limit,
                    current,
                    computed: *computed,
                })));
            }
        }
        Ok(())
    }
}

fn in_scope(scope: &Scope, decision: &Reservation) -> bool {
    match scope {
        Scope::Strategy(strategy) => &decision.request.strategy == strategy,
        Scope::Group(group) => &decision.request.group == group,
        Scope::Account => true,
    }
}

fn same_request(first: &GapRequest, second: &GapRequest) -> bool {
    let same = |left: &Dec, right: &Dec| left.compare(right).is_eq();
    let same_option = |left: &Option<Dec>, right: &Option<Dec>| match (left, right) {
        (Some(left), Some(right)) => same(left, right),
        (None, None) => true,
        _ => false,
    };
    first.strategy == second.strategy
        && first.group == second.group
        && first.legs.len() == second.legs.len()
        && first.legs.iter().zip(&second.legs).all(|pair| match pair {
            (Leg::Binary { max_loss: left }, Leg::Binary { max_loss: right }) => same(left, right),
            (
                Leg::Linear {
                    product,
                    side,
                    notional,
                    stop,
                    volatility,
                    max_loss,
                },
                Leg::Linear {
                    product: other_product,
                    side: other_side,
                    notional: other_notional,
                    stop: other_stop,
                    volatility: other_volatility,
                    max_loss: other_max_loss,
                },
            ) => {
                product == other_product
                    && side == other_side
                    && same(notional, other_notional)
                    && same_option(stop, other_stop)
                    && same_option(max_loss, other_max_loss)
                    && same_option(
                        &volatility.as_ref().map(|v| v.sigma),
                        &other_volatility.as_ref().map(|v| v.sigma),
                    )
            }
            _ => false,
        })
}

fn zero() -> Result<Dec, NumError> {
    Dec::parse("0")
}
