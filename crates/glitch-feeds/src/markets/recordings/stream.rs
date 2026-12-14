use std::{
    collections::BTreeMap,
    future::Future,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, SystemTime},
};

use futures_util::{SinkExt, StreamExt};
use glitch_collect::binance::{
    USD_M_SYMBOLS,
    depth::{Depth, Market},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};
use tokio::{
    net::TcpStream,
    time::{Instant, MissedTickBehavior, interval, sleep, timeout},
};
use tokio_websockets::{
    ClientBuilder, Error, Limits, MaybeTlsStream, Message, WebSocketStream, resolver::Resolver,
    upgrade,
};

use super::{
    GapReason, MAX_BATCH, Record, Sources, append,
    binance::Segment,
    bitget::{self, MAX_FRAME, Receipt, write_gap, write_line},
    coinbase, hyperliquid,
};
use crate::{
    http::now_ms,
    services::{self, probe::Check},
};

const ATTEMPTS: u32 = 8;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SNAPSHOT: usize = 1024 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(30);
const STALE: Duration = Duration::from_secs(45);
const BOOK_SAMPLE_MS: i64 = 1000;
const DEPTH_CHANNEL: &str = "depth@100ms";
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) static APPEND: Mutex<()> = Mutex::new(());

#[derive(Clone, Default, Serialize)]
pub(crate) struct Health {
    #[serde(skip)]
    pub(super) latest: BTreeMap<&'static str, Arc<serde_json::Map<String, serde_json::Value>>>,
    pub(super) state: &'static str,
    pub(super) blocked_reason: Option<&'static str>,
    pub(super) last_error: Option<&'static str>,
    pub(super) last_message_ms: Option<i64>,
    pub(super) latency_ms: Option<i64>,
    pub(super) reconnect_count: u32,
    pub(super) gap_count: u32,
    pub(super) records: usize,
    pub(super) books: usize,
}

#[derive(Default)]
struct LiveCandle {
    first_bucket: Option<i64>,
    current: Option<crate::markets::Candle>,
}

impl LiveCandle {
    fn trade(&mut self, record: &Record, health: &mut Health) -> crate::Result<()> {
        let super::Event::Trade { price, size, .. } = &record.event else {
            return Ok(());
        };
        let Some(time) = record.venue_ms else {
            return Ok(());
        };
        if time > record.received_ms {
            return Ok(());
        }
        if time < 0 {
            return Err("invalid candle clock".into());
        }
        let interval = crate::markets::MINUTE;
        let start = time.div_euclid(interval) * interval;
        if start <= *self.first_bucket.get_or_insert(start) {
            return Ok(());
        }
        let level = super::recording_level(price, size)?;
        if let Some(candle) = &mut self.current {
            if candle.start == start {
                return candle.add(time, level);
            }
            let serde_json::Value::Object(mut view) = candle.view(interval) else {
                return Err("invalid candle".into());
            };
            view.insert("received_ms".into(), json!(record.received_ms));
            view.insert("time_basis".into(), json!("venue"));
            health.latest.insert("candle", Arc::new(view));
        }
        self.current = Some(crate::markets::Candle::new(start, time, level));
        Ok(())
    }
}

impl Health {
    pub(super) fn observe(
        &mut self,
        record: &Record,
        depth: usize,
        sequence: Option<u64>,
        source_time: Option<&str>,
    ) -> crate::Result<()> {
        let mut view = record.view(depth)?;
        view.insert("sequence".into(), json!(sequence.map(|n| n.to_string())));
        view.insert("source_timestamp".into(), json!(source_time));
        self.latest.insert(record.kind(), Arc::new(view));
        Ok(())
    }

    pub(crate) fn completed(&self) -> bool {
        self.state == "stopped" && self.books > 0
    }
}

#[derive(Serialize)]
pub(super) struct StreamHealth {
    pub(super) instrument: String,
    #[serde(flatten)]
    pub(super) health: Health,
}

impl StreamHealth {
    pub(super) fn is(&self, instrument: &str) -> bool {
        self.instrument == instrument
    }
}

#[derive(Clone, Default)]
pub(crate) struct Registry {
    health: Arc<Mutex<BTreeMap<(String, String), Health>>>,
    subscriptions: Arc<Mutex<Subscriptions>>,
}

type Subscriptions = BTreeMap<(String, String), Arc<Mutex<Option<Running>>>>;
type Subscription = Arc<tokio::sync::oneshot::Sender<()>>;

struct Running {
    handle: std::sync::Weak<tokio::sync::oneshot::Sender<()>>,
    worker: thread::JoinHandle<()>,
}

impl Registry {
    fn subscribe(
        &self,
        venue: &str,
        instrument: &str,
        open: impl FnOnce(tokio::sync::oneshot::Receiver<()>) -> crate::Result<thread::JoinHandle<()>>,
    ) -> crate::Result<Subscription> {
        let slot = self
            .subscriptions
            .lock()
            .map_err(|_| "subscription lock poisoned")?
            .entry((venue.to_owned(), instrument.to_owned()))
            .or_default()
            .clone();
        let mut running = slot.lock().map_err(|_| "capture lock poisoned")?;
        if let Some(handle) = running.as_ref().and_then(|old| old.handle.upgrade()) {
            return Ok(handle);
        }
        if let Some(old) = running.take() {
            old.worker.join().map_err(|_| "previous capture panicked")?;
        }
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let worker = open(receiver)?;
        let handle = Arc::new(sender);
        *running = Some(Running {
            handle: Arc::downgrade(&handle),
            worker,
        });
        Ok(handle)
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<(String, String), Health>> {
        self.health.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn set(&self, venue: &str, instrument: &str, health: Health) {
        let _previous = self
            .lock()
            .insert((venue.into(), instrument.into()), health);
    }

    pub(super) fn snapshot(&self, venue: &str) -> Vec<StreamHealth> {
        self.lock()
            .iter()
            .filter(|((name, _), _)| name == venue)
            .map(|((_, instrument), health)| StreamHealth {
                instrument: instrument.clone(),
                health: health.clone(),
            })
            .collect()
    }
}

pub(super) struct Summary {
    pub(super) state: &'static str,
    pub(super) blocked_reason: Option<&'static str>,
    pub(super) last_error: Option<&'static str>,
    pub(super) last_message_ms: Option<i64>,
    pub(super) latency_ms: Option<i64>,
    pub(super) reconnect_count: u32,
    pub(super) gap_count: u32,
}

pub(super) fn summarize(active: bool, streams: &[StreamHealth]) -> Summary {
    let health = streams.iter().map(|stream| &stream.health);
    let blocked = health.clone().find(|health| health.state == "blocked");
    let live = health
        .clone()
        .filter(|health| health.state == "live")
        .count();
    Summary {
        state: match () {
            () if !active => "disabled",
            () if blocked.is_some() => "blocked",
            () if live > 0 && live == streams.len() => "live",
            () if live > 0 => "degraded",
            () => "connecting",
        },
        blocked_reason: blocked.and_then(|health| health.blocked_reason),
        last_error: health.clone().find_map(|health| health.last_error),
        last_message_ms: health
            .clone()
            .filter_map(|health| health.last_message_ms)
            .max(),
        latency_ms: health.clone().filter_map(|health| health.latency_ms).max(),
        reconnect_count: health.clone().map(|health| health.reconnect_count).sum(),
        gap_count: health.map(|health| health.gap_count).sum(),
    }
}

enum Stop {
    Gap(GapReason),
    Blocked(&'static str),
}

impl From<GapReason> for Stop {
    fn from(reason: GapReason) -> Self {
        Self::Gap(reason)
    }
}

enum Protocol<'a> {
    Hyperliquid,
    Coinbase(coinbase::State),
    Bitget(bitget::Session<'a>),
    Binance {
        market: Market,
        depth: Box<Depth>,
        segment: Segment,
    },
}

#[derive(Deserialize)]
struct Combined<'a> {
    stream: &'a str,
    #[serde(borrow)]
    data: &'a RawValue,
}

#[derive(PartialEq, Eq)]
enum Channel {
    Depth,
    Trade,
}

impl Combined<'_> {
    fn channel(&self, instrument: &str) -> Result<Channel, GapReason> {
        let (symbol, channel) = self.stream.split_once('@').ok_or(GapReason::Malformed)?;
        if !symbol.eq_ignore_ascii_case(super::binance::native(instrument)) {
            return Err(GapReason::Malformed);
        }
        match channel {
            DEPTH_CHANNEL => Ok(Channel::Depth),
            name if name == trade_channel(instrument) => Ok(Channel::Trade),
            _ => Err(GapReason::Malformed),
        }
    }
}

struct Capture<'a> {
    root: &'a Path,
    sources: &'a Sources,
    venue: &'a str,
    instrument: &'a str,
    endpoint: String,
    subscriptions: Vec<String>,
    ping: Option<&'static str>,
    max_frame: usize,
    http: reqwest::Client,
    batch: Vec<u8>,
    health: Health,
}

impl<'a> Capture<'a> {
    fn new(
        root: &'a Path,
        sources: &'a Sources,
        venue: &'a str,
        instrument: &'a str,
    ) -> crate::Result<Self> {
        if !sources.supports(venue, instrument) {
            return Err("unknown live venue or instrument".into());
        }
        let (subscriptions, ping) = match venue {
            "hyperliquid" => (
                ["l2Book", "trades", "activeAssetCtx"]
                    .map(|kind| {
                        json!({"method": "subscribe", "subscription": {"type": kind, "coin": instrument}})
                            .to_string()
                    })
                    .into(),
                Some(r#"{"method":"ping"}"#),
            ),
            "coinbase" => (
                vec![
                    json!({"type": "subscribe", "product_ids": [instrument], "channels": ["level2_batch", "matches"]})
                        .to_string(),
                ],
                None,
            ),
            "bitget" => {
                let session = bitget::session(instrument, 0);
                let args = ["books", "publicTrade"].map(|topic| {
                    json!({"instType": session.product, "topic": topic, "symbol": session.symbol})
                });
                (
                    vec![json!({"op": "subscribe", "args": args}).to_string()],
                    Some("ping"),
                )
            }
            "binance" => (Vec::new(), None),
            _ => return Err("live venue has no stream adapter".into()),
        };
        let endpoint = ws_url(
            venue,
            instrument,
            &sources.endpoints.active(ws_service(venue, instrument)),
        );
        Ok(Self {
            root,
            sources,
            venue,
            instrument,
            endpoint,
            subscriptions,
            ping,
            max_frame: if venue == "coinbase" {
                coinbase::MAX_FRAME_BYTES
            } else {
                MAX_FRAME as usize
            },
            http: crate::evm_quotes::public_client(SNAPSHOT_TIMEOUT)?,
            batch: Vec::new(),
            health: Health::default(),
        })
    }

    fn current_endpoint(&self) -> String {
        ws_url(
            self.venue,
            self.instrument,
            &self
                .sources
                .endpoints
                .active(ws_service(self.venue, self.instrument)),
        )
    }

    fn protocol(&self) -> crate::Result<Protocol<'a>> {
        let depth = self.sources.recording.depth;
        Ok(match self.venue {
            "hyperliquid" => Protocol::Hyperliquid,
            "coinbase" => Protocol::Coinbase(coinbase::State::default()),
            "bitget" => Protocol::Bitget(bitget::session(self.instrument, depth)),
            "binance" => {
                let market = if USD_M_SYMBOLS.contains(&self.instrument) {
                    Market::UsdM
                } else {
                    Market::Spot
                };
                Protocol::Binance {
                    market,
                    depth: Box::new(
                        Depth::new(market, super::binance::native(self.instrument), depth)
                            .map_err(|_| "invalid Binance depth stream")?,
                    ),
                    segment: Segment::default(),
                }
            }
            _ => return Err("live venue has no stream adapter".into()),
        })
    }

    fn publish(&self) {
        self.sources
            .streams
            .set(self.venue, self.instrument, self.health.clone());
    }

    fn set_state(&mut self, state: &'static str) {
        self.health.state = state;
        self.publish();
    }

    fn blocked(mut self, reason: &'static str) -> Health {
        self.health.blocked_reason = Some(reason);
        self.set_state("blocked");
        self.health
    }

    fn flush(&mut self, time: i64) -> crate::Result<()> {
        if !self.batch.is_empty() {
            let _serial = APPEND
                .lock()
                .map_err(|_| "recording append lock poisoned")?;
            append(
                self.root,
                self.sources,
                self.venue,
                self.instrument,
                time,
                self.batch.as_slice(),
            )?;
            self.batch.clear();
        }
        Ok(())
    }

    fn gap(&mut self, reason: GapReason) -> crate::Result<()> {
        let time = now_ms()?;
        self.flush(time)?;
        write_gap(&mut self.batch, time, reason)?;
        self.flush(time)?;
        self.health.gap_count += 1;
        self.publish();
        Ok(())
    }

    async fn decode(
        &self,
        protocol: &mut Protocol<'_>,
        received_ms: i64,
        raw: &str,
    ) -> Result<Vec<Record>, Stop> {
        let depth = self.sources.recording.depth;
        let record = |(venue_ms, event)| Record {
            received_ms,
            venue_ms,
            event,
        };
        match protocol {
            Protocol::Hyperliquid => hyperliquid::decode(raw, self.instrument, received_ms, depth)
                .map_err(|error| self.reject(GapReason::Malformed, &error)),
            Protocol::Coinbase(state) => Ok(state
                .frame(self.instrument, depth, received_ms, raw)?
                .map(record)
                .into_iter()
                .collect()),
            Protocol::Bitget(session) => {
                let frame = serde_json::from_str(raw).map_err(|_| GapReason::Malformed)?;
                let mut reason = GapReason::Malformed;
                session
                    .decode(&Receipt { received_ms, frame }, &mut reason)
                    .map_err(|error| self.reject(reason, &error))
            }
            Protocol::Binance {
                market,
                depth,
                segment,
            } => {
                let message: Combined<'_> =
                    serde_json::from_str(raw).map_err(|_| GapReason::Malformed)?;
                let payload = message.data.get();
                let update = match message.channel(self.instrument)? {
                    Channel::Trade => {
                        segment.trade(*market, super::binance::native(self.instrument), payload)?
                    }
                    Channel::Depth => {
                        if !depth.ready() {
                            segment.snapshot = Some(self.snapshot().await?);
                        }
                        let receipt =
                            u64::try_from(received_ms).map_err(|_| GapReason::Malformed)?;
                        segment.depth(depth, receipt, payload)?
                    }
                };
                Ok(update
                    .map(|(venue_ms, event)| record((Some(venue_ms), event)))
                    .into_iter()
                    .collect())
            }
        }
    }

    fn reject(&self, reason: GapReason, error: &dyn std::fmt::Display) -> Stop {
        eprintln!("live {}/{}: {error}", self.venue, self.instrument);
        reason.into()
    }

    async fn snapshot(&self) -> Result<Vec<u8>, Stop> {
        let usd_m = USD_M_SYMBOLS.contains(&self.instrument);
        if self.venue != "binance" {
            return Err(GapReason::Sequence.into());
        }
        let service = if usd_m {
            services::REST_BINANCE_USD_M
        } else {
            services::REST_BINANCE_SPOT
        };
        let url = depth_url(
            usd_m,
            self.instrument,
            &self.sources.endpoints.active(service),
        );
        let mut response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|_| GapReason::Disconnect)?;
        match response.status().as_u16() {
            200 => {}
            418 => return Err(Stop::Blocked("http_418")),
            429 => return Err(Stop::Blocked("http_429")),
            451 => return Err(Stop::Blocked("http_451")),
            _ => return Err(GapReason::Disconnect.into()),
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_SNAPSHOT as u64)
        {
            return Err(GapReason::Overflow.into());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| GapReason::Disconnect)? {
            if chunk.len() > MAX_SNAPSHOT - body.len() {
                return Err(GapReason::Overflow.into());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    async fn session(&mut self, socket: &mut Socket) -> crate::Result<Stop> {
        let mut protocol = self.protocol()?;
        for subscription in self.subscriptions.clone() {
            if !send(socket, Message::text(subscription)).await {
                return Ok(GapReason::Disconnect.into());
            }
        }
        let mut ticks = interval(Duration::from_secs(1));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last_book = Instant::now();
        let mut next_ping = last_book + HEARTBEAT;
        let mut pong_due = None;
        let mut venue_times = BTreeMap::new();
        let mut candle = LiveCandle::default();
        let mut book_written_ms: Option<i64> = None;
        loop {
            let frame = tokio::select! {
                biased;
                _ = ticks.tick() => {
                    let now = Instant::now();
                    self.flush(now_ms()?)?;
                    self.publish();
                    if self.current_endpoint() != self.endpoint {
                        return Ok(GapReason::Disconnect.into());
                    }
                    if now.duration_since(last_book) >= STALE
                        || pong_due.is_some_and(|deadline| now >= deadline)
                    {
                        return Ok(GapReason::Stale.into());
                    }
                    if let Some(ping) = self.ping.filter(|_| now >= next_ping) {
                        if !send(socket, Message::text(ping)).await {
                            return Ok(GapReason::Disconnect.into());
                        }
                        pong_due = Some(Instant::now() + IO_TIMEOUT);
                        next_ping = now + HEARTBEAT;
                    }
                    continue;
                }
                frame = socket.next() => frame,
            };
            let received_ms = now_ms()?;
            let frame = match frame {
                Some(Ok(frame)) if !frame.is_close() => frame,
                Some(Err(Error::PayloadTooLong { .. })) => return Ok(GapReason::Overflow.into()),
                Some(Err(Error::Protocol(_))) => return Ok(GapReason::Malformed.into()),
                _ => return Ok(GapReason::Disconnect.into()),
            };
            pong_due = None;
            if frame.is_ping() {
                if !matches!(timeout(IO_TIMEOUT, socket.flush()).await, Ok(Ok(()))) {
                    return Ok(GapReason::Disconnect.into());
                }
                continue;
            }
            if frame.is_pong() {
                continue;
            }
            let Some(raw) = frame.as_text() else {
                return Ok(GapReason::Malformed.into());
            };
            if raw == "pong" {
                continue;
            }
            let records = match self.decode(&mut protocol, received_ms, raw).await {
                Ok(records) => records,
                Err(stop) => return Ok(stop),
            };
            let mut normalized = Vec::new();
            for record in &records {
                if let Some(time) = record.venue_ms {
                    let prior = venue_times.entry(record.kind()).or_insert(time);
                    if time < *prior {
                        return Ok(self.reject(
                            GapReason::Malformed,
                            &format!(
                                "{} venue clock moved back {} ms",
                                record.kind(),
                                *prior - time
                            ),
                        ));
                    }
                    *prior = time;
                }
                let sequence = match &protocol {
                    Protocol::Binance { depth, .. } if record.kind() == "book" => depth.sequence(),
                    Protocol::Bitget(session) if record.kind() == "book" => session.sequence(),
                    _ => None,
                };
                #[derive(Deserialize)]
                struct Clock {
                    time: Option<String>,
                    sequence: Option<u64>,
                }
                let clock = if matches!(protocol, Protocol::Coinbase(_)) {
                    serde_json::from_str::<Clock>(raw).ok()
                } else {
                    None
                };
                if let Err(error) = self.health.observe(
                    record,
                    self.sources.recording.depth,
                    sequence.or_else(|| clock.as_ref().and_then(|c| c.sequence)),
                    clock.as_ref().and_then(|c| c.time.as_deref()),
                ) {
                    return Ok(self.reject(GapReason::Malformed, &error));
                }
                if let Err(error) = candle.trade(record, &mut self.health) {
                    return Ok(self.reject(GapReason::Malformed, &error));
                }
                if record.kind() == "book" {
                    if book_written_ms.is_some_and(|at| received_ms - at < BOOK_SAMPLE_MS) {
                        continue;
                    }
                    book_written_ms = Some(received_ms);
                }
                write_line(&mut normalized, record)?;
            }
            if normalized.len() as u64 > MAX_BATCH {
                return Ok(GapReason::Overflow.into());
            }
            if (self.batch.len() + normalized.len()) as u64 > MAX_BATCH {
                self.flush(received_ms)?;
            }
            if let Some(record) = records.last() {
                self.health.last_message_ms = Some(received_ms);
                self.health.latency_ms = record.venue_ms.map(|venue| received_ms - venue);
            }
            self.batch.extend(normalized);
            self.health.records += records.len();
            let books = records
                .iter()
                .filter(|record| record.kind() == "book")
                .count();
            self.health.books += books;
            if books > 0 {
                last_book = Instant::now();
                if self.health.state != "live" {
                    self.set_state("live");
                }
            }
        }
    }

    async fn run<R: Resolver>(
        mut self,
        client: impl Fn(&str, usize) -> crate::Result<ClientBuilder<'static, R>>,
        stop: impl Future<Output = ()>,
        attempts: Option<u32>,
    ) -> crate::Result<Health> {
        tokio::pin!(stop);
        self.set_state("connecting");
        self.gap(GapReason::CaptureBoundary)?;
        let mut failures = 0_u32;
        let mut connected = false;
        loop {
            self.endpoint = self.current_endpoint();
            let client = client(&self.endpoint, self.max_frame)?;
            let connection = tokio::select! {
                biased;
                () = &mut stop => break,
                result = timeout(IO_TIMEOUT, client.connect()) => result,
            };
            if connected {
                self.health.reconnect_count += 1;
            }
            connected = true;
            match connection {
                Ok(Ok((mut socket, _))) => {
                    let books_before = self.health.books;
                    let outcome = tokio::select! {
                        biased;
                        () = &mut stop => None,
                        outcome = self.session(&mut socket) => Some(outcome),
                    };
                    self.health.latest.clear();
                    self.set_state("reconnecting");
                    let _close = timeout(IO_TIMEOUT, socket.close()).await;
                    match outcome.transpose()? {
                        None => {
                            self.gap(GapReason::CaptureBoundary)?;
                            self.set_state("stopped");
                            return Ok(self.health);
                        }
                        Some(Stop::Gap(reason)) => self.gap(reason)?,
                        Some(Stop::Blocked(reason)) => {
                            self.gap(GapReason::Disconnect)?;
                            return Ok(self.blocked(reason));
                        }
                    }
                    if self.health.books > books_before {
                        failures = 0;
                    }
                }
                Ok(Err(Error::Upgrade(upgrade::Error::DidNotSwitchProtocols(status)))) => {
                    match status {
                        418 => return Ok(self.blocked("http_418")),
                        429 => return Ok(self.blocked("http_429")),
                        451 => return Ok(self.blocked("http_451")),
                        _ => self.gap(GapReason::Disconnect)?,
                    }
                }
                _ => self.gap(GapReason::Disconnect)?,
            }
            failures += 1;
            if attempts.is_some_and(|limit| failures >= limit) {
                self.set_state("budget_exhausted");
                return Ok(self.health);
            }
            self.set_state("reconnecting");
            let ceiling = 1_000_u64 << (failures - 1).min(5);
            let delay = Duration::from_millis(fastrand::u64(ceiling / 2..=ceiling));
            tokio::select! {
                biased;
                () = &mut stop => break,
                () = sleep(delay) => {}
            }
        }
        self.set_state("stopped");
        Ok(self.health)
    }
}

async fn send(socket: &mut Socket, message: Message) -> bool {
    matches!(timeout(IO_TIMEOUT, socket.send(message)).await, Ok(Ok(())))
}

#[cfg(test)]
fn client(endpoint: &str, max_frame: usize) -> crate::Result<ClientBuilder<'static>> {
    Ok(ClientBuilder::new()
        .uri(endpoint)?
        .limits(Limits::default().max_payload_len(Some(max_frame))))
}

pub(crate) fn public_client(
    endpoint: &str,
    max_frame: usize,
) -> crate::Result<ClientBuilder<'static, PublicResolver>> {
    Ok(ClientBuilder::new()
        .uri(endpoint)?
        .limits(Limits::default().max_payload_len(Some(max_frame)))
        .resolver(PublicResolver))
}

pub(crate) struct PublicResolver;

impl Resolver for PublicResolver {
    async fn resolve(&self, host: &str, port: u16) -> Result<std::net::SocketAddr, Error> {
        let literal = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = literal.parse::<std::net::IpAddr>() {
            let host = match ip {
                std::net::IpAddr::V4(ip) => url::Host::Ipv4(ip),
                std::net::IpAddr::V6(ip) => url::Host::Ipv6(ip),
            };
            return if crate::evm_quotes::public_host(host) {
                Ok(std::net::SocketAddr::new(ip, port))
            } else {
                Err(Error::CannotResolveHost)
            };
        }
        crate::evm_quotes::resolve_public(host, port)
            .await
            .ok()
            .and_then(|addresses| addresses.into_iter().next())
            .ok_or(Error::CannotResolveHost)
    }
}

pub(crate) fn ws_service(venue: &str, instrument: &str) -> &'static str {
    match venue {
        "hyperliquid" => services::WS_HYPERLIQUID,
        "coinbase" => services::WS_COINBASE,
        "bitget" => services::WS_BITGET,
        _ if USD_M_SYMBOLS.contains(&instrument) => services::WS_BINANCE_USD_M,
        _ => services::WS_BINANCE_SPOT,
    }
}

pub(crate) fn ws_url(venue: &str, instrument: &str, base: &str) -> String {
    if venue != "binance" {
        return base.into();
    }
    let lower = super::binance::native(instrument).to_ascii_lowercase();
    let trades = trade_channel(instrument);
    format!("{base}?streams={lower}@{DEPTH_CHANNEL}/{lower}@{trades}")
}

fn trade_channel(instrument: &str) -> &'static str {
    if USD_M_SYMBOLS.contains(&instrument) {
        "aggTrade"
    } else {
        "trade"
    }
}

pub(crate) fn depth_url(usd_m: bool, instrument: &str, base: &str) -> String {
    let instrument = super::binance::native(instrument);
    let base = base.trim_end_matches('/');
    if usd_m {
        format!("{base}/fapi/v1/depth?symbol={instrument}&limit=1000")
    } else {
        format!("{base}/api/v3/depth?symbol={instrument}&limit=5000")
    }
}

pub(crate) async fn probe<R: Resolver>(
    sources: &Sources,
    venue: &str,
    instrument: &str,
    client: ClientBuilder<'_, R>,
    deadline: Duration,
) -> Vec<Check> {
    let mut checks = Vec::new();
    let capture = match Capture::new(Path::new(""), sources, venue, instrument) {
        Ok(capture) => capture,
        Err(_) => {
            checks.push(Check::fail(
                "connect",
                "venue has no stream adapter for this instrument",
            ));
            return checks;
        }
    };
    let client = client.limits(Limits::default().max_payload_len(Some(capture.max_frame)));
    let end = Instant::now() + deadline;
    let mut socket = match tokio::time::timeout_at(end, client.connect()).await {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(Error::Upgrade(upgrade::Error::DidNotSwitchProtocols(status)))) => {
            checks.push(Check::fail(
                "connect",
                format!("server answered HTTP {status} instead of upgrading"),
            ));
            return checks;
        }
        Ok(Err(Error::CannotResolveHost)) => {
            checks.push(Check::fail(
                "connect",
                "host did not resolve to public addresses only",
            ));
            return checks;
        }
        Ok(Err(_)) => {
            checks.push(Check::fail("connect", "connection or TLS handshake failed"));
            return checks;
        }
        Err(_) => {
            checks.push(Check::fail(
                "connect",
                "no WebSocket upgrade within the deadline",
            ));
            return checks;
        }
    };
    checks.push(Check::pass("connect", "WebSocket upgraded"));
    for subscription in &capture.subscriptions {
        if !send(&mut socket, Message::text(subscription.clone())).await {
            checks.push(Check::fail(
                "subscribe",
                "could not send the subscribe frame",
            ));
            return checks;
        }
    }
    checks.push(Check::pass(
        "subscribe",
        if capture.subscriptions.is_empty() {
            format!("streams for {instrument} requested in the URL")
        } else {
            format!(
                "{} subscribe frame(s) sent for {instrument}",
                capture.subscriptions.len()
            )
        },
    ));
    let market_data = match capture.first_market_data(&mut socket, end).await {
        Ok(kind) => Check::pass(
            "market data",
            format!("valid {kind} for {instrument} received"),
        ),
        Err(detail) => Check::fail("market data", detail),
    };
    checks.push(market_data);
    let _close = timeout(IO_TIMEOUT, socket.close()).await;
    checks
}

impl Capture<'_> {
    async fn first_market_data(
        &self,
        socket: &mut Socket,
        end: Instant,
    ) -> Result<&'static str, String> {
        let mut protocol = self.protocol().map_err(|error| error.to_string())?;
        loop {
            let frame = match tokio::time::timeout_at(end, socket.next()).await {
                Err(_) => return Err("no valid book or trade within 10 s".into()),
                Ok(Some(Ok(frame))) if !frame.is_close() => frame,
                Ok(Some(Err(Error::PayloadTooLong { .. }))) => {
                    return Err("a message exceeded the frame size limit".into());
                }
                Ok(_) => return Err("server closed the connection before sending data".into()),
            };
            if frame.is_ping() || frame.is_pong() {
                continue;
            }
            let Some(raw) = frame.as_text() else {
                return Err("server sent a binary frame; the recorder expects JSON text".into());
            };
            if raw == "pong" {
                continue;
            }
            if self.venue == "binance" {
                let message: Combined<'_> = serde_json::from_str(raw)
                    .map_err(|_| "message is not a Binance combined-stream envelope".to_owned())?;
                let channel = message
                    .channel(self.instrument)
                    .map_err(|reason| format!("decoder rejected a message ({})", reason.code()))?;
                if channel == Channel::Depth {
                    continue;
                }
            }
            let records = self
                .decode(
                    &mut protocol,
                    now_ms().map_err(|error| error.to_string())?,
                    raw,
                )
                .await
                .map_err(|stop| match stop {
                    Stop::Gap(reason) => format!("decoder rejected a message ({})", reason.code()),
                    Stop::Blocked(reason) => format!("venue refused the request ({reason})"),
                })?;
            for record in &records {
                record
                    .view(self.sources.recording.depth)
                    .map_err(|_| "decoded record failed validation".to_owned())?;
                if matches!(record.kind(), "book" | "trade") {
                    return Ok(record.kind());
                }
            }
        }
    }
}

pub(crate) fn start(root: &Path, sources: &Sources) -> crate::Result<Vec<Subscription>> {
    let mut subscriptions = Vec::new();
    super::ethereum::start(root, sources)?;
    super::catalog::prediction::start(sources)?;
    for (venue, source) in sources
        .venues
        .iter()
        .filter(|(venue, source)| source.real && *venue != super::ethereum::VENUE)
    {
        for instrument in &source.instruments {
            subscriptions.push(sources.streams.subscribe(venue, instrument, |stopped| {
                let (root, sources) = (root.to_path_buf(), sources.clone());
                let (venue, instrument) = (venue.clone(), instrument.clone());
                Ok(thread::Builder::new()
                    .name(format!("live-{venue}-{instrument}"))
                    .spawn(move || {
                        let result = (|| -> crate::Result<Health> {
                            let capture = Capture::new(&root, &sources, &venue, &instrument)?;
                            tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()?
                                .block_on(capture.run(
                                    public_client,
                                    async {
                                        drop(stopped.await);
                                    },
                                    None,
                                ))
                        })();
                        if let Err(error) = result {
                            eprintln!("live stream {venue}/{instrument} stopped: {error}");
                            sources.streams.set(
                                &venue,
                                &instrument,
                                Health {
                                    state: "blocked",
                                    blocked_reason: Some("stream_error"),
                                    ..Health::default()
                                },
                            );
                        }
                    })?)
            })?);
        }
    }
    Ok(subscriptions)
}

pub(crate) fn record(
    root: &Path,
    sources: &Sources,
    instrument: &str,
    seconds: u64,
) -> crate::Result<Health> {
    if !sources
        .venues
        .get("bitget")
        .is_some_and(|source| source.real)
        || !sources.supports("bitget", instrument)
        || !(1..=300).contains(&seconds)
    {
        return Err(
            "Bitget recording requires an enabled instrument and duration of 1–300 seconds".into(),
        );
    }
    let _archive = crate::lock_archive_root(root)?;
    let capture = Capture::new(root, sources, "bitget", instrument)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        #[cfg(unix)]
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        #[cfg(unix)]
        let terminate = terminate.recv();
        #[cfg(not(unix))]
        let terminate = std::future::pending::<Option<()>>();
        let duration = Duration::from_secs(seconds);
        let started = SystemTime::now();
        let mut wall_clock = interval(Duration::from_secs(1));
        let wall_limit = async {
            loop {
                wall_clock.tick().await;
                if started
                    .elapsed()
                    .map_or(true, |elapsed| elapsed >= duration)
                {
                    break;
                }
            }
        };
        let stop = async {
            tokio::select! {
                () = sleep(duration) => {}
                () = wall_limit => {}
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate => {}
            }
        };
        capture.run(public_client, stop, Some(ATTEMPTS)).await
    })
}

#[cfg(test)]
mod tests;
