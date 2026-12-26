use std::collections::BTreeMap;
use std::fmt;

use glitch_num::{Dec, NumError, RoundingMode};

use crate::account::{AccountSnapshot, ClockEvidence, Side};

const QUANTUM: i32 = -24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarginMode {
    Cross,
    Isolated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeverageSetting {
    pub mode: MarginMode,
    pub leverage: u32,
}

impl LeverageSetting {
    pub fn notional_capacity(&self, collateral: &Dec) -> Result<Dec, LeverageError> {
        if collateral.compare(&zero()?).is_lt() {
            return Err(LeverageError::InvalidProjection);
        }
        Ok(collateral.mul_round(&integer(self.leverage)?, QUANTUM, RoundingMode::Floor)?)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcceptedLeverage {
    instrument: String,
    setting: LeverageSetting,
}

impl AcceptedLeverage {
    pub fn instrument(&self) -> &str {
        &self.instrument
    }

    pub fn setting(&self) -> LeverageSetting {
        self.setting
    }
}

// keep: Venue evidence from a position row; instruments without a position have no row.
#[derive(Clone, Debug)]
pub struct PositionMargin {
    pub setting: LeverageSetting,
    pub max_leverage: u32,
    pub position_value: Dec,
    pub liquidation_price: Option<Dec>,
}

// keep: Per-coin user leverage; the venue reports it with or without a position row.
#[derive(Clone, Debug)]
pub struct LeverageReading {
    pub instrument: String,
    pub setting: LeverageSetting,
    pub clock: ClockEvidence,
}

#[derive(Clone, Debug)]
pub struct InstrumentMargin {
    instrument: String,
    max_leverage: u32,
    maintenance_rate: Dec,
}

impl InstrumentMargin {
    pub fn new(
        instrument: &str,
        max_leverage: u32,
        maintenance_rate: Dec,
    ) -> Result<Self, LeverageError> {
        if instrument.is_empty() || max_leverage == 0 {
            return Err(LeverageError::InvalidInstrument);
        }
        // keep: Maintenance must stay below initial margin at the venue maximum.
        let initial_at_max =
            integer(1)?.div_round(&integer(max_leverage)?, QUANTUM, RoundingMode::Floor)?;
        if maintenance_rate.compare(&zero()?).is_le()
            || maintenance_rate.compare(&initial_at_max).is_ge()
        {
            return Err(LeverageError::InvalidInstrument);
        }
        Ok(Self {
            instrument: instrument.to_owned(),
            max_leverage,
            maintenance_rate,
        })
    }

    pub fn instrument(&self) -> &str {
        &self.instrument
    }

    pub fn max_leverage(&self) -> u32 {
        self.max_leverage
    }
}

#[derive(Clone, Debug)]
pub struct LeverageLimits {
    max_leverage: Option<u32>,
    max_margin_usage: Dec,
    min_liquidation_distance: Dec,
}

impl LeverageLimits {
    pub fn new(
        max_leverage: Option<u32>,
        max_margin_usage: Dec,
        min_liquidation_distance: Dec,
    ) -> Result<Self, LeverageError> {
        let (zero, one) = (zero()?, integer(1)?);
        if max_leverage == Some(0)
            || max_margin_usage.compare(&zero).is_le()
            || max_margin_usage.compare(&one).is_gt()
            || min_liquidation_distance.compare(&zero).is_lt()
            || min_liquidation_distance.compare(&one).is_ge()
        {
            return Err(LeverageError::InvalidLimits);
        }
        Ok(Self {
            max_leverage,
            max_margin_usage,
            min_liquidation_distance,
        })
    }

    pub fn accept_target(
        &self,
        target: LeverageSetting,
        instrument: &InstrumentMargin,
    ) -> Result<AcceptedLeverage, LeverageError> {
        if target.leverage == 0 {
            return Err(LeverageError::InvalidTarget);
        }
        if target.leverage > instrument.max_leverage {
            return Err(LeverageError::AboveVenueMax {
                target: target.leverage,
                venue_max: instrument.max_leverage,
            });
        }
        if let Some(operator_max) = self.max_leverage.filter(|max| target.leverage > *max) {
            return Err(LeverageError::AboveOperatorCap {
                target: target.leverage,
                operator_max,
            });
        }
        Ok(AcceptedLeverage {
            instrument: instrument.instrument.clone(),
            setting: target,
        })
    }
}

#[derive(Clone, Debug)]
enum GateState {
    Requested {
        setting: LeverageSetting,
        at_ms: u64,
    },
    Verified(LeverageSetting),
    Halted(LeverageError),
}

#[derive(Debug, Default)]
pub struct LeverageGate {
    instruments: BTreeMap<String, GateState>,
}

impl LeverageGate {
    pub fn request(
        &mut self,
        target: AcceptedLeverage,
        at_ms: u64,
    ) -> Result<LeverageSetting, LeverageError> {
        if let Some(GateState::Halted(error)) = self.instruments.get(&target.instrument) {
            return Err(error.clone());
        }
        let AcceptedLeverage {
            instrument,
            setting,
        } = target;
        self.instruments
            .insert(instrument, GateState::Requested { setting, at_ms });
        Ok(setting)
    }

    pub fn observe(
        &mut self,
        instrument: &str,
        observed: LeverageSetting,
        snapshot_ms: u64,
    ) -> Result<(), LeverageError> {
        let expected = match self.instruments.get(instrument) {
            None => return Err(LeverageError::Unverified(instrument.to_owned())),
            Some(GateState::Halted(error)) => return Err(error.clone()),
            Some(GateState::Requested { at_ms, .. }) if snapshot_ms <= *at_ms => {
                return Err(LeverageError::StaleSnapshot(instrument.to_owned()));
            }
            Some(GateState::Requested { setting, .. } | GateState::Verified(setting)) => *setting,
        };
        let next = if observed == expected {
            GateState::Verified(expected)
        } else {
            GateState::Halted(LeverageError::Halted {
                instrument: instrument.to_owned(),
                expected,
                observed,
            })
        };
        let result = match &next {
            GateState::Halted(error) => Err(error.clone()),
            GateState::Requested { .. } | GateState::Verified(_) => Ok(()),
        };
        self.instruments.insert(instrument.to_owned(), next);
        result
    }

    pub fn observe_snapshot(
        &mut self,
        snapshot: &AccountSnapshot,
    ) -> Result<BTreeMap<String, LeverageError>, LeverageError> {
        let at_ms = snapshot_ms(snapshot.clock)?;
        let mut errors = BTreeMap::new();
        for (instrument, margin) in &snapshot.margins {
            if !self.instruments.contains_key(instrument) {
                continue;
            }
            if let Err(error) = self.observe(instrument, margin.setting, at_ms) {
                errors.insert(instrument.clone(), error);
            }
        }
        Ok(errors)
    }

    pub fn observe_reading(&mut self, reading: &LeverageReading) -> Result<(), LeverageError> {
        self.observe(
            &reading.instrument,
            reading.setting,
            snapshot_ms(reading.clock)?,
        )
    }

    pub fn admit_entry(&self, instrument: &str) -> Result<LeverageSetting, LeverageError> {
        match self.instruments.get(instrument) {
            Some(GateState::Verified(setting)) => Ok(*setting),
            Some(GateState::Halted(error)) => Err(error.clone()),
            None | Some(GateState::Requested { .. }) => {
                Err(LeverageError::Unverified(instrument.to_owned()))
            }
        }
    }
}

fn snapshot_ms(clock: ClockEvidence) -> Result<u64, LeverageError> {
    u64::try_from(clock.exchange_ms)
        .map_err(|_| LeverageError::InvalidSnapshotClock(clock.exchange_ms))
}

#[derive(Clone, Debug)]
pub struct Projection {
    pub side: Side,
    pub size: Dec,
    pub mark: Dec,
    pub equity: Dec,
    pub margin_used: Dec,
    pub maintenance_used: Dec,
}

#[derive(Clone, Debug)]
pub struct PreTrade {
    pub margin_usage: Dec,
    pub liquidation_price: Option<Dec>,
    pub liquidation_distance: Dec,
}

pub fn check_pre_trade(
    projection: &Projection,
    setting: LeverageSetting,
    instrument: &InstrumentMargin,
    limits: &LeverageLimits,
) -> Result<PreTrade, LeverageError> {
    let setting = limits.accept_target(setting, instrument)?.setting();
    let zero = zero()?;
    let one = integer(1)?;
    if projection.size.compare(&zero).is_le()
        || projection.mark.compare(&zero).is_le()
        || projection.equity.compare(&zero).is_le()
        || projection.margin_used.compare(&zero).is_lt()
        || projection.maintenance_used.compare(&zero).is_lt()
        || projection
            .maintenance_used
            .compare(&projection.margin_used)
            .is_gt()
    {
        return Err(LeverageError::InvalidProjection);
    }
    let notional = projection
        .size
        .mul_round(&projection.mark, QUANTUM, RoundingMode::Ceiling)?;
    let initial =
        notional.div_round(&integer(setting.leverage)?, QUANTUM, RoundingMode::Ceiling)?;
    let maintenance =
        notional.mul_round(&instrument.maintenance_rate, QUANTUM, RoundingMode::Ceiling)?;
    let margin_usage = projection.margin_used.checked_add(&initial)?.div_round(
        &projection.equity,
        QUANTUM,
        RoundingMode::Ceiling,
    )?;
    if margin_usage.compare(&limits.max_margin_usage).is_gt() {
        return Err(LeverageError::MarginUsage {
            usage: margin_usage.to_canonical_string(),
            maximum: limits.max_margin_usage.to_canonical_string(),
        });
    }

    let available = match setting.mode {
        MarginMode::Isolated => initial.checked_sub(&maintenance)?,
        MarginMode::Cross => projection
            .equity
            .checked_sub(&projection.maintenance_used)?
            .checked_sub(&maintenance)?,
    };
    // keep: Ceiling rounding leaves no maintenance buffer for quantum-scale notionals.
    if available.compare(&zero).is_le() {
        return Err(LeverageError::Liquidatable);
    }
    let (liquidation_price, offset) = liquidation(
        projection.side,
        &projection.size,
        &projection.mark,
        &available,
        &instrument.maintenance_rate,
    )?;
    let liquidation_distance = match liquidation_price {
        None => one,
        Some(_) => offset.div_round(&projection.mark, QUANTUM, RoundingMode::Floor)?,
    };
    if liquidation_distance
        .compare(&limits.min_liquidation_distance)
        .is_lt()
    {
        return Err(LeverageError::LiquidationDistance {
            distance: liquidation_distance.to_canonical_string(),
            minimum: limits.min_liquidation_distance.to_canonical_string(),
        });
    }
    Ok(PreTrade {
        margin_usage,
        liquidation_price,
        liquidation_distance,
    })
}

fn liquidation(
    side: Side,
    size: &Dec,
    mark: &Dec,
    available: &Dec,
    maintenance_rate: &Dec,
) -> Result<(Option<Dec>, Dec), LeverageError> {
    let one = integer(1)?;
    let denominator = match side {
        Side::Buy => one.checked_sub(maintenance_rate)?,
        Side::Sell => one.checked_add(maintenance_rate)?,
    };
    // keep: Round the offset down so the projected liquidation is never farther than exact.
    let offset = available
        .div_round(size, QUANTUM, RoundingMode::Floor)?
        .div_round(&denominator, QUANTUM, RoundingMode::Floor)?;
    let price = match side {
        Side::Buy if offset.compare(mark).is_ge() => None,
        Side::Buy => Some(mark.checked_sub(&offset)?),
        Side::Sell => Some(mark.checked_add(&offset)?),
    };
    Ok((price, offset))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiquidationCheck {
    Within,
    IsolatedUnchecked,
    Failed(LeverageError),
}

pub fn reconcile_liquidation(
    snapshot: &AccountSnapshot,
    tolerance: &Dec,
) -> Result<BTreeMap<String, LiquidationCheck>, LeverageError> {
    if tolerance.compare(&zero()?).is_lt() {
        return Err(LeverageError::InvalidProjection);
    }
    let mut checks = BTreeMap::new();
    for (instrument, margin) in &snapshot.margins {
        let check = match margin.setting.mode {
            MarginMode::Isolated => LiquidationCheck::IsolatedUnchecked,
            MarginMode::Cross => match reconcile_cross(snapshot, instrument, margin, tolerance) {
                Ok(()) => LiquidationCheck::Within,
                Err(error) => LiquidationCheck::Failed(error),
            },
        };
        checks.insert(instrument.clone(), check);
    }
    Ok(checks)
}

fn reconcile_cross(
    snapshot: &AccountSnapshot,
    instrument: &str,
    margin: &PositionMargin,
    tolerance: &Dec,
) -> Result<(), LeverageError> {
    let zero = zero()?;
    let size = snapshot
        .positions
        .get(instrument)
        .ok_or(LeverageError::InvalidProjection)?;
    let (side, magnitude) = if size.compare(&zero).is_lt() {
        (Side::Sell, zero.checked_sub(size)?)
    } else {
        (Side::Buy, *size)
    };
    if magnitude.compare(&zero).is_le() || margin.position_value.compare(&zero).is_le() {
        return Err(LeverageError::InvalidProjection);
    }
    // keep: The venue sets maintenance margin to half the initial margin at its maximum leverage.
    let maintenance_rate = integer(1)?.div_round(
        &Dec::parse(&(2 * u64::from(margin.max_leverage)).to_string())?,
        QUANTUM,
        RoundingMode::Floor,
    )?;
    // keep: The venue's position value over size is its mark; the snapshot mark may be a higher midpoint.
    let mark = margin
        .position_value
        .div_round(&magnitude, QUANTUM, RoundingMode::Floor)?;
    let available = snapshot
        .cross
        .account_value
        .checked_sub(&snapshot.cross.maintenance_used)?;
    if available.compare(&zero).is_le() {
        return Err(LeverageError::Liquidatable);
    }
    let (engine, _) = liquidation(side, &magnitude, &mark, &available, &maintenance_rate)?;
    match (&margin.liquidation_price, engine) {
        (None, None) => Ok(()),
        (Some(venue), Some(engine)) => check_liquidation_drift(venue, &engine, tolerance),
        (venue, engine) => Err(LeverageError::LiquidationPresence {
            venue: venue.as_ref().map(Dec::to_canonical_string),
            engine: engine.as_ref().map(Dec::to_canonical_string),
        }),
    }
}

pub fn check_liquidation_drift(
    venue: &Dec,
    engine: &Dec,
    tolerance: &Dec,
) -> Result<(), LeverageError> {
    let zero = zero()?;
    if venue.compare(&zero).is_le()
        || engine.compare(&zero).is_le()
        || tolerance.compare(&zero).is_lt()
    {
        return Err(LeverageError::InvalidProjection);
    }
    let difference = if venue.compare(engine).is_ge() {
        venue.checked_sub(engine)?
    } else {
        engine.checked_sub(venue)?
    };
    let drift = difference.div_round(venue, QUANTUM, RoundingMode::Ceiling)?;
    if drift.compare(tolerance).is_gt() {
        return Err(LeverageError::LiquidationDrift {
            drift: drift.to_canonical_string(),
            tolerance: tolerance.to_canonical_string(),
        });
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeverageError {
    InvalidInstrument,
    InvalidLimits,
    InvalidTarget,
    InvalidProjection,
    AboveVenueMax {
        target: u32,
        venue_max: u32,
    },
    AboveOperatorCap {
        target: u32,
        operator_max: u32,
    },
    Unverified(String),
    StaleSnapshot(String),
    InvalidSnapshotClock(i64),
    Halted {
        instrument: String,
        expected: LeverageSetting,
        observed: LeverageSetting,
    },
    MarginUsage {
        usage: String,
        maximum: String,
    },
    Liquidatable,
    LiquidationDistance {
        distance: String,
        minimum: String,
    },
    LiquidationDrift {
        drift: String,
        tolerance: String,
    },
    LiquidationPresence {
        venue: Option<String>,
        engine: Option<String>,
    },
    Arithmetic,
}

impl fmt::Display for LeverageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "leverage check failed: {self:?}")
    }
}

impl std::error::Error for LeverageError {}

impl From<NumError> for LeverageError {
    fn from(_: NumError) -> Self {
        Self::Arithmetic
    }
}

fn zero() -> Result<Dec, NumError> {
    Dec::parse("0")
}

fn integer(value: u32) -> Result<Dec, NumError> {
    Dec::parse(&value.to_string())
}
