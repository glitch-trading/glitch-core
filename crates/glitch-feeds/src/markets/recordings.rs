use std::{collections::BTreeSet, io::Read, path::Path};

use glitch_num::Dec;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{Book, Level, Side, Trade};
use crate::{Result, http::Response};

mod binance;
pub(crate) mod bitget;
pub(crate) mod catalog;
mod coinbase;
pub(crate) mod ethereum;
mod hyperliquid;
pub(crate) mod pairs;
pub(crate) mod stream;

pub(crate) use binance::import as import_binance;
pub(crate) use coinbase::import as import_coinbase;
pub(crate) use hyperliquid::import_frames;

const HOUR: i64 = 3_600_000;
const PAGE: usize = 50;
const MAX_BATCH: u64 = 256 * 1024;
const MAX_RECORD: usize = 32 * 1024;
const ARCHIVE: &str = "market-recordings.sqlite3";

pub(crate) const BINANCE_LIVE_TERMS: &str = "binance-terms-of-use-v1";

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sources {
    #[serde(default)]
    outcomes: Vec<catalog::prediction::Pin>,
    recording: Limits,
    venues: std::collections::BTreeMap<String, Source>,
    #[serde(skip)]
    pub(crate) streams: stream::Registry,
    #[serde(skip)]
    ethereum: Option<ethereum::Chain>,
    #[serde(skip)]
    pub(crate) endpoints: crate::services::Endpoints,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    depth: usize,
    retention_hours: i64,
    payload_bytes_per_stream: i64,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    real: bool,
    #[serde(default)]
    instruments: Vec<String>,
    #[serde(default)]
    terms: Option<String>,
    #[serde(default)]
    chain_id: Option<u64>,
    #[serde(default)]
    rpc: Option<String>,
    #[serde(default)]
    pools: Vec<ethereum::PoolConfig>,
}

impl Sources {
    pub(crate) fn load(path: Option<&Path>) -> Result<Self> {
        let defaults = include_str!("../../../../config/live-sources.toml");
        let text = path.map(std::fs::read_to_string).transpose()?;
        let parse = |text: &str| -> Result<Self> {
            toml::from_str(text).map_err(|error: toml::de::Error| {
                format!("invalid live sources: {}", error.message()).into()
            })
        };
        let mut config = parse(text.as_deref().unwrap_or(defaults))?;
        let allowed = parse(defaults)?;
        for venue in ["bitget", ethereum::VENUE] {
            if let Some(default) = allowed.venues.get(venue) {
                config
                    .venues
                    .entry(venue.into())
                    .or_insert_with(|| default.clone());
            }
        }
        if !(1..=100).contains(&config.recording.depth)
            || !(1..=168).contains(&config.recording.retention_hours)
            || !(MAX_BATCH as i64..=64 * 1024 * 1024)
                .contains(&config.recording.payload_bytes_per_stream)
            || config.venues.keys().ne(allowed.venues.keys())
        {
            return Err("invalid live source limits or venue list".into());
        }
        for (venue, source) in &config.venues {
            match (venue.as_str(), source.terms.as_deref()) {
                (_, None) if venue != "binance" || !source.real => {}
                ("binance", Some(BINANCE_LIVE_TERMS)) => {}
                ("binance", None) => {
                    return Err(format!(
                        "Binance real mode requires terms = \"{BINANCE_LIVE_TERMS}\""
                    )
                    .into());
                }
                _ => {
                    return Err(
                        "terms are only accepted for Binance, as the current version".into(),
                    );
                }
            }
            if venue == ethereum::VENUE {
                config.ethereum = Some(ethereum::Chain::parse(source)?);
                continue;
            }
            if source.chain_id.is_some() || source.rpc.is_some() || !source.pools.is_empty() {
                return Err(format!(
                    "chain_id, rpc and pools apply only to [venues.{}], not {venue}",
                    ethereum::VENUE
                )
                .into());
            }
            let instruments = &allowed
                .venues
                .get(venue)
                .ok_or("unknown live venue")?
                .instruments;
            let mut seen = BTreeSet::new();
            if source.instruments.is_empty()
                || source.instruments.iter().any(|symbol| {
                    let spot = venue == "binance"
                        && symbol.strip_suffix("-SPOT").is_some_and(|native| {
                            glitch_collect::binance::USD_M_SYMBOLS.contains(&native)
                        });
                    (!instruments.contains(symbol) && !spot) || !seen.insert(symbol)
                })
            {
                return Err("invalid live source instrument list".into());
            }
        }
        if let (Some(chain), Some(source)) =
            (&config.ethereum, config.venues.get_mut(ethereum::VENUE))
        {
            source.instruments = chain.pools.iter().map(|pool| pool.id.clone()).collect();
        }
        let mut slugs = BTreeSet::new();
        if config.outcomes.len() > 8 {
            return Err("too many outcome markets".into());
        }
        for pin in &config.outcomes {
            if !slugs.insert(pin.validate()?) {
                return Err("duplicate outcome slug".into());
            }
        }
        Ok(config)
    }

    fn supports(&self, venue: &str, instrument: &str) -> bool {
        self.venues
            .get(venue)
            .is_some_and(|source| source.instruments.iter().any(|symbol| symbol == instrument))
    }

    pub(crate) fn ethereum_rpc(&self) -> Option<&str> {
        self.ethereum.as_ref().map(ethereum::Chain::endpoint)
    }

    fn venue_streams(&self, venue: &str, usd_m: Option<bool>) -> Vec<&String> {
        let keep = |symbol: &&String| {
            usd_m.is_none_or(|usd_m| {
                glitch_collect::binance::USD_M_SYMBOLS.contains(&symbol.as_str()) == usd_m
            })
        };
        self.venues
            .get(venue)
            .map(|source| source.instruments.iter().filter(keep).collect())
            .unwrap_or_default()
    }

    pub(crate) fn stream_state(&self, venue: &str, usd_m: Option<bool>) -> &'static str {
        let instruments = self.venue_streams(venue, usd_m);
        let active =
            !instruments.is_empty() && self.venues.get(venue).is_some_and(|source| source.real);
        let streams: Vec<_> = self
            .streams
            .snapshot(venue)
            .into_iter()
            .filter(|stream| instruments.iter().any(|symbol| stream.is(symbol)))
            .collect();
        stream::summarize(active, &streams).state
    }

    pub(crate) fn probe_instrument(&self, venue: &str, usd_m: Option<bool>) -> Option<String> {
        self.venue_streams(venue, usd_m)
            .first()
            .map(|symbol| (*symbol).clone())
    }

    pub(crate) fn health(&self) -> Value {
        self.venues
            .iter()
            .map(|(venue, source)| {
                let streams = self.streams.snapshot(venue);
                let summary = stream::summarize(source.real, &streams);
                json!({
                    "venue": venue, "real": source.real,
                    "instruments": source.instruments,
                    "requires_terms": venue == "binance",
                    "terms_accepted": source.terms.is_some(),
                    "retention_hours": self.recording.retention_hours,
                    "payload_bytes_per_stream": self.recording.payload_bytes_per_stream,
                    "state": summary.state,
                    "blocked_reason": summary.blocked_reason,
                    "last_error": summary.last_error,
                    "last_message_ms": summary.last_message_ms,
                    "latency_ms": summary.latency_ms,
                    "reconnect_count": summary.reconnect_count,
                    "gap_count": summary.gap_count,
                    "streams": streams,
                })
            })
            .collect()
    }

    fn cutoff(&self, now: i64) -> i64 {
        now.saturating_sub(self.recording.retention_hours * HOUR)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    received_ms: i64,
    venue_ms: Option<i64>,
    event: Event,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    Book {
        bids: Vec<WireLevel>,
        asks: Vec<WireLevel>,
    },
    Trade {
        id: i64,
        side: Option<Side>,
        price: String,
        size: String,
    },
    Ticker {
        price: String,
    },
    Context {
        mark: String,
        funding: Option<String>,
    },
    Pool {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool_address: Option<String>,
        block: u64,
        block_hash: String,
        price: String,
        curve: PoolCurve,
        ladder: Vec<PoolRung>,
        unpriced_swaps: u32,
    },
    Gap {
        reason: GapReason,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum PoolCurve {
    ConstantProduct {
        base_reserve: String,
        quote_reserve: String,
    },
    ConcentratedLiquidity {
        liquidity: String,
        sqrt_price_x96: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PoolRung {
    size: String,
    bid: RungQuote,
    ask: RungQuote,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum RungQuote {
    Ok {
        price: String,
        marginal: String,
    },
    Failed {
        reason: crate::evm_quotes::pools::RungFailure,
    },
}

fn uint_text(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 78
        && raw.bytes().all(|byte| byte.is_ascii_digit())
        && (raw == "0" || !raw.starts_with('0'))
}

impl Event {
    fn check_pool(&self) -> Result<()> {
        let Self::Pool {
            pool_address,
            block_hash,
            price,
            curve,
            ladder,
            ..
        } = self
        else {
            return Ok(());
        };
        if pool_address
            .as_deref()
            .is_some_and(|id| crate::evm_quotes::address(id).is_none())
        {
            return Err("invalid recorded pool address".into());
        }
        let hash = block_hash.strip_prefix("0x").unwrap_or_default();
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("invalid pool block hash".into());
        }
        recording_price(price)?;
        match curve {
            PoolCurve::ConstantProduct {
                base_reserve,
                quote_reserve,
            } => {
                recording_price(base_reserve)?;
                recording_price(quote_reserve)?;
            }
            PoolCurve::ConcentratedLiquidity {
                liquidity,
                sqrt_price_x96,
            } => {
                if !uint_text(liquidity) || !uint_text(sqrt_price_x96) {
                    return Err("invalid concentrated pool state".into());
                }
            }
        }
        if ladder.is_empty() || ladder.len() > 16 {
            return Err("invalid pool ladder length".into());
        }
        for rung in ladder {
            recording_price(&rung.size)?;
            for quote in [&rung.bid, &rung.ask] {
                if let RungQuote::Ok { price, marginal } = quote {
                    recording_price(price)?;
                    recording_price(marginal)?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WireLevel {
    price: String,
    size: String,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum GapReason {
    CaptureBoundary,
    Disconnect,
    Sequence,
    Checksum,
    Stale,
    Overflow,
    Malformed,
}

impl GapReason {
    const fn code(self) -> &'static str {
        match self {
            Self::CaptureBoundary => "capture_boundary",
            Self::Disconnect => "disconnect",
            Self::Sequence => "sequence",
            Self::Checksum => "checksum",
            Self::Stale => "stale",
            Self::Overflow => "overflow",
            Self::Malformed => "malformed",
        }
    }
}

fn recording_price(raw: &str) -> Result<Dec> {
    let zero = Dec::parse("0")?;
    super::bounded_decimal(raw, 18, 18)
        .filter(|value| value.compare(&zero).is_gt())
        .ok_or_else(|| "invalid recording decimal".into())
}

fn recording_level(price: &str, size: &str) -> Result<Level> {
    Ok(Level {
        price: recording_price(price)?,
        size: recording_price(size)?,
    })
}

impl Record {
    fn kind(&self) -> &'static str {
        match self.event {
            Event::Book { .. } => "book",
            Event::Trade { .. } => "trade",
            Event::Ticker { .. } => "ticker",
            Event::Context { .. } => "context",
            Event::Pool { .. } => "pool",
            Event::Gap { .. } => "gap",
        }
    }

    fn source(&self) -> (i64, &'static str) {
        match self.venue_ms {
            Some(time) => (time, "venue"),
            None => (self.received_ms, "receipt"),
        }
    }

    fn view(&self, depth: usize) -> Result<Map<String, Value>> {
        let (time, basis) = self.source();
        let view = match &self.event {
            Event::Book { bids, asks } => {
                let levels = |rows: &[WireLevel]| -> Result<Vec<Level>> {
                    rows.iter()
                        .map(|row| recording_level(&row.price, &row.size))
                        .collect()
                };
                let mut book = Book::new(time, basis, levels(bids)?, levels(asks)?)?;
                book.bids.truncate(depth);
                book.asks.truncate(depth);
                book.view(self.received_ms)?
            }
            Event::Trade {
                id,
                side,
                price,
                size,
            } => {
                if *id < 0 {
                    return Err("negative trade ID".into());
                }
                let level = recording_level(price, size)?;
                match side {
                    Some(side) => Trade {
                        id: *id,
                        source_time_ms: time,
                        side: *side,
                        level,
                    }
                    .view(),
                    None => json!({
                        "id": id.to_string(), "source_time_ms": time, "side": null,
                        "price": super::text(level.price), "size": super::text(level.size),
                    }),
                }
            }
            Event::Ticker { price } => {
                let price = recording_price(price)?;
                json!({"price": super::text(price)})
            }
            Event::Context { mark, funding } => {
                let mark = recording_price(mark)?;
                let funding = funding
                    .as_ref()
                    .map(|raw| super::bounded_decimal(raw, 18, 18).ok_or("invalid funding rate"))
                    .transpose()?;
                json!({"mark": super::text(mark), "funding": funding.map(super::text)})
            }
            Event::Pool {
                block,
                block_hash,
                price,
                curve,
                ladder,
                unpriced_swaps,
                ..
            } => {
                self.event.check_pool()?;
                json!({
                    "block": block, "block_hash": block_hash, "price": price, "curve": curve,
                    "ladder": ladder, "unpriced_swaps": unpriced_swaps,
                })
            }
            Event::Gap { reason } => json!({"reason": reason}),
        };
        let Value::Object(mut view) = view else {
            return Err("invalid recording response".into());
        };
        view.extend([
            ("kind".into(), json!(self.kind())),
            ("received_ms".into(), json!(self.received_ms)),
            ("venue_ms".into(), json!(self.venue_ms)),
            ("source_time_ms".into(), json!(time)),
            ("time_basis".into(), json!(basis)),
        ]);
        Ok(view)
    }
}

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS recording (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        venue TEXT NOT NULL, instrument TEXT NOT NULL, window_ms INTEGER NOT NULL,
        received_ms INTEGER NOT NULL, venue_ms INTEGER, kind TEXT NOT NULL,
        payload BLOB NOT NULL
    ) STRICT;
    CREATE INDEX IF NOT EXISTS recording_stream ON recording(venue, instrument, id);
    CREATE INDEX IF NOT EXISTS recording_kind ON recording(venue, instrument, kind, id);
    CREATE INDEX IF NOT EXISTS recording_age ON recording(received_ms);
    CREATE INDEX IF NOT EXISTS recording_window ON recording(venue, instrument, window_ms, id);
";

pub(crate) fn append(
    root: &Path,
    sources: &Sources,
    venue: &str,
    instrument: &str,
    now: i64,
    input: impl Read,
) -> Result<usize> {
    if !sources.supports(venue, instrument) {
        return Err("unknown recording venue or instrument".into());
    }
    let mut batch = Vec::new();
    input.take(MAX_BATCH + 1).read_to_end(&mut batch)?;
    if batch.len() as u64 > MAX_BATCH || batch.is_empty() {
        return Err("invalid recording batch size".into());
    }
    let archive = root.join(ARCHIVE);
    let _archive_guard = crate::lock_archive_root(root)?;
    let mut connection = Connection::open_with_flags(
        archive,
        OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;")?;
    connection.execute_batch(SCHEMA)?;
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut count = 0;
    for line in batch
        .strip_suffix(b"\n")
        .unwrap_or(&batch)
        .split(|byte| *byte == b'\n')
    {
        if line.len() > MAX_RECORD {
            return Err("record exceeds byte limit".into());
        }
        let record: Record = serde_json::from_slice(line)?;
        if record.received_ms < sources.cutoff(now).max(0)
            || record.received_ms > now
            || record.venue_ms.is_some_and(|time| time < 0)
            || (record.kind() == "gap" && record.venue_ms.is_some())
        {
            return Err("invalid recording time".into());
        }
        let depth = sources.recording.depth;
        if let Event::Book { bids, asks } = &record.event
            && (bids.len() > depth || asks.len() > depth)
        {
            return Err("book exceeds configured depth".into());
        }
        record.view(depth)?;
        let last_receipt: Option<i64> = tx.query_row(
            "SELECT received_ms FROM recording WHERE venue=?1 AND instrument=?2 ORDER BY id DESC LIMIT 1",
            params![venue, instrument], |row| row.get(0),
        ).optional()?;
        let last_venue: Option<i64> = tx
            .query_row(
                "SELECT venue_ms FROM recording WHERE venue=?1 AND instrument=?2
             AND kind=?3 AND venue_ms IS NOT NULL AND id > COALESCE(
                (SELECT MAX(id) FROM recording WHERE venue=?1 AND instrument=?2 AND kind='gap'), 0)
             ORDER BY id DESC LIMIT 1",
                params![venue, instrument, record.kind()],
                |row| row.get(0),
            )
            .optional()?;
        if last_receipt.is_some_and(|last| record.received_ms < last)
            || record
                .venue_ms
                .zip(last_venue)
                .is_some_and(|(next, last)| next < last)
        {
            return Err("recording clock moved backwards without a gap".into());
        }
        tx.execute(
            "INSERT INTO recording(venue,instrument,window_ms,received_ms,venue_ms,kind,payload)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                venue,
                instrument,
                record.received_ms / HOUR * HOUR,
                record.received_ms,
                record.venue_ms,
                record.kind(),
                line
            ],
        )?;
        count += 1;
    }
    tx.execute(
        "DELETE FROM recording WHERE received_ms < ?1",
        [sources.cutoff(now)],
    )?;
    tx.execute(
        "DELETE FROM recording WHERE id IN (
            SELECT id FROM (
                SELECT id, SUM(length(payload)) OVER (ORDER BY id DESC ROWS UNBOUNDED PRECEDING) AS bytes
                FROM recording WHERE venue=?1 AND instrument=?2
            ) WHERE bytes > ?3
        )",
        params![venue, instrument, sources.recording.payload_bytes_per_stream],
    )?;
    tx.commit()?;
    Ok(count)
}

fn last_pool_block(root: &Path, venue: &str, instrument: &str) -> Result<Option<u64>> {
    let archive = root.join(ARCHIVE);
    match archive.symlink_metadata() {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let connection = Connection::open_with_flags(
        archive,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='recording')",
        [],
        |row| row.get(0),
    )?;
    if !table {
        return Ok(None);
    }
    let payload: Option<Vec<u8>> = connection
        .query_row(
            "SELECT payload FROM recording WHERE venue=?1 AND instrument=?2 AND kind='pool'
             ORDER BY id DESC LIMIT 1",
            params![venue, instrument],
            |row| row.get(0),
        )
        .optional()?;
    payload
        .map(
            |payload| match serde_json::from_slice::<Record>(&payload)?.event {
                Event::Pool { block, .. } => Ok(block),
                _ => Err("expected a recorded pool".into()),
            },
        )
        .transpose()
}

pub(crate) fn replay(
    root: &Path,
    sources: &Sources,
    path: &str,
    query: &str,
    now: i64,
) -> Result<Response> {
    let Some((venue, instrument)) = path.split_once('/') else {
        return Ok(crate::http::error(404, "unknown recording stream"));
    };
    if !sources.supports(venue, instrument) {
        return Ok(crate::http::error(404, "unknown recording stream"));
    }
    let after = if query.is_empty() {
        Some(0)
    } else {
        query
            .strip_prefix("after=")
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|id| *id >= 0)
    };
    let Some(after) = after else {
        return Ok(crate::http::error(
            400,
            "expected a nonnegative after cursor",
        ));
    };
    let archive = root.join(ARCHIVE);
    let mut events = Vec::new();
    let exists = match archive.symlink_metadata() {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if !exists && after != 0 {
        return Ok(crate::http::error(
            409,
            "cursor is unavailable; restart replay",
        ));
    }
    if exists {
        let connection = Connection::open_with_flags(
            archive,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let snapshot = connection.unchecked_transaction()?;
        if after != 0
            && !snapshot.query_row(
                "SELECT EXISTS(SELECT 1 FROM recording WHERE id=?1 AND venue=?2 AND instrument=?3
             AND received_ms BETWEEN ?4 AND ?5)",
                params![after, venue, instrument, sources.cutoff(now), now],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(crate::http::error(
                409,
                "cursor is unavailable; restart replay",
            ));
        }
        let mut stmt = snapshot.prepare(
            "SELECT id, window_ms, payload FROM recording WHERE venue=?1 AND instrument=?2
             AND id > ?3 AND received_ms BETWEEN ?4 AND ?5 ORDER BY id LIMIT ?6",
        )?;
        let rows = stmt.query_map(
            params![
                venue,
                instrument,
                after,
                sources.cutoff(now),
                now,
                PAGE as i64 + 1
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            },
        )?;
        for row in rows {
            let (id, window, payload) = row?;
            if events.len() == PAGE {
                let next = events.last().and_then(|row: &Value| row.get("cursor"));
                return Ok((
                    200,
                    json!({"mode": "replay", "events": events, "next_after": next}),
                ));
            }
            let mut view =
                serde_json::from_slice::<Record>(&payload)?.view(sources.recording.depth)?;
            view.insert("cursor".into(), json!(id));
            view.insert("window_ms".into(), json!(window));
            events.push(Value::Object(view));
        }
    }
    Ok((
        200,
        json!({"mode": "replay", "events": events, "next_after": null}),
    ))
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;

    fn store(root: &Path, sources: &Sources, now: i64, lines: &str) -> Result<usize> {
        append(root, sources, "hyperliquid", "BTC", now, lines.as_bytes())
    }

    fn events(root: &Path, sources: &Sources, now: i64, query: &str) -> Value {
        let (status, page) = replay(root, sources, "hyperliquid/BTC", query, now).unwrap();
        assert_eq!(status, 200);
        page
    }

    fn trade(received_ms: i64, venue_ms: i64) -> String {
        json!({
            "received_ms": received_ms, "venue_ms": venue_ms,
            "event": {"kind": "trade", "id": 7, "side": "sell",
                "price": "120.0000000000000001", "size": "0.001"},
        })
        .to_string()
    }

    #[test]
    fn atomic_batches_and_gap_resets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sources = Sources::load(None).unwrap();
        assert_eq!(
            store(root, &sources, HOUR, &trade(HOUR - 1, 200)).unwrap(),
            1
        );
        assert!(
            store(
                root,
                &sources,
                HOUR,
                &format!("{}\n{}", trade(HOUR, 300), trade(HOUR, 299))
            )
            .is_err()
        );
        let gap = json!({"received_ms": HOUR, "event": {"kind": "gap", "reason": "sequence"}});
        assert_eq!(
            store(
                root,
                &sources,
                HOUR,
                &format!("{gap}\n{}\n", trade(HOUR, 100))
            )
            .unwrap(),
            2
        );

        let page = events(root, &sources, HOUR, "");
        let rows = page["events"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["window_ms"], 0);
        assert_eq!(rows[1]["window_ms"], HOUR);
        assert_eq!(rows[1]["time_basis"], "receipt");
        assert_eq!(rows[1]["reason"], "sequence");
        assert_eq!(rows[2]["side"], "sell");
        assert_eq!(rows[2]["price"], "120.0000000000000001");
        assert_eq!(rows[2]["venue_ms"], 100);
        assert!(store(root, &sources, HOUR, &trade(HOUR - 1, 400)).is_err());

        let last = &rows[2]["cursor"];
        assert_eq!(
            events(root, &sources, HOUR, &format!("after={last}"))["events"],
            json!([])
        );
        assert_eq!(events(root, &sources, HOUR * 26, "")["events"], json!([]));
    }

    #[test]
    fn rejects_invalid_observations_and_config() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("sources.toml");
        let defaults = include_str!("../../../../config/live-sources.toml");
        for bad in [
            defaults.replace("BTCUSDC", "BTC-USD"),
            defaults.replace("depth = 20", "depth = 0"),
            defaults.replace("real = false", "real = false\nhost = \"example.net\""),
        ] {
            fs::write(&config, bad).unwrap();
            assert!(Sources::load(Some(&config)).is_err());
        }
        fs::write(&config, defaults.replacen("real = false", "real = true", 1)).unwrap();
        let enabled = Sources::load(Some(&config)).unwrap();
        let health = enabled.health();
        let rows = health.as_array().unwrap();
        let venue = rows
            .iter()
            .find(|row| row["venue"] == "hyperliquid")
            .unwrap();
        assert_eq!(venue["state"], "connecting");
        assert_eq!(venue["blocked_reason"], json!(null));

        let sources = Sources::load(None).unwrap();
        let crossed = json!({
            "received_ms": HOUR, "event": {"kind": "book",
                "bids": [{"price": "11", "size": "1"}],
                "asks": [{"price": "10", "size": "1"}]},
        });
        assert!(store(dir.path(), &sources, HOUR, &crossed.to_string()).is_err());
        let unknown_key = trade(HOUR, 200).replace("\"kind\":", "\"unexpected\":true,\"kind\":");
        assert!(store(dir.path(), &sources, HOUR, &unknown_key).is_err());
        let float = trade(HOUR, 200).replace("\"0.001\"", "0.001");
        assert!(store(dir.path(), &sources, HOUR, &float).is_err());
        assert_eq!(events(dir.path(), &sources, HOUR, "")["events"], json!([]));
    }

    #[test]
    fn rejects_binance_real_mode_without_recorded_terms() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("sources.toml");
        let defaults = include_str!("../../../../config/live-sources.toml");
        fs::write(
            &config,
            defaults.replace(
                "[venues.binance]\nreal = false",
                "[venues.binance]\nreal = true",
            ),
        )
        .unwrap();
        assert!(Sources::load(Some(&config)).is_err());
        let accepted = format!("terms = \"{BINANCE_LIVE_TERMS}\"");
        for bad in [
            defaults.replace(
                "[venues.binance]\nreal = false",
                "[venues.binance]\nreal = true\nterms = \"binance-vision-v1\"",
            ),
            defaults.replace(
                "[venues.coinbase]\nreal = false",
                &format!("[venues.coinbase]\nreal = false\n{accepted}"),
            ),
        ] {
            fs::write(&config, bad).unwrap();
            assert!(Sources::load(Some(&config)).is_err());
        }
        fs::write(
            &config,
            defaults.replace(
                "[venues.binance]\nreal = false",
                &format!("[venues.binance]\nreal = true\n{accepted}"),
            ),
        )
        .unwrap();
        let sources = Sources::load(Some(&config)).unwrap();
        let health = sources.health();
        let binance = health
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["venue"] == "binance")
            .unwrap();
        assert_eq!(binance["terms_accepted"], true);
    }

    #[test]
    fn replay_applies_reduced_depth_to_retained_books() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut sources = Sources::load(None).unwrap();
        let input = json!({
            "received_ms": HOUR,
            "event": {"kind": "book",
                "bids": [{"price": "10", "size": "2"}, {"price": "9", "size": "20"}],
                "asks": [{"price": "11", "size": "2"}, {"price": "12", "size": "3"}]},
        })
        .to_string();
        store(root, &sources, HOUR, &input).unwrap();
        sources.recording.depth = 1;
        assert!(store(root, &sources, HOUR, &input).is_err());
        let page = events(root, &sources, HOUR, "");
        let book = &page["events"][0];
        assert_eq!(
            book["bids"],
            json!([{"price": "10", "size": "2", "cumulative_size": "2"}])
        );
        assert_eq!(
            book["asks"],
            json!([{"price": "11", "size": "2", "cumulative_size": "2"}])
        );
        assert_eq!(
            super::super::decimal(book["imbalance"].as_str().unwrap())
                .unwrap()
                .compare(&Dec::parse("0").unwrap()),
            std::cmp::Ordering::Equal
        );
    }

    #[cfg(unix)]
    #[test]
    fn import_and_replay_reject_a_symlink_archive() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sources = Sources::load(None).unwrap();
        let input = trade(HOUR, HOUR);
        store(root, &sources, HOUR, &input).unwrap();
        let archive = root.join(ARCHIVE);
        let target = root.join("other.sqlite3");
        fs::rename(&archive, &target).unwrap();
        std::os::unix::fs::symlink(&target, archive).unwrap();
        assert!(store(root, &sources, HOUR, &input).is_err());
        assert!(replay(root, &sources, "hyperliquid/BTC", "", HOUR).is_err());
    }

    #[test]
    fn retention_rolls_forward_per_stream_and_pages_stably() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut sources = Sources::load(None).unwrap();
        let trade = trade(HOUR, HOUR);
        let batch = format!("{trade}\n");
        let input = batch.repeat(PAGE + 2);
        sources.recording.payload_bytes_per_stream = (trade.len() * (PAGE + 1)) as i64;
        append(root, &sources, "hyperliquid", "ETH", HOUR, trade.as_bytes()).unwrap();
        store(root, &sources, HOUR, &input).unwrap();
        let first = events(root, &sources, HOUR, "");
        assert_eq!(first["events"].as_array().unwrap().len(), PAGE);
        assert_eq!(first["events"][0]["cursor"], 3);
        assert_eq!(
            replay(root, &sources, "hyperliquid/BTC", "after=2", HOUR)
                .unwrap()
                .0,
            409
        );
        let second = events(
            root,
            &sources,
            HOUR,
            &format!("after={}", first["next_after"]),
        );
        assert_eq!(second["events"].as_array().unwrap().len(), 1);
        assert_eq!(second["next_after"], Value::Null);

        let (_, eth) = replay(root, &sources, "hyperliquid/ETH", "", HOUR).unwrap();
        assert_eq!(eth["events"].as_array().unwrap().len(), 1);
        store(
            root,
            &sources,
            25 * HOUR + 1,
            &trade.replace("3600000", "90000001"),
        )
        .unwrap();
        let conn = Connection::open(root.join(ARCHIVE)).unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM recording", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}
