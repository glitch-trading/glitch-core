use super::super::{Event, Record, Sources, WireLevel};
use super::{InstrumentId, Listing, Operation, Product};
use super::{Observations, recording_price};
use crate::{Result, http::now_ms};
use glitch_canon::sha256_hex;
use glitch_feeds::prediction_catalog::PredictionSnapshot;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::markets::recordings) struct Pin {
    slug: String,
    base: String,
    condition_id: String,
    up_token: String,
    down_token: String,
    expiry_ms: u64,
    rules_sha256: String,
    #[serde(default)]
    access_confirmed: bool,
    #[serde(skip)]
    cache: Arc<Mutex<Snapshot>>,
}

#[derive(Clone, Default)]
struct Snapshot {
    rows: Vec<(Listing, Observations)>,
    reason: Option<&'static str>,
    received_ms: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Market {
    slug: String,
    question: String,
    description: String,
    condition_id: String,
    outcomes: String,
    clob_token_ids: String,
    end_date: String,
    order_min_size: Box<RawValue>,
    active: bool,
    closed: bool,
    accepting_orders: bool,
    uma_resolution_status: Option<String>,
}

#[derive(Deserialize)]
struct Book {
    asset_id: String,
    market: String,
    timestamp: String,
    min_order_size: String,
    tick_size: String,
    bids: Vec<WireLevel>,
    asks: Vec<WireLevel>,
}

pub(in crate::markets::recordings) fn validate_pins(pins: &[Pin]) -> Result<()> {
    if pins.len() > 8 {
        return Err("too many outcome markets".into());
    }
    let mut slugs = BTreeSet::new();
    let mut conditions = BTreeSet::new();
    let mut tokens = BTreeSet::new();
    for pin in pins {
        if !slugs.insert(pin.validate()?) {
            return Err("duplicate outcome slug".into());
        }
        if !conditions.insert(&pin.condition_id) {
            return Err("duplicate outcome condition".into());
        }
        if !tokens.insert(&pin.up_token) || !tokens.insert(&pin.down_token) {
            return Err("duplicate outcome token".into());
        }
    }
    Ok(())
}

impl Pin {
    fn validate(&self) -> Result<&str> {
        if !matches!(self.base.as_str(), "BTC" | "ETH" | "SOL")
            || self.slug.is_empty()
            || self.slug.len() > 128
            || !self
                .slug
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || !glitch_polymarket::valid_outcome_ids(
                &self.condition_id,
                &self.up_token,
                &self.down_token,
            )
            || self.expiry_ms == 0
            || !crate::strategies::valid_sha256(&self.rules_sha256)
        {
            return Err("invalid prediction pin".into());
        }
        Ok(&self.slug)
    }

    fn resolve(&self, raw: &[u8], now: i64) -> Result<Vec<Listing>> {
        let market: Market = serde_json::from_slice(raw)?;
        let names: [String; 2] = serde_json::from_str(&market.outcomes)?;
        let tokens: [String; 2] = serde_json::from_str(&market.clob_token_ids)?;
        let expiry = time::OffsetDateTime::parse(
            &market.end_date,
            &time::format_description::well_known::Rfc3339,
        )?
        .unix_timestamp_nanos();
        if market.slug != self.slug
            || market.condition_id != self.condition_id
            || expiry != i128::from(self.expiry_ms) * 1_000_000
            || market.question.trim().is_empty()
            || market.question.len() > 512
            || sha256_hex(market.description.as_bytes()) != self.rules_sha256
        {
            return Err("prediction contract changed".into());
        }
        let minimum = market.order_min_size.get();
        recording_price(minimum)?;
        let state = if market.closed && market.uma_resolution_status.as_deref() == Some("resolved")
        {
            "settled"
        } else if market.closed {
            "pending_resolution"
        } else if u64::try_from(now)? >= self.expiry_ms {
            "expired"
        } else if !market.active || !market.accepting_orders {
            "suspended"
        } else {
            "live"
        };
        let [first, second] = names;
        let [a, b] = tokens;
        let snapshot = PredictionSnapshot {
            slug: &market.slug,
            question: &market.question,
            condition: &market.condition_id,
            expiry_ms: self.expiry_ms,
            outcomes: [(&first, &a), (&second, &b)],
        };
        let mut rows = snapshot.pinned(
            &self.base,
            &self.condition_id,
            self.expiry_ms,
            &self.up_token,
            &self.down_token,
        )?;
        for row in &mut rows {
            row.minimum_size = Some(minimum.into());
            row.source_state = Some(state);
        }
        Ok(rows.into())
    }

    fn publish(&self, snapshot: Snapshot) {
        *self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
    }

    fn snapshot(&self) -> Snapshot {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) fn listings(&self, now: i64) -> Vec<(Listing, Observations)> {
        let snapshot = self.snapshot();
        let reason = snapshot.reason.unwrap_or(if self.access_confirmed {
            "connecting"
        } else {
            "access_unconfirmed"
        });
        if snapshot.rows.is_empty() {
            return [&self.up_token, &self.down_token]
                .map(|token| {
                    let mut row = Listing::data_listing(
                        InstrumentId {
                            venue: "polymarket".into(),
                            network: "polygon".into(),
                            native_id: token.clone(),
                            product: Product::Binary {
                                condition_id: self.condition_id.clone(),
                                outcome_token: token.clone(),
                            },
                        },
                        self.base.clone(),
                        "payout".into(),
                        vec![Operation::Discovery],
                    );
                    row.source_state = Some(reason);
                    row.expiry_ms = Some(self.expiry_ms);
                    (row, Observations::new())
                })
                .into();
        }
        snapshot
            .rows
            .into_iter()
            .map(|(mut row, mut data)| {
                if row.source_state == Some("live") {
                    if u64::try_from(now).is_ok_and(|ms| ms >= self.expiry_ms) {
                        row.source_state = Some("expired");
                    } else if !fresh(snapshot.received_ms, now)
                        || !data
                            .get("book")
                            .and_then(|v| v["source_time_ms"].as_i64())
                            .is_some_and(|t| fresh(t, now))
                    {
                        row.source_state = Some("stale");
                    }
                    if row.source_state != Some("live") {
                        data.clear();
                        row.operations = vec![Operation::Discovery];
                    }
                }
                (row, data)
            })
            .collect()
    }

    async fn refresh(&self, fetch: &impl AsyncFn(&str) -> Result<Vec<u8>>) -> Result<Snapshot> {
        let raw = fetch(&format!(
            "https://gamma-api.polymarket.com/markets/slug/{}",
            self.validate()?
        ))
        .await?;
        let received_ms = now_ms()?;
        let mut snapshot = Snapshot {
            received_ms,
            ..Default::default()
        };
        for mut row in self.resolve(&raw, received_ms)? {
            let mut observations = Observations::new();
            if row.source_state == Some("live")
                && let Product::Binary {
                    outcome_token: token,
                    ..
                } = &row.id.product
            {
                let raw = fetch(&format!(
                    "https://clob.polymarket.com/book?token_id={token}"
                ))
                .await?;
                observations.insert("book", book(&mut row, &raw, now_ms()?)?);
            }
            snapshot.rows.push((row, observations));
        }
        Ok(snapshot)
    }
}

fn fresh(time: i64, now: i64) -> bool {
    now.checked_sub(time)
        .is_some_and(|age| (0..=45000).contains(&age))
}

fn book(row: &mut Listing, raw: &[u8], now: i64) -> Result<Value> {
    let mut book: Book = serde_json::from_slice(raw)?;
    let source = book.timestamp.parse()?;
    if !matches!(&row.id.product,Product::Binary{condition_id,outcome_token:token} if *condition_id==book.market && *token==book.asset_id)
        || !fresh(source, now)
        || row.source_state != Some("live")
        || !row
            .expiry_ms
            .is_some_and(|expiry| u64::try_from(now).is_ok_and(|t| t < expiry))
        || !recording_price(&book.min_order_size)?
            .compare(&recording_price(
                row.minimum_size.as_deref().ok_or("missing minimum")?,
            )?)
            .is_eq()
    {
        return Err("ineligible prediction book".into());
    }
    let tick = recording_price(&book.tick_size)?;
    let one = recording_price("1")?;
    if !tick.compare(&one).is_lt() {
        return Err("invalid prediction tick".into());
    }
    for level in book.bids.iter().chain(&book.asks) {
        let price = recording_price(&level.price)?;
        let ticks = price.div_round(&tick, 0, glitch_num::RoundingMode::Down)?;
        if price.compare(&one).is_gt()
            || !ticks
                .mul_round(&tick, -18, glitch_num::RoundingMode::Down)?
                .compare(&price)
                .is_eq()
        {
            return Err("invalid probability".into());
        }
    }
    book.bids.reverse();
    book.asks.reverse();
    let record = Record {
        received_ms: now,
        venue_ms: Some(source),
        event: Event::Book {
            bids: book.bids,
            asks: book.asks,
        },
    };
    let view = record.view(100)?;
    row.tick = Some(book.tick_size);
    row.operations.extend([Operation::Quotes, Operation::Depth]);
    Ok(Value::Object(view))
}

#[derive(Debug, thiserror::Error)]
#[error("provider denied access")]
struct Denied;

#[derive(Debug, thiserror::Error)]
#[error("prediction provider temporarily unavailable")]
struct Transient;

async fn get(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let mut response = client.get(url).send().await.map_err(|_| Transient)?;
    match response.status().as_u16() {
        200 => {}
        403 | 429 | 451 => return Err(Denied.into()),
        500..=599 => return Err(Transient.into()),
        _ => return Err("prediction source unavailable".into()),
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Transient)? {
        if bytes.len() + chunk.len() > 256 * 1024 {
            return Err("oversized prediction response".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn deny_provider(pins: &[Pin]) {
    for pin in pins {
        pin.publish(Snapshot {
            reason: Some("provider_unavailable"),
            ..Default::default()
        });
    }
}

const POLL_INTERVAL: Duration = Duration::from_secs(15);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

async fn poll(
    pins: &[Pin],
    fetch: impl AsyncFn(&str) -> Result<Vec<u8>>,
    sleep: impl AsyncFn(Duration),
) {
    let mut delay = POLL_INTERVAL;
    loop {
        let mut transient = 0;
        for pin in pins {
            match pin.refresh(&fetch).await {
                Ok(snapshot) => pin.publish(snapshot),
                Err(error) if error.is::<Denied>() => {
                    deny_provider(pins);
                    return;
                }
                Err(error) => {
                    let reason = if error.is::<Transient>() {
                        transient += 1;
                        "provider_temporarily_unavailable"
                    } else {
                        "invalid_or_unavailable_market"
                    };
                    pin.publish(Snapshot {
                        reason: Some(reason),
                        ..Default::default()
                    });
                }
            }
        }
        delay = if transient == pins.len() {
            delay.saturating_mul(2).min(MAX_BACKOFF)
        } else {
            POLL_INTERVAL
        };
        sleep(delay).await;
    }
}

pub(in crate::markets::recordings) fn start(sources: &Sources) -> Result<()> {
    start_with(sources, get).map(drop)
}

fn start_with(
    sources: &Sources,
    fetch: impl AsyncFn(&reqwest::Client, &str) -> Result<Vec<u8>> + Send + 'static,
) -> Result<Option<std::thread::JoinHandle<()>>> {
    let pins: Vec<_> = sources
        .outcomes
        .iter()
        .filter(|pin| pin.access_confirmed)
        .cloned()
        .collect();
    if pins.is_empty() {
        return Ok(None);
    }
    let client = crate::evm_quotes::public_client(Duration::from_secs(4))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let worker = std::thread::Builder::new()
        .name("outcome-books".into())
        .spawn(move || {
            runtime.block_on(poll(
                &pins,
                async |url: &str| fetch(&client, url).await,
                tokio::time::sleep,
            ))
        })?;
    Ok(Some(worker))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use serde_json::json;
    fn fixture() -> (Pin, Value, Value) {
        let condition = format!("0x{}", "a".repeat(64));
        let pin=serde_json::from_value(json!({"base":"BTC","condition_id":condition,"slug":"btc-updown-5m-1","up_token":"11","down_token":"22","expiry_ms":100000,"rules_sha256":sha256_hex(b"rule")})).unwrap();
        let market = json!({"slug":"btc-updown-5m-1","conditionId":condition,"outcomes":"[\"Down\",\"Up\"]","clobTokenIds":"[\"22\",\"11\"]","active":true,"closed":false,"acceptingOrders":true,"description":"rule","question":"BTC up?","endDate":"1970-01-01T00:01:40Z","orderMinSize":5});
        let book = json!({"asset_id":"11","market":condition,"timestamp":"1000","min_order_size":"5","tick_size":"0.01","bids":[{"price":"0.40","size":"10"}],"asks":[{"price":"0.60","size":"10"}]});
        (pin, market, book)
    }

    #[test]
    fn pins_by_name_and_rejects_substitution() {
        let (mut pin, market, depth) = fixture();
        pin.validate().unwrap();
        let mut row = pin
            .resolve(market.to_string().as_bytes(), 1000)
            .unwrap()
            .remove(0);
        assert_eq!(row.id.native_id, "11");
        let mut reordered = market.clone();
        reordered["outcomes"] = json!("[\"Up\",\"Down\"]");
        reordered["clobTokenIds"] = json!("[\"11\",\"22\"]");
        assert_eq!(
            pin.resolve(reordered.to_string().as_bytes(), 1000).unwrap()[0].id,
            row.id
        );
        for (field, raw) in [
            ("conditionId", "other"),
            ("clobTokenIds", "[\"33\",\"11\"]"),
            ("description", "changed"),
            ("clobTokenIds", "[\"22\",\"12\"]"),
            ("outcomes", "[\"No\",\"Up\"]"),
            ("outcomes", "[\"Red\",\"Blue\"]"),
        ] {
            let mut bad = market.clone();
            bad[field] = json!(raw);
            assert!(pin.resolve(bad.to_string().as_bytes(), 1000).is_err());
        }
        for (key, raw) in [
            ("asset_id", "22"),
            ("market", "other"),
            ("min_order_size", "0"),
            ("timestamp", "1001"),
        ] {
            let mut bad = depth.clone();
            bad[key] = json!(raw);
            assert!(book(&mut row, bad.to_string().as_bytes(), 1000).is_err());
        }
        assert!(book(&mut row, depth.to_string().as_bytes(), 50000).is_err());
        assert!(book(&mut row, depth.to_string().as_bytes(), 1000).is_ok());
        assert!(
            row.operations.contains(&Operation::Quotes)
                && !row.operations.contains(&Operation::PaperModeling)
        );
        pin.slug = "https://user@example.org".into();
        assert!(pin.validate().is_err());
    }

    #[test]
    fn denial_revokes_quotes_and_keeps_the_pinned_contract() {
        let (pin, market, depth) = fixture();
        let mut row = pin
            .resolve(market.to_string().as_bytes(), 1000)
            .unwrap()
            .remove(0);
        let view = book(&mut row, depth.to_string().as_bytes(), 1000).unwrap();
        pin.publish(Snapshot {
            rows: vec![(row, Observations::from([("book", view)]))],
            received_ms: 1000,
            reason: None,
        });
        let mut sources = Sources::load(None).unwrap();
        sources.outcomes.push(pin.clone());
        let read = |now| {
            super::super::route(&sources, "product=binary&base=BTC", now)
                .unwrap()
                .1
        };
        assert!(
            read(1000)["instruments"][0]["operations"]
                .as_array()
                .unwrap()
                .contains(&json!("quotes"))
        );
        assert_eq!(
            read(50000)["instruments"][0]["operations"],
            json!(["discovery"])
        );
        deny_provider(&sources.outcomes);
        let page = read(1001);
        assert_eq!(page["instruments"].as_array().unwrap().len(), 2);
        assert!(
            page["instruments"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["source_state"] == "provider_unavailable"
                    && item["operations"] == json!(["discovery"]))
        );
    }

    #[test]
    fn lifecycle_and_denial_remain_distinct() {
        let (pin, mut market, depth) = fixture();
        assert_eq!(
            pin.listings(1000)[0].0.source_state,
            Some("access_unconfirmed")
        );
        assert_eq!(
            pin.resolve(market.to_string().as_bytes(), 100000).unwrap()[0].source_state,
            Some("expired")
        );
        for (key, value, state) in [
            ("active", json!(false), "suspended"),
            ("closed", json!(true), "pending_resolution"),
            ("umaResolutionStatus", json!("resolved"), "settled"),
        ] {
            market[key] = value;
            let mut row = pin
                .resolve(market.to_string().as_bytes(), 1000)
                .unwrap()
                .remove(0);
            assert_eq!(row.source_state, Some(state));
            assert!(book(&mut row, depth.to_string().as_bytes(), 1000).is_err());
        }
    }

    async fn response(status: u16, length: usize) -> Result<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/", listener.local_addr()?);
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert!(socket.read(&mut [0; 1024]).await.unwrap() > 0);
            socket.write_all(format!("HTTP/1.1 {status} Fixture\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            socket.write_all(&vec![b'x'; length]).await.unwrap();
        };
        let client = reqwest::Client::builder().no_proxy().build()?;
        let (result, ()) = tokio::join!(get(&client, &url), server);
        result
    }

    #[tokio::test]
    async fn denial_stops_polling_all_pins_but_transient_errors_do_not() {
        for (status, retry_reason) in [
            (Some(403), None),
            (Some(429), None),
            (Some(451), None),
            (Some(404), Some("invalid_or_unavailable_market")),
            (Some(500), Some("provider_temporarily_unavailable")),
            (None, Some("provider_temporarily_unavailable")),
        ] {
            let pins = [fixture().0, fixture().0];
            let calls = std::cell::Cell::new(0);
            let fetch = async |_: &str| {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    if let Some(status) = status {
                        return response(status, 0).await;
                    }
                    let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                    let url = format!("http://{}/", stalled.local_addr()?);
                    let client = reqwest::Client::builder()
                        .no_proxy()
                        .timeout(Duration::from_millis(50))
                        .build()?;
                    return get(&client, &url).await;
                }
                assert_eq!(pins[0].snapshot().reason, retry_reason);
                assert!(
                    pins[0]
                        .listings(1000)
                        .iter()
                        .all(|(row, data)| row.operations == [Operation::Discovery]
                            && data.is_empty())
                );
                response(451, 0).await
            };
            let slept = std::cell::Cell::new(false);
            let sleep = async |_: Duration| slept.set(true);
            tokio::time::timeout(Duration::from_secs(3), poll(&pins, fetch, sleep))
                .await
                .unwrap();
            assert!(!slept.get());
            assert_eq!(calls.get(), if retry_reason.is_some() { 2 } else { 1 });
            for pin in pins {
                assert!(
                    pin.listings(1000)
                        .iter()
                        .all(|(row, _)| row.source_state == Some("provider_unavailable"))
                );
            }
        }
    }

    #[tokio::test]
    async fn transient_failures_back_off_to_a_cap_and_reset_after_success() {
        let (pin, market, _) = fixture();
        let pins = [pin];
        let calls = std::cell::Cell::new(0);
        let fetch = async |_: &str| {
            calls.set(calls.get() + 1);
            match calls.get() {
                7 => Ok(market.to_string().into_bytes()),
                10 => Err(Denied.into()),
                _ => Err(Transient.into()),
            }
        };
        let delays = std::cell::RefCell::new(Vec::new());
        let sleep = async |delay: Duration| delays.borrow_mut().push(delay.as_secs());
        poll(&pins, fetch, sleep).await;
        assert_eq!(
            delays.into_inner(),
            [30, 60, 120, 240, 300, 300, 15, 30, 60]
        );
        assert_eq!(pins[0].snapshot().reason, Some("provider_unavailable"));
    }

    #[tokio::test]
    async fn response_limit_includes_exactly_256_kib() {
        let limit = 256 * 1024;
        assert_eq!(response(200, limit).await.unwrap().len(), limit);
        assert_eq!(
            response(200, limit + 1).await.unwrap_err().to_string(),
            "oversized prediction response"
        );
    }

    const SOURCES: &str = include_str!("../../../../../../config/live-sources.toml");

    fn market(slug: &str, condition: char, up: u64, down: u64) -> String {
        format!(
            r#"
[[outcomes]]
base="BTC"
condition_id="0x{}"
slug="{slug}"
up_token="{up}"
down_token="{down}"
expiry_ms=100000
rules_sha256="{}"
"#,
            condition.to_string().repeat(64),
            sha256_hex(b"rule")
        )
    }

    #[test]
    fn only_confirmed_pins_start_outbound_polling() {
        use std::sync::mpsc;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sources.toml");
        let unconfirmed = market("unconfirmed", 'a', 11, 22);
        std::fs::write(&path, format!("{SOURCES}{unconfirmed}")).unwrap();
        let sources = Sources::load(Some(&path)).unwrap();
        let (sent, requests) = mpsc::channel();
        let fetch = async move |_: &reqwest::Client, url: &str| {
            sent.send(url.to_owned()).unwrap();
            Err(Denied.into())
        };
        assert!(start_with(&sources, fetch.clone()).unwrap().is_none());
        assert_eq!(requests.try_recv(), Err(mpsc::TryRecvError::Empty));

        let confirmed = market("confirmed", 'b', 33, 44);
        std::fs::write(
            &path,
            format!("{SOURCES}{unconfirmed}{confirmed}access_confirmed=true"),
        )
        .unwrap();
        let sources = Sources::load(Some(&path)).unwrap();
        let worker = start_with(&sources, fetch).unwrap().unwrap();
        let timeout = Duration::from_secs(3);
        assert_eq!(
            requests.recv_timeout(timeout).unwrap(),
            "https://gamma-api.polymarket.com/markets/slug/confirmed"
        );
        assert_eq!(
            requests.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        worker.join().unwrap();
        assert_eq!(
            sources.outcomes[0].listings(1000)[0].0.source_state,
            Some("access_unconfirmed")
        );
        assert_eq!(
            sources.outcomes[1].listings(1000)[0].0.source_state,
            Some("provider_unavailable")
        );
    }

    #[test]
    fn loading_validates_ids_and_rule_digests() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sources.toml");
        let pin = fixture().0;
        let config = format!("{SOURCES}{}", market("first", 'a', 11, 22));
        std::fs::write(&path, config.replace("\"22\"", "\"bad\"")).unwrap();
        assert!(Sources::load(Some(&path)).is_err());
        for digest in [
            pin.rules_sha256.to_ascii_uppercase(),
            "a".repeat(63),
            "g".repeat(64),
        ] {
            std::fs::write(&path, config.replace(&pin.rules_sha256, &digest)).unwrap();
            assert!(Sources::load(Some(&path)).is_err(), "{digest}");
        }
    }

    #[test]
    fn configured_markets_require_distinct_slugs_conditions_and_outcome_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sources.toml");
        let base = SOURCES;
        let first = market("first", 'a', 11, 22);
        let load = |other: String| {
            std::fs::write(&path, format!("{base}{first}{other}")).unwrap();
            Sources::load(Some(&path))
        };
        let independent = load(market("second", 'b', 33, 44)).unwrap();
        let (_, page) = super::super::route(&independent, "product=binary&base=BTC", 1000).unwrap();
        assert_eq!(page["instruments"].as_array().unwrap().len(), 4);
        assert!(load(market("first", 'b', 33, 44)).is_err());
        assert!(load(market("second", 'a', 11, 22)).is_err());
        assert!(load(market("second", 'a', 33, 44)).is_err());
        assert!(load(market("second", 'b', 22, 44)).is_err());
        assert!(load(market("second", 'b', 33, 11)).is_err());
        let markets: String = (1..=8)
            .map(|index| {
                let name = index.to_string();
                market(
                    &name,
                    name.chars().next().unwrap(),
                    index * 2,
                    index * 2 + 1,
                )
            })
            .collect();
        std::fs::write(&path, format!("{base}{markets}")).unwrap();
        Sources::load(Some(&path)).unwrap();
        std::fs::write(
            &path,
            format!("{base}{markets}{}", market("last", 'f', 100, 101)),
        )
        .unwrap();
        assert!(Sources::load(Some(&path)).is_err());
    }

    #[test]
    fn expiry_revokes_published_quotes_and_rejects_new_books() {
        let (pin, market, mut depth) = fixture();
        depth["timestamp"] = json!("99999");
        let mut row = pin
            .resolve(market.to_string().as_bytes(), 99999)
            .unwrap()
            .remove(0);
        let raw = depth.to_string();
        assert!(book(&mut row, raw.as_bytes(), 100000).is_err());
        let view = book(&mut row, raw.as_bytes(), 99999).unwrap();
        pin.publish(Snapshot {
            rows: vec![(row, Observations::from([("book", view)]))],
            received_ms: 99999,
            reason: None,
        });
        assert!(pin.listings(99999)[0].1.contains_key("book"));
        let (row, data) = pin.listings(100000).remove(0);
        assert_eq!(row.source_state, Some("expired"));
        assert_eq!(row.operations, vec![Operation::Discovery]);
        assert!(data.is_empty());
    }
}
