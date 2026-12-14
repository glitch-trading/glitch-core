use std::{cmp::Ordering, collections::BTreeMap, path::Path};

use glitch_num::{Dec, RoundingMode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Result,
    coverage::AssetClass,
    http::{Api, Response, error},
};

mod amm;
mod coinbase_stats;
pub(crate) mod instruments;
mod live;
pub(crate) mod recordings;
pub(crate) mod replay;

const MINUTE: i64 = 60_000;
const RETENTION: i64 = 24 * 60 * MINUTE;
const STALE_AFTER: i64 = 2 * MINUTE;
const ROUND: RoundingMode = RoundingMode::HalfEven;
const VENUES: [Venue; 3] = [Venue::Hyperliquid, Venue::Binance, Venue::Coinbase];

#[derive(Clone, Copy)]
enum Venue {
    Hyperliquid,
    Binance,
    Coinbase,
}

impl Venue {
    fn id(self) -> &'static str {
        match self {
            Self::Hyperliquid => "hyperliquid",
            Self::Binance => "binance",
            Self::Coinbase => "coinbase",
        }
    }
}

pub(crate) fn company_market(pair: &str, venue: &str) -> bool {
    pair == "BTC-USD" && VENUES.iter().any(|entry| entry.id() == venue)
}

pub(crate) struct MarketData {
    spot: Option<live::LiveMarkets>,
    replay: Option<replay::source::ReplaySource>,
    recorded: Option<recordings::pairs::RecordedMarkets>,
}

impl MarketData {
    pub(crate) fn from_env(root: &Path, sources: &recordings::Sources) -> Result<Option<Self>> {
        let capture = std::env::var_os("GLITCH_MARKET_REPLAY_FILE").filter(|name| !name.is_empty());
        let reload = match std::env::var("GLITCH_MARKET_REPLAY_RELOAD").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("" | "false") => false,
            Ok("true") => true,
            _ => return Err("GLITCH_MARKET_REPLAY_RELOAD must be true or false".into()),
        };
        if reload && capture.is_none() {
            return Err("market replay reload requires a capture".into());
        }
        let recorded = recordings::pairs::RecordedMarkets::new(root, sources)?;
        let replay = capture
            .map(|name| {
                replay::source::ReplaySource::start(root, &name, crate::http::now_ms()?, reload)
            })
            .transpose()?;
        let live_fee =
            std::env::var("GLITCH_MARKET_COINBASE_TAKER_BPS").or_else(|failure| match failure {
                std::env::VarError::NotPresent => Ok(String::new()),
                other => Err(other),
            })?;
        let spot = if live_fee.is_empty() {
            None
        } else {
            let pairs =
                std::env::var("GLITCH_MARKET_SPOT_PAIRS").or_else(|failure| match failure {
                    std::env::VarError::NotPresent => Ok("BTC-USD".into()),
                    other => Err(other),
                })?;
            reject_overlap(recorded.as_ref(), &pairs)?;
            Some(live::LiveMarkets::start(parse_fee(&live_fee)?, &pairs)?)
        };
        Ok(
            (spot.is_some() || replay.is_some() || recorded.is_some()).then_some(Self {
                spot,
                replay,
                recorded,
            }),
        )
    }

    pub(crate) fn route(&self, path: &str, query: &str, now: i64) -> Result<Response> {
        let Self {
            spot,
            replay,
            recorded,
        } = self;
        if let Some(replay) = replay
            && path.starts_with("/api/markets/ETH-USDC/")
        {
            return replay.snapshot()?.route(path, query, now);
        }
        if path == "/api/markets" {
            if !query.is_empty() {
                return Ok(error(400, "markets does not accept query parameters"));
            }
            let (_, mut catalog) = if let Some(spot) = spot {
                spot.route(path, query, now)?
            } else {
                (
                    200,
                    json!({"markets": [], "retention_ms": RETENTION, "quote_sample_ms": MINUTE}),
                )
            };
            if let Some(replay) = replay {
                catalog
                    .get_mut("markets")
                    .and_then(Value::as_array_mut)
                    .ok_or("invalid market catalog")?
                    .push(replay.snapshot()?.metadata());
            }
            if let Some(recorded) = recorded {
                let fields = catalog.as_object_mut().ok_or("invalid market catalog")?;
                fields
                    .get_mut("markets")
                    .and_then(Value::as_array_mut)
                    .ok_or("invalid market catalog")?
                    .extend(recorded.catalog());
                let comparison = match fields.get("comparison").and_then(Value::as_str) {
                    Some(existing) => format!("{existing}. {}", recordings::pairs::COMPARISON),
                    None => recordings::pairs::COMPARISON.to_owned(),
                };
                drop(fields.insert("comparison".into(), json!(comparison)));
            }
            return Ok((200, catalog));
        }
        if let Some(recorded) = recorded
            && let Some(response) = recorded.route(path, query, now)?
        {
            return Ok(response);
        }
        match spot {
            Some(spot) => spot.route(path, query, now),
            None => Ok(error(
                404,
                "market data source is not enabled for this pair",
            )),
        }
    }

    #[cfg(test)]
    pub(crate) fn recorded_only(root: &Path, sources: &recordings::Sources) -> Result<Self> {
        Ok(Self {
            spot: None,
            replay: None,
            recorded: Some(
                recordings::pairs::RecordedMarkets::new(root, sources)?
                    .ok_or("no recorded venues")?,
            ),
        })
    }

    #[cfg(test)]
    pub(crate) fn replay_only(root: &Path, now: i64) -> Result<Self> {
        Ok(Self {
            replay: Some(replay::source::ReplaySource::start(
                root,
                "market-replay.json".as_ref(),
                now,
                false,
            )?),
            spot: None,
            recorded: None,
        })
    }
}

pub(crate) fn with_rwa_archives(api: &Api, (code, mut response): Response) -> Result<Response> {
    let Some(markets) = response.get_mut("markets").and_then(Value::as_array_mut) else {
        return Ok((code, response));
    };
    let visibility = api.queue.dataset_catalog()?;
    let mut by_symbol = BTreeMap::<_, Vec<_>>::new();
    for feed in api.registry.0.values() {
        if feed.asset_class == AssetClass::Rwa
            && feed.venue == "hyperliquid"
            && let Some(base) = feed.instrument.strip_prefix("xyz:")
            && !base.is_empty()
            && base.len() <= 120
            && base.bytes().all(|byte| byte.is_ascii_alphanumeric())
            && !visibility.get(&feed.id).is_some_and(|entry| entry.hidden)
        {
            by_symbol.entry(base).or_default().push(&feed.id);
        }
    }
    for (base, archives) in by_symbol {
        let pair = format!("xyz-{base}-USD");
        let symbol = format!("xyz:{base}");
        if let Some(venue) = markets
            .iter_mut()
            .filter(|market| market.get("pair").and_then(Value::as_str) == Some(pair.as_str()))
            .filter_map(|market| market.get_mut("venues").and_then(Value::as_array_mut))
            .flatten()
            .find(|venue| {
                venue.get("id").and_then(Value::as_str) == Some("hyperliquid")
                    && venue.get("symbol").and_then(Value::as_str) == Some(symbol.as_str())
            })
        {
            drop(
                venue
                    .as_object_mut()
                    .ok_or("invalid recorded venue")?
                    .insert("archives".into(), json!(archives)),
            );
            continue;
        }
        markets.push(json!({
            "pair": format!("xyz-{base}-USD"), "base": base, "quote": "USD", "class": "rwa",
            "venues": [{
                "id": "hyperliquid", "kind": "clob", "instrument": "perpetual",
                "symbol": format!("xyz:{base}"), "native_quote_currency": "USD",
                "archives": archives,
            }],
        }));
    }
    Ok((code, response))
}

fn reject_overlap(
    recorded: Option<&recordings::pairs::RecordedMarkets>,
    spot_pairs: &str,
) -> Result<()> {
    match recorded.and_then(|recorded| spot_pairs.split(',').find(|pair| recorded.serves(pair))) {
        Some(overlap) => Err(format!(
            "GLITCH_MARKET_SPOT_PAIRS lists {overlap}, which live recordings already serve"
        )
        .into()),
        None => Ok(()),
    }
}

fn parse_fee(raw: &str) -> Result<Dec> {
    let ceiling = Dec::parse("1000")?;
    decimal(raw)
        .filter(|value| !raw.starts_with('-') && value.compare(&ceiling) != Ordering::Greater)
        .ok_or_else(|| "taker fees must be decimals from 0 to 1000 bps".into())
}

fn ranking_row(venue: &str, source: i64, bid: Dec, ask: Dec, mid: Dec) -> Result<(Dec, Value)> {
    let spread = offset_bps(ask.checked_sub(&bid)?, mid)?;
    Ok((
        spread,
        json!({
            "venue": venue, "source_time_ms": source,
            "bid": text(bid), "ask": text(ask),
            "bid_bps": text(offset_bps(bid.checked_sub(&mid)?, mid)?),
            "ask_bps": text(offset_bps(ask.checked_sub(&mid)?, mid)?),
            "spread_bps": text(spread),
        }),
    ))
}

fn reference_view(venue: &str, book: &Book, mid: Dec, now: i64) -> Value {
    json!({
        "venue": venue, "price": text(mid), "source_time_ms": book.source_time_ms,
        "time_basis": book.time_basis, "status": freshness(book.source_time_ms, now),
    })
}

fn unsupported() -> Value {
    json!({"status": "not_supported"})
}

fn candle_interval(raw: &str) -> Option<i64> {
    match raw {
        "5m" => Some(5 * MINUTE),
        "15m" => Some(15 * MINUTE),
        "1h" => Some(60 * MINUTE),
        "4h" => Some(240 * MINUTE),
        _ => None,
    }
}

fn history_window(value: &str) -> Option<i64> {
    if value == "24h" {
        Some(RETENTION)
    } else {
        candle_interval(value)
    }
}

fn quote_query(query: &str) -> Option<(Dec, i64)> {
    let (mut size, mut window) = (None, None);
    for field in query.split('&') {
        match field.split_once('=')? {
            ("size", value) if size.is_none() => size = Some(positive(value)?),
            ("window", value) if window.is_none() => window = Some(history_window(value)?),
            _ => return None,
        }
    }
    Some((size?, window?))
}

fn decimal(raw: &str) -> Option<Dec> {
    bounded_decimal(raw, 14, 8)
}

fn bounded_decimal(raw: &str, whole_digits: usize, fractional_digits: usize) -> Option<Dec> {
    let digits = raw.strip_prefix('-').unwrap_or(raw);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.is_empty()
        || whole.len() > whole_digits
        || fraction.len() > fractional_digits
        || digits.ends_with('.')
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Dec::parse(raw).ok()
}

fn positive(raw: &str) -> Option<Dec> {
    let zero = Dec::parse("0").ok()?;
    decimal(raw).filter(|value| value.compare(&zero) == Ordering::Greater)
}

fn min(left: Dec, right: Dec) -> Dec {
    if left.compare(&right) == Ordering::Greater {
        right
    } else {
        left
    }
}

fn max(left: Dec, right: Dec) -> Dec {
    if left.compare(&right) == Ordering::Less {
        right
    } else {
        left
    }
}

fn text(value: Dec) -> String {
    value.to_canonical_string()
}

fn sample_times(latest: i64, window: i64) -> impl Iterator<Item = i64> {
    let first = (latest - window + MINUTE).max(0);
    (0..=((latest - first) / MINUTE)).map(move |index| first + index * MINUTE)
}

pub(crate) fn freshness(source: i64, now: i64) -> &'static str {
    match now.checked_sub(source) {
        Some(0..=STALE_AFTER) => "ok",
        Some(age) if age > STALE_AFTER => "stale",
        _ => "missing",
    }
}

#[derive(Clone, Copy)]
struct Level {
    price: Dec,
    size: Dec,
}

impl Level {
    fn parse(price: &str, size: &str) -> Result<Self> {
        Ok(Self {
            price: positive(price).ok_or("invalid market price")?,
            size: positive(size).ok_or("invalid market size")?,
        })
    }
}

struct Book {
    source_time_ms: i64,
    time_basis: &'static str,
    bids: Vec<Level>,
    asks: Vec<Level>,
}

impl Book {
    fn new(
        source_time_ms: i64,
        time_basis: &'static str,
        bids: Vec<Level>,
        asks: Vec<Level>,
    ) -> Result<Self> {
        if source_time_ms < 0
            || !(1..=100).contains(&bids.len())
            || !(1..=100).contains(&asks.len())
            || !bids.windows(2).all(
                |pair| matches!(pair, [a, b] if a.price.compare(&b.price) == Ordering::Greater),
            )
            || !asks
                .windows(2)
                .all(|pair| matches!(pair, [a, b] if a.price.compare(&b.price) == Ordering::Less))
            || !matches!((bids.first(), asks.first()), (Some(bid), Some(ask)) if bid.price.compare(&ask.price) == Ordering::Less)
        {
            return Err("invalid or crossed order book".into());
        }
        Ok(Self {
            source_time_ms,
            time_basis,
            bids,
            asks,
        })
    }

    fn mid(&self) -> Result<Dec> {
        let bid = self.bids.first().ok_or("missing bid")?;
        let ask = self.asks.first().ok_or("missing ask")?;
        Ok(bid
            .price
            .checked_add(&ask.price)?
            .div_round(&Dec::parse("2")?, -9, ROUND)?)
    }

    fn view(&self, now: i64) -> Result<Value> {
        let (bids, bid_total) = book_levels(&self.bids)?;
        let (asks, ask_total) = book_levels(&self.asks)?;
        let imbalance = bid_total.checked_sub(&ask_total)?.div_round(
            &bid_total.checked_add(&ask_total)?,
            -6,
            ROUND,
        )?;
        Ok(json!({
            "status": freshness(self.source_time_ms, now), "source_time_ms": self.source_time_ms,
            "time_basis": self.time_basis, "mid": text(self.mid()?), "imbalance": text(imbalance),
            "bids": bids, "asks": asks,
        }))
    }
}

fn book_levels(levels: &[Level]) -> Result<(Vec<Value>, Dec)> {
    let mut total = Dec::parse("0")?;
    let mut rows = Vec::with_capacity(levels.len());
    for level in levels {
        total = total.checked_add(&level.size)?;
        rows.push(json!({"price": text(level.price), "size": text(level.size), "cumulative_size": text(total)}));
    }
    Ok((rows, total))
}

fn fee_multiplier(fee: Dec, buy: bool) -> Result<Dec> {
    let rate = fee.div_round(&Dec::parse("10000")?, -12, ROUND)?;
    let one = Dec::parse("1")?;
    Ok(if buy {
        one.checked_add(&rate)?
    } else {
        one.checked_sub(&rate)?
    })
}

#[derive(Clone, Copy)]
enum Quote {
    Priced { net: Dec, gross: Dec },
    Insufficient(Dec),
    Unavailable(&'static str),
}

impl Quote {
    fn view(&self) -> Value {
        match *self {
            Self::Priced { net, gross } => json!({
                "status": "ok", "price": text(net), "gross_price": text(gross),
            }),
            Self::Insufficient(size) => json!({
                "status": "insufficient_depth", "available_size": text(size),
            }),
            Self::Unavailable(status) => json!({"status": status}),
        }
    }
}

fn quote(levels: &[Level], size: Dec, fee: Dec) -> Result<Quote> {
    let zero = Dec::parse("0")?;
    let mut remaining = size;
    let mut notional = zero;
    for level in levels {
        let take = min(remaining, level.size);
        notional = notional.checked_add(&take.mul_round(&level.price, -16, ROUND)?)?;
        remaining = remaining.checked_sub(&take)?;
        if remaining.compare(&zero) == Ordering::Equal {
            let net = notional.mul_round(&fee, -28, ROUND)?;
            return Ok(Quote::Priced {
                net: net.div_round(&size, -8, ROUND)?,
                gross: notional.div_round(&size, -8, ROUND)?,
            });
        }
    }
    Ok(Quote::Insufficient(size.checked_sub(&remaining)?))
}

fn offset_bps(delta: Dec, mid: Dec) -> Result<Dec> {
    Ok(delta
        .mul_round(&Dec::parse("10000")?, -9, ROUND)?
        .div_round(&mid, -6, ROUND)?)
}

fn depth_levels(levels: &[Level], mid: Dec) -> Result<Vec<Value>> {
    let mut total = Dec::parse("0")?;
    levels.iter().map(|level| {
        total = total.checked_add(&level.size)?;
        let offset = offset_bps(level.price.checked_sub(&mid)?, mid)?;
        Ok(json!({"offset_bps": text(offset), "price": text(level.price), "cumulative_size": text(total)}))
    }).collect()
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Side {
    Buy,
    Sell,
}

struct Trade {
    id: i64,
    source_time_ms: i64,
    side: Side,
    level: Level,
}

impl Trade {
    fn view(&self) -> Value {
        json!({
            "id": self.id.to_string(), "source_time_ms": self.source_time_ms, "side": self.side,
            "price": text(self.level.price), "size": text(self.level.size),
        })
    }
}

struct Candle {
    start: i64,
    first: Level,
    last: Level,
    high: Dec,
    low: Dec,
    volume: Dec,
    source_time_ms: i64,
}

impl Candle {
    fn new(start: i64, source_time_ms: i64, level: Level) -> Self {
        Self {
            start,
            first: level,
            last: level,
            high: level.price,
            low: level.price,
            volume: level.size,
            source_time_ms,
        }
    }

    fn add(&mut self, source_time_ms: i64, level: Level) -> Result<()> {
        self.last = level;
        self.high = max(self.high, level.price);
        self.low = min(self.low, level.price);
        self.volume = self.volume.checked_add(&level.size)?;
        self.source_time_ms = source_time_ms;
        Ok(())
    }

    fn view(&self, interval: i64) -> Value {
        json!({
            "start_ms": self.start, "end_ms": self.start + interval,
            "source_time_ms": self.source_time_ms, "open": text(self.first.price),
            "high": text(self.high), "low": text(self.low), "close": text(self.last.price),
            "volume": text(self.volume), "status": "ok",
        })
    }
}

#[cfg(test)]
mod tests;
