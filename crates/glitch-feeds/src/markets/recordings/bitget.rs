use std::{
    cmp::Ordering,
    io::{BufRead, Read},
    path::Path,
};

use serde::de::DeserializeOwned;
use serde_json::value::RawValue;

use super::*;

pub(super) const MAX_FRAME: u64 = 256 * 1024;
const MAX_LEVELS: usize = 1_000;
const MAX_TRADES: usize = 512;
const MAX_INPUT: u64 = 4 * 1024 * 1024;
const GAP_RESERVE: usize = 256;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt<'a> {
    pub(super) received_ms: i64,
    #[serde(borrow)]
    pub(super) frame: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Channel<'a> {
    inst_type: &'a str,
    topic: &'a str,
    symbol: &'a str,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    arg: Channel<'a>,
    action: Option<&'a str>,
    event: Option<&'a str>,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Integer {
    Number(i64),
    Text(String),
}

impl Integer {
    fn nonnegative(self) -> Result<i64> {
        let value = match self {
            Self::Number(value) => value,
            Self::Text(value) => value.parse()?,
        };
        if value < 0 {
            return Err("invalid negative Bitget integer".into());
        }
        Ok(value)
    }
}

#[derive(Deserialize)]
struct Depth {
    seq: Integer,
    pseq: Integer,
    ts: Integer,
    b: Vec<[String; 2]>,
    a: Vec<[String; 2]>,
}

#[derive(Deserialize)]
struct Fill {
    i: Integer,
    #[serde(rename = "T")]
    time: Integer,
    #[serde(rename = "S")]
    side: Side,
    p: String,
    v: String,
}

pub(super) struct Session<'a> {
    pub(super) symbol: &'a str,
    pub(super) product: &'static str,
    pub(super) depth: usize,
    sequence: Option<(i64, bool)>,
    bids: Vec<(Dec, Dec)>,
    asks: Vec<(Dec, Dec)>,
}

fn data<T: DeserializeOwned>(message: &Message<'_>) -> Result<T> {
    serde_json::from_str(message.data.ok_or("missing Bitget data")?.get())
        .map_err(|_| "invalid Bitget channel data".into())
}

impl Session<'_> {
    pub(super) fn sequence(&self) -> Option<u64> {
        self.sequence.and_then(|(last, _)| last.try_into().ok())
    }

    pub(super) fn decode(
        &mut self,
        receipt: &Receipt<'_>,
        failure: &mut GapReason,
    ) -> Result<Vec<Record>> {
        let raw = receipt.frame.get();
        if raw == r#""pong""# {
            return Ok(Vec::new());
        }
        let message: Message<'_> =
            serde_json::from_str(raw).map_err(|_| "invalid Bitget message envelope")?;
        if message.arg.symbol != self.symbol || message.arg.inst_type != self.product {
            return Err("Bitget frame belongs to a different instrument or product".into());
        }
        let received_ms = receipt.received_ms;
        match (message.arg.topic, message.event, message.action) {
            ("books" | "publicTrade", Some("subscribe"), None) if message.data.is_none() => {
                Ok(Vec::new())
            }
            ("books", None, Some(action @ ("snapshot" | "update"))) => {
                let [depth]: [Depth; 1] = data(&message)?;
                let seq = depth.seq.nonnegative()?;
                let prev = depth.pseq.nonnegative()?;
                let snapshot = action == "snapshot";
                if snapshot {
                    if self.sequence.is_some() {
                        *failure = GapReason::Sequence;
                        return Err("unexpected Bitget snapshot within a session".into());
                    }
                } else {
                    let linked = self.sequence.is_some_and(|(last, after_snapshot)| {
                        prev > 0
                            && seq > prev
                            && if after_snapshot {
                                (prev..=seq).contains(&last)
                            } else {
                                prev == last
                            }
                    });
                    if !linked {
                        *failure = GapReason::Sequence;
                        return Err("Bitget book sequence gap; a new snapshot is required".into());
                    }
                }
                apply(&mut self.bids, depth.b, Ordering::Greater)?;
                apply(&mut self.asks, depth.a, Ordering::Less)?;
                self.sequence = Some((seq, snapshot));
                Ok(vec![Record {
                    received_ms,
                    venue_ms: Some(depth.ts.nonnegative()?),
                    event: Event::Book {
                        bids: top(&self.bids, self.depth),
                        asks: top(&self.asks, self.depth),
                    },
                }])
            }
            ("publicTrade", None, Some("update")) => {
                let fills: Vec<Fill> = data(&message)?;
                if fills.is_empty() || fills.len() > MAX_TRADES {
                    return Err("invalid Bitget trade batch length".into());
                }
                let mut records = fills
                    .into_iter()
                    .map(|fill| {
                        Ok(Record {
                            received_ms,
                            venue_ms: Some(fill.time.nonnegative()?),
                            event: Event::Trade {
                                id: fill.i.nonnegative()?,
                                side: Some(fill.side),
                                price: fill.p,
                                size: fill.v,
                            },
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                records.sort_by_key(|record| record.venue_ms);
                Ok(records)
            }
            _ => Err("unexpected Bitget public message".into()),
        }
    }
}

fn apply(book: &mut Vec<(Dec, Dec)>, rows: Vec<[String; 2]>, ordering: Ordering) -> Result<()> {
    if rows.len() > MAX_LEVELS {
        return Err("Bitget depth frame exceeds level limit".into());
    }
    let mut previous: Option<Dec> = None;
    for [price, size] in rows {
        let price = recording_price(&price)?;
        // The live v3 feed deletes a level with size "0"; the published spec omits this.
        let size = if size == "0" {
            None
        } else {
            Some(recording_price(&size)?)
        };
        if previous.is_some_and(|last| last.compare(&price) != ordering) {
            return Err("unordered or duplicate Bitget levels".into());
        }
        previous = Some(price);
        match book.binary_search_by(|(level, _)| {
            let result = level.compare(&price);
            if ordering.is_gt() {
                result.reverse()
            } else {
                result
            }
        }) {
            Ok(index) => match size {
                Some(size) => {
                    *book.get_mut(index).ok_or("invalid Bitget level index")? = (price, size)
                }
                None => drop(book.remove(index)),
            },
            Err(index) => {
                if let Some(size) = size {
                    book.insert(index, (price, size));
                }
            }
        }
    }
    if book.len() > MAX_LEVELS {
        return Err("Bitget local book exceeds level limit".into());
    }
    Ok(())
}

fn top(book: &[(Dec, Dec)], depth: usize) -> Vec<WireLevel> {
    book.iter()
        .take(depth)
        .map(|&(price, size)| WireLevel {
            price: super::super::text(price),
            size: super::super::text(size),
        })
        .collect()
}

pub(super) fn session(instrument: &str, depth: usize) -> Session<'_> {
    let (symbol, product) = instrument
        .strip_suffix("-PERP")
        .map_or((instrument, "spot"), |symbol| (symbol, "usdt-futures"));
    Session {
        symbol,
        product,
        depth,
        sequence: None,
        bids: Vec::new(),
        asks: Vec::new(),
    }
}

pub(crate) fn import(
    root: &Path,
    sources: &Sources,
    instrument: &str,
    now: i64,
    mut input: impl BufRead,
) -> Result<usize> {
    if !sources.supports("bitget", instrument) {
        return Err("unknown Bitget recording instrument".into());
    }
    let mut session = session(instrument, sources.recording.depth);
    let mut batch = Vec::new();
    let mut line = Vec::new();
    let mut last_receipt = None;
    let mut last_book_time = None;
    let mut last_trade_time = None;
    let mut remaining = MAX_INPUT;
    let mut count = 0;
    let mut failure = GapReason::Disconnect;
    let result = (|| -> Result<()> {
        loop {
            line.clear();
            let length = input
                .by_ref()
                .take(MAX_FRAME.min(remaining) + 1)
                .read_until(b'\n', &mut line)? as u64;
            if length == 0 {
                return Ok(());
            }
            if length > MAX_FRAME || length > remaining {
                failure = GapReason::Overflow;
                return Err("Bitget input exceeds byte limit".into());
            }
            remaining -= length;
            failure = GapReason::Malformed;
            let receipt: Receipt<'_> =
                serde_json::from_slice(&line).map_err(|_| "invalid Bitget receipt envelope")?;
            if receipt.received_ms < sources.cutoff(now).max(0)
                || receipt.received_ms > now
                || last_receipt.is_some_and(|last| receipt.received_ms < last)
            {
                return Err("invalid Bitget receipt time".into());
            }
            if last_receipt.is_none() {
                write_gap(&mut batch, receipt.received_ms, GapReason::Disconnect)?;
            }
            last_receipt = Some(receipt.received_ms);
            let records = session.decode(&receipt, &mut failure)?;
            let previous_length = batch.len();
            for record in &records {
                record.view(session.depth)?;
                let previous = match record.event {
                    Event::Book { .. } => &mut last_book_time,
                    _ => &mut last_trade_time,
                };
                if record.venue_ms < *previous {
                    return Err("Bitget venue clock moved backwards".into());
                }
                *previous = record.venue_ms;
            }
            for record in &records {
                write_line(&mut batch, record)?;
            }
            if batch.len() + GAP_RESERVE > MAX_BATCH as usize {
                batch.truncate(previous_length);
                failure = GapReason::Overflow;
                return Err("normalized Bitget batch exceeds byte limit".into());
            }
            count += records.len();
            failure = GapReason::Disconnect;
        }
    })();
    if let Some(time) = last_receipt {
        write_gap(&mut batch, time, failure)?;
        append(root, sources, "bitget", instrument, now, batch.as_slice())?;
    }
    result?;
    Ok(count)
}

pub(super) fn write_line(batch: &mut Vec<u8>, record: &Record) -> Result<()> {
    serde_json::to_writer(&mut *batch, record)?;
    batch.push(b'\n');
    Ok(())
}

pub(super) fn write_gap(batch: &mut Vec<u8>, received_ms: i64, reason: GapReason) -> Result<()> {
    write_line(
        batch,
        &Record {
            received_ms,
            venue_ms: None,
            event: Event::Gap { reason },
        },
    )
}

#[cfg(test)]
mod tests;
