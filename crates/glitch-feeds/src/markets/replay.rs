use std::{collections::HashSet, ffi::OsStr, fs::File, io::Read, path::Path};

use rustix::fs::{Mode, OFlags, open, openat};

use serde::{Deserialize, Serialize};

use super::{
    Dec, MINUTE, Quote, RETENTION, Result, Value, amm, candle_interval, error, freshness, json,
    quote_query, ranking_row, text, unsupported,
};
use crate::{
    evm_quotes::pools::{CHAIN_ID, USDC_TOKEN, WETH},
    http::Response,
};

pub(crate) mod assembly;
mod candles;
pub(super) mod source;
mod stats;
mod trades;

const PAIR: &str = "ETH-USDC";
const VENUE: &str = "captured-pool";
pub(crate) const CONTRACT: &str = "0xb4e16d0168e52d35cacd2c6185b44281ec28c9dc";
const SECOND_VENUE: &str = "captured-pool-secondary";
pub(crate) const SECOND_CONTRACT: &str = "0x397ff1542f962076d0bfe58ea045ffa2d347aca0";
const BASIS: &str = "block";
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SNAPSHOTS: usize = 10_000;
const CAPTURE_AGE: i64 = RETENTION + 60 * MINUTE;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Capture {
    chain_id: u64,
    contract: String,
    snapshots: Vec<Snapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    secondary: Option<SecondaryCapture>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SecondaryCapture {
    contract: String,
    snapshots: Vec<Snapshot>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    block_number: u64,
    block_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_hash: Option<String>,
    block_timestamp_ms: i64,
    get_reserves_result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    swap_logs: Option<Vec<trades::Log>>,
}

struct Observation {
    number: u64,
    hash: String,
    parent_hash: Option<String>,
    time: i64,
    pool: amm::Pool,
    trades: Option<trades::BlockTrades>,
}

pub(crate) struct Replay {
    primary: PoolReplay,
    secondary: Option<Box<PoolReplay>>,
}

struct PoolReplay {
    venue: &'static str,
    contract: &'static str,
    history: Vec<Observation>,
    volume: stats::Volume,
}

impl Replay {
    fn open_capture(root: &Path, name: &OsStr) -> Result<File> {
        const FILENAME: &str = "market-replay.json";
        if name != OsStr::new(FILENAME) {
            return Err("GLITCH_MARKET_REPLAY_FILE must be market-replay.json".into());
        }
        let directory = open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| "cannot open market replay data root")?;
        let file = File::from(
            openat(
                &directory,
                FILENAME,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(|_| "cannot open market replay file")?,
        );
        if !file
            .metadata()
            .map_err(|_| "cannot inspect market replay file")?
            .is_file()
        {
            return Err("market replay requires a regular file".into());
        }
        Ok(file)
    }

    fn read_capture(file: &File, now: i64) -> Result<Self> {
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "cannot read market replay file")?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err("market replay exceeds 8 MiB".into());
        }
        Self::parse(&bytes, now).map_err(|_| "invalid market replay capture".into())
    }

    #[cfg(test)]
    pub(super) fn load(root: &Path, name: &OsStr, now: i64) -> Result<Self> {
        Self::read_capture(&Self::open_capture(root, name)?, now)
    }

    pub(crate) fn parse(bytes: &[u8], now: i64) -> Result<Self> {
        let capture: Capture = serde_json::from_slice(bytes)?;
        if capture.chain_id != CHAIN_ID || !capture.contract.eq_ignore_ascii_case(CONTRACT) {
            return Err("invalid mainnet constant-product replay capture".into());
        }
        let mut primary = PoolReplay::parse(VENUE, CONTRACT, capture.snapshots, now)?;
        let mut secondary = capture
            .secondary
            .map(|capture| {
                if !capture.contract.eq_ignore_ascii_case(SECOND_CONTRACT) {
                    return Err("invalid secondary pool contract".into());
                }
                PoolReplay::parse(SECOND_VENUE, SECOND_CONTRACT, capture.snapshots, now)
                    .map(Box::new)
            })
            .transpose()?;
        if let Some(secondary) = &mut secondary {
            primary.check_shared_blocks(secondary)?;
            secondary
                .history
                .retain(|row| row.time >= now.saturating_sub(RETENTION));
        }
        primary
            .history
            .retain(|row| row.time >= now.saturating_sub(RETENTION));
        Ok(Self { primary, secondary })
    }

    fn pools(&self) -> impl Iterator<Item = &PoolReplay> {
        std::iter::once(&self.primary).chain(self.secondary.as_deref())
    }

    pub(super) fn metadata(&self) -> Value {
        let venues = self.pools().map(PoolReplay::metadata).collect::<Vec<_>>();
        json!({"pair": PAIR, "base": "ETH", "quote": "USDC", "venues": venues})
    }

    pub(super) fn route(&self, path: &str, query: &str, now: i64) -> Result<Response> {
        let response = match path {
            "/api/markets/ETH-USDC/quotes" => {
                let Some((size, window)) = quote_query(query) else {
                    return Ok(error(
                        400,
                        "expected positive base size and window=5m,15m,1h,4h,24h",
                    ));
                };
                self.quotes(size, window, now)?
            }
            "/api/markets/ETH-USDC/depth" if query.is_empty() => self.depth(now)?,
            "/api/markets/ETH-USDC/depth" => {
                return Ok(error(400, "resource does not accept query parameters"));
            }
            _ => {
                let Some((venue, resource)) = path
                    .strip_prefix("/api/markets/ETH-USDC/venues/")
                    .and_then(|route| route.split_once('/'))
                else {
                    return Ok(error(404, "unknown market route"));
                };
                let Some(pool) = self.pools().find(|pool| pool.venue == venue) else {
                    return Ok(error(404, "unknown market route"));
                };
                match resource {
                    "book" if query.is_empty() => pool.ladder(now)?,
                    "candles" => {
                        let Some(interval) =
                            query.strip_prefix("interval=").and_then(candle_interval)
                        else {
                            return Ok(error(400, "expected interval=5m,15m,1h,4h"));
                        };
                        candles::response(&pool.history, interval, now)?
                    }
                    "stats" if query.is_empty() => pool.volume.response(now),
                    "trades" if query.is_empty() => trades::response(&pool.history, now),
                    "book" | "stats" | "trades" => {
                        return Ok(error(400, "resource does not accept query parameters"));
                    }
                    _ => return Ok(error(404, "unknown market route")),
                }
            }
        };
        Ok((200, response))
    }

    fn reference(&self, now: i64) -> Result<(&Observation, Dec, Value)> {
        let mut pool = &self.primary;
        let mut latest = pool.latest()?;
        for secondary in self.pools().skip(1) {
            let other = secondary.latest()?;
            if other.time > latest.time {
                pool = secondary;
                latest = other;
            }
        }
        let mid = latest.pool.mid()?;
        Ok((
            latest,
            mid,
            json!({"venue": pool.venue, "price": text(mid),
                "source_time_ms": latest.time, "time_basis": BASIS, "status": freshness(latest.time, now),
                "block_hash": latest.hash,
            }),
        ))
    }

    fn quotes(&self, size: Dec, window: i64, now: i64) -> Result<Value> {
        let (reference, mid, reference_mid) = self.reference(now)?;
        let first = (reference.time / MINUTE * MINUTE - window + MINUTE).max(0);
        let mut ranking = Vec::new();
        let mut venues = Vec::new();
        for pool in self.pools() {
            venues.push(pool.quote_series(size, first, reference.time, now)?);
            let latest = pool.latest()?;
            if latest.number == reference.number
                && latest.hash == reference.hash
                && freshness(latest.time, now) == "ok"
                && let (Quote::Priced { net: bid, .. }, Quote::Priced { net: ask, .. }) =
                    latest.pool.quote(size)?
            {
                ranking.push(ranking_row(pool.venue, latest.time, bid, ask, mid)?);
            }
        }
        ranking.sort_by(|(left, _), (right, _)| left.compare(right));
        let ranking = ranking.into_iter().map(|(_, row)| row).collect::<Vec<_>>();
        Ok(json!({
            "pair": PAIR, "captured": true, "size": text(size), "window_ms": window,
            "reference_mid": reference_mid, "venues": venues, "ranking": ranking,
        }))
    }

    fn depth(&self, now: i64) -> Result<Value> {
        let (_, mid, reference_mid) = self.reference(now)?;
        let venues = self
            .pools()
            .map(|pool| pool.depth_side(now, mid))
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({
            "pair": PAIR, "captured": true, "reference_mid": reference_mid, "venues": venues,
        }))
    }
}

impl PoolReplay {
    fn parse(
        venue: &'static str,
        contract: &'static str,
        snapshots: Vec<Snapshot>,
        now: i64,
    ) -> Result<Self> {
        if !(1..=MAX_SNAPSHOTS).contains(&snapshots.len()) {
            return Err("invalid number of replay snapshots".into());
        }
        let mut history: Vec<Observation> = Vec::new();
        let mut hashes = HashSet::new();
        for snapshot in snapshots {
            let time = snapshot.block_timestamp_ms;
            if time <= 0
                || time > now
                || time < now.saturating_sub(CAPTURE_AGE)
                || time % 1000 != 0
                || snapshot.block_number == 0
                || !valid_hash(&snapshot.block_hash)
                || snapshot
                    .parent_hash
                    .as_deref()
                    .is_some_and(|hash| !valid_hash(hash))
                || !hashes.insert(snapshot.block_hash.to_ascii_lowercase())
                || history.last().is_some_and(|previous| {
                    time <= previous.time || snapshot.block_number <= previous.number
                })
            {
                return Err("invalid or unordered replay block".into());
            }
            let pool = reserves(&snapshot.get_reserves_result)?;
            let hash = snapshot.block_hash.to_ascii_lowercase();
            let trades = snapshot
                .swap_logs
                .map(|logs| trades::BlockTrades::decode(logs, &hash, time))
                .transpose()?;
            history.push(Observation {
                number: snapshot.block_number,
                hash,
                parent_hash: snapshot.parent_hash.map(|hash| hash.to_ascii_lowercase()),
                time,
                pool,
                trades,
            });
        }
        if history
            .last()
            .is_some_and(|row| row.time < now.saturating_sub(RETENTION))
        {
            return Err("market replay newest block is outside retention".into());
        }
        let volume = stats::Volume::from_capture(&history)?;
        Ok(Self {
            venue,
            contract,
            history,
            volume,
        })
    }

    fn check_shared_blocks(&self, other: &Self) -> Result<()> {
        for row in &other.history {
            if let Ok(index) = self
                .history
                .binary_search_by_key(&row.number, |block| block.number)
            {
                let shared = self
                    .history
                    .get(index)
                    .ok_or("missing shared replay block")?;
                if shared.hash != row.hash
                    || shared.time != row.time
                    || matches!((&shared.parent_hash, &row.parent_hash), (Some(a), Some(b)) if a != b)
                {
                    return Err("conflicting shared replay block".into());
                }
            }
        }
        Ok(())
    }

    fn metadata(&self) -> Value {
        let name = if self.venue == VENUE {
            "Captured WETH/USDC pool"
        } else {
            "Captured WETH/USDC pool 2"
        };
        json!({
            "id": self.venue, "kind": "amm", "symbol": "WETH/USDC",
            "name": name, "instrument": "spot", "native_quote_currency": "USDC",
        })
    }

    fn latest(&self) -> Result<&Observation> {
        self.history
            .last()
            .ok_or_else(|| "empty market replay".into())
    }

    fn ladder(&self, now: i64) -> Result<Value> {
        let observation = self.latest()?;
        let pool = &observation.pool;
        let quotes = amm::SIZES.into_iter().map(|size| {
            let (bid, ask) = pool.quote_views(Dec::parse(size)?)?;
            Ok(json!({"size": size, "source_time_ms": observation.time, "bid": bid, "ask": ask}))
        }).collect::<Result<Vec<_>>>()?;
        Ok(json!({
            "status": freshness(observation.time, now), "source_time_ms": observation.time,
            "time_basis": BASIS, "block": format!("0x{:x}", observation.number),
            "block_hash": observation.hash, "chain_id": CHAIN_ID, "pool": self.contract,
            "pool_identity_pinned": true, "execution_supported": false,
            "base_token": WETH.identity_view(), "quote_token": USDC_TOKEN.identity_view(),
            "price_impact_basis": "post_trade_marginal_vs_pre_trade",
            "fee": fee(), "quotes": quotes,
            "base_reserve": text(amm::decimal_units(&pool.base, 18)?), "quote_reserve": text(amm::decimal_units(&pool.counter, 6)?),
            "curve": "constant_product",
        }))
    }

    fn quote_series(&self, size: Dec, first: i64, end: i64, now: i64) -> Result<Value> {
        let mut history = self
            .history
            .iter()
            .filter(|row| row.time >= first)
            .peekable();
        let mut points = Vec::new();
        for minute in (first..=end).step_by(MINUTE as usize) {
            let mut observed = None;
            while history.peek().is_some_and(|row| row.time < minute + MINUTE) {
                observed = history.next();
            }
            let (bid, ask) = match observed {
                Some(row) => row.pool.quote(size)?,
                None => (Quote::Unavailable("missing"), Quote::Unavailable("missing")),
            };
            points.push(json!({
                "sample_time_ms": observed.map_or(minute, |row| row.time),
                "source_time_ms": observed.map(|row| row.time), "time_basis": BASIS,
                "bid": bid.view(), "ask": ask.view(),
            }));
        }
        Ok(json!({"venue": self.venue, "fee": fee(), "points": points,
            "status": freshness(self.latest()?.time, now),
        }))
    }

    fn depth_side(&self, now: i64, mid: Dec) -> Result<Value> {
        let latest = self.latest()?;
        Ok(json!({
            "venue": self.venue, "status": freshness(latest.time, now),
            "source_time_ms": latest.time, "time_basis": BASIS, "fee": fee(),
            "block_hash": latest.hash,
            "bids": latest.pool.depth_side(mid, false)?, "asks": latest.pool.depth_side(mid, true)?,
        }))
    }
}

fn is_linked(blocks: &[Observation]) -> bool {
    blocks.windows(2).all(|pair| {
        matches!(pair, [left, right]
            if left.number.checked_add(1) == Some(right.number)
                && right.parent_hash.as_deref() == Some(left.hash.as_str()))
    })
}

fn valid_hash(value: &str) -> bool {
    value.strip_prefix("0x").is_some_and(|hash| {
        hash.len() == 64
            && hash.bytes().all(|c| c.is_ascii_hexdigit())
            && hash.bytes().any(|c| c != b'0')
    })
}

fn reserves(result: &str) -> Result<amm::Pool> {
    let (base, counter) = amm::state::decode_reserves(result)?;
    let pool = amm::Pool { base, counter };
    if !pool.mid()?.compare(&Dec::parse("0")?).is_gt() {
        return Err("pool reserve ratio below display precision".into());
    }
    Ok(pool)
}

fn fee() -> Value {
    json!({"kind": "pool_input_fee", "bps": "30",
        "label": "Captured constant-product curve · 30 bps pool fee · excludes gas"})
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) const START: i64 = 1_767_225_600_000;

    pub(super) fn snapshot(number: u64, time: i64, usdc: u128) -> Value {
        let weth = 1_000_000_000_000_000_000_000_u128;
        json!({
            "block_number": number, "block_hash": format!("0x{number:064x}"),
            "block_timestamp_ms": time,
            "get_reserves_result": format!("0x{usdc:064x}{weth:064x}{:064x}", 0),
        })
    }

    pub(super) fn capture(rows: Vec<Value>) -> Value {
        json!({"chain_id": 1, "contract": CONTRACT, "snapshots": rows})
    }

    #[test]
    fn replay_load_confines_capture_and_hides_decoder_values() -> Result<()> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let capture_path = root.path().join("market-replay.json");
        let outside_path = outside.path().join("market-replay.json");
        let bytes = serde_json::to_vec(&capture(vec![snapshot(20, START, 2_500_000_000_000)]))?;
        std::fs::write(&outside_path, &bytes)?;
        std::os::unix::fs::symlink(&outside_path, &capture_path)?;
        assert!(Replay::load(root.path(), OsStr::new("market-replay.json"), START).is_err());
        assert!(Replay::load(root.path(), outside_path.as_os_str(), START).is_err());
        assert!(Replay::load(root.path(), OsStr::new("../market-replay.json"), START).is_err());
        std::fs::remove_file(&capture_path)?;

        std::fs::write(&capture_path, br#"{"chain_id":"private-fixture-value"}"#)?;
        let error = Replay::load(root.path(), OsStr::new("market-replay.json"), START)
            .err()
            .ok_or("malformed fixture was accepted")?;
        assert_eq!(error.to_string(), "invalid market replay capture");
        std::fs::write(capture_path, bytes)?;
        assert!(Replay::load(root.path(), OsStr::new("market-replay.json"), START).is_ok());
        Ok(())
    }

    #[test]
    fn captured_quotes_bind_to_a_read_only_catalog_instrument() -> Result<()> {
        use glitch_feeds::instrument_catalog::{AdmissionError, Catalog, Operation};

        let root = tempfile::tempdir()?;
        let name = "market-replay.json";
        let mut row = snapshot(20, START, 2_500_000);
        set_field(
            &mut row,
            "get_reserves_result",
            json!(format!(
                "0x{:064x}{:064x}{:064x}",
                2_500_000,
                10_u128.pow(18),
                0
            )),
        )?;
        std::fs::write(
            root.path().join(name),
            serde_json::to_vec(&capture(vec![row]))?,
        )?;
        let source = source::ReplaySource::start(root.path(), OsStr::new(name), START, false)?;
        let catalog = Catalog::discover(&[&source])?;
        let instrument = catalog
            .instruments()
            .next()
            .ok_or("missing replay instrument")?;
        assert_eq!(
            catalog.revalidate(catalog.revision(), &instrument.id, &[Operation::Quotes]),
            Ok(())
        );
        assert_eq!(
            catalog.revalidate(catalog.revision(), &instrument.id, &[Operation::LimitOrder]),
            Err(AdmissionError::Unsupported(Operation::LimitOrder))
        );

        let replay = source.snapshot()?;
        let path = "/api/markets/ETH-USDC/venues/captured-pool/book";
        let (status, book) = replay.route(path, "", START)?;
        assert_eq!(status, 200);
        for (field, expected) in [
            ("/status", json!("ok")),
            ("/pool", json!(instrument.id.native_id)),
            ("/chain_id", json!(1)),
            ("/block", json!("0x14")),
            ("/block_hash", json!(format!("0x{:064x}", 20))),
            ("/base_token", json!({"id": WETH.address, "decimals": 18})),
            (
                "/quote_token",
                json!({"id": USDC_TOKEN.address, "decimals": 6}),
            ),
            ("/execution_supported", json!(false)),
            ("/pool_identity_pinned", json!(true)),
            (
                "/price_impact_basis",
                json!("post_trade_marginal_vs_pre_trade"),
            ),
            ("/quotes/2/size", json!("1")),
            ("/quotes/2/bid/direction", json!("sell_base")),
            ("/quotes/2/bid/price", json!("1.24812200")),
            ("/quotes/2/bid/price_impact_bps", json!("-7500.000000")),
            ("/quotes/2/ask/direction", json!("buy_base")),
            ("/quotes/2/ask/status", json!("insufficient_depth")),
            ("/quotes/1/ask/price_impact_bps", json!("2345.679012")),
        ] {
            assert_eq!(book.pointer(field), Some(&expected), "{field}");
        }
        assert!(book.pointer("/quotes/2/ask/price_impact_bps").is_none());
        assert_eq!(
            replay.route(path, "", START + 3 * MINUTE)?.1.get("status"),
            Some(&json!("stale"))
        );
        Ok(())
    }

    #[test]
    fn captured_routes_keep_missing_minutes_and_stale_blocks_visible() -> Result<()> {
        let first = START + 12_000;
        let newest = START + 132_000;
        let body = capture(vec![
            snapshot(20, first, 2_500_000_000_000),
            snapshot(21, newest, 2_600_000_000_000),
        ]);
        let data = Replay::parse(&serde_json::to_vec(&body)?, newest)?;
        let (_, book) = data.route(
            "/api/markets/ETH-USDC/venues/captured-pool/book",
            "",
            newest,
        )?;
        assert_eq!(book.get("block"), Some(&json!("0x15")));
        assert_eq!(book.get("source_time_ms"), Some(&json!(newest)));
        let gross_bid = book
            .pointer("/quotes/2/bid/gross_price")
            .and_then(Value::as_str)
            .ok_or("missing gross bid")?;
        assert!(
            Dec::parse(gross_bid)?
                .compare(&Dec::parse("2597.402597")?)
                .is_eq()
        );
        let (_, current) =
            data.route("/api/markets/ETH-USDC/quotes", "size=1&window=5m", newest)?;
        assert_eq!(current.pointer("/ranking/0/venue"), Some(&json!(VENUE)));

        let later = newest + 180_000;
        let (_, quotes) = data.route("/api/markets/ETH-USDC/quotes", "size=1&window=5m", later)?;
        assert_eq!(
            quotes.pointer("/venues/0/points/2/source_time_ms"),
            Some(&json!(first))
        );
        assert_eq!(
            quotes.pointer("/venues/0/points/3/bid/status"),
            Some(&json!("missing"))
        );
        assert_eq!(
            quotes.pointer("/venues/0/points/3/source_time_ms"),
            Some(&Value::Null)
        );
        assert_eq!(
            quotes.pointer("/venues/0/points/4/source_time_ms"),
            Some(&json!(newest))
        );
        assert_eq!(
            quotes.pointer("/venues/0/points/4/ask/status"),
            Some(&json!("ok"))
        );
        assert_eq!(quotes.get("ranking"), Some(&json!([])));
        let (_, depth) = data.route("/api/markets/ETH-USDC/depth", "", later)?;
        assert_eq!(
            depth.pointer("/reference_mid/status"),
            Some(&json!("stale"))
        );
        let mid = depth
            .pointer("/reference_mid/price")
            .and_then(Value::as_str)
            .ok_or("missing reserve midpoint")?;
        assert!(Dec::parse(mid)?.compare(&Dec::parse("2600")?).is_eq());
        assert_eq!(
            depth.pointer("/venues/0/asks/0/cumulative_size"),
            Some(&json!("0.01"))
        );
        for (resource, query) in [("trades", ""), ("stats", ""), ("candles", "interval=1h")] {
            let (_, result) = data.route(
                &format!("/api/markets/ETH-USDC/venues/captured-pool/{resource}"),
                query,
                newest,
            )?;
            assert_eq!(result.get("status"), Some(&json!("not_supported")));
        }
        Ok(())
    }

    #[test]
    fn compares_two_captured_pools_on_a_shared_block() -> Result<()> {
        let mut body = capture(vec![snapshot(21, START, 2_500_000_000_000)]);
        set_field(
            &mut body,
            "secondary",
            json!({
                "contract": SECOND_CONTRACT,
                "snapshots": [snapshot(21, START, 1_300_000_000_000)],
            }),
        )?;
        let parse = |body: &Value| Replay::parse(&serde_json::to_vec(body)?, START);
        let data = parse(&body)?;
        assert_eq!(
            data.metadata().pointer("/venues/1/id"),
            Some(&json!(SECOND_VENUE))
        );
        let quotes = |data: &Replay, now| {
            data.route("/api/markets/ETH-USDC/quotes", "size=1&window=5m", now)
        };
        let (_, ranked) = quotes(&data, START)?;
        assert_eq!(ranked.pointer("/reference_mid/venue"), Some(&json!(VENUE)));
        assert_eq!(
            ranked.pointer("/ranking/0/venue"),
            Some(&json!(SECOND_VENUE))
        );
        assert_eq!(ranked.pointer("/ranking/1/venue"), Some(&json!(VENUE)));
        assert_eq!(
            quotes(&data, START + 3 * MINUTE)?.1.get("ranking"),
            Some(&json!([]))
        );
        let (_, depth) = data.route("/api/markets/ETH-USDC/depth", "", START)?;
        assert_eq!(
            depth.pointer("/venues/1/source_time_ms"),
            Some(&json!(START))
        );
        let offset = depth
            .pointer("/venues/1/asks/0/offset_bps")
            .and_then(Value::as_str)
            .ok_or("missing secondary depth offset")?;
        assert!(Dec::parse(offset)?.compare(&Dec::parse("-4000")?).is_lt());

        let mut shifted = body.clone();
        let other_time = START - MINUTE;
        *shifted
            .pointer_mut("/secondary/snapshots/0")
            .ok_or("missing secondary snapshot")? = snapshot(20, other_time, 1_300_000_000_000);
        let (_, quotes) = quotes(&parse(&shifted)?, START)?;
        assert_eq!(quotes.pointer("/ranking/0/venue"), Some(&json!(VENUE)));
        assert!(quotes.pointer("/ranking/1").is_none());
        assert_eq!(
            quotes.pointer("/venues/1/points/3/source_time_ms"),
            Some(&json!(other_time))
        );
        assert_eq!(
            quotes.pointer("/venues/1/points/4/bid/status"),
            Some(&json!("missing"))
        );

        *shifted
            .pointer_mut("/secondary/snapshots/0/block_number")
            .ok_or("missing block number")? = json!(21);
        assert!(parse(&shifted).is_err());
        *body
            .pointer_mut("/secondary/contract")
            .ok_or("missing secondary contract")? = json!(CONTRACT);
        assert!(parse(&body).is_err());
        Ok(())
    }

    const TRADES: &str = "/api/markets/ETH-USDC/venues/captured-pool/trades";
    const CANDLES: &str = "/api/markets/ETH-USDC/venues/captured-pool/candles";

    const STATS: &str = "/api/markets/ETH-USDC/venues/captured-pool/stats";

    #[test]
    fn captured_volume_accepts_full_day_at_twelve_second_cadence() -> Result<()> {
        let start = START - RETENTION;
        let weth = 10u128.pow(18);
        let mut rows = Vec::new();
        for index in 0..=7_200 {
            let block = 20 + index;
            let time = start + i64::try_from(index)? * 12_000;
            let swaps = match index {
                0 => vec![log(0, [2_450_000_000, 0, 0, weth])],
                1 => vec![log(0, [0, weth / 2, 1_200_000_000, 0])],
                7_200 => vec![log(0, [2_450_000_000, 0, 0, weth])],
                _ => vec![],
            };
            let mut row = with_swaps(block, time, swaps)?;
            set_field(
                &mut row,
                "parent_hash",
                json!(format!("0x{:064x}", block - 1)),
            )?;
            rows.push(row);
        }
        let root = tempfile::tempdir()?;
        let name = "market-replay.json";
        let mut batches = Vec::new();
        for (index, batch) in rows.chunks(16).enumerate() {
            let path = root.path().join(format!("batch-{index}.json"));
            std::fs::write(&path, serde_json::to_vec(&capture(batch.to_vec()))?)?;
            batches.push(path);
        }
        let now = START + 3 * MINUTE;
        let mut bytes = assembly::assemble(batches.into_iter().rev(), now)?;
        bytes.push(b'\n');
        std::fs::write(root.path().join(name), bytes)?;
        let data = Replay::load(root.path(), OsStr::new(name), now)?;
        let (_, stats) = data.route(STATS, "", START)?;
        assert_eq!(
            stats.get("volume_24h"),
            Some(&json!({
                "status": "ok", "source_time_ms": START, "time_basis": "block",
                "value": "1.500000000000000000", "unit": "WETH",
            }))
        );
        assert_eq!(
            stats.pointer("/funding/status"),
            Some(&json!("not_supported"))
        );
        assert_eq!(
            data.route(STATS, "", now)?.1.pointer("/volume_24h/status"),
            Some(&json!("stale"))
        );
        assert_eq!(data.route(STATS, "window=1h", now)?.0, 400);
        Ok(())
    }

    #[test]
    fn captured_volume_distinguishes_complete_zero_from_missing_coverage() -> Result<()> {
        let mut end = with_swaps(21, START, vec![])?;
        set_field(&mut end, "parent_hash", json!(format!("0x{:064x}", 20)))?;
        let check = |rows, status| -> Result<()> {
            let data = Replay::parse(&serde_json::to_vec(&capture(rows))?, START)?;
            let (_, result) = data.route(STATS, "", START)?;
            let expected = if status == "ok" {
                json!({"status": "ok", "value": "0", "unit": "WETH",
                    "source_time_ms": START, "time_basis": "block"})
            } else {
                json!({"status": status})
            };
            assert_eq!(result.get("volume_24h"), Some(&expected));
            Ok(())
        };
        let anchor = snapshot(20, START - RETENTION - 12_000, 2_500_000_000_000);
        check(vec![anchor.clone(), end.clone()], "ok")?;
        check(vec![end.clone()], "missing")?;
        let mut bad_parent = end.clone();
        set_field(
            &mut bad_parent,
            "parent_hash",
            json!(format!("0x{:064x}", 19)),
        )?;
        check(vec![anchor.clone(), bad_parent], "missing")?;
        let mut missing_block = end.clone();
        set_field(&mut missing_block, "block_number", json!(22))?;
        check(vec![anchor.clone(), missing_block], "missing")?;
        let mut unknown_logs = end.clone();
        set_field(&mut unknown_logs, "swap_logs", Value::Null)?;
        let sampled_anchor = with_swaps(20, START - RETENTION, vec![])?;
        check(vec![sampled_anchor, unknown_logs], "missing")?;
        set_field(&mut end, "swap_logs", json!([log(0, [1, 1, 1, 1])]))?;
        check(vec![anchor, end], "missing")?;
        Ok(())
    }

    fn log(index: u64, amounts: [u128; 4]) -> Value {
        let [a, b, c, d] = amounts;
        json!({"log_index": index, "data": format!("0x{a:064x}{b:064x}{c:064x}{d:064x}")})
    }

    fn with_swaps(block: u64, time: i64, logs: Vec<Value>) -> Result<Value> {
        let mut row = snapshot(block, time, 2_500_000_000_000);
        set_field(&mut row, "swap_logs", json!(logs))?;
        Ok(row)
    }

    pub(super) fn set_field(row: &mut Value, key: &str, value: Value) -> Result<()> {
        drop(
            row.as_object_mut()
                .ok_or("missing snapshot object")?
                .insert(key.into(), value),
        );
        Ok(())
    }

    pub(super) fn candle_capture() -> Result<Vec<Value>> {
        let weth = 10u128.pow(18);
        let mut rows = vec![
            snapshot(20, START - 12_000, 2_500_000_000_000),
            with_swaps(
                21,
                START,
                vec![
                    log(5, [2_450_000_000, 0, 0, weth]),
                    log(2, [0, weth / 2, 1_200_000_000, 0]),
                ],
            )?,
            with_swaps(
                22,
                START + 12_000,
                vec![log(0, [2_350_000_000, 0, 0, weth])],
            )?,
            with_swaps(23, START + 24_000, vec![])?,
            snapshot(24, START + 5 * MINUTE, 2_500_000_000_000),
        ];
        for (index, row) in (20_u64..).zip(rows.iter_mut().skip(1)) {
            set_field(row, "parent_hash", json!(format!("0x{index:064x}")))?;
        }
        Ok(rows)
    }

    #[test]
    fn captured_candles_use_linked_blocks_and_log_order() -> Result<()> {
        let end = START + 5 * MINUTE;
        let rows = candle_capture()?;
        let data = Replay::parse(&serde_json::to_vec(&capture(rows))?, end)?;
        let (status, chart) = data.route(CANDLES, "interval=5m", end)?;
        assert_eq!(status, 200);
        assert_eq!(chart.get("status"), Some(&json!("ok")));
        assert_eq!(chart.get("source_time_ms"), Some(&json!(START + 12_000)));
        assert_eq!(
            chart
                .get("candles")
                .and_then(Value::as_array)
                .and_then(|rows| rows.last()),
            Some(&json!({
                "status": "ok", "start_ms": START, "end_ms": end,
                "source_time_ms": START + 12_000, "open": "2400.00000000",
                "high": "2450.00000000", "low": "2350.00000000",
                "close": "2350.00000000", "volume": "2.500000000000000000",
            }))
        );
        assert_eq!(
            data.route(CANDLES, "interval=5m", end + 5 * MINUTE)?
                .1
                .get("status"),
            Some(&json!("stale"))
        );
        assert_eq!(
            data.route(CANDLES, "interval=15m", end + 10 * MINUTE)?
                .1
                .get("status"),
            Some(&json!("missing"))
        );
        assert_eq!(data.route(CANDLES, "interval=1m", end)?.0, 400);
        Ok(())
    }

    #[test]
    fn captured_candles_reject_gaps_unknown_logs_and_partial_buckets() -> Result<()> {
        let now = START + 5 * MINUTE;
        let check = |rows| -> Result<()> {
            let data = Replay::parse(&serde_json::to_vec(&capture(rows))?, now)?;
            let (_, chart) = data.route(CANDLES, "interval=5m", now)?;
            assert_eq!(chart.get("status"), Some(&json!("missing")));
            assert_eq!(chart.get("source_time_ms"), Some(&Value::Null));
            let last = chart
                .get("candles")
                .and_then(Value::as_array)
                .and_then(|rows| rows.last());
            assert_eq!(
                last,
                Some(&json!({"status": "missing", "start_ms": START, "end_ms": now}))
            );
            Ok(())
        };
        let sample = candle_capture()?;
        check(sample.iter().skip(1).cloned().collect())?;
        check(sample.iter().take(4).cloned().collect())?;
        let mut wrong_parent = sample.clone();
        wrong_parent.get_mut(2).ok_or("missing fixture block")?["parent_hash"] =
            json!(format!("0x{:064x}", 19));
        check(wrong_parent)?;
        let mut gap = sample.clone();
        gap.remove(2);
        gap.get_mut(2).ok_or("missing fixture block")?["parent_hash"] =
            json!(format!("0x{:064x}", 21));
        check(gap)?;
        let mut unknown = sample.clone();
        unknown.get_mut(2).ok_or("missing fixture block")?["swap_logs"] = Value::Null;
        check(unknown)?;
        let mut omitted = sample.clone();
        omitted.get_mut(2).ok_or("missing fixture block")?["swap_logs"] =
            json!([log(0, [0, 100, 0, 50])]);
        check(omitted)?;
        let mut empty = sample;
        empty.get_mut(1).ok_or("missing fixture block")?["swap_logs"] = json!([]);
        empty.get_mut(2).ok_or("missing fixture block")?["swap_logs"] = json!([]);
        check(empty)?;
        Ok(())
    }

    #[test]
    fn captured_trades_preserve_block_order_direction_and_coverage() -> Result<()> {
        let weth = 10u128.pow(18);
        let buy = log(12, [2_450_000_000, 0, 0, weth]);
        let sell = log(2, [0, weth / 2, 1_200_000_000, 0]);
        let complex = log(3, [0, weth, 0, weth / 2]);
        let now = START + 24_000;
        let data = Replay::parse(
            &serde_json::to_vec(&capture(vec![
                with_swaps(20, START, vec![buy, complex, sell])?,
                with_swaps(21, START + 12_000, vec![])?,
                snapshot(22, now, 2_500_000_000_000),
            ]))?,
            now,
        )?;
        let (_, trades) = data.route(TRADES, "", now)?;
        assert_eq!(trades.get("status"), Some(&json!("ok")));
        assert_eq!(trades.get("coverage"), Some(&json!("sampled_blocks")));
        assert_eq!(
            trades.get("latest_sampled_block_time_ms"),
            Some(&json!(START + 12_000))
        );
        assert_eq!(trades.get("source_time_ms"), Some(&json!(START)));
        assert_eq!(trades.get("omitted_swaps"), Some(&json!(1)));
        assert_eq!(trades.get("truncated"), Some(&json!(false)));
        let id = |index| format!("0x{:064x}:{index}", 20);
        assert_eq!(
            trades.get("trades"),
            Some(&json!([
                {"id": id(2), "source_time_ms": START, "side": "sell", "price": "2400.00000000", "size": "0.500000000000000000"},
                {"id": id(12), "source_time_ms": START, "side": "buy", "price": "2450.00000000", "size": "1.000000000000000000"},
            ]))
        );
        assert_eq!(
            data.route(TRADES, "", START + 180_000)?.1.get("status"),
            Some(&json!("stale"))
        );
        assert_eq!(data.route(TRADES, "window=5m", now)?.0, 400);
        Ok(())
    }

    #[test]
    fn captured_trades_keep_empty_arrays_bound_rows_and_reject_invalid_logs() -> Result<()> {
        let data = Replay::parse(
            &serde_json::to_vec(&capture(vec![with_swaps(20, START, vec![])?]))?,
            START,
        )?;
        assert_eq!(
            data.route(TRADES, "", START)?.1.get("trades"),
            Some(&json!([]))
        );
        let trade = |index| log(index, [2_450_000_000, 0, 0, 10u128.pow(18)]);
        let parse = |logs| {
            Replay::parse(
                &serde_json::to_vec(&capture(vec![with_swaps(20, START, logs)?]))?,
                START,
            )
        };
        let (_, bounded) = parse((0..51).map(trade).collect())?.route(TRADES, "", START)?;
        assert_eq!(bounded.get("truncated"), Some(&json!(true)));
        let rows = bounded
            .get("trades")
            .and_then(Value::as_array)
            .ok_or("missing rows")?;
        assert_eq!(rows.len(), 50);
        assert_eq!(
            rows.first().and_then(|row| row.get("id")),
            Some(&json!(format!("0x{:064x}:1", 20)))
        );
        for invalid in [
            vec![trade(1), trade(1)],
            vec![json!({"log_index": 0, "data": "0x12"})],
            vec![log(0, [0, 0, 0, 1])],
            vec![log(0, [1 << 112, 0, 0, 1])],
            (0..257).map(trade).collect(),
        ] {
            assert!(parse(invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn small_pool_depth_stops_before_reserve_exhaustion() -> Result<()> {
        let atomic_weth = 10_000_000_000_000_001_u128;
        let pool = reserves(&format!(
            "0x{:064x}{atomic_weth:064x}{:064x}",
            26_000_000, 0
        ))?;
        let asks = pool.depth_side(pool.mid()?, true)?;
        assert_eq!(asks.len(), 1);
        assert_eq!(
            asks.first().and_then(|row| row.get("cumulative_size")),
            Some(&json!("0.01"))
        );
        let (_, ask) = pool.quote(Dec::parse("1")?)?;
        assert_eq!(ask.view().get("status"), Some(&json!("insufficient_depth")));
        Ok(())
    }

    #[test]
    fn capture_rejects_bad_identity_order_and_abi() -> Result<()> {
        let row = || snapshot(20, START, 2_500_000_000_000);
        let mut wrong_chain = capture(vec![row()]);
        *wrong_chain
            .get_mut("chain_id")
            .ok_or("missing chain field")? = json!(10);
        let mut wrong_pool = capture(vec![row()]);
        *wrong_pool.get_mut("contract").ok_or("missing pool field")? = json!("0x00");
        let mut invalid_abi = row();
        *invalid_abi
            .get_mut("get_reserves_result")
            .ok_or("missing reserves field")? =
            json!(format!("0x{1:064x}{1:064x}{0:064x}", 1_u64 << 32, 1));
        for invalid in [
            wrong_chain,
            wrong_pool,
            capture(vec![row(), row()]),
            capture(vec![
                snapshot(1, START - CAPTURE_AGE - 1000, 2_500_000_000_000),
                row(),
            ]),
            capture(vec![snapshot(21, START + 12_000, 1)]),
            capture(vec![snapshot(20, START, 0)]),
            capture(vec![invalid_abi]),
        ] {
            assert!(Replay::parse(&serde_json::to_vec(&invalid)?, START).is_err());
        }
        Ok(())
    }
}
