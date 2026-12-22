use glitch_num::{Dec, NumError, RoundingMode};

use super::{Error, ROUND, SCALE, product};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarginMode {
    Cross,
    Isolated,
}

#[derive(Clone, Copy, Debug)]
pub struct MarginTier {
    pub lower_bound: Dec,
    pub max_leverage: u32,
}

#[derive(Clone, Copy, Debug)]
struct Tier {
    lower_bound: Dec,
    max_leverage: u32,
    rate: Dec,
    deduction: Dec,
}

#[derive(Clone, Debug)]
pub struct MarginSpec {
    pub(super) mode: MarginMode,
    pub(super) liquidation_fee_bps: Dec,
    max_leverage: u32,
    tiers: Vec<Tier>,
}

impl MarginSpec {
    pub fn hyperliquid(
        mode: MarginMode,
        tiers: &[MarginTier],
        liquidation_fee_bps: Dec,
    ) -> Result<Self, Error> {
        let zero = Dec::parse("0")?;
        let one = Dec::parse("1")?;
        let first = tiers.first().ok_or(Error::InvalidInput)?;
        if first.lower_bound.compare(&zero).is_ne()
            || liquidation_fee_bps.compare(&zero).is_lt()
            || liquidation_fee_bps.compare(&Dec::parse("10000")?).is_ge()
        {
            return Err(Error::InvalidInput);
        }
        let mut built: Vec<Tier> = Vec::with_capacity(tiers.len());
        for tier in tiers {
            if tier.max_leverage == 0 {
                return Err(Error::InvalidInput);
            }
            let rate = one.div_round(
                &Dec::parse(&(u64::from(tier.max_leverage) * 2).to_string())?,
                SCALE,
                ROUND,
            )?;
            let deduction = match built.last() {
                None => zero,
                Some(previous)
                    if tier.lower_bound.compare(&previous.lower_bound).is_gt()
                        && tier.max_leverage < previous.max_leverage =>
                {
                    previous.deduction.checked_add(&product(
                        tier.lower_bound,
                        rate.checked_sub(&previous.rate)?,
                    )?)?
                }
                Some(_) => return Err(Error::InvalidInput),
            };
            built.push(Tier {
                lower_bound: tier.lower_bound,
                max_leverage: tier.max_leverage,
                rate,
                deduction,
            });
        }
        Ok(Self {
            mode,
            liquidation_fee_bps,
            max_leverage: first.max_leverage,
            tiers: built,
        })
    }

    pub fn max_leverage(&self) -> u32 {
        self.max_leverage
    }

    fn tier(&self, notional: Dec) -> Option<&Tier> {
        self.tiers
            .iter()
            .rev()
            .find(|tier| notional.compare(&tier.lower_bound).is_ge())
    }

    pub(super) fn allows(&self, notional: Dec, collateral: Dec) -> Result<bool, NumError> {
        let Some(tier) = self.tier(notional) else {
            return Ok(false);
        };
        let limit = product(collateral, Dec::parse(&tier.max_leverage.to_string())?)?;
        Ok(notional.compare(&limit).is_le())
    }

    pub(super) fn liquidation_price(
        &self,
        direction: i8,
        quantity: Dec,
        entry: Dec,
        collateral: Dec,
    ) -> Result<Option<Dec>, NumError> {
        let zero = Dec::parse("0")?;
        let one = Dec::parse("1")?;
        let cost = product(quantity, entry)?;
        let mut root = None;
        for tier in &self.tiers {
            let maintenance = product(tier.lower_bound, tier.rate)?.checked_sub(&tier.deduction)?;
            let gap = if direction > 0 {
                collateral
                    .checked_add(&tier.lower_bound)?
                    .checked_sub(&cost)?
            } else {
                collateral
                    .checked_add(&cost)?
                    .checked_sub(&tier.lower_bound)?
            }
            .checked_sub(&maintenance)?;
            let before_root = if direction > 0 {
                gap.compare(&zero).is_lt()
            } else {
                gap.compare(&zero).is_gt()
            };
            if before_root {
                root = Some(tier);
            } else {
                break;
            }
        }
        let Some(tier) = root else {
            return Ok(None);
        };
        let (numerator, factor, mode) = if direction > 0 {
            (
                cost.checked_sub(&collateral)?
                    .checked_sub(&tier.deduction)?,
                one.checked_sub(&tier.rate)?,
                RoundingMode::Ceiling,
            )
        } else {
            (
                collateral
                    .checked_add(&cost)?
                    .checked_add(&tier.deduction)?,
                one.checked_add(&tier.rate)?,
                RoundingMode::Floor,
            )
        };
        let price = numerator.div_round(&product(quantity, factor)?, SCALE, mode)?;
        Ok(price.compare(&zero).is_gt().then_some(price))
    }
}
