use std::{
    error::Error,
    fs::File,
    io::{Read, Write},
    path::Path,
};

use glitch_indicators::{Ema, EmaSeed, SessionVwap};
use glitch_journal::{Binding, Journal, Market};
use glitch_num::{Dec, RoundingMode};
use glitch_risk::account::{DailyBaseline, Network, Venue, check_bounded};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::btc_signal::{DAY_MS, STEP_MS};

const MAX_SNAPSHOT_AGE_MS: i64 = 5_000;
const MAX_RECORD_BYTES: u64 = 2 * 1024 * 1024;
type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    market: String,
    decision_ms: i64,
    candles: Vec<Candle>,
    snapshot: Snapshot,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    observed_ms: i64,
    positions: Vec<Value>,
    open_orders: Vec<Value>,
    equity: String,
    available: String,
    entry_limit: String,
    baseline: Baseline,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Baseline {
    utc_day: i64,
    opening_equity: String,
    net_transfers: String,
    transfers_through_ms: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candle {
    start_ms: i64,
    high: String,
    low: String,
    close: String,
    volume: String,
}

pub fn run(record_path: &Path, journal_path: &Path, mut output: impl Write) -> Result<()> {
    let binding = Binding::new(
        Market::Hyperliquid,
        "testnet-dry-run",
        "btc-ema-vwap-replay",
    )?;
    let mut journal = Journal::open(journal_path, &binding)?;
    if let Some(reason) = journal.halt_reason()? {
        return Err(format!("replay halted: {reason}").into());
    }
    let report = match evaluate(record_path, &mut journal) {
        Ok(report) => report,
        Err(error) => {
            journal.halt(&error.to_string())?;
            return Err(error);
        }
    };
    serde_json::to_writer_pretty(&mut output, &report)?;
    writeln!(output)?;
    Ok(())
}

fn evaluate(path: &Path, journal: &mut Journal) -> Result<Value> {
    if !journal.unresolved()?.is_empty() {
        return Err("unresolved intents require verified client-ID reconciliation".into());
    }
    let mut bytes = Vec::new();
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err("expected a regular replay file".into());
    }
    let size = file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
    if size as u64 > MAX_RECORD_BYTES {
        return Err("record exceeds the replay size bound".into());
    }
    let record: Record = serde_json::from_slice(&bytes).map_err(|_| "invalid replay record")?;
    if record.market != "BTC" {
        return Err("expected native BTC perpetual".into());
    }
    record.snapshot.validate(record.decision_ms, journal)?;
    let signal = signal(&record.candles, record.decision_ms)?;
    Ok(json!({
        "mode": "dry_run", "network": "testnet", "live_eligible": false,
        "ema": decimal_text(signal.ema),
        "utc_vwap": decimal_text(signal.vwap),
        "direction": signal.direction.map(Direction::side),
        "crossing": signal.crossing.map(Direction::side),
        "entry": null, "conditional_bracket": null,
        "proposal_blocked": "missing_study_evidence"
    }))
}

fn decimal_text(value: Dec) -> String {
    let text = value.to_canonical_string();
    if text.contains('.') && !text.contains('E') {
        return text.trim_end_matches('0').trim_end_matches('.').to_owned();
    }
    text
}

impl Snapshot {
    fn validate(&self, decision_ms: i64, journal: &mut Journal) -> Result<()> {
        if self.observed_ms <= 0
            || !(0..=MAX_SNAPSHOT_AGE_MS).contains(&decision_ms.saturating_sub(self.observed_ms))
            || self.observed_ms / DAY_MS != decision_ms / DAY_MS
        {
            return Err("snapshot timestamp is stale, future or from another UTC day".into());
        }
        if !self.positions.is_empty() || !self.open_orders.is_empty() {
            return Err(
                "account is not flat or recorded order/position state is incomplete".into(),
            );
        }
        let equity = amount(&self.equity, "equity", false)?;
        let available = amount(&self.available, "available", false)?;
        if available.compare(&equity).is_gt() {
            return Err("available capital exceeds account equity".into());
        }
        let price = amount(&self.entry_limit, "entry limit", true)?;
        let integer = price.quantize(0, RoundingMode::Down)?;
        let fraction = price.quantize(-1, RoundingMode::Down)?;
        let significant = i32::try_from(price.digit_bounds().1)? - 4;
        if price.compare(&integer).is_ne()
            && (price.compare(&fraction).is_ne()
                || price
                    .compare(&price.quantize(significant, RoundingMode::Down)?)
                    .is_ne())
        {
            return Err("invalid BTC limit precision".into());
        }

        let binding = glitch_risk::account::Binding::new(
            Network::Testnet,
            "0x0000000000000000000000000000000000000000",
        )?;
        let baseline = DailyBaseline {
            binding: binding.clone(),
            venue: Venue::Default,
            utc_day: self.baseline.utc_day,
            opening_equity: amount(&self.baseline.opening_equity, "opening equity", true)?,
            net_transfers: check_bounded(
                Dec::parse(&self.baseline.net_transfers)?,
                "net transfers",
                false,
            )?,
            transfers_through_ms: self.baseline.transfers_through_ms,
        };
        let pnl = baseline.pnl(equity, self.observed_ms, &binding, Venue::Default)?;
        journal.pin_daily_opening(
            Venue::Default.dex(),
            baseline.utc_day,
            baseline.opening_equity,
        )?;
        let loss_floor =
            baseline
                .opening_equity
                .mul_round(&Dec::parse("-0.05")?, -26, RoundingMode::Down)?;
        if pnl.compare(&loss_floor).is_le() {
            return Err("UTC-day loss limit reached".into());
        }
        Ok(())
    }
}

fn amount(text: &str, name: &str, positive: bool) -> Result<Dec> {
    let value = check_bounded(Dec::parse(text)?, name, positive)?;
    if value.compare(&Dec::parse("0")?).is_lt() {
        return Err(format!("{name} must be nonnegative").into());
    }
    Ok(value)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Buy,
    Sell,
}

impl Direction {
    fn side(self) -> &'static str {
        match self {
            Self::Buy => "buy",
            Self::Sell => "sell",
        }
    }
}

struct Signal {
    ema: Dec,
    vwap: Dec,
    direction: Option<Direction>,
    crossing: Option<Direction>,
}

fn signal(candles: &[Candle], decision_ms: i64) -> Result<Signal> {
    let cutoff = decision_ms / STEP_MS * STEP_MS;
    let first = candles.first().ok_or("missing candles")?;
    let span = i64::try_from(candles.len())?.checked_mul(STEP_MS);
    if cutoff <= 0 {
        return Err("invalid replay decision timestamp".into());
    }
    let session_start = (cutoff - 1) / DAY_MS * DAY_MS;
    if first.start_ms != session_start - DAY_MS
        || !matches!(span, Some(span) if cutoff - span == first.start_ms && first.start_ms >= 0)
    {
        return Err("candle coverage must end at the latest completed three-minute bar".into());
    }
    let mut ema = Ema::new(9, EmaSeed::First)?;
    let mut vwap = SessionVwap::new(DAY_MS)?;
    let mut expected = first.start_ms;
    let mut previous = (false, None);
    let mut direction_defined = false;
    let mut direction = None;
    for candle in candles {
        if candle.start_ms != expected {
            return Err("candle gap, duplicate or disorder".into());
        }
        expected += STEP_MS;
        let high = amount(&candle.high, "high", true)?;
        let low = amount(&candle.low, "low", true)?;
        let close = amount(&candle.close, "close", true)?;
        let size = amount(&candle.volume, "volume", false)?;
        if low.compare(&close).is_gt() || high.compare(&close).is_lt() {
            return Err("invalid candle price range".into());
        }
        ema.update(candle.start_ms, close)?;
        vwap.update(candle.start_ms, high, low, close, size)?;
        previous = (direction_defined, direction);
        direction_defined = ema.ready() && vwap.ready();
        direction = None;
        if direction_defined {
            direction = match vwap.compare(ema.value()?)? {
                std::cmp::Ordering::Less => Some(Direction::Sell),
                std::cmp::Ordering::Greater => Some(Direction::Buy),
                std::cmp::Ordering::Equal => None,
            };
        }
    }
    if !direction_defined {
        return Err("missing current UTC volume or candle warm-up".into());
    }
    Ok(Signal {
        ema: ema.value()?,
        vwap: vwap.value()?,
        direction,
        crossing: if !previous.0 || direction == previous.1 {
            None
        } else {
            direction
        },
    })
}
