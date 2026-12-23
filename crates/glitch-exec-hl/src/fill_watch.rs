use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
};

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
    pub fee: Dec,
    pub fee_token: String,
}

impl Fill {
    fn same_as(&self, other: &Self) -> bool {
        self.coin == other.coin
            && self.side == other.side
            && self.price.compare(&other.price).is_eq()
            && self.size.compare(&other.size).is_eq()
            && self.time_ms == other.time_ms
            && self.fee.compare(&other.fee).is_eq()
            && self.fee_token == other.fee_token
    }
}

#[derive(Debug)]
pub enum FillWatchError {
    Malformed,
    Journal(glitch_journal::Error),
    Mismatch,
    InvalidWindow,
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
            Self::InvalidWindow => "fill watch start and grace must be non-negative",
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
        fee: String,
        #[serde(rename = "feeToken")]
        fee_token: String,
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
            if fill.coin.is_empty() || fill.fee_token.is_empty() || fill.time < 0 {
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
                // keep: Maker rebates make the fee negative.
                fee: Dec::parse(&fill.fee).map_err(|_| FillWatchError::Malformed)?,
                fee_token: fill.fee_token,
            })
        })
        .collect()
}
pub const CHECKED_FILL_CAPACITY: usize = 4_096;

type FillKey = (u64, u64);

pub struct FillWatch {
    since_ms: i64,
    grace_ms: i64,
    seen: BTreeMap<FillKey, Fill>,
    checked: BTreeMap<FillKey, Fill>,
    checked_order: VecDeque<FillKey>,
    unverified_replays: u64,
}

impl FillWatch {
    pub fn open(journal: &Journal, start_ms: i64, grace_ms: i64) -> Result<Self, FillWatchError> {
        if start_ms < 0 || grace_ms < 0 {
            return Err(FillWatchError::InvalidWindow);
        }
        Ok(Self {
            since_ms: journal.fill_watermark()?.unwrap_or(start_ms),
            grace_ms,
            seen: BTreeMap::new(),
            checked: BTreeMap::new(),
            checked_order: VecDeque::new(),
            unverified_replays: 0,
        })
    }
    pub fn since_ms(&self) -> i64 {
        self.since_ms
    }
    pub fn unverified_replays(&self) -> u64 {
        self.unverified_replays
    }
    pub fn record(&mut self, journal: &mut Journal, fill: Fill) -> Result<(), FillWatchError> {
        require_running(journal)?;
        let key = (fill.trade_id, fill.order_id);
        match self.seen.get(&key).or_else(|| self.checked.get(&key)) {
            Some(known) if !known.same_as(&fill) => halt(
                journal,
                "account stream repeated a fill with different details",
            ),
            Some(_) => Ok(()),
            // keep: Callers record the subscription replay to cover downtime; fills before the watermark were checked.
            None if fill.time_ms < self.since_ms => {
                self.unverified_replays = self.unverified_replays.saturating_add(1);
                Ok(())
            }
            None => {
                self.seen.insert(key, fill);
                Ok(())
            }
        }
    }
    pub fn check_snapshot(
        &mut self,
        journal: &mut Journal,
        snapshot: &[Fill],
        now_ms: i64,
    ) -> Result<(), FillWatchError> {
        require_running(journal)?;
        // keep: Callers page `snapshot` to cover since_ms..now_ms; now_ms is the venue clock, or the watermark skips fills.
        let cutoff = now_ms.saturating_sub(self.grace_ms).max(self.since_ms);
        let mut venue = BTreeMap::new();
        for fill in snapshot.iter().filter(|fill| fill.time_ms >= self.since_ms) {
            let key = (fill.trade_id, fill.order_id);
            if venue
                .insert(key, fill)
                .is_some_and(|known| !known.same_as(fill))
            {
                return halt(journal, "venue repeated a fill with different details");
            }
            match self.seen.get(&key) {
                None if fill.time_ms < cutoff => {
                    return halt(journal, "venue fill is missing from the account stream");
                }
                Some(known) if !known.same_as(fill) => {
                    return halt(journal, "venue fill differs from the account stream");
                }
                _ => {}
            }
        }
        if self
            .seen
            .iter()
            .any(|(key, fill)| fill.time_ms < cutoff && !venue.contains_key(key))
        {
            return halt(journal, "account stream fill is missing from venue fills");
        }
        journal.advance_fill_watermark(cutoff)?;
        let (mut confirmed, pending): (Vec<_>, Vec<_>) = std::mem::take(&mut self.seen)
            .into_iter()
            .partition(|(_, fill)| fill.time_ms < cutoff);
        self.seen = pending.into_iter().collect();
        confirmed.sort_by_key(|(_, fill)| fill.time_ms);
        for (key, fill) in confirmed {
            self.checked_order.push_back(key);
            self.checked.insert(key, fill);
        }
        while self.checked_order.len() > CHECKED_FILL_CAPACITY {
            if let Some(oldest) = self.checked_order.pop_front() {
                self.checked.remove(&oldest);
            }
        }
        self.since_ms = cutoff;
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
