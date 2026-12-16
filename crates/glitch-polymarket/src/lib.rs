#![forbid(unsafe_code)]

use dec::{Context, Rounding};
pub mod binary_book;
mod costs;
mod execution_risk;
mod horizon_books;
mod lifecycle;
pub use lifecycle::{MarketLifecycle, MarketObservation, ResolutionStatus};
pub mod maker_quotes;
pub mod shared_binary;
pub use execution_risk::{
    EXECUTION_RISK_ENGINE_ID, ExecutionRiskGrid, ExecutionRiskPricing, ExecutionRiskReport,
    ExecutionRiskRow, PairedBooks, RiskPoint,
};
pub use horizon_books::{
    DatedHorizonBooks, HorizonBookDiagnostic, TwapForecast, TwapForecastSource,
    TwapModelBookDiagnostic, horizon_book_coherence, horizon_model_book_gap,
};
mod paper;
pub use costs::{COST_GRID_ENGINE_ID, CostGrid, CostMetrics, CostReport, CostRole, CostRow};
mod settlement;
pub use paper::{
    HorizonCoherenceDiagnostic, PaperEntry, PaperPortfolio, ProbabilityBounds, horizon_coherence,
    incremental_entry, net_buy_edge, settlement_entry,
};
pub use settlement::{
    LiabilityStatus, OpenLiability, SettlementEdge, SettlementEvent, SettlementPolicy,
    SettlementTerms,
};

pub type Decimal = dec::Decimal<32>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Decimal,
    Identity,
    Rules,
    Timing,
    EntryClosed(MarketLifecycle),
    Tick,
    Book,
    OrderSize,
    Depth,
    ExitDepth,
    Buffer,
    Portfolio,
    Probability,
    Settlement,
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Decimal => "decimal is outside the supported range or precision",
            Self::Identity => "invalid or mismatched condition, rule hash, or outcome token",
            Self::Rules => "unsupported or incompatible market rules",
            Self::Timing => "market closed or timestamp outside the allowed window",
            Self::EntryClosed(state) => {
                return write!(formatter, "market cannot accept entries: {state:?}");
            }
            Self::Tick => "book price does not align with the market tick",
            Self::Book => "book levels are crossed, duplicated, misordered, or exceed the limit",
            Self::OrderSize => "shares must meet the market minimum and two-decimal precision",
            Self::Depth => "insufficient ask depth for the requested shares",
            Self::ExitDepth => "insufficient bid depth to unwind a stranded leg",
            Self::Buffer => "buffer per share exceeds one collateral unit",
            Self::Portfolio => "paper entries violate tranche, chronology, or cash limits",
            Self::Settlement => "invalid settlement terms, lifecycle event, or redemption amount",
            Self::Probability => "invalid paper probability bounds",
        })
    }
}

impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;

const MAX_TIME: u64 = 1 << 53;
const MAX_AGE_MS: u64 = 2_000;
const MAX_LEVELS: usize = 10_000;
fn one() -> Decimal {
    Decimal::from(1u8)
}

#[expect(
    clippy::expect_used,
    reason = "only static decimal literals are parsed"
)]
fn literal(value: &str) -> Decimal {
    value.parse().expect("valid decimal literal")
}

#[expect(clippy::expect_used, reason = "only precisions 28 and 60 are used")]
fn context(precision: usize) -> Context<Decimal> {
    let mut context = Context::default();
    context
        .set_precision(precision)
        .expect("supported precision");
    context.set_rounding(Rounding::HalfEven);
    context
}

fn validate_decimal(value: Decimal, positive: bool) -> Result<()> {
    let adjusted = i64::from(value.exponent()) + i64::from(value.digits()) - 1;
    if !value.is_finite()
        || value.digits() > 24
        || !(-18..=18).contains(&adjusted)
        || value > Decimal::from(1_000_000_000_000_u64)
        || value < Decimal::from(0u8)
        || (positive && value.is_zero())
    {
        return Err(Error::Decimal);
    }
    Ok(())
}

fn hex_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn condition_id(value: &str) -> bool {
    value.strip_prefix("0x").is_some_and(hex_hash)
}

fn token_id(value: &str) -> bool {
    const MAX_TOKEN: &str =
        "115792089237316195423570985008687907853269984665640564039457584007913129639935";
    !value.is_empty()
        && !value.starts_with('0')
        && value.bytes().all(|c| c.is_ascii_digit())
        && (value.len() < MAX_TOKEN.len() || (value.len() == MAX_TOKEN.len() && value <= MAX_TOKEN))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Up,
    Down,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MarketSpec {
    pub asset: String,
    pub condition_id: String,
    pub up_token: String,
    pub down_token: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub strike: Decimal,
    pub oracle: String,
    pub twap_seconds: u64,
    pub rule_hash: String,
    pub tick_size: Decimal,
    pub min_shares: Decimal,
    pub fee_rate: Decimal,
    pub fee_exponent: u8,
    pub up_inclusive: bool,
}

#[derive(Debug, Clone)]
pub struct Market(MarketSpec);

pub fn valid_outcome_ids(condition: &str, up: &str, down: &str) -> bool {
    condition_id(condition) && token_id(up) && token_id(down) && up != down
}

impl Market {
    pub fn new(spec: MarketSpec) -> Result<Self> {
        if !valid_outcome_ids(&spec.condition_id, &spec.up_token, &spec.down_token)
            || !hex_hash(&spec.rule_hash)
        {
            return Err(Error::Identity);
        }
        let interval = spec
            .end_ms
            .checked_sub(spec.start_ms)
            .ok_or(Error::Timing)?;
        if spec.end_ms > MAX_TIME {
            return Err(Error::Timing);
        }
        let payoff = match interval {
            300_000 | 900_000 | 14_400_000 => ("chainlink_twap60", 60),
            3_600_000 => ("binance_candle", 0),
            _ => return Err(Error::Rules),
        };
        if !matches!(spec.asset.as_str(), "BTC" | "ETH" | "SOL")
            || (spec.oracle.as_str(), spec.twap_seconds) != payoff
            || spec.fee_exponent > 4
        {
            return Err(Error::Rules);
        }
        for value in [spec.strike, spec.tick_size, spec.min_shares] {
            validate_decimal(value, true)?;
        }
        validate_decimal(spec.fee_rate, false)?;
        if spec.fee_rate > one() {
            return Err(Error::Rules);
        }
        if !["0.1", "0.01", "0.005", "0.0025", "0.001", "0.0001"]
            .iter()
            .any(|tick| spec.tick_size == literal(tick))
        {
            return Err(Error::Tick);
        }
        Ok(Self(spec))
    }

    pub fn spec(&self) -> &MarketSpec {
        &self.0
    }

    pub fn token_for(&self, side: Side) -> &str {
        match side {
            Side::Up => &self.0.up_token,
            Side::Down => &self.0.down_token,
        }
    }

    fn check_open(&self, now_ms: u64) -> Result<()> {
        if !(self.0.start_ms..self.0.end_ms).contains(&now_ms) {
            return Err(Error::Timing);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Level {
    price: Decimal,
    size: Decimal,
}

impl Level {
    pub fn new(price: Decimal, size: Decimal) -> Result<Self> {
        validate_decimal(price, true)?;
        validate_decimal(size, true)?;
        if price >= one() {
            return Err(Error::Decimal);
        }
        Ok(Self { price, size })
    }
}

#[derive(Debug, Clone)]
pub struct Book {
    condition: String,
    token: String,
    source_ms: u64,
    received_ms: u64,
    bids: Vec<Level>,
    asks: Vec<Level>,
}

impl Book {
    pub fn token_id(&self) -> &str {
        &self.token
    }

    pub fn check_limit_depth(&self, buy: bool, limit: Decimal, shares: Decimal) -> Result<()> {
        validate_decimal(limit, true)?;
        validate_decimal(shares, true)?;
        if limit >= one() {
            return Err(Error::Decimal);
        }
        if self.bids.is_empty() || self.asks.is_empty() {
            return Err(Error::Book);
        }
        let mut arithmetic = context(60);
        let mut remaining = shares;
        let levels = if buy { &self.asks } else { &self.bids };
        for level in levels {
            if (buy && level.price > limit) || (!buy && level.price < limit) {
                break;
            }
            arithmetic.sub(&mut remaining, &level.size);
            if remaining <= Decimal::from(0u8) {
                return Ok(());
            }
        }
        Err(Error::Depth)
    }

    pub fn new(
        condition: String,
        token: String,
        source_ms: u64,
        received_ms: u64,
        bids: Vec<Level>,
        asks: Vec<Level>,
    ) -> Result<Self> {
        if !condition_id(&condition) || !token_id(&token) {
            return Err(Error::Identity);
        }
        if source_ms > received_ms || received_ms > MAX_TIME {
            return Err(Error::Timing);
        }
        Self::check_levels(&bids, &asks)?;
        Ok(Self {
            condition,
            token,
            source_ms,
            received_ms,
            bids,
            asks,
        })
    }

    fn check_levels(bids: &[Level], asks: &[Level]) -> Result<()> {
        if bids.len() > MAX_LEVELS
            || asks.len() > MAX_LEVELS
            || bids
                .iter()
                .zip(bids.iter().skip(1))
                .any(|(left, right)| left.price <= right.price)
            || asks
                .iter()
                .zip(asks.iter().skip(1))
                .any(|(left, right)| left.price >= right.price)
            || bids
                .first()
                .zip(asks.first())
                .is_some_and(|(bid, ask)| bid.price >= ask.price)
        {
            return Err(Error::Book);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct QuoteTime {
    pub now_ms: u64,
    pub max_age_ms: u64,
}

impl QuoteTime {
    fn check(self, timestamp: u64) -> Result<()> {
        if self.now_ms > MAX_TIME
            || self.max_age_ms > MAX_AGE_MS
            || !matches!(self.now_ms.checked_sub(timestamp), Some(age) if age <= self.max_age_ms)
        {
            return Err(Error::Timing);
        }
        Ok(())
    }
}

fn aligned(value: Decimal, quantum: Decimal) -> bool {
    let mut remainder = value;
    context(60).rem(&mut remainder, &quantum);
    remainder.is_zero()
}

impl Market {
    pub fn validate_historical_book(
        &self,
        token: &str,
        source_ms: u64,
        bids: &[Level],
        asks: &[Level],
    ) -> Result<()> {
        self.check_open(source_ms)?;
        self.check_token(token)?;
        Book::check_levels(bids, asks)?;
        self.check_book_ticks(bids, asks)
    }

    fn check_book_ticks(&self, bids: &[Level], asks: &[Level]) -> Result<()> {
        if bids
            .iter()
            .chain(asks)
            .any(|level| !aligned(level.price, self.0.tick_size))
        {
            return Err(Error::Tick);
        }
        Ok(())
    }

    pub fn validate_observation(&self, token: &str, source_ms: u64, level: Level) -> Result<()> {
        self.check_open(source_ms)?;
        self.check_token(token)?;
        if !aligned(level.price, self.0.tick_size) {
            return Err(Error::Tick);
        }
        Ok(())
    }

    fn check_token(&self, token: &str) -> Result<()> {
        if token != self.0.up_token && token != self.0.down_token {
            return Err(Error::Identity);
        }
        Ok(())
    }
}

pub fn validate_book(market: &Market, book: &Book, time: QuoteTime) -> Result<()> {
    market.check_open(time.now_ms)?;
    if book.condition != market.0.condition_id {
        return Err(Error::Identity);
    }
    market.check_token(&book.token)?;
    market.check_open(book.source_ms)?;
    time.check(book.source_ms)?;
    time.check(book.received_ms)?;
    market.check_book_ticks(&book.bids, &book.asks)
}

fn round_up(mut value: Decimal, quantum: Decimal) -> Decimal {
    let mut rounding = context(60);
    rounding.set_rounding(Rounding::Ceiling);
    rounding.quantize(&mut value, &quantum);
    value
}

pub fn fee_for(market: &Market, shares: Decimal, price: Decimal) -> Result<Decimal> {
    validate_decimal(shares, true)?;
    validate_decimal(price, true)?;
    if price >= one() {
        return Err(Error::Decimal);
    }
    let mut arithmetic = context(60);
    let mut factor = one();
    arithmetic.sub(&mut factor, &price);
    arithmetic.mul(&mut factor, &price);
    arithmetic.pow(&mut factor, &Decimal::from(market.0.fee_exponent));
    let mut fee = shares;
    arithmetic.mul(&mut fee, &market.0.fee_rate);
    arithmetic.mul(&mut fee, &factor);
    Ok(round_up(fee, literal("0.00001")))
}

#[derive(Debug, Clone, PartialEq)]
pub struct BuyEstimate {
    pub condition_id: String,
    pub token_id: String,
    pub shares: Decimal,
    pub notional: Decimal,
    pub fee: Decimal,
    pub total_cost: Decimal,
    pub limit_price: Decimal,
}

pub fn estimate_buy(
    market: &Market,
    book: &Book,
    shares: Decimal,
    time: QuoteTime,
) -> Result<BuyEstimate> {
    validate_book(market, book, time)?;
    validate_decimal(shares, true)?;
    if shares < market.0.min_shares || !aligned(shares, literal("0.01")) {
        return Err(Error::OrderSize);
    }
    let mut arithmetic = context(60);
    let mut remaining = shares;
    let mut notional = Decimal::from(0u8);
    let mut fee = Decimal::from(0u8);
    for level in &book.asks {
        let quantity = if remaining <= level.size {
            remaining
        } else {
            level.size
        };
        let mut cost = quantity;
        arithmetic.mul(&mut cost, &level.price);
        arithmetic.add(&mut notional, &round_up(cost, literal("0.000001")));
        arithmetic.add(&mut fee, &fee_for(market, quantity, level.price)?);
        arithmetic.sub(&mut remaining, &quantity);
        if remaining.is_zero() {
            let mut total_cost = notional;
            context(28).add(&mut total_cost, &fee);
            return Ok(BuyEstimate {
                condition_id: market.0.condition_id.clone(),
                token_id: book.token.clone(),
                shares,
                notional,
                fee,
                total_cost,
                limit_price: level.price,
            });
        }
    }
    Err(Error::Depth)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanKind {
    CompleteSet,
    ThresholdDominance,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArbitragePlan {
    pub kind: PlanKind,
    pub legs: [BuyEstimate; 2],
    pub payout_floor: Decimal,
    pub total_cost: Decimal,
    pub net_floor: Decimal,
}

impl ArbitragePlan {
    pub const fn live_eligible(&self) -> bool {
        false
    }

    pub const fn atomic(&self) -> bool {
        false
    }
}

fn pair(kind: PlanKind, legs: [BuyEstimate; 2], buffer: Decimal) -> Result<Option<ArbitragePlan>> {
    validate_decimal(buffer, false)?;
    if buffer > one() {
        return Err(Error::Buffer);
    }
    let mut arithmetic = context(28);
    let payout_floor = legs[0].shares;
    let mut total_cost = legs[0].total_cost;
    arithmetic.add(&mut total_cost, &legs[1].total_cost);
    let mut net_floor = payout_floor;
    arithmetic.sub(&mut net_floor, &total_cost);
    let mut minimum = payout_floor;
    arithmetic.mul(&mut minimum, &buffer);
    if net_floor <= Decimal::from(0u8) || net_floor < minimum {
        return Ok(None);
    }
    Ok(Some(ArbitragePlan {
        kind,
        legs,
        payout_floor,
        total_cost,
        net_floor,
    }))
}

pub fn complete_set(
    market: &Market,
    up: &Book,
    down: &Book,
    shares: Decimal,
    buffer: Decimal,
    time: QuoteTime,
) -> Result<Option<ArbitragePlan>> {
    if up.token != market.0.up_token || down.token != market.0.down_token {
        return Err(Error::Identity);
    }
    pair(
        PlanKind::CompleteSet,
        [
            estimate_buy(market, up, shares, time)?,
            estimate_buy(market, down, shares, time)?,
        ],
        buffer,
    )
}

pub fn threshold_dominance(
    (low, low_up): (&Market, &Book),
    (high, high_down): (&Market, &Book),
    shares: Decimal,
    buffer: Decimal,
    time: QuoteTime,
) -> Result<Option<ArbitragePlan>> {
    let (a, b) = (low.spec(), high.spec());
    if a.condition_id == b.condition_id
        || a.asset != b.asset
        || a.end_ms != b.end_ms
        || a.oracle != b.oracle
        || a.twap_seconds != b.twap_seconds
        || a.up_inclusive != b.up_inclusive
        || a.strike >= b.strike
        || low_up.token != a.up_token
        || high_down.token != b.down_token
        || [&a.up_token, &a.down_token]
            .iter()
            .any(|token| **token == b.up_token || **token == b.down_token)
    {
        return Err(Error::Rules);
    }
    pair(
        PlanKind::ThresholdDominance,
        [
            estimate_buy(low, low_up, shares, time)?,
            estimate_buy(high, high_down, shares, time)?,
        ],
        buffer,
    )
}
