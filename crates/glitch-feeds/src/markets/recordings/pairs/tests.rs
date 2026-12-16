#![allow(clippy::indexing_slicing, clippy::unwrap_used)]

use std::fs;

use super::*;
use crate::markets::recordings::{BINANCE_LIVE_TERMS, append};

const NOW: i64 = 1_800_000_000_000;
const S: i64 = 1_000;

fn live_sources(dir: &Path) -> Sources {
    let defaults = include_str!("../../../../../../config/live-sources.toml")
        .replace("real = false", "real = true")
        .replace(
            "[venues.binance]\nreal = true",
            &format!("[venues.binance]\nreal = true\nterms = \"{BINANCE_LIVE_TERMS}\""),
        );
    let path = dir.join("live-sources.toml");
    fs::write(&path, defaults).unwrap();
    Sources::load(Some(&path)).unwrap()
}

struct Fixture {
    dir: tempfile::TempDir,
    sources: Sources,
    markets: RecordedMarkets,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let sources = live_sources(dir.path());
        let markets = RecordedMarkets::new(dir.path(), &sources).unwrap().unwrap();
        Self {
            dir,
            sources,
            markets,
        }
    }

    fn put(&self, venue: &str, instrument: &str, lines: &[Value]) {
        let now = lines
            .iter()
            .filter_map(|line| line["received_ms"].as_i64())
            .max()
            .unwrap();
        let batch = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        append(
            self.dir.path(),
            &self.sources,
            venue,
            instrument,
            now,
            batch.as_bytes(),
        )
        .unwrap();
    }

    fn get(&self, path: &str, query: &str, now: i64) -> Response {
        self.markets
            .route(&format!("/api/markets/{path}"), query, now)
            .unwrap()
            .unwrap()
    }

    fn ok(&self, path: &str, query: &str, now: i64) -> Value {
        let (code, value) = self.get(path, query, now);
        assert_eq!(code, 200, "{path}?{query}: {value}");
        value
    }
}

fn book(received_ms: i64, bid: (&str, &str), ask: (&str, &str)) -> Value {
    json!({"received_ms": received_ms, "venue_ms": received_ms - 10, "event": {"kind": "book",
        "bids": [{"price": bid.0, "size": bid.1}], "asks": [{"price": ask.0, "size": ask.1}]}})
}

fn trade(received_ms: i64, id: i64, side: Option<&str>, price: &str, size: &str) -> Value {
    json!({"received_ms": received_ms, "venue_ms": received_ms - 5, "event": {"kind": "trade",
        "id": id, "side": side, "price": price, "size": size}})
}

fn gap(received_ms: i64) -> Value {
    json!({"received_ms": received_ms, "event": {"kind": "gap", "reason": "disconnect"}})
}

#[test]
fn groups_recorded_instruments_by_base_with_unique_venue_ids() {
    let fixture = Fixture::new();
    let catalog = fixture.markets.catalog();
    let pairs = catalog
        .iter()
        .map(|pair| pair["pair"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        pairs,
        [
            "BTC-USD",
            "ETH-USD",
            "SOL-USD",
            "xyz-GOLD-USD",
            "xyz-SILVER-USD"
        ]
    );
    let btc = &catalog[0];
    assert_eq!(
        (&btc["base"], &btc["quote"], &btc["class"]),
        (&json!("BTC"), &json!("USD"), &json!("crypto"))
    );
    assert!(
        btc["venues"]
            .as_array()
            .unwrap()
            .iter()
            .all(|venue| venue["live"] == true),
        "recorded venues are live"
    );
    let venues = btc["venues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|venue| {
            (
                venue["id"].as_str().unwrap(),
                venue["symbol"].as_str().unwrap(),
                venue["instrument"].as_str().unwrap(),
                venue["native_quote_currency"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        venues,
        [
            ("binance-usdc", "BTCUSDC", "spot", "USDC"),
            ("binance-usdt", "BTCUSDT", "perpetual", "USDT"),
            ("bitget-spot", "BTCUSDT", "spot", "USDT"),
            ("bitget-perp", "BTCUSDT-PERP", "perpetual", "USDT"),
            ("coinbase", "BTC-USD", "spot", "USD"),
            ("hyperliquid", "BTC", "perpetual", "USD"),
        ]
    );
    assert!(
        btc["venues"]
            .as_array()
            .unwrap()
            .iter()
            .all(|venue| venue["kind"] == "clob")
    );
    assert_eq!(btc["venues"][0]["name"], "Binance spot USDC");
    assert_eq!(btc["venues"][4]["name"], "Coinbase");
    let gold = &catalog[3];
    assert_eq!(gold["class"], "rwa");
    assert_eq!(gold["base"], "GOLD");
    assert_eq!(gold["venues"][0]["id"], "hyperliquid");
    assert_eq!(gold["venues"][0]["symbol"], "xyz:GOLD");
    assert_eq!(fixture.markets.pairs["BTC-USD"].reference, 4);
    assert_eq!(fixture.markets.pairs["xyz-GOLD-USD"].reference, 0);
}

#[test]
fn only_real_venues_are_served_and_unknown_instruments_are_rejected() -> Result<()> {
    let dir = tempfile::tempdir()?;
    assert!(RecordedMarkets::new(dir.path(), &Sources::load(None)?)?.is_none());

    for (venue, symbol) in [
        ("binance", "BTCEUR"),
        ("coinbase", "BTC-EUR"),
        ("bitget", "BTCEUR-PERP"),
        ("kraken", "XBTUSD"),
        ("hyperliquid", "xyz:"),
    ] {
        assert!(describe(venue, symbol).is_err(), "{venue} {symbol}");
    }
    let twin = || describe("bitget", "BTCUSDT");
    assert!(Pair::build("BTC-USD", vec![twin()?, twin()?]).is_err());
    Ok(())
}

#[test]
fn book_reports_the_latest_snapshot_and_turns_stale_on_age_or_gap() {
    let fixture = Fixture::new();
    let path = "BTC-USD/venues/coinbase/book";
    assert_eq!(fixture.ok(path, "", NOW)["status"], "missing");

    fixture.put(
        "coinbase",
        "BTC-USD",
        &[
            book(NOW - 20 * S, ("99", "1"), ("102", "1")),
            book(NOW - 10 * S, ("100", "3"), ("101", "1")),
        ],
    );
    let view = fixture.ok(path, "", NOW);
    assert_eq!(view["status"], "ok");
    assert_eq!(view["mid"], "100.500000000");
    assert_eq!(view["imbalance"], "0.500000");
    assert_eq!(view["source_time_ms"], NOW - 10 * S - 10);
    assert_eq!(view["time_basis"], "venue");
    assert_eq!(view["received_at_ms"], NOW - 10 * S);
    assert_eq!(view["bids"][0]["price"], "100");

    assert_eq!(
        fixture.ok(path, "", NOW - 10 * S + STALE_AFTER + S)["status"],
        "stale"
    );
    fixture.put("coinbase", "BTC-USD", &[gap(NOW - 5 * S)]);
    assert_eq!(fixture.ok(path, "", NOW)["status"], "stale");
    fixture.put(
        "coinbase",
        "BTC-USD",
        &[book(NOW, ("100", "1"), ("101", "1"))],
    );
    assert_eq!(fixture.ok(path, "", NOW)["status"], "ok");
}

#[test]
fn trades_keep_the_newest_prints_and_count_unknown_sides() {
    let fixture = Fixture::new();
    let path = "BTC-USD/venues/hyperliquid/trades";
    assert_eq!(
        fixture.ok(path, "", NOW),
        json!({"status": "missing", "coverage": "recorded_stream", "trades": []})
    );
    let prints = (0..TRADE_ROWS + 2)
        .map(|index| {
            trade(
                NOW - 60 * S + index * 100,
                index + 1,
                Some("buy"),
                "100",
                "0.1",
            )
        })
        .chain([trade(NOW - S, 999, None, "101", "0.2")])
        .collect::<Vec<_>>();
    fixture.put("hyperliquid", "BTC", &prints);
    let view = fixture.ok(path, "", NOW);
    assert_eq!(view["status"], "ok");
    assert_eq!(view["omitted_unknown_side"], 1);
    assert_eq!(view["source_time_ms"], NOW - S - 5);
    let rows = view["trades"].as_array().unwrap();
    assert_eq!(rows.len() as i64, TRADE_ROWS - 1);
    assert!(rows.iter().all(|row| row["side"] == "buy"));
    assert_eq!(rows.last().unwrap()["id"], (TRADE_ROWS + 2).to_string());

    fixture.put("hyperliquid", "BTC", &[gap(NOW)]);
    assert_eq!(fixture.ok(path, "", NOW)["status"], "stale");
}

#[test]
fn candles_aggregate_only_buckets_the_stream_fully_covered() {
    let fixture = Fixture::new();
    let minute = 60 * S;
    fixture.put(
        "coinbase",
        "BTC-USD",
        &[
            book(NOW - 20 * minute, ("99", "1"), ("100", "1")),
            trade(NOW - 14 * minute, 1, Some("buy"), "100", "1"),
            trade(NOW - 12 * minute, 2, Some("sell"), "110", "2"),
            trade(NOW - 11 * minute, 3, None, "90", "1"),
            book(NOW - 8 * minute, ("99", "1"), ("100", "1")),
            book(NOW - 4 * minute, ("99", "1"), ("100", "1")),
            gap(NOW - 3 * minute),
            trade(NOW - 2 * minute, 4, Some("buy"), "120", "1"),
            book(NOW + 30 * S, ("99", "1"), ("100", "1")),
        ],
    );
    let view = fixture.ok(
        "BTC-USD/venues/coinbase/candles",
        "interval=5m",
        NOW + minute,
    );
    let rows = view["candles"].as_array().unwrap();
    assert_eq!(rows.len(), 287);
    let bucket = |start: i64| {
        rows.iter()
            .find(|row| row["start_ms"] == start)
            .unwrap()
            .clone()
    };
    assert_eq!(
        bucket(NOW - 15 * minute),
        json!({"start_ms": NOW - 15 * minute, "end_ms": NOW - 10 * minute,
            "source_time_ms": NOW - 11 * minute - 5, "open": "100", "high": "110",
            "low": "90", "close": "90", "volume": "4", "status": "ok"})
    );
    assert_eq!(bucket(NOW - 10 * minute)["reason"], "no_trades");
    assert_eq!(bucket(NOW - 20 * minute)["reason"], "no_trades");
    assert_eq!(bucket(NOW - 25 * minute)["reason"], "incomplete_coverage");
    assert_eq!(bucket(NOW - 5 * minute)["reason"], "incomplete_coverage");
    assert_eq!(view["status"], "ok");
    assert_eq!(view["source_time_ms"], NOW - 11 * minute - 5);

    let wide = fixture.ok(
        "BTC-USD/venues/coinbase/candles",
        "interval=15m",
        NOW + minute,
    );
    assert_eq!(wide["status"], "missing");
    assert!(
        wide["candles"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["status"] == "missing")
    );
}

#[test]
fn stats_report_recorded_context_and_never_invent_the_rest() {
    use glitch_feeds::instrument_catalog::{AdmissionError, Catalog, Operation, Product};

    let fixture = Fixture::new();
    fixture.put(
        "hyperliquid",
        "BTC",
        &[json!({"received_ms": NOW - S,
        "event": {"kind": "context", "mark": "100.5", "funding": "0.0000125"}})],
    );
    let view = fixture.ok("BTC-USD/venues/hyperliquid/stats", "", NOW);
    assert_eq!(
        view["mark"],
        json!({"status": "ok", "value": "100.5", "unit": "USD",
            "source_time_ms": NOW - S, "time_basis": "receipt"})
    );
    assert_eq!(view["funding"]["value"], "0.0000125");
    assert_eq!(view["funding"]["unit"], "fraction_per_hour");
    for field in ["oracle", "open_interest", "funding_countdown"] {
        assert_eq!(view[field]["status"], "not_supported");
    }
    assert_eq!(view["volume_24h"]["status"], "missing");

    assert_eq!(
        fixture.ok(
            "BTC-USD/venues/hyperliquid/stats",
            "",
            NOW + STALE_AFTER + S
        )["mark"]["status"],
        "stale"
    );
    assert_eq!(
        fixture.ok("ETH-USD/venues/hyperliquid/stats", "", NOW)["mark"]["status"],
        "missing"
    );
    let spot = fixture.ok("BTC-USD/venues/coinbase/stats", "", NOW);
    assert_eq!(spot["mark"]["status"], "not_supported");
    assert_eq!(spot["funding"]["status"], "not_supported");

    let catalog = Catalog::discover(&[&fixture.markets]).unwrap();
    for (base, quote, product, supports_funding) in [
        ("BTC", "USD", Product::Perpetual {}, true),
        ("ETH", "USD", Product::Perpetual {}, true),
        ("BTC", "USD", Product::Spot {}, false),
        ("BTC", "USDT", Product::Perpetual {}, false),
    ] {
        let rows = catalog
            .instruments()
            .filter(|row| row.base == base && row.quote == quote && row.id.product == product)
            .collect::<Vec<_>>();
        assert!(!rows.is_empty(), "{base}/{quote} {product:?}");
        for instrument in rows {
            assert_eq!(
                catalog.revalidate(catalog.revision(), &instrument.id, &[Operation::Funding]),
                if supports_funding {
                    Ok(())
                } else {
                    Err(AdmissionError::Unsupported(Operation::Funding))
                },
                "{base}/{quote} {product:?}"
            );
        }
    }
}

#[test]
fn quotes_and_depth_compare_latest_books_against_the_usd_spot_reference() {
    let fixture = Fixture::new();
    fixture.put(
        "coinbase",
        "BTC-USD",
        &[book(NOW - 10 * S, ("100", "1"), ("101", "1"))],
    );
    fixture.put(
        "hyperliquid",
        "BTC",
        &[book(NOW - 10 * S, ("100.5", "1"), ("100.7", "1"))],
    );
    let quotes = fixture.ok("BTC-USD/quotes", "size=0.5&window=5m", NOW);
    assert_eq!(quotes["status"], "ok");
    assert_eq!(quotes["reference_mid"]["venue"], "coinbase");
    assert_eq!(quotes["reference_mid"]["price"], "100.500000000");
    let venue = |id: &str| {
        quotes["venues"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["venue"] == id)
            .unwrap()
            .clone()
    };
    let hyperliquid = venue("hyperliquid");
    assert_eq!(hyperliquid["fee"]["kind"], "excluded");
    let points = hyperliquid["points"].as_array().unwrap();
    assert_eq!(points.len(), 5);
    assert_eq!(points[0]["bid"]["status"], "missing");
    assert_eq!(points[4]["ask"]["price"], "100.70000000");
    assert_eq!(points[4]["ask"]["gross_price"], "100.70000000");
    assert_eq!(venue("binance-usdc")["status"], "missing");
    let ranked = quotes["ranking"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["venue"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ranked, ["hyperliquid", "coinbase"]);

    let thin = fixture.ok("BTC-USD/quotes", "size=2&window=5m", NOW);
    assert_eq!(thin["ranking"], json!([]));
    assert_eq!(
        thin["venues"][4]["points"][4]["ask"],
        json!({"status": "insufficient_depth", "available_size": "1"})
    );

    let depth = fixture.ok("BTC-USD/depth", "", NOW);
    assert_eq!(depth["reference_mid"]["venue"], "coinbase");
    let hyperliquid = depth["venues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["venue"] == "hyperliquid")
        .unwrap();
    assert_eq!(hyperliquid["status"], "ok");
    assert_eq!(hyperliquid["bids"][0]["offset_bps"], "0.000000");
    assert_eq!(depth["venues"][0]["status"], "missing");

    fixture.put("coinbase", "BTC-USD", &[gap(NOW - 5 * S)]);
    let broken = fixture.ok("BTC-USD/quotes", "size=0.5&window=5m", NOW);
    assert_eq!(broken["reference_mid"]["status"], "stale");
    assert_eq!(broken["ranking"], json!([]));
    assert_eq!(
        fixture.ok("BTC-USD/depth", "", NOW)["venues"][4]["status"],
        "stale"
    );

    let empty = fixture.ok("ETH-USD/quotes", "size=1&window=5m", NOW);
    assert_eq!(empty["status"], "missing");
    assert_eq!(
        empty["reference_mid"],
        json!({"venue": "coinbase", "status": "missing"})
    );
    assert_eq!(fixture.ok("ETH-USD/depth", "", NOW)["status"], "missing");
}

#[test]
fn rejects_unknown_routes_and_malformed_queries() {
    let fixture = Fixture::new();
    assert!(
        fixture
            .markets
            .route("/api/markets/DOGE-USD/depth", "", NOW)
            .unwrap()
            .is_none()
    );
    for (path, query, code) in [
        ("BTC-USD/venues/kraken/book", "", 404),
        ("BTC-USD/venues/binance/book", "", 404),
        ("BTC-USD/venues/coinbase/orders", "", 404),
        ("BTC-USD/venues/coinbase", "", 404),
        ("BTC-USD/extra", "", 404),
        ("BTC-USD/venues/coinbase/book", "depth=5", 400),
        ("BTC-USD/venues/coinbase/trades", "window=5m", 400),
        ("BTC-USD/venues/coinbase/stats", "x=1", 400),
        ("BTC-USD/venues/coinbase/candles", "", 400),
        ("BTC-USD/venues/coinbase/candles", "interval=2h", 400),
        ("BTC-USD/depth", "x=1", 400),
        ("BTC-USD/quotes", "size=0&window=5m", 400),
        ("BTC-USD/quotes", "size=-1&window=5m", 400),
        ("BTC-USD/quotes", "size=1&window=7m", 400),
        ("BTC-USD/quotes", "size=1", 400),
        ("BTC-USD/quotes", "size=1&window=5m&size=2", 400),
    ] {
        assert_eq!(fixture.get(path, query, NOW).0, code, "{path}?{query}");
    }
}

#[test]
fn recorded_catalog_preserves_native_units_and_does_not_enable_orders() {
    use glitch_feeds::instrument_catalog::{AdmissionError, Catalog, Operation, Product};

    let fixture = Fixture::new();
    let catalog = Catalog::discover(&[&fixture.markets]).unwrap();
    let rows = catalog
        .instruments()
        .filter(|row| row.base == "BTC")
        .collect::<Vec<_>>();
    let quotes = rows
        .iter()
        .map(|row| row.quote.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(quotes, BTreeSet::from(["USD", "USDC", "USDT"]));
    assert!(
        rows.iter()
            .any(|row| matches!(row.id.product, Product::Spot {}))
    );
    let perpetual = rows
        .iter()
        .find(|row| matches!(row.id.product, Product::Perpetual {}))
        .unwrap();
    assert_eq!(
        catalog.revalidate(catalog.revision(), &perpetual.id, &[Operation::Depth]),
        Ok(())
    );
    assert_eq!(
        catalog.revalidate(
            catalog.revision(),
            &perpetual.id,
            &[Operation::AccountReads]
        ),
        Err(AdmissionError::Unsupported(Operation::AccountReads))
    );
}

#[test]
fn adding_spot_alias_preserves_recorded_venue_ids() {
    let pair = Pair::build(
        "SOL-USD",
        ["SOLUSDC", "SOLUSDT", "SOLUSDT-SPOT"]
            .into_iter()
            .map(|symbol| describe("binance", symbol).unwrap())
            .collect(),
    )
    .unwrap();
    assert_eq!(
        pair.venues
            .iter()
            .map(|v| v.id.as_str())
            .collect::<Vec<_>>(),
        ["binance-usdc", "binance-usdt", "binance-usdt-spot"]
    );
}
