use std::{cmp::Ordering, collections::BTreeMap, io::Read, path::Path};

use glitch_num::Dec;
use serde::Deserialize;

use super::{
    Event, GapReason, MAX_BATCH, Record, Result, Side, Sources, WireLevel, append, recording_price,
};
use crate::markets::{
    bounded_decimal,
    live::{SourceTime, source_time},
};

const MAX_CAPTURE_BYTES: u64 = 8 * 1024 * 1024;
pub(super) const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
const MAX_LEVELS_PER_SIDE: usize = 32_768;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Captured {
    received_ms: i64,
    observation: Observation,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Observation {
    Frame { payload: String },
    Disconnect,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Message {
    Snapshot {
        product_id: String,
        bids: Vec<(String, String)>,
        asks: Vec<(String, String)>,
    },
    L2update {
        product_id: String,
        time: String,
        changes: Vec<(Side, String, String)>,
    },
    Match {
        product_id: String,
        time: String,
        trade_id: i64,
        side: Side,
        price: String,
        size: String,
    },
    LastMatch {
        product_id: String,
        trade_id: i64,
    },
    Error,
    #[serde(other)]
    Other,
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

type Levels = BTreeMap<Price, WireLevel>;
pub(super) type Gap = std::result::Result<Option<(Option<i64>, Event)>, GapReason>;

#[derive(Default)]
pub(super) struct State {
    book: Option<(Levels, Levels)>,
    book_time: Option<SourceTime>,
    last_trade: Option<i64>,
    trade_time: Option<SourceTime>,
}

fn snapshot(rows: Vec<(String, String)>) -> std::result::Result<Levels, GapReason> {
    if rows.len() > MAX_LEVELS_PER_SIDE {
        return Err(GapReason::Overflow);
    }
    let mut levels = Levels::new();
    for (price, size) in rows {
        let key = Price(recording_price(&price).map_err(|_| GapReason::Malformed)?);
        recording_price(&size).map_err(|_| GapReason::Malformed)?;
        if levels.insert(key, WireLevel { price, size }).is_some() {
            return Err(GapReason::Malformed);
        }
    }
    Ok(levels)
}

fn book_event(bids: &Levels, asks: &Levels, depth: usize) -> std::result::Result<Event, GapReason> {
    let (Some(bid), Some(ask)) = (bids.last_key_value(), asks.first_key_value()) else {
        return Err(GapReason::Malformed);
    };
    if bid.0 >= ask.0 {
        return Err(GapReason::Malformed);
    }
    Ok(Event::Book {
        bids: bids.values().rev().take(depth).cloned().collect(),
        asks: asks.values().take(depth).cloned().collect(),
    })
}

fn venue_time(
    raw: &str,
    previous: Option<SourceTime>,
    receipt: i64,
) -> std::result::Result<SourceTime, GapReason> {
    let time = source_time(raw).map_err(|_| GapReason::Malformed)?;
    if time.millis < 0 || time.millis > receipt || previous.is_some_and(|last| time < last) {
        return Err(GapReason::Malformed);
    }
    Ok(time)
}

impl State {
    pub(super) fn frame(
        &mut self,
        instrument: &str,
        depth: usize,
        received: i64,
        payload: &str,
    ) -> Gap {
        if payload.len() > MAX_FRAME_BYTES {
            return Err(GapReason::Overflow);
        }
        let message = serde_json::from_str(payload).map_err(|_| GapReason::Malformed)?;
        let product = match &message {
            Message::Snapshot { product_id, .. }
            | Message::L2update { product_id, .. }
            | Message::Match { product_id, .. }
            | Message::LastMatch { product_id, .. } => product_id,
            Message::Error => return Err(GapReason::Malformed),
            Message::Other => return Ok(None),
        };
        if product != instrument {
            return Err(GapReason::Malformed);
        }
        match message {
            Message::Snapshot { bids, asks, .. } => {
                if self.book.is_some() {
                    return Err(GapReason::Sequence);
                }
                let bids = snapshot(bids)?;
                let asks = snapshot(asks)?;
                let event = book_event(&bids, &asks, depth)?;
                self.book = Some((bids, asks));
                Ok(Some((None, event)))
            }
            Message::L2update { time, changes, .. } => {
                let (bids, asks) = self.book.as_mut().ok_or(GapReason::Sequence)?;
                let time = venue_time(&time, self.book_time, received)?;
                let zero = Dec::parse("0").map_err(|_| GapReason::Malformed)?;
                for (side, price, size) in changes {
                    let key = Price(recording_price(&price).map_err(|_| GapReason::Malformed)?);
                    let amount = bounded_decimal(&size, 18, 18)
                        .filter(|value| !value.compare(&zero).is_lt())
                        .ok_or(GapReason::Malformed)?;
                    let levels = match side {
                        Side::Buy => &mut *bids,
                        Side::Sell => &mut *asks,
                    };
                    if amount.compare(&zero).is_eq() {
                        levels.remove(&key);
                    } else {
                        levels.insert(key, WireLevel { price, size });
                        if levels.len() > MAX_LEVELS_PER_SIDE {
                            return Err(GapReason::Overflow);
                        }
                    }
                }
                let event = book_event(bids, asks, depth)?;
                self.book_time = Some(time);
                Ok(Some((Some(time.millis), event)))
            }
            Message::LastMatch { trade_id, .. } => {
                if trade_id <= 0 || self.last_trade.is_some() {
                    return Err(GapReason::Malformed);
                }
                self.last_trade = Some(trade_id);
                Ok(None)
            }
            Message::Match {
                time,
                trade_id,
                side,
                price,
                size,
                ..
            } => {
                if trade_id <= 0 {
                    return Err(GapReason::Malformed);
                }
                if self
                    .last_trade
                    .is_some_and(|last| last.checked_add(1) != Some(trade_id))
                {
                    return Err(GapReason::Sequence);
                }
                let time = venue_time(&time, self.trade_time, received)?;
                recording_price(&price).map_err(|_| GapReason::Malformed)?;
                recording_price(&size).map_err(|_| GapReason::Malformed)?;
                self.last_trade = Some(trade_id);
                self.trade_time = Some(time);
                let side = match side {
                    Side::Buy => Side::Sell,
                    Side::Sell => Side::Buy,
                };
                Ok(Some((
                    Some(time.millis),
                    Event::Trade {
                        id: trade_id,
                        side: Some(side),
                        price,
                        size,
                    },
                )))
            }
            Message::Error | Message::Other => Ok(None),
        }
    }
}

fn line(batch: &mut Vec<u8>, received_ms: i64, venue_ms: Option<i64>, event: Event) -> Result<()> {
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

pub(crate) fn import(
    root: &Path,
    sources: &Sources,
    instrument: &str,
    now: i64,
    input: impl Read,
) -> Result<usize> {
    if !sources.supports("coinbase", instrument) {
        return Err("unknown Coinbase recording instrument".into());
    }
    let mut capture = Vec::new();
    input
        .take(MAX_CAPTURE_BYTES + 1)
        .read_to_end(&mut capture)?;
    if capture.is_empty() || capture.len() as u64 > MAX_CAPTURE_BYTES {
        return Err("invalid Coinbase capture size".into());
    }
    let mut state = State::default();
    let mut batch = Vec::new();
    let mut previous_receipt = None;
    for raw in capture
        .strip_suffix(b"\n")
        .unwrap_or(&capture)
        .split(|byte| *byte == b'\n')
    {
        let Captured {
            received_ms,
            observation,
        } = serde_json::from_slice(raw)?;
        if received_ms < sources.cutoff(now).max(0)
            || received_ms > now
            || previous_receipt.is_some_and(|last| received_ms < last)
        {
            return Err("invalid Coinbase capture receipt clock".into());
        }
        if previous_receipt.is_none() {
            line(
                &mut batch,
                received_ms,
                None,
                Event::Gap {
                    reason: GapReason::CaptureBoundary,
                },
            )?;
        }
        previous_receipt = Some(received_ms);
        let result = match observation {
            Observation::Frame { payload } => {
                state.frame(instrument, sources.recording.depth, received_ms, &payload)
            }
            Observation::Disconnect => Err(GapReason::Disconnect),
        };
        match result {
            Ok(Some((venue_ms, event))) => line(&mut batch, received_ms, venue_ms, event)?,
            Ok(None) => {}
            Err(reason) => {
                state = State::default();
                line(&mut batch, received_ms, None, Event::Gap { reason })?;
            }
        }
    }
    append(root, sources, "coinbase", instrument, now, batch.as_slice())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::markets::recordings::replay;

    const NOW: i64 = 1_767_225_601_000;
    const SNAPSHOT: &str = r#"{"type":"snapshot","product_id":"BTC-USD","bids":[["9","1"],["10","2"]],"asks":[["11","3"]]}"#;
    const UPDATE: &str = r#"{"type":"l2update","product_id":"BTC-USD","time":"2026-01-01T00:00:00.250Z","changes":[["buy","10.0","0"]]}"#;
    const BASELINE: &str = r#"{"type":"last_match","product_id":"BTC-USD","trade_id":12}"#;
    const MATCH: &str = r#"{"type":"match","product_id":"BTC-USD","time":"2026-01-01T00:00:00.500Z","trade_id":13,"side":"sell","price":"10.123456789012345678","size":"0.001"}"#;

    fn frame(payload: &str, received_ms: i64) -> String {
        json!({"received_ms": received_ms, "observation": {"kind":"frame", "payload":payload}})
            .to_string()
    }

    fn import_frames(root: &Path, sources: &Sources, frames: &[&str]) -> Result<usize> {
        let input = frames
            .iter()
            .map(|payload| frame(payload, NOW))
            .collect::<Vec<_>>()
            .join("\n");
        import(root, sources, "BTC-USD", NOW, input.as_bytes())
    }

    fn events(root: &Path, sources: &Sources) -> Vec<Value> {
        let (status, page) = replay(root, sources, "coinbase/BTC-USD", "", NOW).unwrap();
        assert_eq!(status, 200);
        page["events"].as_array().unwrap().clone()
    }

    #[test]
    fn imports_snapshot_diff_and_aggressor_side_with_exact_values_and_clocks() {
        let root = tempfile::tempdir().unwrap();
        let mut sources = Sources::load(None).unwrap();
        sources.recording.depth = 1;
        assert_eq!(
            import_frames(root.path(), &sources, &[SNAPSHOT, UPDATE, BASELINE, MATCH]).unwrap(),
            4
        );
        let rows = events(root.path(), &sources);
        assert_eq!(rows[0]["reason"], "capture_boundary");
        assert_eq!(rows[1]["time_basis"], "receipt");
        assert_eq!(rows[1]["bids"][0]["price"], "10");
        assert_eq!(rows[2]["venue_ms"], NOW - 750);
        assert_eq!(rows[2]["time_basis"], "venue");
        assert_eq!(rows[2]["bids"][0]["price"], "9");
        assert_eq!(rows[3]["received_ms"], NOW);
        assert_eq!(rows[3]["side"], "buy");
        assert_eq!(rows[3]["price"], "10.123456789012345678");
    }

    #[test]
    fn gaps_invalidate_books_until_a_new_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let sources = Sources::load(None).unwrap();
        let skipped = MATCH.replace(":13", ":14");
        let crossed = UPDATE.replace(r#""10.0","0""#, r#""12","1""#);
        let invalid = UPDATE.replace(r#""10.0","0""#, r#""10","-1""#);
        import_frames(
            root.path(),
            &sources,
            &[
                SNAPSHOT, BASELINE, &skipped, UPDATE, SNAPSHOT, &crossed, SNAPSHOT, &invalid,
                SNAPSHOT, "{", UPDATE, SNAPSHOT,
            ],
        )
        .unwrap();
        let rows = events(root.path(), &sources);
        let reasons = rows
            .iter()
            .filter_map(|row| row.get("reason").and_then(Value::as_str))
            .collect::<Vec<_>>();
        assert_eq!(
            reasons,
            [
                "capture_boundary",
                "sequence",
                "sequence",
                "malformed",
                "malformed",
                "malformed",
                "sequence"
            ]
        );
        assert_eq!(rows.last().unwrap()["kind"], "book");
    }

    #[test]
    fn rejects_submillisecond_book_regression_until_a_new_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let sources = Sources::load(None).unwrap();
        let later = UPDATE.replace(".250Z", ".250000001Z");
        import_frames(
            root.path(),
            &sources,
            &[SNAPSHOT, &later, UPDATE, UPDATE, SNAPSHOT, UPDATE],
        )
        .unwrap();
        let rows = events(root.path(), &sources);
        assert_eq!(rows[2]["venue_ms"], NOW - 750);
        assert_eq!(rows[3]["reason"], "malformed");
        assert_eq!(rows[4]["reason"], "sequence");
        assert_eq!(rows[5]["kind"], "book");
        assert_eq!(rows[6]["venue_ms"], NOW - 750);
    }

    #[test]
    fn rejects_submillisecond_trade_regression_at_the_next_sequence() {
        let mut state = State::default();
        let later = MATCH.replace(".500Z", ".500000001Z");
        let regressed = MATCH.replace(":13", ":14");
        assert!(matches!(
            state.frame("BTC-USD", 1, NOW, &later),
            Ok(Some(_))
        ));
        assert!(matches!(
            state.frame("BTC-USD", 1, NOW, &regressed),
            Err(GapReason::Malformed)
        ));
    }

    #[test]
    fn rejects_wrong_product_oversize_and_clock_regression() {
        let root = tempfile::tempdir().unwrap();
        let sources = Sources::load(None).unwrap();
        let wrong_product = SNAPSHOT.replace("BTC-USD", "ETH-USD");
        let later_update = UPDATE.replace(".250Z", ".750Z");
        let oversize = " ".repeat(MAX_FRAME_BYTES + 1);
        import_frames(
            root.path(),
            &sources,
            &[&wrong_product, SNAPSHOT, &later_update, UPDATE, &oversize],
        )
        .unwrap();
        let rows = events(root.path(), &sources);
        assert_eq!(rows[1]["reason"], "malformed");
        assert_eq!(rows[3]["venue_ms"], NOW - 250);
        assert_eq!(rows[4]["reason"], "malformed");
        assert_eq!(rows[5]["reason"], "overflow");
    }

    #[test]
    fn disconnect_resets_state_and_invalid_capture_clock_is_atomic() {
        let root = tempfile::tempdir().unwrap();
        let sources = Sources::load(None).unwrap();
        let snapshot = frame(SNAPSHOT, NOW);
        let older = frame(UPDATE, NOW - 1);
        let input = format!("{snapshot}\n{older}");
        assert!(import(root.path(), &sources, "BTC-USD", NOW, input.as_bytes()).is_err());
        assert!(events(root.path(), &sources).is_empty());

        let disconnect = json!({"received_ms":NOW,"observation":{"kind":"disconnect"}});
        let update = frame(UPDATE, NOW);
        let input = format!("{snapshot}\n{disconnect}\n{update}");
        import(root.path(), &sources, "BTC-USD", NOW, input.as_bytes()).unwrap();
        let rows = events(root.path(), &sources);
        assert_eq!(rows[2]["reason"], "disconnect");
        assert_eq!(rows[3]["reason"], "sequence");
    }
}
