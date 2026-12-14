use std::{
    collections::BTreeMap,
    ops::ControlFlow,
    sync::{Arc, RwLock},
    thread,
    time::{Duration, Instant},
};

use glitch_collect::{
    Error, RequestBudget,
    coinbase::{CoinbaseClient, PageResponse, Product, Window},
};
use serde::Deserialize;

use super::{
    coinbase_stats::{Stats, StatsHistory},
    *,
};

mod candles;
mod trades;
use candles::{CandleHistory, CandlePage, poll_window};
use trades::{TradeHistory, TradePage};

const POLL_INTERVAL: Duration = Duration::from_secs(60);
const MAX_LEVELS: usize = 100;
const ID: &str = "coinbase";

#[derive(Deserialize)]
struct ProductBook {
    sequence: u64,
    time: String,
    #[serde(default)]
    auction_mode: bool,
    bids: Vec<(String, String, u64)>,
    asks: Vec<(String, String, u64)>,
}

struct Observation {
    received_ms: i64,
    sequence: u64,
    source: SourceTime,
    book: Book,
}

impl Observation {
    fn parse(bytes: &[u8], received_ms: i64) -> Result<Self> {
        let wire: ProductBook = serde_json::from_slice(bytes)?;
        let source = source_time(&wire.time)?;
        if wire.auction_mode || source.millis > received_ms {
            return Err("indicative or future Coinbase book".into());
        }
        let book = Book::new(
            source.millis,
            "venue",
            levels(wire.bids, Ordering::Greater)?,
            levels(wire.asks, Ordering::Less)?,
        )?;
        Ok(Self {
            received_ms,
            sequence: wire.sequence,
            source,
            book,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SourceTime {
    pub(super) millis: i64,
    nanos_within_milli: i64,
}

pub(super) fn source_time(raw: &str) -> Result<SourceTime> {
    let (day, clock) = raw
        .strip_suffix('Z')
        .or_else(|| raw.strip_suffix("+00:00"))
        .and_then(|value| value.split_once('T'))
        .ok_or("expected a UTC Coinbase timestamp")?;
    let (clock, fraction) = clock.split_once('.').unwrap_or((clock, "0"));
    let mut fields = clock.split(':');
    let mut part = |upper| -> Result<i64> {
        let field = fields.next().ok_or("missing Coinbase clock field")?;
        if field.len() != 2 || !field.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("invalid Coinbase clock field".into());
        }
        let value = field.parse()?;
        if value > upper {
            return Err("Coinbase clock field out of range".into());
        }
        Ok(value)
    };
    let (hour, minute, second) = (part(23)?, part(59)?, part(59)?);
    if fields.next().is_some()
        || !(1..=9).contains(&fraction.len())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("invalid Coinbase fractional timestamp".into());
    }
    let nanos = fraction
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(9)
        .fold(0_i64, |value, byte| value * 10 + i64::from(byte - b'0'));
    let minute = crate::coverage::date(day)? + hour * 60 + minute;
    Ok(SourceTime {
        millis: minute * MINUTE + second * 1000 + nanos / 1_000_000,
        nanos_within_milli: nanos % 1_000_000,
    })
}

fn levels(rows: Vec<(String, String, u64)>, order: Ordering) -> Result<Vec<Level>> {
    let mut levels = rows
        .into_iter()
        .map(|(price, size, count)| {
            if count == 0 {
                return Err("empty aggregated Coinbase price level".into());
            }
            Level::parse(&price, &size)
        })
        .collect::<Result<Vec<_>>>()?;
    levels.sort_unstable_by(|a, b| {
        if order == Ordering::Less {
            a.price.compare(&b.price)
        } else {
            b.price.compare(&a.price)
        }
    });
    if levels
        .windows(2)
        .any(|pair| matches!(pair, [a, b] if a.price.compare(&b.price) == Ordering::Equal))
    {
        return Err("repeated aggregated Coinbase price level".into());
    }
    levels.truncate(MAX_LEVELS);
    Ok(levels)
}

#[derive(Default)]
struct History(BTreeMap<i64, Arc<Observation>>);

impl History {
    fn latest(&self, now: i64) -> Option<Arc<Observation>> {
        let minute = now / MINUTE * MINUTE;
        self.0
            .range((minute - RETENTION + MINUTE)..=minute)
            .rev()
            .find(|(_, observation)| observation.received_ms <= now)
            .map(|(_, observation)| Arc::clone(observation))
    }

    fn record(&mut self, observation: Observation) -> Result<()> {
        if self.0.last_key_value().is_some_and(|(_, last)| {
            observation.received_ms < last.received_ms
                || observation.sequence < last.sequence
                || observation.source < last.source
        }) {
            return Err("Coinbase book snapshot regressed".into());
        }
        let minute = observation.received_ms / MINUTE * MINUTE;
        self.0.retain(|sample, _| *sample > minute - RETENTION);
        drop(self.0.insert(minute, Arc::new(observation)));
        Ok(())
    }
}

pub(crate) struct LiveMarkets(Arc<BTreeMap<&'static str, LiveMarket>>);

impl LiveMarkets {
    fn new(fee: Dec, pairs: &str) -> Result<Self> {
        let mut markets = BTreeMap::new();
        for pair in pairs.split(',') {
            let product = pair.parse::<Product>().map_err(
                |_| "expected GLITCH_MARKET_SPOT_PAIRS to list BTC-USD, ETH-USD or SOL-USD",
            )?;
            if markets
                .insert(product.id(), LiveMarket::new(fee, product))
                .is_some()
            {
                return Err("duplicate pair in GLITCH_MARKET_SPOT_PAIRS".into());
            }
        }
        Ok(Self(Arc::new(markets)))
    }

    pub(super) fn start(fee: Dec, pairs: &str) -> Result<Self> {
        let markets = Self::new(fee, pairs)?;
        let polling = Arc::clone(&markets.0);
        let mut client = CoinbaseClient::new()?;
        drop(
            thread::Builder::new()
                .name("market-spot".into())
                .spawn(move || {
                    let mut accepted_candle_ends = BTreeMap::new();
                    loop {
                        let started = Instant::now();
                        for (&pair, market) in polling.iter() {
                            if market
                                .poll(&mut client, accepted_candle_ends.entry(pair).or_default())
                                .is_break()
                            {
                                return;
                            }
                        }
                        thread::sleep(POLL_INTERVAL.saturating_sub(started.elapsed()));
                    }
                })?,
        );
        Ok(markets)
    }

    pub(super) fn route(&self, path: &str, query: &str, now: i64) -> Result<Response> {
        if path == "/api/markets" {
            if !query.is_empty() {
                return Ok(error(400, "markets does not accept query parameters"));
            }
            let markets = self
                .0
                .values()
                .map(LiveMarket::metadata)
                .collect::<Vec<_>>();
            return Ok((
                200,
                json!({
                    "markets": markets,
                    "retention_ms": RETENTION, "quote_sample_ms": MINUTE,
                    "comparison": "Spot pairs from one source; up to 100 displayed levels per side",
                }),
            ));
        }
        let Some((pair, resource)) = path
            .strip_prefix("/api/markets/")
            .and_then(|route| route.split_once('/'))
        else {
            return Ok(error(404, "unknown market route"));
        };
        match self.0.get(pair) {
            Some(market) => market.route(resource, query, now),
            None => Ok(error(404, "unknown market route")),
        }
    }
}

impl glitch_feeds::instrument_catalog::CatalogAdapter for LiveMarkets {
    fn instruments(&self) -> Result<Vec<glitch_feeds::instrument_catalog::Instrument>> {
        use glitch_feeds::instrument_catalog::{Instrument, InstrumentId, Product};

        Ok(self
            .0
            .values()
            .map(|market| {
                Instrument::data_listing(
                    InstrumentId {
                        venue: ID.into(),
                        network: "mainnet".into(),
                        native_id: market.product.id().into(),
                        product: Product::Spot {},
                    },
                    market.product.base().into(),
                    "USD".into(),
                    instruments::PUBLIC_MARKET_OPERATIONS.to_vec(),
                )
            })
            .collect())
    }
}

struct LiveMarket {
    product: Product,
    fee: Dec,
    history: RwLock<History>,
    candles: RwLock<CandleHistory>,
    trades: RwLock<TradeHistory>,
    stats: RwLock<StatsHistory>,
}

impl LiveMarket {
    fn new(fee: Dec, product: Product) -> Self {
        Self {
            product,
            fee,
            history: RwLock::default(),
            candles: RwLock::default(),
            trades: RwLock::default(),
            stats: RwLock::default(),
        }
    }

    fn metadata(&self) -> Value {
        json!({
            "pair": self.product.id(), "base": self.product.base(), "quote": "USD",
            "class": "crypto", "venues": [{
                "id": ID, "kind": "clob", "symbol": self.product.id(),
                "instrument": "spot", "native_quote_currency": "USD",
            }],
        })
    }

    fn poll(&self, client: &mut CoinbaseClient, accepted_candle_end: &mut u64) -> ControlFlow<()> {
        let product = self.product;
        let book = RequestBudget::new(1)
            .and_then(|mut budget| client.market_book(product, &mut budget.scope()));
        self.record_poll("book", book, |response| {
            let snapshot =
                Observation::parse(&response.bytes, i64::try_from(response.received_ms)?)?;
            self.history
                .write()
                .map_err(|_| "market history lock poisoned")?
                .record(snapshot)
        })?;

        let window = match crate::http::now_ms() {
            Ok(now) => poll_window(now),
            Err(error) => {
                eprintln!("market candle clock unavailable: {error}");
                None
            }
        };
        if let Some(window) = window {
            self.poll_candles(window, accepted_candle_end, |window| {
                RequestBudget::new(1).and_then(|mut budget| {
                    client.market_candles(product, window, &mut budget.scope())
                })
            })?;
        }

        let trades = RequestBudget::new(1)
            .and_then(|mut budget| client.market_trades(product, &mut budget.scope()));
        self.record_poll("trades", trades, |response| {
            let page = TradePage::parse(response)?;
            self.trades
                .write()
                .map_err(|_| "market trades lock poisoned")?
                .record(page)
        })?;

        let stats = RequestBudget::new(1)
            .and_then(|mut budget| client.market_stats(product, &mut budget.scope()));
        self.record_poll("stats", stats, |response| {
            let snapshot = Stats::parse(
                &response.bytes,
                i64::try_from(response.received_ms)?,
                product,
            )?;
            let mut cache = self
                .stats
                .write()
                .map_err(|_| "market stats lock poisoned")?;
            snapshot.record(&mut cache)
        })
    }

    fn poll_candles(
        &self,
        window: Window,
        accepted_end: &mut u64,
        fetch: impl FnOnce(Window) -> std::result::Result<PageResponse, Error>,
    ) -> ControlFlow<()> {
        if window.end <= *accepted_end {
            return ControlFlow::Continue(());
        }
        self.record_poll("candles", fetch(window), |response| {
            let page = CandlePage::parse(self.product, window, response)?;
            let has_latest_bucket = page.contains_end(window.end);
            self.candles
                .write()
                .map_err(|_| "market candle lock poisoned")?
                .record(page)?;
            if has_latest_bucket {
                *accepted_end = window.end;
            }
            Ok(())
        })
    }

    fn record_poll(
        &self,
        resource: &str,
        response: std::result::Result<PageResponse, Error>,
        record: impl FnOnce(PageResponse) -> Result<()>,
    ) -> ControlFlow<()> {
        let pair = self.product.id();
        match response {
            Ok(response) => {
                if let Err(error) = record(response) {
                    eprintln!("market {pair} {resource} rejected: {error}");
                }
            }
            Err(
                error @ (Error::RateLimited | Error::GeoBlocked | Error::HttpStatus(401 | 403)),
            ) => {
                eprintln!("market polling stopped at {pair} {resource}: {error}");
                return ControlFlow::Break(());
            }
            Err(error) => eprintln!("market {pair} {resource} unavailable: {error}"),
        }
        ControlFlow::Continue(())
    }

    fn route(&self, path: &str, query: &str, now: i64) -> Result<Response> {
        let minute = now / MINUTE * MINUTE;
        let value = match path {
            "venues/coinbase/book" if query.is_empty() => match self.latest(now)? {
                Some(observation) => {
                    let mut view = observation.book.view(now)?;
                    let fields = view.as_object_mut().ok_or("expected book object")?;
                    drop(fields.insert("sequence".into(), json!(observation.sequence)));
                    drop(fields.insert("received_at_ms".into(), json!(observation.received_ms)));
                    view
                }
                None => json!({"status": "missing"}),
            },
            "venues/coinbase/stats" => {
                let snapshot = self
                    .stats
                    .read()
                    .map_err(|_| "market stats lock poisoned")?;
                if query.is_empty() {
                    snapshot.latest(now)
                } else {
                    let Some(window) = query.strip_prefix("window=").and_then(history_window)
                    else {
                        return Ok(error(400, "expected window=5m,15m,1h,4h,24h"));
                    };
                    snapshot.sampled(now, window)
                }
            }
            "venues/coinbase/trades" => {
                let cache = self
                    .trades
                    .read()
                    .map_err(|_| "market trades lock poisoned")?;
                if query.is_empty() {
                    cache.latest(now)
                } else {
                    let Some(window) = query.strip_prefix("window=").and_then(history_window)
                    else {
                        return Ok(error(400, "expected window=5m,15m,1h,4h,24h"));
                    };
                    let snapshot = cache.clone();
                    drop(cache);
                    snapshot.sampled(now, window)
                }
            }
            "venues/coinbase/candles" => {
                let Some(interval) = query.strip_prefix("interval=").and_then(candle_interval)
                else {
                    return Ok(error(400, "expected interval=5m,15m,1h,4h"));
                };
                let history = self
                    .candles
                    .read()
                    .map_err(|_| "market candle lock poisoned")?;
                history.view(interval, now)?
            }
            "depth" if query.is_empty() => {
                self.depth(self.latest(now)?.as_deref().map(|obs| &obs.book), now)?
            }
            "quotes" => {
                let Some((size, window)) = quote_query(query) else {
                    return Ok(error(
                        400,
                        "expected positive base size and window=5m,15m,1h,4h,24h",
                    ));
                };
                self.quotes(now, minute, size, window)?
            }
            "depth" | "venues/coinbase/book" => {
                return Ok(error(400, "resource does not accept query parameters"));
            }
            _ => return Ok(error(404, "unknown market route")),
        };
        Ok((200, value))
    }

    fn latest(&self, now: i64) -> Result<Option<Arc<Observation>>> {
        Ok(self
            .history
            .read()
            .map_err(|_| "market history lock poisoned")?
            .latest(now))
    }

    fn fee(&self) -> Value {
        json!({"kind": "assumed_quote_currency_taker_fee", "bps": text(self.fee),
            "label": "Operator-configured Coinbase assumption"})
    }

    fn depth(&self, book: Option<&Book>, now: i64) -> Result<Value> {
        let Some(book) = book else {
            return Ok(json!({"pair": self.product.id(), "status": "missing",
                "reference_mid": {"venue": ID, "status": "missing"},
                "venues": [{"venue": ID, "status": "missing", "fee": self.fee(),
                    "bids": [], "asks": []}]}));
        };
        let mid = book.mid()?;
        Ok(
            json!({"pair": self.product.id(), "reference_mid": reference_view(ID, book, mid, now),
            "venues": [{"venue": ID, "status": freshness(book.source_time_ms, now),
                "source_time_ms": book.source_time_ms, "time_basis": book.time_basis,
                "fee": self.fee(), "bids": depth_levels(&book.bids, mid)?,
                "asks": depth_levels(&book.asks, mid)?}]}),
        )
    }

    fn quotes(&self, now: i64, minute: i64, size: Dec, window: i64) -> Result<Value> {
        let history = self
            .history
            .read()
            .map_err(|_| "market history lock poisoned")?;
        let latest = history.latest(now);
        let reference = latest.as_deref().map(|observation| &observation.book);
        let observations = sample_times(minute, window)
            .map(|sample| {
                (
                    sample,
                    history
                        .0
                        .get(&sample)
                        .filter(|obs| obs.received_ms <= now)
                        .cloned(),
                )
            })
            .collect::<Vec<_>>();
        drop(history);
        let buy = fee_multiplier(self.fee, true)?;
        let sell = fee_multiplier(self.fee, false)?;
        let mid = reference.map(Book::mid).transpose()?;
        let mut points = Vec::with_capacity(observations.len());
        let mut ranking = Vec::new();
        for (sample, observation) in observations {
            let Some(observation) = observation else {
                points.push(json!({"sample_time_ms": sample,
                    "bid": {"status": "missing"}, "ask": {"status": "missing"}}));
                continue;
            };
            let book = &observation.book;
            let as_of = if sample == minute {
                now
            } else {
                observation.received_ms
            };
            let status = freshness(book.source_time_ms, as_of);
            let (bid, ask) = if status == "ok" {
                (
                    quote(&book.bids, size, sell)?,
                    quote(&book.asks, size, buy)?,
                )
            } else {
                (Quote::Unavailable(status), Quote::Unavailable(status))
            };
            if sample == minute
                && let (Some(mid), Quote::Priced { net: bid, .. }, Quote::Priced { net: ask, .. }) =
                    (mid, &bid, &ask)
            {
                ranking.push(ranking_row(ID, book.source_time_ms, *bid, *ask, mid)?.1);
            }
            points.push(json!({"sample_time_ms": observation.received_ms,
                "source_time_ms": book.source_time_ms, "time_basis": book.time_basis,
                "bid": bid.view(), "ask": ask.view()}));
        }
        let (status, reference) = reference.zip(mid).map_or_else(
            || ("missing", json!({"venue": ID, "status": "missing"})),
            |(book, mid)| ("ok", reference_view(ID, book, mid, now)),
        );
        Ok(
            json!({"pair": self.product.id(), "size": text(size), "window_ms": window,
            "status": status, "reference_mid": reference,
            "venues": [{"venue": ID, "fee": self.fee(), "points": points}], "ranking": ranking}),
        )
    }
}

#[cfg(test)]
mod tests;
