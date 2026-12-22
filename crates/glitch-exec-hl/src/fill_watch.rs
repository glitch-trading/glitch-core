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
pub struct FillWatch {
    since_ms: i64,
    seen: BTreeMap<(u64, u64), Fill>,
}

impl FillWatch {
    pub fn new(since_ms: i64) -> Self {
        Self {
            since_ms,
            seen: BTreeMap::new(),
        }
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
