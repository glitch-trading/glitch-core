use std::{cmp::Ordering, collections::BTreeMap};

use glitch_num::Dec;
use serde::Deserialize;

const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const MAX_LEVELS: usize = 10_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Market {
    Spot,
    UsdM,
}

impl Market {
    fn snapshot_limit(self) -> usize {
        match self {
            Self::Spot => 5000,
            Self::UsdM => 1000,
        }
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Gap {
    #[error("invalid depth message or book")]
    Malformed,
    #[error("depth stream needs a fresh snapshot")]
    Sequence,
    #[error("depth timestamp moved backwards")]
    Clock,
    #[error("depth memory limit exceeded")]
    Overflow,
    #[error("snapshot boundary can no longer establish requested depth")]
    SnapshotBoundary,
}

#[derive(Clone, Copy)]
struct Price(Dec);

impl PartialEq for Price {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Price {}
impl PartialOrd for Price {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Price {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.compare(&other.0)
    }
}

type Side = BTreeMap<Price, Dec>;
type Rows = Vec<[String; 2]>;

#[derive(Deserialize)]
struct Snapshot {
    #[serde(rename = "lastUpdateId")]
    last: u64,
    bids: Rows,
    asks: Rows,
}

#[derive(Deserialize)]
struct Delta {
    #[serde(rename = "e")]
    event: String,
    #[serde(rename = "s")]
    symbol: String,
    #[serde(rename = "E")]
    venue_ms: u64,
    #[serde(rename = "U")]
    first: u64,
    #[serde(rename = "u")]
    last: u64,
    #[serde(rename = "pu")]
    previous: Option<u64>,
    #[serde(rename = "b")]
    bids: Rows,
    #[serde(rename = "a")]
    asks: Rows,
}

#[derive(Debug)]
pub struct Book {
    pub received_ms: u64,
    pub venue_ms: u64,
    pub bids: Vec<(Dec, Dec)>,
    pub asks: Vec<(Dec, Dec)>,
}

pub struct Depth {
    market: Market,
    symbol: String,
    depth: usize,
    state: Option<State>,
}

struct State {
    last: u64,
    times: Option<(u64, u64)>,
    bids: Side,
    asks: Side,
    bid_boundary: Option<Price>,
    ask_boundary: Option<Price>,
}

impl Depth {
    pub fn new(market: Market, symbol: &str, depth: usize) -> Result<Self, Gap> {
        let allowed = match market {
            Market::Spot => &[
                "BTCUSDC", "ETHUSDC", "SOLUSDC", "BTCUSDT", "ETHUSDT", "SOLUSDT",
            ][..],
            Market::UsdM => super::USD_M_SYMBOLS,
        };
        if !allowed.contains(&symbol) || !(1..=100).contains(&depth) {
            return Err(Gap::Malformed);
        }
        Ok(Self {
            market,
            symbol: symbol.into(),
            depth,
            state: None,
        })
    }

    pub fn snapshot(&mut self, snapshot: &[u8], first_buffered: &[u8]) -> Result<(), Gap> {
        self.state = None;
        let first = self.delta(first_buffered)?;
        let snapshot: Snapshot = decode(snapshot)?;
        if snapshot.last < first.first {
            return Err(Gap::Sequence);
        }
        let limit = self.market.snapshot_limit();
        let bids = snapshot_side(snapshot.bids, limit)?;
        let asks = snapshot_side(snapshot.asks, limit)?;
        validate_book(&bids, &asks)?;
        self.state = Some(State {
            last: snapshot.last,
            times: None,
            bid_boundary: bids
                .first_key_value()
                .filter(|_| bids.len() == limit)
                .map(|(p, _)| *p),
            ask_boundary: asks
                .last_key_value()
                .filter(|_| asks.len() == limit)
                .map(|(p, _)| *p),
            bids,
            asks,
        });
        Ok(())
    }

    pub fn sequence(&self) -> Option<u64> {
        self.state.as_ref().map(|state| state.last)
    }

    pub fn ready(&self) -> bool {
        self.state.is_some()
    }

    pub fn apply(&mut self, payload: &[u8], received_ms: u64) -> Result<Option<Book>, Gap> {
        let mut state = self.state.take().ok_or(Gap::Sequence)?;
        let delta = self.delta(payload)?;
        let initial_future = self.market == Market::UsdM && state.times.is_none();
        if (initial_future && delta.last < state.last)
            || (self.market == Market::Spot && delta.last <= state.last)
        {
            self.state = Some(state);
            return Ok(None);
        }
        let continuous = match self.market {
            Market::Spot => delta.first <= state.last.saturating_add(1),
            Market::UsdM if initial_future => delta.first <= state.last,
            Market::UsdM => delta.previous == Some(state.last) && delta.last > state.last,
        };
        if !continuous {
            return Err(Gap::Sequence);
        }
        if state
            .times
            .is_some_and(|(receipt, venue)| received_ms < receipt || delta.venue_ms < venue)
        {
            return Err(Gap::Clock);
        }
        update(&mut state.bids, delta.bids, false)?;
        update(&mut state.asks, delta.asks, false)?;
        validate_book(&state.bids, &state.asks)?;

        let bids = state.bids.iter().rev().take(self.depth);
        let asks = state.asks.iter().take(self.depth);
        if state.bid_boundary.is_some_and(|edge| {
            bids.clone()
                .nth(self.depth - 1)
                .is_none_or(|(p, _)| *p < edge)
        }) || state.ask_boundary.is_some_and(|edge| {
            asks.clone()
                .nth(self.depth - 1)
                .is_none_or(|(p, _)| *p > edge)
        }) {
            return Err(Gap::SnapshotBoundary);
        }
        let book = Book {
            received_ms,
            venue_ms: delta.venue_ms,
            bids: bids.map(|(price, size)| (price.0, *size)).collect(),
            asks: asks.map(|(price, size)| (price.0, *size)).collect(),
        };
        state.last = delta.last;
        state.times = Some((received_ms, delta.venue_ms));
        self.state = Some(state);
        Ok(Some(book))
    }

    fn delta(&self, payload: &[u8]) -> Result<Delta, Gap> {
        let delta: Delta = decode(payload)?;
        if delta.event != "depthUpdate"
            || delta.symbol != self.symbol
            || delta.venue_ms == 0
            || delta.first > delta.last
            || (self.market == Market::UsdM) != delta.previous.is_some()
        {
            return Err(Gap::Malformed);
        }
        Ok(delta)
    }
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, Gap> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(Gap::Overflow);
    }
    serde_json::from_slice(bytes).map_err(|_| Gap::Malformed)
}

fn snapshot_side(rows: Rows, limit: usize) -> Result<Side, Gap> {
    if rows.len() > limit {
        return Err(Gap::Malformed);
    }
    let mut side = Side::new();
    update(&mut side, rows, true)?;
    Ok(side)
}

fn decimal(raw: &str) -> Result<Dec, Gap> {
    let (whole, fraction) = raw.split_once('.').unwrap_or((raw, ""));
    if !(1..=18).contains(&whole.len())
        || fraction.len() > 18
        || raw.ends_with('.')
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return Err(Gap::Malformed);
    }
    Dec::parse(raw).map_err(|_| Gap::Malformed)
}

fn update(side: &mut Side, rows: Rows, snapshot: bool) -> Result<(), Gap> {
    let zero = Dec::parse("0").map_err(|_| Gap::Malformed)?;
    for [price, size] in rows {
        let price = Price(decimal(&price)?);
        let size = decimal(&size)?;
        if price == Price(zero) {
            return Err(Gap::Malformed);
        }
        if size.compare(&zero).is_eq() {
            if snapshot {
                return Err(Gap::Malformed);
            }
            side.remove(&price);
        } else {
            if side.insert(price, size).is_some() && snapshot {
                return Err(Gap::Malformed);
            }
            if side.len() > MAX_LEVELS {
                return Err(Gap::Overflow);
            }
        }
    }
    Ok(())
}

fn validate_book(bids: &Side, asks: &Side) -> Result<(), Gap> {
    if let Some(((bid, _), (ask, _))) = bids.last_key_value().zip(asks.first_key_value())
        && bid < ask
    {
        return Ok(());
    }
    Err(Gap::Malformed)
}

#[cfg(test)]
#[path = "depth_test.rs"]
mod tests;
