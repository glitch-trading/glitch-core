use std::collections::BTreeMap;

use super::{
    Decimal, Error, MAX_TIME, Market, MarketSpec, Result, Side, context, literal, one, round_up,
    validate_decimal,
};

const YEAR_MS: u64 = 365 * 24 * 60 * 60 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettlementTerms {
    pub annual_rate: Decimal,
    pub redemption_lag_ms: u64,
    pub dispute_tail_ms: u64,
    pub oracle_haircut: Decimal,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettlementPolicy {
    five_minutes: SettlementTerms,
    fifteen_minutes: SettlementTerms,
    hourly: SettlementTerms,
    four_hours: SettlementTerms,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettlementEdge {
    pub lock_ms: u64,
    pub earliest_release_ms: u64,
    pub raw_edge: Decimal,
    pub oracle_haircut: Decimal,
    pub lock_cost: Decimal,
    pub adjusted_edge: Decimal,
}

impl SettlementPolicy {
    pub fn new(
        five_minutes: SettlementTerms,
        fifteen_minutes: SettlementTerms,
        hourly: SettlementTerms,
        four_hours: SettlementTerms,
    ) -> Result<Self> {
        for terms in [five_minutes, fifteen_minutes, hourly, four_hours] {
            validate_decimal(terms.annual_rate, false)?;
            validate_decimal(terms.oracle_haircut, false)?;
            if terms.oracle_haircut > one()
                || terms.redemption_lag_ms > MAX_TIME
                || terms.dispute_tail_ms > MAX_TIME
            {
                return Err(Error::Settlement);
            }
        }
        if [five_minutes, fifteen_minutes, four_hours]
            .iter()
            .any(|terms| terms.oracle_haircut >= hourly.oracle_haircut)
        {
            return Err(Error::Settlement);
        }
        Ok(Self {
            five_minutes,
            fifteen_minutes,
            hourly,
            four_hours,
        })
    }

    pub fn score(
        self,
        market: &Market,
        now_ms: u64,
        probability: Decimal,
        cost_per_share: Decimal,
    ) -> Result<SettlementEdge> {
        market.check_open(now_ms)?;
        validate_decimal(probability, false)?;
        validate_decimal(cost_per_share, true)?;
        if probability > one() {
            return Err(Error::Probability);
        }
        let spec = market.spec();
        let terms = match spec.end_ms - spec.start_ms {
            300_000 => self.five_minutes,
            900_000 => self.fifteen_minutes,
            3_600_000 => self.hourly,
            14_400_000 => self.four_hours,
            _ => return Err(Error::Rules),
        };
        let earliest_release_ms = spec.end_ms + terms.redemption_lag_ms + terms.dispute_tail_ms;
        if earliest_release_ms > MAX_TIME {
            return Err(Error::Timing);
        }
        let lock_ms = earliest_release_ms - now_ms;
        let mut arithmetic = context(60);
        let mut lock_cost = terms.annual_rate;
        arithmetic.mul(&mut lock_cost, &Decimal::from(lock_ms));
        arithmetic.div(&mut lock_cost, &Decimal::from(YEAR_MS));
        let lock_cost = round_up(lock_cost, literal("1E-18"));
        let mut raw_edge = probability;
        arithmetic.sub(&mut raw_edge, &cost_per_share);
        let mut adjusted_edge = probability;
        arithmetic.sub(&mut adjusted_edge, &terms.oracle_haircut);
        if adjusted_edge < Decimal::from(0u8) {
            adjusted_edge = Decimal::from(0u8);
        }
        arithmetic.sub(&mut adjusted_edge, &cost_per_share);
        arithmetic.sub(&mut adjusted_edge, &lock_cost);
        Ok(SettlementEdge {
            lock_ms,
            earliest_release_ms,
            raw_edge,
            oracle_haircut: terms.oracle_haircut,
            lock_cost,
            adjusted_edge,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettlementEvent {
    Proposed,
    Disputed,
    ProtocolFinal { up_payout: Decimal },
    Redeemed(Decimal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiabilityStatus {
    Unresolved,
    Proposed,
    Disputed,
    ProtocolFinal,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenLiability {
    pub condition_id: String,
    pub cost: Decimal,
    pub status: LiabilityStatus,
    pub earliest_release_ms: u64,
}

#[derive(Debug, Clone)]
pub(super) struct FinalResolution {
    up_payout: Decimal,
    entitlement: Decimal,
}

#[derive(Debug, Clone)]
pub(super) struct Position {
    pub(super) cost: Decimal,
    pub(super) shares: Decimal,
    pub(super) side: Side,
    pub(super) spec: MarketSpec,
    pub(super) earliest_release_ms: u64,
    pub(super) status: LiabilityStatus,
    pub(super) resolution: Option<FinalResolution>,
    pub(super) redeemed: Option<Decimal>,
}

impl Position {
    fn released(&self, as_of_ms: u64) -> bool {
        as_of_ms >= self.earliest_release_ms
            && self
                .resolution
                .as_ref()
                .is_some_and(|finality| self.redeemed == Some(finality.entitlement))
    }

    fn apply(&mut self, event: SettlementEvent) -> Result<bool> {
        match (event, &self.resolution) {
            (SettlementEvent::Proposed, None) if self.status != LiabilityStatus::Disputed => {
                if self.status == LiabilityStatus::Proposed {
                    return Ok(false);
                }
                self.status = LiabilityStatus::Proposed;
            }
            (SettlementEvent::Disputed, None) => self.status = LiabilityStatus::Disputed,
            (SettlementEvent::ProtocolFinal { up_payout }, prior) => {
                validate_decimal(up_payout, false)?;
                if up_payout > one() {
                    return Err(Error::Settlement);
                }
                if let Some(finality) = prior {
                    return if up_payout == finality.up_payout {
                        Ok(false)
                    } else {
                        Err(Error::Settlement)
                    };
                }
                let mut arithmetic = context(60);
                let mut payout = up_payout;
                if self.side == Side::Down {
                    payout = one();
                    arithmetic.sub(&mut payout, &up_payout);
                }
                arithmetic.mul(&mut payout, &self.shares);
                self.resolution = Some(FinalResolution {
                    up_payout,
                    entitlement: payout,
                });
                self.status = LiabilityStatus::ProtocolFinal;
            }
            (SettlementEvent::Redeemed(amount), Some(finality)) => {
                validate_decimal(amount, false)?;
                if amount > finality.entitlement
                    || self.redeemed.is_some_and(|prior| amount < prior)
                {
                    return Err(Error::Settlement);
                }
                if self.redeemed == Some(amount) {
                    return Ok(false);
                }
                self.redeemed = Some(amount);
            }
            _ => return Err(Error::Settlement),
        }
        Ok(true)
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct SettlementLedger {
    pub(super) positions: BTreeMap<String, Position>,
    pub(super) policy: Option<SettlementPolicy>,
    pub(super) last_event_ms: u64,
}

impl SettlementLedger {
    pub(super) fn observe(
        &mut self,
        market: &Market,
        at_ms: u64,
        event: SettlementEvent,
    ) -> Result<()> {
        let spec = market.spec();
        let position = self
            .positions
            .get_mut(&spec.condition_id)
            .ok_or(Error::Identity)?;
        if &position.spec != spec {
            return Err(Error::Identity);
        }
        if !(spec.end_ms..=MAX_TIME).contains(&at_ms) {
            return Err(Error::Timing);
        }
        if position.apply(event)? {
            self.last_event_ms = at_ms;
        }
        Ok(())
    }

    pub(super) fn released_cash(&self, as_of_ms: u64) -> Decimal {
        let mut cash = Decimal::from(0u8);
        let mut arithmetic = context(60);
        for position in self
            .positions
            .values()
            .filter(|position| position.released(as_of_ms))
        {
            if let Some(amount) = position.redeemed {
                arithmetic.add(&mut cash, &amount);
            }
        }
        cash
    }

    pub(super) fn liabilities(&self, as_of_ms: u64) -> Vec<OpenLiability> {
        self.positions
            .iter()
            .filter(|(_, position)| !position.released(as_of_ms))
            .map(|(condition_id, position)| OpenLiability {
                condition_id: condition_id.clone(),
                cost: position.cost,
                status: position.status,
                earliest_release_ms: position.earliest_release_ms,
            })
            .collect()
    }
}
