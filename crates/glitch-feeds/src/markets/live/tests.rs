#![allow(clippy::indexing_slicing)]

use super::*;

const START: i64 = 1_735_689_600_000;

fn fixture() -> Value {
    json!({
        "sequence": 900, "time": "2025-01-01T00:00:00.123456Z", "auction_mode": false,
        "bids": [["98", "3", 1], ["99", "2", 4]],
        "asks": [["103", "3", 1], ["101", "1", 1]],
    })
}

fn observation(value: &Value, received: i64) -> Result<Observation> {
    Observation::parse(&serde_json::to_vec(value)?, received)
}

fn assert_decimal(value: &Value, expected: &str) -> Result<()> {
    let actual = value.as_str().ok_or("expected decimal JSON string")?;
    assert_eq!(
        Dec::parse(actual)?.compare(&Dec::parse(expected)?),
        Ordering::Equal
    );
    Ok(())
}

#[test]
fn normalizes_aggregates_and_rejects_bad_snapshots() -> Result<()> {
    let valid = observation(&fixture(), START + 1_000)?;
    assert_eq!(valid.book.source_time_ms, START + 123);
    assert_eq!(valid.book.view(START + 1_000)?["bids"][0]["size"], "2");
    assert_decimal(&valid.book.view(START + 1_000)?["mid"], "100")?;
    for (field, invalid) in [
        ("time", json!("2025-02-29T00:00:00Z")),
        ("time", json!("2025-01-01T00:00:02Z")),
        ("time", json!("2025-01-01T00:00:00.Z")),
        ("auction_mode", json!(true)),
        ("bids", json!([["99", "2", 0]])),
        ("bids", json!([["99", "2", 1], ["99.0", "1", 1]])),
        ("bids", json!([["101", "2", 1]])),
        ("asks", json!([])),
    ] {
        let mut value = fixture();
        value[field] = invalid;
        assert!(observation(&value, START + 1_000).is_err(), "{field}");
    }
    Ok(())
}

#[test]
fn routes_use_retained_books_and_keep_quote_gaps() -> Result<()> {
    let markets = LiveMarkets::new(parse_fee("10")?, "BTC-USD")?;
    let market = markets.0.get("BTC-USD").ok_or("missing test market")?;
    let path = "/api/markets/BTC-USD/venues/coinbase/book";
    assert_eq!(markets.route(path, "", START)?.1["status"], "missing");
    market
        .history
        .write()
        .map_err(|_| "test history lock")?
        .record(observation(&fixture(), START + 1_000)?)?;

    let now = START + 2_000;
    let quote_path = "/api/markets/BTC-USD/quotes";
    let (_, quotes) = markets.route(quote_path, "size=2&window=5m", now)?;
    assert_decimal(&quotes["reference_mid"]["price"], "100")?;
    assert_eq!(quotes["venues"][0]["fee"]["bps"], "10");
    let point = &quotes["venues"][0]["points"][4];
    assert_decimal(&point["ask"]["gross_price"], "102")?;
    assert_decimal(&point["ask"]["price"], "102.102")?;
    assert_decimal(&point["bid"]["price"], "98.901")?;
    assert_eq!(point["sample_time_ms"], START + 1_000);
    assert_eq!(quotes["ranking"][0]["venue"], ID);
    let (_, large) = markets.route(quote_path, "size=10&window=5m", now)?;
    assert_eq!(
        large["venues"][0]["points"][4]["ask"]["status"],
        "insufficient_depth"
    );
    assert!(
        large["venues"][0]["points"][4]["ask"]
            .get("price")
            .is_none()
    );
    let (_, gap) = markets.route(quote_path, "size=2&window=5m", now + MINUTE)?;
    assert_eq!(gap["venues"][0]["points"][4]["bid"]["status"], "missing");
    assert_eq!(gap["ranking"], json!([]));
    let (_, depth) = markets.route("/api/markets/BTC-USD/depth", "", now)?;
    assert_decimal(&depth["venues"][0]["asks"][1]["offset_bps"], "300")?;
    assert_decimal(&depth["venues"][0]["asks"][1]["cumulative_size"], "4")?;
    assert_eq!(
        markets.route(path, "", now + 3 * MINUTE)?.1["status"],
        "stale"
    );
    assert_eq!(
        markets.route(path, "", now + RETENTION)?.1["status"],
        "missing"
    );
    assert_eq!(markets.route(quote_path, "size=0&window=5m", now)?.0, 400);
    assert_eq!(
        markets.route("/api/markets/ETH-USDC/depth", "", now)?.0,
        404
    );
    assert_eq!(
        markets
            .route(
                "/api/markets/BTC-USD/venues/coinbase/candles",
                "interval=1h",
                now
            )?
            .1["status"],
        "missing"
    );
    Ok(())
}

#[test]
fn rejects_submillisecond_book_regression() -> Result<()> {
    let mut history = History::default();
    let received = START + 1_000;
    let mut value = fixture();
    history.record(observation(&value, received)?)?;
    value["sequence"] = json!(901);
    value["time"] = json!("2025-01-01T00:00:00.123455999Z");
    assert!(history.record(observation(&value, received)?).is_err());
    assert_eq!(
        history.latest(received).map(|book| book.sequence),
        Some(900)
    );
    value["time"] = json!("2025-01-01T00:00:00.123456001Z");
    history.record(observation(&value, received)?)?;
    assert_eq!(
        history.latest(received).map(|book| book.sequence),
        Some(901)
    );
    Ok(())
}

#[test]
fn retention_caps_snapshots_and_rejects_regressions() -> Result<()> {
    let mut history = History::default();
    for minute in 0..=1_440 {
        let received = START + minute * MINUTE;
        let mut item = observation(&fixture(), received + 1_000)?;
        item.sequence += u64::try_from(minute)?;
        history.record(item)?;
    }
    assert_eq!(history.0.len(), 1_440);
    assert_eq!(
        history.0.first_key_value().map(|(time, _)| *time),
        Some(START + MINUTE)
    );
    assert!(
        history
            .record(observation(&fixture(), START + RETENTION + MINUTE)?)
            .is_err()
    );
    Ok(())
}

#[test]
fn candle_route_aggregates_contiguous_buckets_and_preserves_gaps() -> Result<()> {
    use glitch_collect::coinbase::PageResponse;

    let start = u64::try_from(START)? / 1000;
    let end = START + 30 * MINUTE;
    assert_eq!(
        poll_window(end + 9_999).ok_or("no window")?.end,
        start + 1500
    );
    let received = end + 10_000;
    let window = poll_window(received).ok_or("no window")?;
    assert_eq!(window.end - window.start, 86_400);
    let wire = json!([
        [start + 1800, 99, 110, 100, 105, 50],
        [start + 1500, 98, 109, 101, 105, 4],
        [start + 900, 99, 110, 100, 101, 3],
        [start + 600, 97, 103, 99, 102, 0.3],
        [start + 300, 98, 104, 100, 99, 0.2],
        [start, 99, 103, 101, 100, 0.1],
    ]);
    let markets = LiveMarkets::new(parse_fee("10")?, "BTC-USD")?;
    let market = markets.0.get("BTC-USD").ok_or("missing test market")?;
    let parse = |value: &Value| {
        CandlePage::parse(
            Product::Btc,
            window,
            PageResponse {
                received_ms: u64::try_from(received)?,
                round_trip_ms: 10,
                bytes: serde_json::to_vec(value)?,
            },
        )
    };
    assert!(parse(&json!([[start, 104, 103, 101, 100, 1]])).is_err());
    assert!(parse(&json!([wire[5], wire[5]])).is_err());
    market
        .candles
        .write()
        .map_err(|_| "test candle lock")?
        .record(parse(&wire)?)?;

    let path = "/api/markets/BTC-USD/venues/coinbase/candles";
    assert_eq!(markets.route(path, "interval=1m", received)?.0, 400);
    assert_eq!(
        markets.route(path, "interval=15m", received - 1)?.1["status"],
        "missing"
    );
    let (_, view) = markets.route(path, "interval=15m", received)?;
    assert_eq!(view["time_basis"], "bucket_end");
    assert_eq!(view["source_time_ms"], START + 15 * MINUTE);
    assert_eq!(view["received_at_ms"], received);
    let rows = view["candles"].as_array().ok_or("missing rows")?;
    let [first, gap] = rows.last_chunk::<2>().ok_or("missing test buckets")?;
    assert_eq!(first["start_ms"], START);
    for (field, expected) in [
        ("open", "101"),
        ("high", "104"),
        ("low", "97"),
        ("close", "102"),
        ("volume", "0.6"),
    ] {
        assert_decimal(&first[field], expected)?;
    }
    assert_eq!(gap["start_ms"], START + 15 * MINUTE);
    assert_eq!(gap["status"], "missing");
    assert!(gap.get("volume").is_none());
    let (_, native) = markets.route(path, "interval=5m", received)?;
    assert_eq!(native["source_time_ms"], end);
    assert_eq!(
        markets
            .route(path, "interval=15m", received + 5 * MINUTE)?
            .1["status"],
        "stale"
    );
    assert_eq!(
        markets.route(path, "interval=15m", received + RETENTION)?.1["status"],
        "missing"
    );
    Ok(())
}

#[test]
fn candle_history_merges_sparse_pages_and_preserves_receipt_times() -> Result<()> {
    use glitch_collect::coinbase::PageResponse;

    let start = u64::try_from(START)? / 1000;
    let first = START + 15 * MINUTE + 10_000;
    let second = first + 5 * MINUTE;
    let third = second + 5 * MINUTE;
    let unchanged = json!([start + 600, 97, 103, 99, 102, 3]);
    let page = |receipt: i64, rows: Value| {
        CandlePage::parse(
            Product::Btc,
            poll_window(receipt).ok_or("no candle window")?,
            PageResponse {
                received_ms: u64::try_from(receipt)?,
                round_trip_ms: 10,
                bytes: serde_json::to_vec(&rows)?,
            },
        )
    };
    let markets = LiveMarkets::new(parse_fee("10")?, "BTC-USD")?;
    let market = markets.0.get("BTC-USD").ok_or("missing test market")?;
    {
        let mut history = market.candles.write().map_err(|_| "test candle lock")?;
        history.record(page(
            first,
            json!([[start, 99, 104, 100, 101, 1], unchanged]),
        )?)?;
        history.record(page(
            second,
            json!([[start + 300, 98, 104, 101, 99, 2], unchanged]),
        )?)?;
        history.record(page(third, json!([]))?)?;
        assert!(history.record(page(first, json!([]))?).is_err());
    }
    let path = "/api/markets/BTC-USD/venues/coinbase/candles";
    let row_at = |interval, now, start| -> Result<Value> {
        let (_, view) = markets.route(path, interval, now)?;
        view["candles"]
            .as_array()
            .ok_or("missing candles")?
            .iter()
            .find(|row| row["start_ms"] == start)
            .cloned()
            .ok_or_else(|| "missing candle slot".into())
    };
    assert_eq!(
        row_at("interval=15m", second - 1, START)?["status"],
        "missing"
    );
    let row = row_at("interval=15m", third, START)?;
    assert_eq!(row["source_time_ms"], START + 15 * MINUTE);
    assert_eq!(row["received_at_ms"], second);
    assert_decimal(&row["volume"], "6")?;
    assert_eq!(
        row_at("interval=5m", third, START + 10 * MINUTE)?["received_at_ms"],
        first
    );

    let revision = third + 5 * MINUTE;
    market
        .candles
        .write()
        .map_err(|_| "test candle lock")?
        .record(page(revision, json!([[start + 600, 97, 103, 99, 100, 4]]))?)?;
    let row = row_at("interval=15m", revision, START)?;
    assert_eq!(row["received_at_ms"], revision);
    assert_decimal(&row["close"], "100")?;
    assert_decimal(&row["volume"], "7")?;
    assert_eq!(
        markets.route(path, "interval=15m", third + RETENTION)?.1["status"],
        "missing"
    );
    Ok(())
}

#[test]
fn live_trades_expose_aggressor_side_and_source_freshness() -> Result<()> {
    let markets = LiveMarkets::new(parse_fee("10")?, "BTC-USD")?;
    let market = markets.0.get("BTC-USD").ok_or("missing test market")?;
    let path = "/api/markets/BTC-USD/venues/coinbase/trades";
    assert_eq!(markets.route(path, "", START)?.1["status"], "missing");
    assert_eq!(markets.route(path, "limit=2", START)?.0, 400);

    let mut rows = json!([
        {"trade_id": 12, "time": "2025-01-01T00:00:00.500Z", "price": "101.25", "size": "0.01", "side": "sell"},
        {"trade_id": 11, "time": "2025-01-01T00:00:00.100Z", "price": "100", "size": "0.02", "side": "buy"}
    ]);
    let parse = |rows: &Value, received_ms| {
        TradePage::parse(glitch_collect::coinbase::PageResponse {
            received_ms,
            round_trip_ms: 10,
            bytes: serde_json::to_vec(rows)?,
        })
    };
    let receipt = u64::try_from(START + 1_000)?;
    assert!(parse(&json!([]), receipt).is_err());
    let oversized = Value::Array(vec![
        rows[0].clone();
        CoinbaseClient::MARKET_TRADE_LIMIT + 1
    ]);
    assert!(parse(&oversized, receipt).is_err());
    let mut cache = market.trades.write().map_err(|_| "test trades lock")?;
    cache.record(parse(&rows, receipt)?)?;
    assert!(cache.record(parse(&rows, receipt - 1)?).is_err());
    rows[0]["trade_id"] = json!(11);
    assert!(parse(&rows, receipt).is_err());
    rows[0]["trade_id"] = json!(12);
    rows[0]["time"] = json!("2025-01-01T00:00:02Z");
    assert!(parse(&rows, receipt).is_err());
    rows[0]["time"] = json!("2025-01-01T00:00:00.400Z");
    assert!(cache.record(parse(&rows, receipt + 1)?).is_err());
    rows[0]["size"] = json!("0");
    assert!(parse(&rows, receipt).is_err());
    drop(cache);

    assert_eq!(markets.route(path, "", START + 900)?.1["status"], "missing");
    let (_, page) = markets.route(path, "", START + 1_000)?;
    assert_eq!(page["status"], "ok");
    assert_eq!(page["coverage"], "latest_page");
    assert_eq!(page["source_time_ms"], START + 500);
    assert_eq!(page["trades"][0]["id"], "11");
    assert_eq!(page["trades"][0]["side"], "sell");
    assert_eq!(page["trades"][1]["side"], "buy");
    assert_eq!(page["trades"][1]["price"], "101.25");
    assert_eq!(
        markets.route(path, "", START + 3 * MINUTE)?.1["status"],
        "stale"
    );
    let (_, partial) = markets.route(path, "", START + RETENTION + 101)?;
    assert_eq!(
        partial["trades"].as_array().ok_or("expected trades")?.len(),
        1
    );
    let (_, expired) = markets.route(path, "", START + RETENTION + 501)?;
    assert_eq!(expired["status"], "missing");
    assert_eq!(expired["trades"], json!([]));
    Ok(())
}

#[test]
fn live_stats_report_venue_volume_with_receipt_time_and_expire() -> Result<()> {
    let markets = LiveMarkets::new(parse_fee("10")?, "BTC-USD")?;
    let market = markets.0.get("BTC-USD").ok_or("missing test market")?;
    let path = "/api/markets/BTC-USD/venues/coinbase/stats";
    let view = |now| markets.route(path, "", now).map(|(_, response)| response);
    assert_eq!(view(START)?["volume_24h"], json!({"status": "missing"}));
    assert_eq!(markets.route(path, "window=1m", START)?.0, 400);

    let mut cache = market.stats.write().map_err(|_| "test stats lock")?;
    Stats::parse(br#"{"volume":"0"}"#, START, Product::Btc)?.record(&mut cache)?;
    for invalid in [
        r#"{"volume_30day":"700"}"#,
        r#"{"volume":0}"#,
        r#"{"volume":null}"#,
        r#"{"volume":"-1"}"#,
        r#"{"volume":"1e2"}"#,
        r#"{"volume":"1.000000001"}"#,
    ] {
        assert!(Stats::parse(invalid.as_bytes(), START + 1, Product::Btc).is_err());
    }
    assert!(
        Stats::parse(br#"{"volume":"800"}"#, START - 1, Product::Btc)?
            .record(&mut cache)
            .is_err()
    );
    drop(cache);
    assert_eq!(view(START - 1)?["volume_24h"]["status"], "missing");
    assert_eq!(view(START)?["volume_24h"]["value"], "0");

    let received = START + MINUTE;
    let snapshot = Stats::parse(
        br#"{"volume":"53687.76764233","volume_30day":"786763.72930864","last":"6250.02","rfq_volume_24hour":"78.23"}"#,
        received,
        Product::Btc,
    )?;
    let mut cache = market.stats.write().map_err(|_| "test stats lock")?;
    snapshot.record(&mut cache)?;
    drop(cache);

    let response = view(received)?;
    assert_eq!(
        response["volume_24h"],
        json!({"status": "ok", "value": "53687.76764233", "unit": "BTC",
            "source_time_ms": received, "time_basis": "receipt"})
    );
    for field in [
        "mark",
        "oracle",
        "funding",
        "open_interest",
        "funding_countdown",
    ] {
        assert_eq!(response[field], json!({"status": "not_supported"}));
    }
    assert_eq!(view(received + STALE_AFTER)?["volume_24h"]["status"], "ok");
    assert_eq!(
        view(received + STALE_AFTER + 1)?["volume_24h"]["status"],
        "stale"
    );
    assert_eq!(
        view(received + RETENTION + 1)?["volume_24h"],
        json!({"status": "missing"})
    );
    Ok(())
}

#[test]
fn live_trade_history_deduplicates_visible_pages_by_trade_id() -> Result<()> {
    let markets = LiveMarkets::new(parse_fee("10")?, "BTC-USD")?;
    let market = markets.0.get("BTC-USD").ok_or("missing test market")?;
    let path = "/api/markets/BTC-USD/venues/coinbase/trades";
    let query = "window=5m";
    let observed = START + MINUTE + 1_000;
    let page = |rows, received_ms| -> Result<_> {
        TradePage::parse(glitch_collect::coinbase::PageResponse {
            received_ms: u64::try_from(received_ms)?,
            round_trip_ms: 10,
            bytes: serde_json::to_vec(&rows)?,
        })
    };
    let trade = |id, time| {
        json!({"trade_id": id, "time": time,
        "price": "101.25", "size": "0.01", "side": "sell"})
    };
    let first = trade(10, "2025-01-01T00:00:00Z");
    let overlap = trade(11, "2025-01-01T00:00:00Z");
    let newest = trade(12, "2025-01-01T00:01:00Z");
    {
        let mut cache = market.trades.write().map_err(|_| "test trades lock")?;
        cache.record(page(json!([overlap, first]), START + 1_000)?)?;
        cache.record(page(json!([newest, overlap]), observed)?)?;
    }
    let ids = |response: Value| -> Result<Vec<Value>> {
        Ok(response["trades"]
            .as_array()
            .ok_or("expected trade rows")?
            .iter()
            .map(|row| row["id"].clone())
            .collect())
    };
    assert_eq!(markets.route(path, "window=5m&limit=2", observed)?.0, 400);
    assert_eq!(
        ids(markets.route(path, query, observed - 1)?.1)?,
        [json!("10"), json!("11")]
    );
    assert_eq!(
        ids(markets.route(path, "", observed)?.1)?,
        [json!("11"), json!("12")]
    );

    let (_, sample) = markets.route(path, query, observed)?;
    assert_eq!(sample["status"], "ok");
    assert_eq!(sample["coverage"], "sampled_pages");
    assert_eq!(sample["source_time_ms"], START + MINUTE);
    assert_eq!(sample["latest_page_received_at_ms"], observed);
    assert_eq!(sample["truncated"], false);
    assert_eq!(ids(sample)?, [json!("10"), json!("11"), json!("12")]);

    let (_, stale) = markets.route(path, query, START + 5 * MINUTE + 1)?;
    assert_eq!(stale["status"], "stale");
    assert_eq!(ids(stale)?, [json!("12")]);
    let (_, expired) = markets.route(path, query, START + 6 * MINUTE + 1)?;
    assert_eq!(expired["status"], "missing");
    assert!(ids(expired)?.is_empty());
    Ok(())
}

#[test]
fn live_volume_history_preserves_gaps_and_receipt_times() -> Result<()> {
    let markets = LiveMarkets::new(parse_fee("10")?, "BTC-USD")?;
    let market = markets.0.get("BTC-USD").ok_or("missing test market")?;
    let path = "/api/markets/BTC-USD/venues/coinbase/stats";
    let mut cache = market.stats.write().map_err(|_| "test stats lock")?;
    for (offset, payload) in [
        (1, br#"{"volume":"1"}"#),
        (2, br#"{"volume":"0"}"#),
        (2 * MINUTE + 3, br#"{"volume":"7"}"#),
    ] {
        Stats::parse(payload, START + offset, Product::Btc)?.record(&mut cache)?;
    }
    drop(cache);

    let (_, history) = markets.route(path, "window=5m", START + 2 * MINUTE + 3)?;
    assert_eq!(
        history.pointer("/points/2"),
        Some(&json!({"sample_time_ms": START, "volume_24h": {
            "status": "ok", "value": "0", "unit": "BTC", "time_basis": "receipt",
            "source_time_ms": START + 2,
        }}))
    );
    assert_eq!(
        history.pointer("/points/3"),
        Some(&json!({"sample_time_ms": START + MINUTE, "volume_24h": {"status": "missing"}}))
    );
    assert_eq!(
        history.pointer("/points/4/volume_24h/value"),
        Some(&json!("7"))
    );

    let (_, before_receipt) = markets.route(path, "window=5m", START + 2 * MINUTE + 2)?;
    assert_eq!(
        before_receipt.pointer("/points/4/volume_24h"),
        Some(&json!({"status": "missing"}))
    );
    let (_, expired) = markets.route(path, "window=24h", START + RETENTION + 3 * MINUTE)?;
    let points = expired
        .get("points")
        .and_then(Value::as_array)
        .ok_or("missing points")?;
    assert_eq!(points.len(), 1_440);
    assert!(
        points
            .iter()
            .all(|point| { point.pointer("/volume_24h/status") == Some(&json!("missing")) })
    );
    Ok(())
}

#[test]
fn configured_pairs_have_independent_routes_and_base_units() -> Result<()> {
    let fee = parse_fee("10")?;
    for pairs in ["", "ETH-USD,", "ETH-USD,ETH-USD", "BTC-USDC", "../ETH-USD"] {
        assert!(LiveMarkets::new(fee, pairs).is_err(), "{pairs}");
    }
    let markets = LiveMarkets::new(fee, "SOL-USD,ETH-USD")?;
    let (_, catalog) = markets.route("/api/markets", "", START)?;
    assert_eq!(
        catalog["markets"]
            .as_array()
            .ok_or("missing catalog")?
            .len(),
        2
    );
    assert_eq!(catalog["markets"][0]["pair"], "ETH-USD");
    assert_eq!(catalog["markets"][0]["base"], "ETH");
    assert_eq!(catalog["markets"][1]["venues"][0]["symbol"], "SOL-USD");
    assert_eq!(
        markets.route("/api/markets/BTC-USD/depth", "", START)?.0,
        404
    );

    let eth = markets.0.get("ETH-USD").ok_or("missing configured pair")?;
    eth.history
        .write()
        .map_err(|_| "test history lock")?
        .record(observation(&fixture(), START + 1_000)?)?;
    {
        let mut stats = eth.stats.write().map_err(|_| "test stats lock")?;
        Stats::parse(br#"{"volume":"25"}"#, START + 1_000, Product::Eth)?.record(&mut stats)?;
    }

    let now = START + 2_000;
    let (_, quotes) = markets.route("/api/markets/ETH-USD/quotes", "size=2&window=5m", now)?;
    assert_eq!(quotes["pair"], "ETH-USD");
    assert_eq!(quotes["venues"][0]["points"][4]["ask"]["status"], "ok");
    let (_, depth) = markets.route("/api/markets/SOL-USD/depth", "", now)?;
    assert_eq!(depth["pair"], "SOL-USD");
    assert_eq!(depth["status"], "missing");
    for (pair, status) in [("ETH-USD", "ok"), ("SOL-USD", "missing")] {
        let path = format!("/api/markets/{pair}/venues/{ID}/stats");
        let (_, stats) = markets.route(&path, "", now)?;
        assert_eq!(stats["volume_24h"]["status"], status);
        if pair == "ETH-USD" {
            assert_eq!(stats["volume_24h"]["unit"], "ETH");
            let (_, history) = markets.route(&path, "window=5m", now)?;
            assert_eq!(history["points"][4]["volume_24h"]["unit"], "ETH");
        }
    }
    Ok(())
}

#[test]
fn candle_poll_retries_until_the_newest_bucket_is_recorded() -> Result<()> {
    let end = START + 15 * MINUTE;
    let received = end + 10_000;
    let window = poll_window(received).ok_or("no candle window")?;
    let markets = LiveMarkets::new(parse_fee("10")?, "ETH-USD")?;
    let market = markets.0.get("ETH-USD").ok_or("missing test market")?;
    let mut accepted_end = 0;
    let response = |bytes: Vec<u8>, received_ms: i64| -> Result<PageResponse> {
        Ok(PageResponse {
            bytes,
            received_ms: u64::try_from(received_ms)?,
            round_trip_ms: 10,
        })
    };
    let wire = |start| serde_json::to_vec(&json!([[start, 99, 103, 101, 100, 1]]));
    let sparse = response(wire(window.end - 600)?, received + MINUTE)?;
    let malformed = response(b"{}".to_vec(), received + 2 * MINUTE)?;
    let regressed = response(wire(window.end - 300)?, received)?;
    let recovered = response(wire(window.end - 300)?, received + 4 * MINUTE)?;

    assert!(
        market
            .poll_candles(window, &mut accepted_end, |_| Err(Error::HttpStatus(503)))
            .is_continue()
    );
    for page in [sparse, malformed, regressed] {
        assert!(
            market
                .poll_candles(window, &mut accepted_end, |_| Ok(page))
                .is_continue()
        );
        assert_eq!(accepted_end, 0);
    }
    assert!(
        market
            .poll_candles(window, &mut accepted_end, |_| Ok(recovered))
            .is_continue()
    );
    assert_eq!(accepted_end, window.end);

    let mut called = false;
    assert!(
        market
            .poll_candles(window, &mut accepted_end, |_| {
                called = true;
                Err(Error::RateLimited)
            })
            .is_continue()
    );
    assert!(!called);

    let now = received + 4 * MINUTE;
    let (_, view) = markets.route(
        "/api/markets/ETH-USD/venues/coinbase/candles",
        "interval=5m",
        now,
    )?;
    assert_eq!(view["source_time_ms"], end);
    assert_eq!(view["received_at_ms"], now);
    let rows = view["candles"].as_array().ok_or("missing candles")?;
    assert_eq!(rows.iter().filter(|row| row["status"] == "ok").count(), 2);

    let next = poll_window(received + 5 * MINUTE).ok_or("no next candle window")?;
    assert!(
        market
            .poll_candles(next, &mut accepted_end, |_| Err(Error::RateLimited))
            .is_break()
    );
    assert_eq!(accepted_end, window.end);
    Ok(())
}

#[test]
fn spot_catalog_lists_configured_inputs_without_asserting_trading_state() -> Result<()> {
    use glitch_feeds::instrument_catalog::{Catalog, Operation, Product, TradingState};

    let markets = LiveMarkets::new(parse_fee("10")?, "BTC-USD")?;
    let catalog = Catalog::discover(&[&markets])?;
    let listing = catalog.instruments().next().ok_or("missing listing")?;
    assert_eq!(listing.id.native_id, "BTC-USD");
    assert_eq!(listing.id.product, Product::Spot {});
    assert_eq!(listing.trading_state, TradingState::Unknown);
    assert_eq!(listing.quote, "USD");
    assert_eq!(
        catalog.revalidate(catalog.revision(), &listing.id, &[Operation::Quotes]),
        Ok(())
    );
    Ok(())
}
