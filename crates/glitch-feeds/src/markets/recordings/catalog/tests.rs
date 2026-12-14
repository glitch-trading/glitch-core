#![allow(clippy::indexing_slicing, clippy::unwrap_used)]
use super::super::Record;
use super::*;

fn observe(health: &mut Health, event: Value) -> Result<()> {
    let record: Record =
        serde_json::from_value(json!({"received_ms":1000,"venue_ms":999,"event":event}))?;
    health.observe(&record, 20, Some(9), None)
}

#[test]
fn conformance() {
    let mut sources = Sources::load(None).unwrap();
    for (venue, symbol) in [
        ("hyperliquid", "BTC"),
        ("coinbase", "BTC-USD"),
        ("binance", "BTCUSDC"),
        ("bitget", "BTCUSDT"),
    ] {
        sources.venues.get_mut(venue).unwrap().real = true;
        let mut health = Health {
            state: "live",
            ..Default::default()
        };
        let valid = json!({"kind":"book","bids":[{"price":"9","size":"2"}],"asks":[{"price":"10","size":"1"},{"price":"11","size":"1"}]});
        for (field, value) in [("price", "8"), ("price", "bad"), ("size", "0")] {
            let mut bad = valid.clone();
            bad["asks"][0][field] = json!(value);
            assert!(observe(&mut health, bad).is_err());
        }
        observe(&mut health, valid.clone()).unwrap();
        let (row, latest) = discover(&sources, venue, symbol, true, Some(&health), 1000).unwrap();
        assert!(
            row.operations.contains(&Operation::Quotes)
                && !row.operations.contains(&Operation::PaperModeling)
        );
        assert_eq!(latest["book"]["sequence"], "9");
        let quote = at_size(&latest, recording_price("2").unwrap(), 1000).unwrap();
        assert_eq!(quote["buy"]["price"], "10.50000000");
        assert_eq!(quote["sell"]["price"], "9.00000000");
        assert_eq!(
            discover(&sources, venue, symbol, true, Some(&health), 46000)
                .unwrap()
                .0
                .source_state,
            Some("stale")
        );
        health.state = "reconnecting";
        assert!(
            !discover(&sources, venue, symbol, true, Some(&health), 1000)
                .unwrap()
                .0
                .operations
                .contains(&Operation::Depth)
        );
        health.latest.clear();
        health.state = "live";
        observe(
            &mut health,
            json!({"kind":"context","mark":"10","funding":"0"}),
        )
        .unwrap();
        assert!(
            !discover(&sources, venue, symbol, true, Some(&health), 1000)
                .unwrap()
                .0
                .operations
                .contains(&Operation::Quotes)
        );
        observe(&mut health, valid).unwrap();
        let (row, _) = discover(&sources, venue, symbol, true, Some(&health), 1000).unwrap();
        assert_eq!(
            row.operations.contains(&Operation::Funding),
            venue == "hyperliquid"
        );
        sources.streams.set(venue, symbol, health.clone());
        let page = route(&sources, &format!("venue={venue}&base=BTC"), 1000)
            .unwrap()
            .1;
        let id = page["instruments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == json!(row.id))
            .unwrap()["canonical_id"]
            .as_str()
            .unwrap();
        let revision = page["revision"].as_str().unwrap();
        assert_eq!(
            route(&sources, &format!("id={id}&revision={revision}"), 46000)
                .unwrap()
                .0,
            409
        );
        assert_eq!(
            route(&sources, &format!("id={id}&size=1"), 46000)
                .unwrap()
                .0,
            409
        );
        let response = route(&sources, &format!("id={id}&size=2"), 1000).unwrap().1;
        assert_eq!(response["quote_at_size"], quote);
        assert_eq!(quote["source_time_ms"], 999);
        assert_eq!(quote["age_ms"], 1);
        assert_eq!(quote["sequence"], "9");
        let book: Record = serde_json::from_value(json!({
            "received_ms":1010,"venue_ms":1009,
            "event":{"kind":"book","bids":[{"price":"9","size":"2"}],"asks":[{"price":"12","size":"2"}]}
        })).unwrap();
        let mut changed = health.clone();
        changed.observe(&book, 20, Some(10), None).unwrap();
        sources.streams.set(venue, symbol, changed);
        let (status, next) = route(
            &sources,
            &format!("id={id}&size=2&revision={revision}"),
            1020,
        )
        .unwrap();
        assert_eq!(status, 200, "{venue} {next}");
        assert_eq!(next["revision"], revision);
        let next = &next["quote_at_size"];
        assert_eq!(next["buy"]["price"], "12.00000000");
        assert_eq!(next["source_time_ms"], 1009);
        assert_eq!(next["age_ms"], 11);
        assert_eq!(next["sequence"], "10");
        sources.streams.set(venue, symbol, health);
    }
    sources.streams.set(
        "binance",
        "BTCUSDC",
        Health {
            state: "blocked",
            blocked_reason: Some("http_429"),
            ..Default::default()
        },
    );
    let response = route(&sources, "base=BTC", 1000).unwrap().1;
    let items = response["instruments"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|r| r["source_state"] == "http_429" && r["operations"] == json!(["discovery"]))
    );
    assert!(items.iter().any(|r| {
        r["id"]["venue"] == "coinbase"
            && r["operations"]
                .as_array()
                .unwrap()
                .contains(&json!("quotes"))
    }));
}

#[test]
fn strict_pages() {
    let sources = Sources::load(None).unwrap();
    let page = |q| route(&sources, q, 1000).unwrap();
    for query in [
        "limit=0",
        "limit=101",
        "bad=1",
        "limit=2&limit=3",
        "cursor=bogus",
        "product=other",
        "size=-1",
        "size=1",
        "venue=https://host",
    ] {
        assert_eq!(page(query).0, 400);
    }
    let first = page("base=BTC&limit=1").1;
    let cursor = first["next_cursor"].as_str().unwrap();
    let next = route(&sources, &format!("base=BTC&limit=1&cursor={cursor}"), 1000)
        .unwrap()
        .1;
    assert_ne!(first["instruments"][0]["id"], next["instruments"][0]["id"]);
    assert_eq!(
        route(&sources, &format!("base=ETH&cursor={cursor}"), 1000)
            .unwrap()
            .0,
        400
    );
    let all = page("base=BTC").1;
    for unit in ["USD", "USDT", "USDC"] {
        assert!(
            all["instruments"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["quote"] == unit)
        );
    }
    assert!(!all.to_string().contains("https://"));
}

#[test]
fn pool_is_a_signal_only() {
    let sources = Sources::load(None).unwrap();
    let mut health = Health {
        state: "live",
        ..Default::default()
    };
    observe(&mut health,json!({"kind":"pool","block":10,"block_hash":format!("0x{}","a".repeat(64)),"price":"100","curve":{"kind":"constant_product","base_reserve":"10","quote_reserve":"1000"},"unpriced_swaps":0,"ladder":[{"size":"1","bid":{"status":"ok","price":"90","marginal":"85"},"ask":{"status":"ok","price":"110","marginal":"115"}}]})).unwrap();
    let (row, latest) = discover(
        &sources,
        "ethereum",
        "uniswap-v2",
        true,
        Some(&health),
        1000,
    )
    .unwrap();
    assert!(
        row.operations.contains(&Operation::Quotes)
            && !row.operations.contains(&Operation::Depth)
            && !row.operations.contains(&Operation::MarketOrder)
            && !row.operations.contains(&Operation::PaperModeling)
    );
    assert_eq!(row.trading_state, TradingState::Disabled);
    assert_eq!(row.pool.unwrap().base_decimals, 18);
    assert_eq!(
        at_size(&latest, recording_price("1").unwrap(), 1000).unwrap()["buy"]["impact_bps"],
        "1000.000000"
    );
}

#[test]
fn binance_spot_and_perpetual_share_only_the_native_symbol() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("sources.toml");
    let template = include_str!("../../../../../../config/live-sources.toml");
    let config = template.replace("\"SOLUSDT\"]", "\"SOLUSDT\",\"SOLUSDT-SPOT\"]");
    std::fs::write(&path, &config).unwrap();
    let sources = Sources::load(Some(&path)).unwrap();
    let page = route(&sources, "base=SOL&quote=USDT&venue=binance", 1000)
        .unwrap()
        .1;
    let rows = page["instruments"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0]["id"], rows[1]["id"]);
    for row in rows {
        assert_eq!(row["id"]["native_id"], "SOLUSDT");
    }
    assert_ne!(rows[0]["id"]["product"], rows[1]["id"]["product"]);
    assert!(
        super::super::stream::ws_url("binance", "SOLUSDT-SPOT", "wss://example.org")
            .ends_with("solusdt@trade")
    );
    std::fs::write(&path, config.replace("SOLUSDT-SPOT", "OTHER-SPOT")).unwrap();
    assert!(Sources::load(Some(&path)).is_err());
}
