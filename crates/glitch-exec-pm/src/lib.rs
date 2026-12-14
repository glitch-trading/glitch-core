#![forbid(unsafe_code)]

use dec::{Context, Rounding};
use glitch_polymarket::{
    Book, Decimal, Market, MarketLifecycle, MarketObservation, QuoteTime, Side, validate_book,
};
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Copy)]
pub struct Order<'a> {
    pub client_id: &'a str,
    pub outcome: Side,
    pub direction: Direction,
    pub shares: Decimal,
    pub limit_price: Decimal,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_order_cash: Decimal,
    pub max_total_position_shares: Decimal,
    pub max_fee_rate: Decimal,
    pub max_age_ms: u64,
    pub minimum_remaining_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepareError {
    ClientId,
    Limits,
    Timing,
    FeeCeiling,
    Outcome,
    Unavailable,
    Inventory,
    Book(glitch_polymarket::Error),
    Precision,
    ShareCap,
    CashCap,
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ClientId => "invalid client order ID",
            Self::Limits => "invalid order limits",
            Self::Timing => "outside the permitted execution window",
            Self::FeeCeiling => "market fee exceeds the ceiling",
            Self::Outcome => "market, network, or token differs from the pinned outcome",
            Self::Unavailable => "outcome market evidence is unavailable",
            Self::Inventory => {
                "expected fresh, sufficient inventory for the pinned account and outcome"
            }
            Self::Book(error) => return write!(f, "invalid order book: {error}"),
            Self::Precision => "invalid order size, tick, or cash precision",
            Self::ShareCap => "buy shares exceed the total position share cap",
            Self::CashCap => "notional plus fee reserve exceeds the cash cap",
        })
    }
}

impl std::error::Error for PrepareError {}

#[derive(Debug, Clone)]
pub struct PreparedFok<'a> {
    order: Order<'a>,
    market: &'a Market,
    cash_reserve: Decimal,
    fee_reserve: Decimal,
}

impl<'a> PreparedFok<'a> {
    pub fn order(&self) -> Order<'a> {
        self.order
    }

    pub fn client_id(&self) -> &str {
        self.order.client_id
    }

    pub fn token_id(&self) -> &str {
        self.market.token_for(self.order.outcome)
    }

    pub fn market(&self) -> &Market {
        self.market
    }

    pub fn rule_hash(&self) -> &str {
        &self.market.spec().rule_hash
    }

    pub fn fee_reserve(&self) -> Decimal {
        self.fee_reserve
    }

    pub fn cash_reserve(&self) -> Decimal {
        self.cash_reserve
    }

    pub const fn live_eligible(&self) -> bool {
        false
    }
}

struct DecimalConstants {
    maximum: Decimal,
    share_quantum: Decimal,
    fill_quantum: Decimal,
    notional_quantum: Decimal,
    fee_quantum: Decimal,
    peak_factor: Decimal,
}

static DECIMALS: LazyLock<DecimalConstants> = LazyLock::new(|| DecimalConstants {
    maximum: Decimal::from(1_000_000_000_000u64),
    share_quantum: literal("0.01"),
    fill_quantum: literal("0.000001"),
    notional_quantum: literal("0.000001"),
    fee_quantum: literal("0.00001"),
    peak_factor: literal("0.25"),
});

fn positive_decimal(value: Decimal, maximum: Decimal) -> bool {
    let adjusted = i64::from(value.exponent()) + i64::from(value.digits()) - 1;
    value.is_finite()
        && value.digits() <= 24
        && (-18..=18).contains(&adjusted)
        && value > Decimal::from(0u8)
        && value <= maximum
}

fn aligned(context: &mut Context<Decimal>, mut amount: Decimal, quantum: &Decimal) -> bool {
    context.rem(&mut amount, quantum);
    amount.is_zero()
}

fn aligned_to_scale(context: &mut Context<Decimal>, amount: Decimal, quantum: &Decimal) -> bool {
    let mut at_scale = amount;
    context.quantize(&mut at_scale, quantum);
    at_scale == amount
}

#[expect(clippy::expect_used, reason = "static decimal literal")]
fn literal(value: &str) -> Decimal {
    value.parse().expect("valid decimal literal")
}

pub fn prepare_order<'a>(
    market: &'a Market,
    book: &Book,
    order: Order<'a>,
    limits: Limits,
    now_ms: u64,
) -> Result<PreparedFok<'a>, PrepareError> {
    if !(1..=64).contains(&order.client_id.len())
        || !order
            .client_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return Err(PrepareError::ClientId);
    }
    let decimals = &*DECIMALS;
    if ![
        limits.max_order_cash,
        limits.max_total_position_shares,
        limits.max_fee_rate,
    ]
    .into_iter()
    .all(|value| positive_decimal(value, decimals.maximum))
        || !(1..=2_000).contains(&limits.max_age_ms)
        || limits.minimum_remaining_ms < 30_000
    {
        return Err(PrepareError::Limits);
    }
    let spec = market.spec();
    if now_ms < spec.start_ms
        || !matches!(spec.end_ms.checked_sub(now_ms), Some(remaining) if remaining > limits.minimum_remaining_ms)
    {
        return Err(PrepareError::Timing);
    }
    if spec.fee_rate > limits.max_fee_rate {
        return Err(PrepareError::FeeCeiling);
    }
    if book.token_id() != market.token_for(order.outcome) {
        return Err(PrepareError::Outcome);
    }
    validate_book(
        market,
        book,
        QuoteTime {
            now_ms,
            max_age_ms: limits.max_age_ms,
        },
    )
    .map_err(PrepareError::Book)?;

    let mut arithmetic = Context::default();
    arithmetic
        .set_precision(60)
        .map_err(|_| PrepareError::Precision)?;
    if !positive_decimal(order.shares, decimals.maximum)
        || !positive_decimal(order.limit_price, decimals.maximum)
        || order.limit_price >= Decimal::from(1u8)
        || order.shares < spec.min_shares
        || !aligned_to_scale(&mut arithmetic, order.shares, &decimals.share_quantum)
        || !aligned(&mut arithmetic, order.limit_price, &spec.tick_size)
    {
        return Err(PrepareError::Precision);
    }

    let buy = order.direction == Direction::Buy;
    if buy && order.shares > limits.max_total_position_shares {
        return Err(PrepareError::ShareCap);
    }
    book.check_limit_depth(buy, order.limit_price, order.shares)
        .map_err(PrepareError::Book)?;
    let mut notional = order.shares;
    arithmetic.mul(&mut notional, &order.limit_price);
    if !aligned_to_scale(&mut arithmetic, notional, &decimals.notional_quantum) {
        return Err(PrepareError::Precision);
    }

    let mut factor = decimals.peak_factor;
    arithmetic.pow(&mut factor, &Decimal::from(spec.fee_exponent));
    let mut fee_per_fill_unit = decimals.fill_quantum;
    arithmetic.mul(&mut fee_per_fill_unit, &limits.max_fee_rate);
    arithmetic.mul(&mut fee_per_fill_unit, &factor);
    arithmetic.set_rounding(Rounding::Ceiling);
    arithmetic.quantize(&mut fee_per_fill_unit, &decimals.fee_quantum);
    let mut fee_reserve = order.shares;
    arithmetic.div(&mut fee_reserve, &decimals.fill_quantum);
    arithmetic.mul(&mut fee_reserve, &fee_per_fill_unit);
    arithmetic.add(&mut notional, &fee_reserve);
    if notional > limits.max_order_cash {
        return Err(PrepareError::CashCap);
    }

    Ok(PreparedFok {
        order,
        market,
        cash_reserve: if buy { notional } else { Decimal::from(0u8) },
        fee_reserve,
    })
}

#[derive(Debug, Clone, Copy)]
pub struct OutcomeBinding<'a> {
    pub market: &'a Market,
    pub network: &'a str,
    pub account: &'a str,
    pub token: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub struct ConfirmedInventory<'a> {
    pub account: &'a str,
    pub network: &'a str,
    pub condition: &'a str,
    pub token: &'a str,
    pub source_ms: u64,
    pub held: Decimal,
    pub sellable: Decimal,
}

#[derive(Debug, Clone, Copy)]
pub struct OutcomeSnapshot<'a> {
    pub market: &'a Market,
    pub network: &'a str,
    pub observation: MarketObservation<'a>,
    pub book: &'a Book,
    pub inventory: ConfirmedInventory<'a>,
}

pub fn prepare_outcome<'a>(
    binding: OutcomeBinding<'a>,
    snapshot: Option<OutcomeSnapshot<'_>>,
    order: Order<'a>,
    limits: Limits,
    now_ms: u64,
) -> Result<PreparedFok<'a>, PrepareError> {
    let snapshot = snapshot.ok_or(PrepareError::Unavailable)?;
    let spec = binding.market.spec();
    if binding.network.is_empty()
        || binding.network != snapshot.network
        || spec != snapshot.market.spec()
        || binding.token != binding.market.token_for(order.outcome)
    {
        return Err(PrepareError::Outcome);
    }
    let lifecycle = binding
        .market
        .lifecycle(snapshot.observation, now_ms)
        .map_err(PrepareError::Book)?;
    if lifecycle != MarketLifecycle::Open {
        return Err(PrepareError::Book(glitch_polymarket::Error::EntryClosed(
            lifecycle,
        )));
    }
    if !matches!(
        now_ms.checked_sub(snapshot.observation.source_ms),
        Some(age) if age <= limits.max_age_ms
    ) {
        return Err(PrepareError::Timing);
    }
    let prepared = prepare_order(binding.market, snapshot.book, order, limits, now_ms)?;
    let inventory = snapshot.inventory;
    if binding.account.is_empty()
        || inventory.account != binding.account
        || inventory.network != binding.network
        || inventory.condition != spec.condition_id
        || inventory.token != binding.token
        || !matches!(now_ms.checked_sub(inventory.source_ms), Some(age) if age <= limits.max_age_ms)
        || !nonnegative_inventory(inventory.held)
        || !nonnegative_inventory(inventory.sellable)
        || inventory.sellable > inventory.held
        || (order.direction == Direction::Sell && order.shares > inventory.sellable)
    {
        return Err(PrepareError::Inventory);
    }
    if order.direction == Direction::Buy {
        let mut available = limits.max_total_position_shares;
        let mut arithmetic = Context::default();
        arithmetic
            .set_precision(60)
            .map_err(|_| PrepareError::Precision)?;
        arithmetic.sub(&mut available, &inventory.held);
        if order.shares > available {
            return Err(PrepareError::ShareCap);
        }
    }
    Ok(prepared)
}

fn nonnegative_inventory(amount: Decimal) -> bool {
    amount.is_finite() && (amount.is_zero() || positive_decimal(amount, DECIMALS.maximum))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used, reason = "test decimal constants are valid")]
    fn power_of_ten_quantization_matches_remainder() {
        let constants = &*DECIMALS;
        for quantum in [constants.share_quantum, constants.notional_quantum] {
            for coefficient in [
                "1",
                "100",
                "123400",
                "999999999999999999999999",
                "100000000000000000000000",
            ] {
                for exponent in -18..=12 {
                    let amount: Decimal = format!("{coefficient}e{exponent}").parse().unwrap();
                    let mut remainder = Context::default();
                    let mut quantize = Context::default();
                    remainder.set_precision(60).unwrap();
                    quantize.set_precision(60).unwrap();
                    assert_eq!(
                        aligned_to_scale(&mut quantize, amount, &quantum),
                        aligned(&mut remainder, amount, &quantum),
                        "{amount} at {quantum}",
                    );
                }
            }
        }
    }
}
