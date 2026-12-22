use std::{fmt, str::FromStr};

use bigdecimal::BigDecimal;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarError {
    InvalidThreshold,
    InvalidTrade,
    ReceiptOrder,
}

impl fmt::Display for BarError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidThreshold => "bar threshold must be a positive plain decimal or count",
            Self::InvalidTrade => "trade price and size must be positive",
            Self::ReceiptOrder => "archive events must be ordered by receipt time",
        })
    }
}

impl std::error::Error for BarError {}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Threshold {
    Tick { trades: u64 },
    Volume { size: String },
    Notional { quote: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Limit {
    Tick(u64),
    Volume(BigDecimal),
    Notional(BigDecimal),
}

pub fn positive(raw: &str) -> Result<BigDecimal, BarError> {
    if raw.is_empty()
        || !raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
    {
        return Err(BarError::InvalidThreshold);
    }
    let value = BigDecimal::from_str(raw).map_err(|_| BarError::InvalidThreshold)?;
    if value <= BigDecimal::default() {
        return Err(BarError::InvalidThreshold);
    }
    Ok(value)
}

impl Threshold {
    pub fn validate(&self) -> Result<(), BarError> {
        self.limit().map(|_| ())
    }

    fn limit(&self) -> Result<Limit, BarError> {
        match self {
            Self::Tick { trades: 0 } => Err(BarError::InvalidThreshold),
            Self::Tick { trades } => Ok(Limit::Tick(*trades)),
            Self::Volume { size } => positive(size).map(Limit::Volume),
            Self::Notional { quote } => positive(quote).map(Limit::Notional),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trade {
    pub source_ms: u64,
    pub received_ms: u64,
    pub price: BigDecimal,
    pub size: BigDecimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Trade(Trade),
    Gap { received_ms: u64 },
}

impl Event {
    pub const fn received_ms(&self) -> u64 {
        match self {
            Self::Trade(trade) => trade.received_ms,
            Self::Gap { received_ms } => *received_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Complete,
    Interrupted,
    Open,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bar {
    pub status: Status,
    pub min_source_ms: u64,
    pub max_source_ms: u64,
    pub end_received_ms: u64,
    pub open: BigDecimal,
    pub high: BigDecimal,
    pub low: BigDecimal,
    pub close: BigDecimal,
    pub volume: BigDecimal,
    pub notional: BigDecimal,
    pub trades: u64,
}

impl Bar {
    fn start(trade: &Trade) -> Self {
        Self {
            status: Status::Open,
            min_source_ms: trade.source_ms,
            max_source_ms: trade.source_ms,
            end_received_ms: trade.received_ms,
            open: trade.price.clone(),
            high: trade.price.clone(),
            low: trade.price.clone(),
            close: trade.price.clone(),
            volume: trade.size.clone(),
            notional: &trade.price * &trade.size,
            trades: 1,
        }
    }

    fn add(&mut self, trade: &Trade) {
        self.min_source_ms = self.min_source_ms.min(trade.source_ms);
        self.max_source_ms = self.max_source_ms.max(trade.source_ms);
        self.end_received_ms = trade.received_ms;
        self.high = self.high.clone().max(trade.price.clone());
        self.low = self.low.clone().min(trade.price.clone());
        self.close = trade.price.clone();
        self.volume += &trade.size;
        self.notional += &trade.price * &trade.size;
        self.trades += 1;
    }

    fn reached(&self, limit: &Limit) -> bool {
        match limit {
            Limit::Tick(count) => self.trades >= *count,
            Limit::Volume(size) => &self.volume >= size,
            Limit::Notional(quote) => &self.notional >= quote,
        }
    }

    fn end(mut self, status: Status) -> Self {
        self.status = status;
        self
    }
}

pub fn build(
    threshold: &Threshold,
    events: &[Event],
    cutoff_ms: u64,
) -> Result<Vec<Bar>, BarError> {
    let limit = threshold.limit()?;
    let zero = BigDecimal::default();
    let mut bars = Vec::new();
    let mut open: Option<Bar> = None;
    let mut received_ms = 0;
    for event in events {
        if event.received_ms() < received_ms {
            return Err(BarError::ReceiptOrder);
        }
        received_ms = event.received_ms();
        if received_ms > cutoff_ms {
            break;
        }
        match event {
            Event::Gap { .. } => bars.extend(open.take().map(|bar| bar.end(Status::Interrupted))),
            Event::Trade(trade) => {
                if trade.price <= zero || trade.size <= zero {
                    return Err(BarError::InvalidTrade);
                }
                let bar = match open.take() {
                    Some(mut bar) => {
                        bar.add(trade);
                        bar
                    }
                    None => Bar::start(trade),
                };
                // keep: trades are never split, so the trade reaching the threshold closes the bar and may overshoot it.
                if bar.reached(&limit) {
                    bars.push(bar.end(Status::Complete));
                } else {
                    open = Some(bar);
                }
            }
        }
    }
    bars.extend(open);
    Ok(bars)
}
