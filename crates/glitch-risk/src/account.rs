use std::{cmp::Ordering, collections::BTreeMap, fmt};

use glitch_num::{Dec, NumError, py_context::PyContext};

use crate::leverage::PositionMargin;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountError(pub String);

impl fmt::Display for AccountError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for AccountError {}

impl From<NumError> for AccountError {
    fn from(_: NumError) -> Self {
        Self("Account decimal arithmetic failed".into())
    }
}

fn error(message: &str) -> AccountError {
    AccountError(message.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    Mainnet,
    Testnet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Venue {
    Default,
    Xyz,
}

impl Venue {
    pub fn dex(self) -> &'static str {
        match self {
            Self::Default => "",
            Self::Xyz => "xyz",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    network: Network,
    address: String,
}

impl Binding {
    pub fn new(network: Network, address: &str) -> Result<Self, AccountError> {
        if !is_hex_id(address, 40) {
            return Err(error(
                "Expected mainnet/testnet and a hexadecimal trading account address",
            ));
        }
        Ok(Self {
            network,
            address: address.to_ascii_lowercase(),
        })
    }

    pub fn network(&self) -> Network {
        self.network
    }

    pub fn address(&self) -> &str {
        &self.address
    }
}

fn is_hex_id(value: &str, digits: usize) -> bool {
    value
        .strip_prefix("0x")
        .is_some_and(|hex| hex.len() == digits && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderIdentity {
    exchange_id: u64,
    client_id: Option<String>,
}

impl OrderIdentity {
    pub fn new(exchange_id: u64, client_id: Option<&str>) -> Result<Self, AccountError> {
        if client_id.is_some_and(|id| !is_hex_id(id, 32)) {
            return Err(error("Malformed client order ID"));
        }
        Ok(Self {
            exchange_id,
            client_id: client_id.map(str::to_ascii_lowercase),
        })
    }

    pub fn exposure_id(&self) -> String {
        self.client_id
            .clone()
            .unwrap_or_else(|| format!("0x{:032x}", self.exchange_id))
    }

    pub fn client_id(&self) -> Option<&str> {
        self.client_id.as_deref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Debug, Clone)]
pub struct OpenOrder {
    pub identity: OrderIdentity,
    pub symbol: String,
    pub side: Side,
    pub size: Dec,
    pub limit_price: Dec,
    pub reduce_only: bool,
}

impl PartialEq for OpenOrder {
    fn eq(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.symbol == other.symbol
            && self.side == other.side
            && self.size.compare(&other.size).is_eq()
            && self.limit_price.compare(&other.limit_price).is_eq()
            && self.reduce_only == other.reduce_only
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ClockSample {
    pub unix_micros: i64,
    pub monotonic_micros: u64,
}

impl ClockSample {
    pub fn check_elapsed(self, now: Self, maximum_seconds: u32) -> bool {
        let Some(elapsed) = now.monotonic_micros.checked_sub(self.monotonic_micros) else {
            return false;
        };
        let wall = i128::from(now.unix_micros) - i128::from(self.unix_micros);
        elapsed <= u64::from(maximum_seconds) * 1_000_000
            && (wall - i128::from(elapsed)).abs() <= 500_000
    }

    pub fn within_exchange_skew(self, exchange_ms: i64) -> bool {
        (i128::from(self.unix_micros) - i128::from(exchange_ms) * 1000).abs() <= 2_000_000
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ClockEvidence {
    pub exchange_ms: i64,
    pub received: ClockSample,
}

impl ClockEvidence {
    pub fn check(self, now: ClockSample, maximum_seconds: u32) -> Result<(), AccountError> {
        if maximum_seconds == 0 {
            return Err(error("Invalid clock limits or monotonic evidence"));
        }
        if !self.received.check_elapsed(now, maximum_seconds) {
            return Err(error(
                "Clock evidence stale or wall clock changed relative to monotonic time",
            ));
        }
        if !self.received.within_exchange_skew(self.exchange_ms) {
            return Err(error("Exchange clock differs by more than 2 seconds"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct DailyBaseline {
    pub binding: Binding,
    pub venue: Venue,
    pub utc_day: i64,
    pub opening_equity: Dec,
    pub net_transfers: Dec,
    pub transfers_through_ms: i64,
}

impl DailyBaseline {
    pub fn pnl(
        &self,
        equity: Dec,
        exchange_ms: i64,
        binding: &Binding,
        venue: Venue,
    ) -> Result<Dec, AccountError> {
        if self.venue != venue {
            return Err(error("Daily baseline venue binding mismatch"));
        }
        if &self.binding != binding {
            return Err(error("Daily baseline account/network binding mismatch"));
        }
        if self.utc_day != exchange_ms.div_euclid(86_400_000) {
            return Err(error("Daily baseline must cover the snapshot UTC day"));
        }
        if self.transfers_through_ms != exchange_ms {
            return Err(error(
                "Net transfers must cover exactly the exchange snapshot timestamp",
            ));
        }
        check_bounded(self.opening_equity, "opening equity", false)?;
        if self.opening_equity.compare(&Dec::parse("0")?) == Ordering::Less {
            return Err(error("Opening equity must be nonnegative"));
        }
        check_bounded(self.net_transfers, "net transfers", false)?;
        let context = PyContext::default28();
        Ok(context.sub(
            &context.sub(&equity, &self.opening_equity)?,
            &self.net_transfers,
        )?)
    }
}

pub fn check_bounded(value: Dec, field: &str, positive: bool) -> Result<Dec, AccountError> {
    let (digits, adjusted) = value.digit_bounds();
    if digits > 24 || adjusted.abs() > 24 || (positive && !value.compare(&Dec::parse("0")?).is_gt())
    {
        return Err(AccountError(format!(
            "{field} must be finite, bounded and positive where required"
        )));
    }
    Ok(value)
}

// keep: Cross-margin account value and maintenance from the same venue read as the positions.
#[derive(Debug, Clone)]
pub struct CrossMargin {
    pub account_value: Dec,
    pub maintenance_used: Dec,
}

#[derive(Debug, Clone)]
pub struct AccountSnapshot {
    pub binding: Binding,
    pub venue: Venue,
    pub equity: Dec,
    pub positions: BTreeMap<String, Dec>,
    pub orders: Vec<OpenOrder>,
    pub marks: BTreeMap<String, Dec>,
    pub margins: BTreeMap<String, PositionMargin>,
    pub cross: CrossMargin,
    pub daily_pnl: Option<Dec>,
    pub started: ClockSample,
    pub clock: ClockEvidence,
    pub withdrawable: Dec,
    pub opening_equity: Option<Dec>,
}

impl AccountSnapshot {
    pub fn daily_baseline_block(&self, reduce_only: bool) -> Option<&'static str> {
        (!reduce_only && (self.daily_pnl.is_none() || self.opening_equity.is_none()))
            .then_some("awaiting_daily_baseline")
    }

    pub fn apply_daily_baseline(&mut self, baseline: &DailyBaseline) -> Result<(), AccountError> {
        self.daily_pnl = Some(baseline.pnl(
            self.equity,
            self.clock.exchange_ms,
            &self.binding,
            self.venue,
        )?);
        self.opening_equity = Some(baseline.opening_equity);
        Ok(())
    }

    pub fn has_unidentified_orders(&self) -> bool {
        self.orders
            .iter()
            .any(|order| order.identity.client_id().is_none())
    }

    pub fn check(
        &self,
        binding: &Binding,
        now: ClockSample,
        maximum_seconds: u32,
    ) -> Result<(), AccountError> {
        if &self.binding != binding {
            return Err(error("Account snapshot network/account binding mismatch"));
        }
        self.clock.check(now, maximum_seconds)?;
        if now.unix_micros.div_euclid(86_400_000_000)
            != self.clock.exchange_ms.div_euclid(86_400_000)
        {
            return Err(error(
                "Account snapshot crossed the UTC daily-loss boundary",
            ));
        }
        Ok(())
    }
}
