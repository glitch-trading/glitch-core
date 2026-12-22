use std::{collections::BTreeMap, fmt};

use glitch_journal::Journal;
use glitch_num::Dec;
use glitch_risk::account::Side;
use serde::Deserialize;
#[derive(Clone, Debug)]
pub struct Fill {
    pub trade_id: u64,
    pub order_id: u64,
    pub coin: String,
    pub side: Side,
    pub price: Dec,
    pub size: Dec,
    pub time_ms: i64,
}

impl Fill {
    fn same_as(&self, other: &Self) -> bool {
        self.coin == other.coin
            && self.side == other.side
            && self.price.compare(&other.price).is_eq()
            && self.size.compare(&other.size).is_eq()
            && self.time_ms == other.time_ms
    }
}

#[derive(Debug)]
pub enum FillWatchError {
    Malformed,
    Journal(glitch_journal::Error),
    Mismatch,
    NoBaseline,
    StaleSnapshot,
}

impl From<glitch_journal::Error> for FillWatchError {
    fn from(error: glitch_journal::Error) -> Self {
        Self::Journal(error)
    }
}

impl fmt::Display for FillWatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Malformed => "venue fill list is malformed",
            Self::Journal(_) => "journal refused the fill check; inspect journal state",
            Self::Mismatch => "account stream and venue fills disagree; account halted",
            Self::NoBaseline => "position check needs a baseline venue position snapshot",
            Self::StaleSnapshot => "venue position snapshot predates the baseline",
        })
    }
}

impl std::error::Error for FillWatchError {}
pub fn parse_fills(body: &[u8]) -> Result<Vec<Fill>, FillWatchError> {
    #[derive(Deserialize)]
    struct Raw {
        coin: String,
        px: String,
        sz: String,
        side: String,
        time: i64,
        oid: u64,
        tid: u64,
    }
    let raw: Vec<Raw> = serde_json::from_slice(body).map_err(|_| FillWatchError::Malformed)?;
    let zero = Dec::parse("0").map_err(|_| FillWatchError::Malformed)?;
    raw.into_iter()
        .map(|fill| {
            let side = match fill.side.as_str() {
                "B" => Side::Buy,
                "A" => Side::Sell,
                _ => return Err(FillWatchError::Malformed),
            };
            let positive = |text: &str| {
                Dec::parse(text)
                    .ok()
                    .filter(|value| value.compare(&zero).is_gt())
                    .ok_or(FillWatchError::Malformed)
            };
            if fill.coin.is_empty() || fill.time < 0 {
                return Err(FillWatchError::Malformed);
            }
            Ok(Fill {
                trade_id: fill.tid,
                order_id: fill.oid,
                price: positive(&fill.px)?,
                size: positive(&fill.sz)?,
                coin: fill.coin,
                side,
                time_ms: fill.time,
            })
        })
        .collect()
}
#[derive(Clone, Debug)]
pub struct Positions {
    pub time_ms: i64,
    pub sizes: BTreeMap<String, Dec>,
}

pub fn parse_positions(body: &[u8]) -> Result<Positions, FillWatchError> {
    #[derive(Deserialize)]
    struct Raw {
        time: i64,
        #[serde(rename = "assetPositions")]
        asset_positions: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        #[serde(rename = "type")]
        mode: String,
        position: Position,
    }
    #[derive(Deserialize)]
    struct Position {
        coin: String,
        szi: String,
    }
    let raw: Raw = serde_json::from_slice(body).map_err(|_| FillWatchError::Malformed)?;
    if raw.time < 0 {
        return Err(FillWatchError::Malformed);
    }
    let mut sizes = BTreeMap::new();
    for entry in raw.asset_positions {
        let size = Dec::parse(&entry.position.szi).map_err(|_| FillWatchError::Malformed)?;
        if entry.mode != "oneWay"
            || entry.position.coin.is_empty()
            || sizes.insert(entry.position.coin, size).is_some()
        {
            return Err(FillWatchError::Malformed);
        }
    }
    Ok(Positions {
        time_ms: raw.time,
        sizes,
    })
}

pub struct FillWatch {
    since_ms: i64,
    seen: BTreeMap<(u64, u64), Fill>,
    baseline: Option<Positions>,
}

impl FillWatch {
    pub fn new(since_ms: i64) -> Self {
        Self {
            since_ms,
            seen: BTreeMap::new(),
            baseline: None,
        }
    }

    // keep: Fills at or before the baseline time are taken as already included in it.
    pub fn with_baseline(baseline: Positions) -> Result<Self, FillWatchError> {
        let since_ms = baseline
            .time_ms
            .checked_add(1)
            .ok_or(FillWatchError::Malformed)?;
        Ok(Self {
            since_ms,
            seen: BTreeMap::new(),
            baseline: Some(baseline),
        })
    }

    pub fn record(&mut self, journal: &mut Journal, fill: Fill) -> Result<(), FillWatchError> {
        require_running(journal)?;
        let key = (fill.trade_id, fill.order_id);
        match self.seen.get(&key) {
            Some(known) if !known.same_as(&fill) => halt(
                journal,
                "account stream repeated a fill with different details",
            ),
            Some(_) => Ok(()),
            None => {
                self.seen.insert(key, fill);
                Ok(())
            }
        }
    }

    pub fn check_snapshot(
        &self,
        journal: &mut Journal,
        snapshot: &[Fill],
    ) -> Result<(), FillWatchError> {
        require_running(journal)?;
        // keep: Only snapshot fills unseen on the stream halt; a lagging or truncated snapshot may omit stream fills.
        for fill in snapshot.iter().filter(|fill| fill.time_ms >= self.since_ms) {
            match self.seen.get(&(fill.trade_id, fill.order_id)) {
                None => return halt(journal, "venue fill is missing from the account stream"),
                Some(known) if !known.same_as(fill) => {
                    return halt(journal, "venue fill differs from the account stream");
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    // keep: A venue position must equal baseline plus streamed fills at a fill-time boundary within lag_ms.
    pub fn check_positions(
        &self,
        journal: &mut Journal,
        snapshot: &Positions,
        lag_ms: u32,
    ) -> Result<(), FillWatchError> {
        require_running(journal)?;
        let baseline = self.baseline.as_ref().ok_or(FillWatchError::NoBaseline)?;
        if snapshot.time_ms < baseline.time_ms {
            return Err(FillWatchError::StaleSnapshot);
        }
        let earliest = (snapshot.time_ms - i64::from(lag_ms)).max(baseline.time_ms);
        let zero = Dec::parse("0").map_err(|_| FillWatchError::Malformed)?;
        let coins: std::collections::BTreeSet<&String> = baseline
            .sizes
            .keys()
            .chain(snapshot.sizes.keys())
            .chain(self.seen.values().map(|fill| &fill.coin))
            .collect();
        for coin in coins {
            let mut deltas: BTreeMap<i64, Dec> = BTreeMap::new();
            for fill in self.seen.values().filter(|fill| {
                &fill.coin == coin
                    && fill.time_ms >= self.since_ms
                    && fill.time_ms <= snapshot.time_ms
            }) {
                let signed = match fill.side {
                    Side::Buy => fill.size,
                    Side::Sell => zero
                        .checked_sub(&fill.size)
                        .map_err(|_| FillWatchError::Malformed)?,
                };
                let total = deltas.entry(fill.time_ms).or_insert(zero);
                *total = total
                    .checked_add(&signed)
                    .map_err(|_| FillWatchError::Malformed)?;
            }
            // keep: Same-millisecond fills have no reliable order, so only whole-millisecond boundaries are candidates.
            let mut position = *baseline.sizes.get(coin).unwrap_or(&zero);
            let mut candidates = Vec::new();
            for (time_ms, delta) in deltas {
                if time_ms > earliest {
                    candidates.push(position);
                }
                position = position
                    .checked_add(&delta)
                    .map_err(|_| FillWatchError::Malformed)?;
            }
            candidates.push(position);
            let venue = snapshot.sizes.get(coin).unwrap_or(&zero);
            if !candidates
                .iter()
                .any(|expected| expected.compare(venue).is_eq())
            {
                return halt(journal, "venue position differs from the account stream");
            }
        }
        Ok(())
    }
}

fn require_running(journal: &Journal) -> Result<(), FillWatchError> {
    if journal.halt_reason()?.is_some() {
        return Err(FillWatchError::Journal(glitch_journal::Error::Halted));
    }
    Ok(())
}

fn halt(journal: &mut Journal, reason: &str) -> Result<(), FillWatchError> {
    journal.halt(reason)?;
    Err(FillWatchError::Mismatch)
}
