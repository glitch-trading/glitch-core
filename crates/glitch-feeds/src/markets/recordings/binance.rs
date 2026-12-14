use std::{io::Read, path::Path};

use glitch_collect::binance::{
    USD_M_SYMBOLS,
    depth::{Depth, Gap, Market},
};
use serde::Deserialize;

use super::{
    Event, GapReason, MAX_BATCH, Record, Side, Sources, WireLevel, append, recording_price,
};
use crate::{Result, markets::text};

pub(super) fn native(instrument: &str) -> &str {
    instrument.strip_suffix("-SPOT").unwrap_or(instrument)
}

const MAX_CAPTURE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_PAYLOAD_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Captured {
    received_ms: i64,
    observation: Observation,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Observation {
    Start { snapshot: String },
    Depth { payload: String },
    Trade { payload: String },
    Disconnect,
}

#[derive(Deserialize)]
struct Trade {
    #[serde(rename = "e")]
    event: String,
    #[serde(rename = "s")]
    symbol: String,
    #[serde(rename = "t")]
    spot_id: Option<i64>,
    #[serde(rename = "a")]
    aggregate_id: Option<i64>,
    #[serde(rename = "T")]
    time: i64,
    #[serde(rename = "p")]
    price: String,
    #[serde(rename = "q")]
    size: String,
    #[serde(rename = "m")]
    buyer_is_maker: bool,
}

impl From<Gap> for GapReason {
    fn from(gap: Gap) -> Self {
        match gap {
            Gap::Malformed | Gap::Clock => Self::Malformed,
            Gap::Sequence | Gap::SnapshotBoundary => Self::Sequence,
            Gap::Overflow => Self::Overflow,
        }
    }
}

pub(super) type Update = std::result::Result<Option<(i64, Event)>, GapReason>;

#[derive(Default)]
pub(super) struct Segment {
    pub(super) snapshot: Option<Vec<u8>>,
    last_trade: Option<(i64, i64)>,
}

impl Segment {
    pub(super) fn trade(&mut self, market: Market, instrument: &str, payload: &str) -> Update {
        let trade: Trade = serde_json::from_str(payload).map_err(|_| GapReason::Malformed)?;
        let id = match (
            market,
            trade.event.as_str(),
            trade.spot_id,
            trade.aggregate_id,
        ) {
            (Market::Spot, "trade", Some(id), None)
            | (Market::UsdM, "aggTrade", None, Some(id))
                if id >= 0 =>
            {
                id
            }
            _ => return Err(GapReason::Malformed),
        };
        if trade.symbol != instrument || trade.time <= 0 {
            return Err(GapReason::Malformed);
        }
        recording_price(&trade.price).map_err(|_| GapReason::Malformed)?;
        recording_price(&trade.size).map_err(|_| GapReason::Malformed)?;
        if self
            .last_trade
            .is_some_and(|(last_id, last_time)| id <= last_id || trade.time < last_time)
        {
            return Err(GapReason::Sequence);
        }
        self.last_trade = Some((id, trade.time));
        Ok(Some((
            trade.time,
            Event::Trade {
                id,
                side: Some(if trade.buyer_is_maker {
                    Side::Sell
                } else {
                    Side::Buy
                }),
                price: trade.price,
                size: trade.size,
            },
        )))
    }

    pub(super) fn depth(&mut self, depth: &mut Depth, received_ms: u64, payload: &str) -> Update {
        if let Some(snapshot) = self.snapshot.take() {
            depth.snapshot(&snapshot, payload.as_bytes())?;
        }
        let Some(book) = depth.apply(payload.as_bytes(), received_ms)? else {
            return Ok(None);
        };
        let time = i64::try_from(book.venue_ms).map_err(|_| GapReason::Malformed)?;
        let rows = |levels: Vec<_>| {
            levels
                .into_iter()
                .map(|(price, size)| WireLevel {
                    price: text(price),
                    size: text(size),
                })
                .collect()
        };
        Ok(Some((
            time,
            Event::Book {
                bids: rows(book.bids),
                asks: rows(book.asks),
            },
        )))
    }
}

pub(crate) fn import(
    root: &Path,
    sources: &Sources,
    instrument: &str,
    now: i64,
    input: impl Read,
) -> Result<usize> {
    let venue = "binance";
    if !sources.supports(venue, instrument) {
        return Err("unknown Binance recording instrument".into());
    }
    let market = if USD_M_SYMBOLS.contains(&instrument) {
        Market::UsdM
    } else {
        Market::Spot
    };
    let mut depth = Depth::new(market, native(instrument), sources.recording.depth)?;
    let mut segment = None;
    let mut capture = Vec::new();
    input
        .take(MAX_CAPTURE_BYTES + 1)
        .read_to_end(&mut capture)?;
    if capture.is_empty() || capture.len() as u64 > MAX_CAPTURE_BYTES {
        return Err("invalid Binance capture size".into());
    }

    let mut batch = Vec::new();
    let mut previous_receipt = sources.cutoff(now).max(0);
    for raw in capture
        .strip_suffix(b"\n")
        .unwrap_or(&capture)
        .split(|byte| *byte == b'\n')
    {
        let Captured {
            received_ms,
            observation,
        } = serde_json::from_slice(raw)?;
        if received_ms < previous_receipt || received_ms > now {
            return Err("invalid Binance capture receipt clock".into());
        }
        previous_receipt = received_ms;
        let result = match observation {
            Observation::Start { snapshot } if snapshot.len() <= MAX_PAYLOAD_BYTES => {
                segment = Some(Segment {
                    snapshot: Some(snapshot.into_bytes()),
                    last_trade: None,
                });
                append_record(
                    &mut batch,
                    received_ms,
                    None,
                    Event::Gap {
                        reason: GapReason::CaptureBoundary,
                    },
                )?;
                continue;
            }
            Observation::Disconnect => Err(GapReason::Disconnect),
            Observation::Start { .. } => Err(GapReason::Overflow),
            Observation::Depth { payload } | Observation::Trade { payload }
                if payload.len() > MAX_PAYLOAD_BYTES =>
            {
                Err(GapReason::Overflow)
            }
            Observation::Depth { payload } => segment
                .as_mut()
                .ok_or(GapReason::Sequence)
                .and_then(|state| state.depth(&mut depth, received_ms as u64, &payload)),
            Observation::Trade { payload } => segment
                .as_mut()
                .ok_or(GapReason::Sequence)
                .and_then(|state| state.trade(market, native(instrument), &payload)),
        };
        match result {
            Ok(Some((venue_ms, event))) => {
                append_record(&mut batch, received_ms, Some(venue_ms), event)?
            }
            Ok(None) => {}
            Err(reason) => {
                segment = None;
                append_record(&mut batch, received_ms, None, Event::Gap { reason })?;
            }
        }
    }
    append(root, sources, venue, instrument, now, batch.as_slice())
}

fn append_record(
    batch: &mut Vec<u8>,
    received_ms: i64,
    venue_ms: Option<i64>,
    event: Event,
) -> Result<()> {
    serde_json::to_writer(
        &mut *batch,
        &Record {
            received_ms,
            venue_ms,
            event,
        },
    )?;
    batch.push(b'\n');
    if batch.len() as u64 > MAX_BATCH {
        return Err("normalized capture exceeds recording batch limit".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
