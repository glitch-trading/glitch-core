use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

use glitch_num::{Dec, NumError, RoundingMode};

use crate::position_plan::{Action, Entry, InstrumentId, Leg, PlanError, PositionPlanV2, Product};

#[derive(Clone, Debug)]
pub struct LegSnapshot {
    pub instrument_id: InstrumentId,
    pub account: String,
    pub price: Dec,
    pub observed_ms: u64,
    pub quantity_step: Dec,
    pub minimum_quantity: Dec,
    pub minimum_quote_notional: Dec,
    pub confirmed_quantity: Dec,
    pub has_open_orders: bool,
    pub margin_rate: Dec,
    pub fee_rate: Dec,
    pub funding_rate_buffer: Dec,
}

#[derive(Clone, Debug)]
pub struct Account {
    pub settlement_unit: String,
    pub available: Dec,
}

#[derive(Clone, Debug)]
pub struct Fx {
    pub valuation_unit: String,
    pub rate: Dec,
    pub observed_ms: u64,
}

#[derive(Clone, Debug)]
pub struct SizedLeg {
    pub leg_key: String,
    pub account: String,
    pub allocation: Dec,
    pub delta: Dec,
    pub unit_notional: Dec,
    pub cash: Dec,
    pub margin: Dec,
    pub fee_buffer: Dec,
    pub funding_buffer: Dec,
    pub idle: Dec,
}

#[derive(Debug, thiserror::Error)]
pub enum SizingError {
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error(transparent)]
    Decimal(#[from] NumError),
    #[error("expected a positive group budget and a valid observation window")]
    InvalidBudget,
    #[error("expected an open or rebalance action")]
    UnsupportedAction,
    #[error("invalid or missing snapshot for {leg}")]
    InvalidLeg { leg: String },
    #[error("stale or future observation for {leg}")]
    StaleData { leg: String },
    #[error("missing conversion from {unit} to the group valuation unit")]
    MissingFx { unit: String },
    #[error("outstanding orders block sizing for {leg}")]
    OpenOrders { leg: String },
    #[error("order is below the minimum or cannot be expressed in lots for {leg}")]
    BelowMinimum { leg: String },
    #[error("unknown account or invalid settlement balance for {leg}")]
    UnsupportedAccount { leg: String },
    #[error("insufficient balance in paper account {account}")]
    InsufficientBalance { account: String },
}

pub fn size_group(
    plan: &PositionPlanV2,
    action_json: &[u8],
    budget: Dec,
    snapshots: &BTreeMap<String, LegSnapshot>,
    accounts: &BTreeMap<String, Account>,
    fx: &BTreeMap<String, Fx>,
    observation_window: RangeInclusive<u64>,
) -> Result<Vec<SizedLeg>, SizingError> {
    let zero = Dec::parse("0")?;
    if budget.compare(&zero).is_le() || observation_window.is_empty() {
        return Err(SizingError::InvalidBudget);
    }

    let action = plan.decode_action(action_json)?;
    let group = plan
        .groups()
        .iter()
        .find(|group| group.key == action.group_key)
        .ok_or(SizingError::UnsupportedAction)?;
    let mut remaining = BTreeMap::new();
    let mut positions = BTreeSet::new();
    group
        .legs
        .iter()
        .map(|leg| {
            let bps = match &action.action {
                Action::Open {} => leg.allocation_bps,
                Action::Rebalance { targets } => {
                    targets
                        .iter()
                        .find(|target| target.leg_key == leg.key)
                        .ok_or(SizingError::UnsupportedAction)?
                        .allocation_bps
                }
                _ => return Err(SizingError::UnsupportedAction),
            };
            let invalid_leg = || SizingError::InvalidLeg {
                leg: leg.key.clone(),
            };
            let snapshot = snapshots.get(&leg.key).ok_or_else(invalid_leg)?;
            if snapshot.instrument_id != leg.instrument.id
                || !positions.insert((&snapshot.account, &snapshot.instrument_id))
            {
                return Err(invalid_leg());
            }
            let account = accounts
                .get(&snapshot.account)
                .filter(|account| {
                    account.settlement_unit == leg.instrument.settlement_unit
                        && account.available.compare(&zero).is_ge()
                })
                .ok_or_else(|| SizingError::UnsupportedAccount {
                    leg: leg.key.clone(),
                })?;
            let valuation = &group.sizing_policy.valuation_currency;
            let quote_fx = conversion(
                &leg.instrument.quote_unit,
                valuation,
                fx,
                &observation_window,
                leg,
            )?;
            let settlement_fx = conversion(
                &account.settlement_unit,
                valuation,
                fx,
                &observation_window,
                leg,
            )?;
            if !observation_window.contains(&snapshot.observed_ms) {
                return Err(SizingError::StaleData {
                    leg: leg.key.clone(),
                });
            }
            let allocation = budget.checked_mul(&Dec::parse(&format!("{bps}e-4"))?)?;
            let result = size_leg(
                leg,
                snapshot,
                allocation,
                quote_fx,
                *observation_window.end(),
            )?;
            let available = remaining
                .entry(&snapshot.account)
                .or_insert(account.available.checked_mul(&settlement_fx)?);
            *available = available
                .checked_sub(&result.cash)?
                .checked_sub(&result.margin)?
                .checked_sub(&result.fee_buffer)?
                .checked_sub(&result.funding_buffer)?;
            if available.compare(&zero).is_lt() {
                return Err(SizingError::InsufficientBalance {
                    account: snapshot.account.clone(),
                });
            }
            Ok(result)
        })
        .collect()
}

fn conversion(
    unit: &str,
    valuation: &str,
    fx: &BTreeMap<String, Fx>,
    window: &RangeInclusive<u64>,
    leg: &Leg,
) -> Result<Dec, SizingError> {
    if unit == valuation {
        return Ok(Dec::parse("1")?);
    }
    let quote = fx
        .get(unit)
        .filter(|quote| quote.valuation_unit == valuation)
        .ok_or_else(|| SizingError::MissingFx {
            unit: unit.to_owned(),
        })?;
    if !window.contains(&quote.observed_ms) {
        return Err(SizingError::StaleData {
            leg: leg.key.clone(),
        });
    }
    if quote.rate.compare(&Dec::parse("0")?).is_le() {
        return Err(SizingError::InvalidLeg {
            leg: leg.key.clone(),
        });
    }
    Ok(quote.rate)
}

fn size_leg(
    leg: &Leg,
    snapshot: &LegSnapshot,
    allocation: Dec,
    quote_fx: Dec,
    now_ms: u64,
) -> Result<SizedLeg, SizingError> {
    let zero = Dec::parse("0")?;
    let one = Dec::parse("1")?;
    let invalid = || SizingError::InvalidLeg {
        leg: leg.key.clone(),
    };
    let cash_product = matches!(
        leg.instrument.id.product,
        Product::Spot {} | Product::Binary { .. }
    );
    let short = leg.entry == Entry::OpenShort;
    let held = if short {
        zero.checked_sub(&snapshot.confirmed_quantity)?
    } else {
        snapshot.confirmed_quantity
    };
    if snapshot.price.compare(&zero).is_le()
        || snapshot.quantity_step.compare(&zero).is_le()
        || snapshot.minimum_quantity.compare(&zero).is_lt()
        || snapshot.minimum_quote_notional.compare(&zero).is_lt()
        || snapshot.margin_rate.compare(&zero).is_le()
        || snapshot.margin_rate.compare(&one).is_gt()
        || snapshot.fee_rate.compare(&zero).is_lt()
        || snapshot.funding_rate_buffer.compare(&zero).is_lt()
        || held.compare(&zero).is_lt()
        || (cash_product
            && (!snapshot.margin_rate.compare(&one).is_eq()
                || !snapshot.funding_rate_buffer.compare(&zero).is_eq()))
        || matches!(leg.instrument.id.product, Product::Future { expiry_ms } if expiry_ms <= now_ms)
    {
        return Err(invalid());
    }
    if snapshot.has_open_orders {
        return Err(SizingError::OpenOrders {
            leg: leg.key.clone(),
        });
    }

    let round_lots =
        |quantity: Dec, per_lot: Dec, rounding: RoundingMode| -> Result<Dec, NumError> {
            quantity
                .div_round(&per_lot, 0, rounding)?
                .checked_mul(&snapshot.quantity_step)
        };
    if !round_lots(held, snapshot.quantity_step, RoundingMode::Floor)?
        .compare(&held)
        .is_eq()
    {
        return Err(invalid());
    }
    let quote_per_unit = snapshot
        .price
        .checked_mul(&Dec::parse(&leg.instrument.multiplier)?)?;
    let unit_notional = quote_per_unit.checked_mul(&quote_fx)?;
    let lot_notional = unit_notional.checked_mul(&snapshot.quantity_step)?;
    let held_notional = held.checked_mul(&unit_notional)?;
    let gap = allocation.checked_sub(&held_notional)?;
    let reducing = gap.compare(&zero).is_lt();
    let quantity = if reducing {
        round_lots(zero.checked_sub(&gap)?, lot_notional, RoundingMode::Ceiling)?
    } else {
        let per_lot = lot_notional.checked_mul(
            &one.checked_add(&snapshot.fee_rate)?
                .checked_add(&snapshot.funding_rate_buffer)?,
        )?;
        round_lots(gap, per_lot, RoundingMode::Floor)?
    };
    if !gap.compare(&zero).is_eq()
        && (quantity.compare(&zero).is_eq()
            || quantity.compare(&snapshot.minimum_quantity).is_lt()
            || quantity
                .checked_mul(&quote_per_unit)?
                .compare(&snapshot.minimum_quote_notional)
                .is_lt())
    {
        return Err(SizingError::BelowMinimum {
            leg: leg.key.clone(),
        });
    }

    let notional = quantity.checked_mul(&unit_notional)?;
    let added = if reducing { zero } else { notional };
    let fee_buffer = notional.checked_mul(&snapshot.fee_rate)?;
    let funding_buffer = added.checked_mul(&snapshot.funding_rate_buffer)?;
    let delta = if short != reducing {
        zero.checked_sub(&quantity)?
    } else {
        quantity
    };
    let idle = if reducing {
        zero
    } else {
        gap.checked_sub(&added)?
            .checked_sub(&fee_buffer)?
            .checked_sub(&funding_buffer)?
    };
    Ok(SizedLeg {
        leg_key: leg.key.clone(),
        account: snapshot.account.clone(),
        allocation,
        delta,
        unit_notional,
        cash: if cash_product { added } else { zero },
        margin: if cash_product {
            zero
        } else {
            added.checked_mul(&snapshot.margin_rate)?
        },
        fee_buffer,
        funding_buffer,
        idle,
    })
}
