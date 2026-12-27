use std::{collections::BTreeMap, fmt};

use glitch_journal::Journal;
use glitch_num::Dec;
use glitch_risk::account::Side;
use serde::{Deserialize, Serialize};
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

    fn stored_key(&self) -> String {
        format!("{}:{}", self.trade_id, self.order_id)
    }

    fn stored(&self) -> Result<(String, String), FillWatchError> {
        let detail = serde_json::to_string(&StoredFill {
            coin: self.coin.clone(),
            side: side_code(self.side).into(),
            px: self.price.to_canonical_string(),
            sz: self.size.to_canonical_string(),
            time: self.time_ms,
            fee: self.fee.to_canonical_string(),
            fee_token: self.fee_token.clone(),
        })
        .map_err(|_| FillWatchError::Malformed)?;
        Ok((self.stored_key(), detail))
    }

    fn checked(&self, journal: &Journal) -> Result<Option<Self>, FillWatchError> {
        let Some(detail) = journal.checked_fill(&self.stored_key())? else {
            return Ok(None);
        };
        let corrupt = || FillWatchError::Journal(glitch_journal::Error::Format);
        let stored: StoredFill = serde_json::from_str(&detail).map_err(|_| corrupt())?;
        let dec = |text: &str| Dec::parse(text).map_err(|_| corrupt());
        Ok(Some(Self {
            trade_id: self.trade_id,
            order_id: self.order_id,
            side: parse_side(&stored.side).ok_or_else(corrupt)?,
            price: dec(&stored.px)?,
            size: dec(&stored.sz)?,
            fee: dec(&stored.fee)?,
            coin: stored.coin,
            time_ms: stored.time,
            fee_token: stored.fee_token,
        }))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredFill {
    coin: String,
    side: String,
    px: String,
    sz: String,
    time: i64,
    fee: String,
    fee_token: String,
}

fn side_code(side: Side) -> &'static str {
    match side {
        Side::Buy => "B",
        Side::Sell => "A",
    }
}

fn parse_side(code: &str) -> Option<Side> {
    match code {
        "B" => Some(Side::Buy),
        "A" => Some(Side::Sell),
        _ => None,
    }
}

#[derive(Debug)]
pub enum FillWatchError {
    Malformed,
    MalformedClock,
    Journal(glitch_journal::Error),
    Mismatch,
    ClockJump,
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
            Self::MalformedClock => "venue account state has no valid time",
            Self::Journal(_) => "journal refused the fill check; inspect journal state",
            Self::Mismatch => "account stream and venue fills disagree; account halted",
            Self::ClockJump => {
                "venue time and fill watermark differ past the jump bound; account halted"
            }
            Self::InvalidWindow => {
                "fill watch start and grace must be non-negative and the jump bound positive"
            }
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
            let side = parse_side(&fill.side).ok_or(FillWatchError::Malformed)?;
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
// keep: Only the venue clock may set the cutoff; a host clock ahead of the venue skips fills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExchangeTime(i64);

impl ExchangeTime {
    pub fn from_clearinghouse_state(body: &[u8]) -> Result<Self, FillWatchError> {
        #[derive(Deserialize)]
        struct State {
            time: i64,
        }
        // keep: Derived structs also accept a sequence; require an object, and the derive rejects duplicate keys.
        Some(body)
            .filter(|body| body.trim_ascii_start().starts_with(b"{"))
            .and_then(|body| serde_json::from_slice::<State>(body).ok())
            .filter(|state| state.time >= 0)
            .map(|state| Self(state.time))
            .ok_or(FillWatchError::MalformedClock)
    }
    pub fn ms(self) -> i64 {
        self.0
    }
}
// keep: The crate has no logger; the caller logs `Unverified` because that replay was accepted unchecked.
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recorded {
    Pending,
    Repeated,
    Unverified,
}

pub const CHECKED_FILL_CAPACITY: usize = 4_096;

type FillKey = (u64, u64);

pub struct FillWatch {
    since_ms: i64,
    grace_ms: i64,
    max_jump_ms: i64,
    seen: BTreeMap<FillKey, Fill>,
    unverified_replays: u64,
}

impl FillWatch {
    pub fn open(
        journal: &Journal,
        start_ms: i64,
        grace_ms: i64,
        max_jump_ms: i64,
    ) -> Result<Self, FillWatchError> {
        if start_ms < 0 || grace_ms < 0 || max_jump_ms <= 0 {
            return Err(FillWatchError::InvalidWindow);
        }
        Ok(Self {
            since_ms: journal.fill_watermark()?.unwrap_or(start_ms),
            grace_ms,
            max_jump_ms,
            seen: BTreeMap::new(),
            unverified_replays: 0,
        })
    }
    pub fn since_ms(&self) -> i64 {
        self.since_ms
    }
    pub fn unverified_replays(&self) -> u64 {
        self.unverified_replays
    }
    pub fn record(
        &mut self,
        journal: &mut Journal,
        fill: Fill,
    ) -> Result<Recorded, FillWatchError> {
        require_running(journal)?;
        let key = (fill.trade_id, fill.order_id);
        let known = match self.seen.get(&key) {
            Some(known) => Some(known.clone()),
            None => fill.checked(journal)?,
        };
        match known {
            Some(known) if !known.same_as(&fill) => halt(
                journal,
                "account stream repeated a fill with different details",
            ),
            Some(_) => Ok(Recorded::Repeated),
            // keep: Callers record the subscription replay to cover downtime; fills before the watermark were checked.
            None if fill.time_ms < self.since_ms => {
                self.unverified_replays = self.unverified_replays.saturating_add(1);
                Ok(Recorded::Unverified)
            }
            None => {
                self.seen.insert(key, fill);
                Ok(Recorded::Pending)
            }
        }
    }
    pub fn check_snapshot(
        &mut self,
        journal: &mut Journal,
        snapshot: &[Fill],
        now: ExchangeTime,
    ) -> Result<(), FillWatchError> {
        require_running(journal)?;
        // keep: Callers page `snapshot` to cover since_ms..now.
        let venue_cutoff = now.0.saturating_sub(self.grace_ms);
        // keep: A mis-scaled venue time or start would persist a far-future watermark and skip every later fill.
        if venue_cutoff.saturating_sub(self.since_ms) > self.max_jump_ms {
            return jump_halt(journal, "venue time jumped past the allowed skew");
        }
        // keep: Measure from venue time, not the grace cutoff, so a correct start with grace above the bound runs.
        if self.since_ms.saturating_sub(now.0) > self.max_jump_ms {
            return jump_halt(
                journal,
                "fill watermark is ahead of venue time past the allowed skew",
            );
        }
        let cutoff = venue_cutoff.max(self.since_ms);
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
        let mut confirmed: Vec<_> = self
            .seen
            .values()
            .filter(|fill| fill.time_ms < cutoff)
            .collect();
        confirmed.sort_by_key(|fill| fill.time_ms);
        let stored = confirmed
            .into_iter()
            .map(Fill::stored)
            .collect::<Result<Vec<_>, _>>()?;
        journal.confirm_fills(cutoff, &stored, CHECKED_FILL_CAPACITY)?;
        self.seen.retain(|_, fill| fill.time_ms >= cutoff);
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

fn halt<T>(journal: &mut Journal, reason: &str) -> Result<T, FillWatchError> {
    journal.halt(reason)?;
    Err(FillWatchError::Mismatch)
}

fn jump_halt(journal: &mut Journal, reason: &str) -> Result<(), FillWatchError> {
    journal.halt(reason)?;
    Err(FillWatchError::ClockJump)
}
