#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::unreachable)]

use std::fs;

use num_bigint::BigUint;
use serde_json::json;

use super::*;
use crate::{
    evm_quotes::pools::fixture::{self, Chain as MockChain, V2, V3, hash},
    markets::recordings::pairs::RecordedMarkets,
};

const DEFAULTS: &str = include_str!("../../../../../../config/live-sources.toml");

fn config() -> String {
    format!(
        r#"[recording]
depth = 20
retention_hours = 24
payload_bytes_per_stream = 8388608

[venues.hyperliquid]
real = false
instruments = ["BTC"]

[venues.binance]
real = false
instruments = ["ETHUSDC"]

[venues.coinbase]
real = false
instruments = ["ETH-USD"]

[venues.bitget]
real = false
instruments = ["ETHUSDT"]

[venues.ethereum]
real = true
chain_id = 1
rpc = "https://ethereum-rpc.publicnode.com"

[[venues.ethereum.pools]]
id = "uniswap-v2"
protocol = "uniswap-v2"
address = "{V2}"
pair = "WETH/USDC"

[[venues.ethereum.pools]]
id = "uniswap-v3-5bps"
protocol = "uniswap-v3"
address = "{V3}"
pair = "WETH/USDC"
fee_pips = 500
"#
    )
}

fn load(dir: &Path, text: &str) -> Result<Sources> {
    let path = dir.join("live-sources.toml");
    fs::write(&path, text).unwrap();
    Sources::load(Some(&path))
}

fn new_poller() -> Poller {
    Poller {
        pools: [fixture::v2_pool(), fixture::v3_pool()]
            .into_iter()
            .map(|pool| Tracked {
                pool,
                recorded: None,
                active: true,
            })
            .collect(),
        last: None,
    }
}

fn kinds(batch: &Batch) -> Vec<&'static str> {
    batch.records.iter().map(Record::kind).collect()
}

#[test]
fn pools_become_the_venue_instruments() {
    let dir = tempfile::tempdir().unwrap();
    let sources = load(dir.path(), &config()).unwrap();
    assert_eq!(
        sources.venues[VENUE].instruments,
        ["uniswap-v2", "uniswap-v3-5bps"]
    );
    let defaults = Sources::load(None).unwrap();
    assert!(!defaults.venues[VENUE].real);
    assert_eq!(defaults.venues[VENUE].instruments.len(), 4);
    let without = DEFAULTS.split("\n# Ethereum mainnet").next().unwrap();
    assert!(load(dir.path(), without).unwrap().ethereum.is_some());
}

#[test]
fn configuration_rejections() {
    let dir = tempfile::tempdir().unwrap();
    let base = config();
    for (case, text) in [
        (
            "unknown protocol",
            base.replace("protocol = \"uniswap-v2\"", "protocol = \"curve\""),
        ),
        (
            "another chain",
            base.replace("chain_id = 1", "chain_id = 5"),
        ),
        ("missing chain", base.replace("chain_id = 1\n", "")),
        (
            "unknown pool key",
            base.replace("fee_pips = 500", "fee_pips = 500\ntick_spacing = 10"),
        ),
        (
            "plain http",
            base.replace("https://ethereum", "http://ethereum"),
        ),
        (
            "private host",
            base.replace("ethereum-rpc.publicnode.com", "10.0.0.1"),
        ),
        (
            "rpc elsewhere",
            base.replace(
                "[venues.bitget]\nreal = false",
                "[venues.bitget]\nreal = false\nrpc = \"https://ethereum-rpc.publicnode.com\"",
            ),
        ),
        (
            "instruments",
            base.replace(
                "chain_id = 1\n",
                "chain_id = 1\ninstruments = [\"uniswap-v2\"]\n",
            ),
        ),
        (
            "repeated pool",
            base.replace("id = \"uniswap-v3-5bps\"", "id = \"uniswap-v2\""),
        ),
        (
            "v2 fee",
            base.replace(
                "pair = \"WETH/USDC\"\n\n",
                "pair = \"WETH/USDC\"\nfee_pips = 3000\n\n",
            ),
        ),
    ] {
        assert!(load(dir.path(), &text).is_err(), "{case} was accepted");
    }
}

#[test]
fn parse_errors_never_echo_the_rpc_line() {
    let dir = tempfile::tempdir().unwrap();
    let text = config().replace(
        "rpc = \"https://ethereum-rpc.publicnode.com\"",
        "rpc = \"https://example.com/v2/secret-key\" trailing",
    );
    let error = load(dir.path(), &text).err().unwrap().to_string();
    assert!(!error.contains("secret-key"), "{error}");
}

#[test]
fn a_repeated_or_reorged_head_is_never_recorded_twice() {
    let mut chain = MockChain::linked(100, 101);
    let mut poller = new_poller();
    let first = poller.cycle(&mut |request| chain.rpc(request), 1).unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(kinds(&first[0]), ["book", "pool"]);

    assert!(
        poller
            .cycle(&mut |request| chain.rpc(request), 2)
            .unwrap()
            .is_empty()
    );
    chain.add(101, hash(9_101), hash(100));
    let calls = chain.calls;
    assert!(
        poller
            .cycle(&mut |request| chain.rpc(request), 3)
            .unwrap()
            .is_empty()
    );
    assert_eq!(chain.calls, calls + 1, "only the head number is read");

    let mut restarted = new_poller();
    for tracked in &mut restarted.pools {
        tracked.recorded = Some(101);
    }
    assert!(
        restarted
            .cycle(&mut |request| chain.rpc(request), 4)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn linked_heads_collect_skipped_swaps_and_broken_links_write_a_gap() {
    let mut chain = MockChain::linked(100, 101);
    let mut poller = new_poller();
    poller.cycle(&mut |request| chain.rpc(request), 1).unwrap();

    for number in 102..=103 {
        chain.add(number, hash(number), hash(number - 1));
    }
    chain.tip = 103;
    let sell = [0u128, 10u128.pow(18), 1_445_952_975, 0]
        .map(BigUint::from)
        .to_vec();
    drop(chain.logs.insert((V2.into(), hash(102)), vec![(4, sell)]));
    let batches = poller.cycle(&mut |request| chain.rpc(request), 2).unwrap();
    assert_eq!(kinds(&batches[0]), ["trade", "book", "pool"]);
    let trade = &batches[0].records[0];
    assert_eq!(trade.venue_ms, Some(chain.blocks[&102].2 as i64 * 1000));
    let Event::Trade { id, side, .. } = &trade.event else {
        unreachable!("the first record is the swap")
    };
    assert_eq!(*id, 102 * LOG_SLOTS as i64 + 4);
    assert!(matches!(side, Some(Side::Sell)));

    chain.add(104, hash(104), hash(7_777));
    chain.tip = 104;
    let batches = poller.cycle(&mut |request| chain.rpc(request), 3).unwrap();
    assert_eq!(kinds(&batches[0]), ["gap", "book", "pool"]);

    for number in 105..=110 {
        chain.add(number, hash(number), hash(number - 1));
    }
    chain.tip = 110;
    let batches = poller.cycle(&mut |request| chain.rpc(request), 4).unwrap();
    assert_eq!(kinds(&batches[1]), ["gap", "book", "pool"]);
}

#[test]
fn a_failed_read_keeps_nothing_and_a_foreign_chain_stops() {
    let mut chain = MockChain::linked(100, 101);
    let mut poller = new_poller();
    let mut failing = |request: Value| {
        if request["method"] == "eth_getLogs" {
            return Err(Failure::RateLimited);
        }
        chain.rpc(request)
    };
    assert_eq!(
        poller.cycle(&mut failing, 1).err(),
        Some(Failure::RateLimited)
    );
    assert!(poller.last.is_none() && poller.pools.iter().all(|pool| pool.recorded.is_none()));
    assert_eq!(reason(Failure::RateLimited), "rpc_rate_limited");

    let mut foreign = MockChain::linked(100, 101);
    foreign.chain_id = 5;
    assert_eq!(
        poller.verify(&mut |request| foreign.rpc(request)).err(),
        Some(Failure::InvalidConfiguration)
    );
    let mut forged = MockChain::linked(100, 101);
    forged.factory = "0x0000000000000000000000000000000000000bad";
    assert_eq!(
        poller.verify(&mut |request| forged.rpc(request)).unwrap(),
        [1]
    );
    assert!(!poller.pools[1].active);
}

#[test]
fn recorded_pools_serve_markets_as_amm_venues() {
    use glitch_feeds::instrument_catalog::{AdmissionError, Catalog, Operation};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sources = load(root, &config()).unwrap();
    let mut chain = MockChain::linked(100, 101);
    let mut poller = new_poller();
    let swap = [0u128, 10u128.pow(18), 1_445_952_975, 0]
        .map(BigUint::from)
        .to_vec();
    drop(chain.logs.insert((V2.into(), hash(101)), vec![(2, swap)]));
    let now = chain.blocks[&101].2 as i64 * 1000 + 3_000;
    let batches = poller
        .cycle(&mut |request| chain.rpc(request), now)
        .unwrap();
    let mut writer = Writer {
        root,
        sources: &sources,
        ids: vec!["uniswap-v2".into(), "uniswap-v3-5bps".into()],
        health: vec![Health::default(); 2],
    };
    writer.write(batches, now).unwrap();
    assert_eq!(
        last_pool_block(root, VENUE, "uniswap-v2").unwrap(),
        Some(101)
    );
    let health = sources.health();
    let venue = health
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["venue"] == VENUE)
        .unwrap();
    assert_eq!(venue["state"], "live");
    assert_eq!(venue["latency_ms"], 3_000);

    let markets = RecordedMarkets::new(root, &sources).unwrap().unwrap();
    let get = |path: &str, query: &str| {
        let (status, body) = markets
            .route(&format!("/api/markets/ETH-USD/{path}"), query, now)
            .unwrap()
            .unwrap();
        assert_eq!(status, 200, "{path}: {body}");
        body
    };
    let catalog = markets.catalog();
    let venues = &catalog[0]["venues"];
    assert_eq!(venues[0]["kind"], "amm");
    assert_eq!(venues[0]["name"], "Uniswap v2 0.3%");
    assert_eq!(venues[1]["name"], "Uniswap v3 0.05%");
    assert_eq!(venues[1]["native_quote_currency"], "USDC");

    let ladder = get("venues/uniswap-v2/book", "");
    assert_eq!(ladder["status"], "ok");
    assert_eq!(ladder["block"], "0x65");
    assert_eq!(ladder["curve"], "constant_product");
    assert_eq!(ladder["execution_supported"], false);
    assert_eq!(ladder["pool_identity_pinned"], true);
    assert_eq!(ladder["chain_id"], 1);
    assert_eq!(ladder["base_token"]["decimals"], 18);
    assert_eq!(ladder["quote_token"]["decimals"], 6);
    assert_ne!(ladder["base_token"]["id"], ladder["quote_token"]["id"]);
    assert_eq!(ladder["quotes"][2]["size"], "1");
    assert_eq!(ladder["quotes"][2]["bid"]["price"], "1445.952975");
    assert_eq!(ladder["quotes"][2]["bid"]["direction"], "sell_base");
    assert_eq!(ladder["quotes"][2]["ask"]["direction"], "buy_base");
    let impact = |side: &str| {
        glitch_num::Dec::parse(
            ladder["quotes"][2][side]["price_impact_bps"]
                .as_str()
                .unwrap(),
        )
        .unwrap()
    };
    let zero = glitch_num::Dec::parse("0").unwrap();
    assert!(impact("bid").compare(&zero).is_lt());
    assert!(impact("ask").compare(&zero).is_gt());
    assert_eq!(ladder["fee"]["bps"], "30");

    let catalog = Catalog::discover(&[&markets]).unwrap();
    let pool = catalog
        .instruments()
        .find(|row| row.id.native_id == V2)
        .unwrap();
    assert_eq!(
        catalog.revalidate(catalog.revision(), &pool.id, &[Operation::Quotes]),
        Ok(())
    );
    assert_eq!(
        catalog.revalidate(catalog.revision(), &pool.id, &[Operation::LimitOrder]),
        Err(AdmissionError::Unsupported(Operation::LimitOrder))
    );

    let changed = config().replace(V2, "0x0000000000000000000000000000000000000001");
    let changed_sources = load(root, &changed).unwrap();
    let changed_markets = RecordedMarkets::new(root, &changed_sources)
        .unwrap()
        .unwrap();
    let (_, rejected) = changed_markets
        .route(
            &format!(
                "/api/markets/ETH-USD/venues/{}/book",
                writer.ids.first().unwrap()
            ),
            "",
            now,
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        rejected,
        json!({"status": "missing", "reason": "pool_identity_mismatch", "execution_supported": false})
    );

    let trades = get("venues/uniswap-v2/trades", "");
    assert_eq!(trades["trades"][0]["price"], "1445.952975");
    let stats = get("venues/uniswap-v3-5bps/stats", "");
    assert_eq!(stats["mark"]["value"], "1450.383328036307");

    let quotes = get("quotes", "size=1&window=5m");
    let v2 = quotes["venues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["venue"] == "uniswap-v2")
        .unwrap();
    let last = v2["points"].as_array().unwrap().last().unwrap();
    assert_eq!(last["bid"]["gross_price"], "1445.95297500");
    assert_eq!(last["ask"]["gross_price"], "1455.20749700");

    let depth = get("depth", "");
    let pool = depth["venues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["venue"] == "uniswap-v3-5bps")
        .unwrap();
    assert_eq!(pool["status"], "ok");
    assert_eq!(pool["bids"].as_array().unwrap().len(), 5);
}

#[test]
fn pool_gap_requires_new_observation_and_invalid_batches_never_reach_disk() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sources = load(root, &config()).unwrap();
    let mut chain = MockChain::linked(100, 101);
    let now = now_ms().unwrap();
    for (height, block) in &mut chain.blocks {
        block.2 = now as u64 / 1000 - 3 - (101 - height) * 12;
    }
    let mut batches = |now| {
        new_poller()
            .cycle(&mut |request| chain.rpc(request), now)
            .unwrap()
    };
    let mut writer = Writer {
        root,
        sources: &sources,
        ids: vec!["uniswap-v2".into(), "uniswap-v3-5bps".into()],
        health: vec![Health::default(); 2],
    };
    let mut invalid = batches(now);
    for record in &mut invalid[0].records {
        if let Event::Pool { price, .. } = &mut record.event {
            *price = "0".into();
        }
    }
    assert!(writer.write(invalid, now).is_err());
    assert!(!root.join(super::super::ARCHIVE).exists());
    writer.write(batches(now), now).unwrap();
    let route = |q: &str| super::super::catalog::route(&sources, q, now_ms().unwrap()).unwrap();
    let page = route("venue=ethereum").1;
    let row = page["instruments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["pool"]["pool_id"] == "uniswap-v2")
        .unwrap();
    let id = row["canonical_id"].as_str().unwrap();
    let quote = || route(&format!("id={id}&size=1")).0;
    assert_eq!(quote(), 200);
    writer
        .interrupt(&[true, false], GapReason::Disconnect, Some("disconnect"))
        .unwrap();
    assert!(writer.health[0].latest.is_empty());
    assert_eq!(quote(), 409);
    let now = now_ms().unwrap();
    writer.write(batches(now), now).unwrap();
    assert_eq!(quote(), 200);
}
