#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use serde_json::{Value, json};

use super::*;
use crate::markets::recordings::replay;

const NOW: i64 = 1_767_225_601_000;

fn start() -> Value {
    json!({"kind":"start", "snapshot": r#"{"lastUpdateId":10,"bids":[["9","2"],["8","3"]],"asks":[["11","4"]]}"#})
}

fn depth(payload: &str) -> Value {
    json!({"kind":"depth", "payload":payload})
}

fn trade(payload: &str) -> Value {
    json!({"kind":"trade", "payload":payload})
}

fn run(instrument: &str, observations: Vec<Value>) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    let mut sources = Sources::load(None).unwrap();
    if instrument == "SOLUSDT-SPOT" {
        sources
            .venues
            .get_mut("binance")
            .unwrap()
            .instruments
            .push(instrument.into());
    }
    sources.recording.depth = 1;
    let capture = observations
        .into_iter()
        .map(|observation| json!({"received_ms":NOW,"observation":observation}).to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let count = import(dir.path(), &sources, instrument, NOW, capture.as_bytes()).unwrap();
    let (status, page) = replay(
        dir.path(),
        &sources,
        &format!("binance/{instrument}"),
        "",
        NOW,
    )
    .unwrap();
    assert_eq!(status, 200);
    let events = page["events"].as_array().unwrap().clone();
    assert_eq!(count, events.len());
    events
}

#[test]
fn spot_replays_snapshot_bridge_and_marks_a_sequence_gap_before_resync() {
    let bridge = r#"{"e":"depthUpdate","s":"BTCUSDC","E":1767225600100,"U":10,"u":11,"b":[["9.0","0"]],"a":[]}"#;
    let rows = run(
        "BTCUSDC",
        vec![
            start(),
            depth(
                r#"{"e":"depthUpdate","s":"BTCUSDC","E":1767225600050,"U":9,"u":10,"b":[],"a":[]}"#,
            ),
            depth(bridge),
            trade(
                r#"{"e":"trade","E":1767225600201,"s":"BTCUSDC","t":71,"p":"9.123456789012345678","q":"0.01","T":1767225600200,"m":true}"#,
            ),
            depth(
                r#"{"e":"depthUpdate","s":"BTCUSDC","E":1767225600300,"U":13,"u":14,"b":[],"a":[]}"#,
            ),
            depth(bridge),
            start(),
            depth(bridge),
        ],
    );
    assert_eq!(rows[0]["reason"], "capture_boundary");
    assert_eq!(rows[1]["bids"][0]["price"], "8");
    assert_eq!(rows[1]["received_ms"], NOW);
    assert_eq!(rows[1]["venue_ms"], 1_767_225_600_100_i64);
    assert_eq!(rows[1]["time_basis"], "venue");
    assert_eq!(rows[2]["side"], "sell");
    assert_eq!(rows[2]["price"], "9.123456789012345678");
    assert_eq!(rows[2]["venue_ms"], 1_767_225_600_200_i64);
    assert_eq!(rows[3]["reason"], "sequence");
    assert_eq!(rows[4]["reason"], "sequence");
    assert_eq!(rows[5]["reason"], "capture_boundary");
    assert_eq!(rows[6]["kind"], "book");
}

#[test]
fn usd_m_validates_previous_update_and_preserves_aggregate_taker_side() {
    let rows = run(
        "BTCUSDT",
        vec![
            start(),
            depth(
                r#"{"e":"depthUpdate","s":"BTCUSDT","E":1767225600100,"U":9,"u":10,"pu":8,"b":[],"a":[]}"#,
            ),
            depth(
                r#"{"e":"depthUpdate","s":"BTCUSDT","E":1767225600101,"U":11,"u":13,"pu":10,"b":[["10","1"]],"a":[]}"#,
            ),
            trade(
                r#"{"e":"aggTrade","E":1767225600301,"s":"BTCUSDT","a":23,"p":"10","q":"0.2","f":70,"l":71,"T":1767225600300,"m":false}"#,
            ),
            depth(
                r#"{"e":"depthUpdate","s":"BTCUSDT","E":1767225600400,"U":14,"u":15,"pu":12,"b":[],"a":[]}"#,
            ),
            json!({"kind":"disconnect"}),
            start(),
            trade(
                r#"{"e":"trade","s":"BTCUSDT","t":71,"p":"10","q":"1","T":1767225600500,"m":true}"#,
            ),
        ],
    );
    assert_eq!(rows[2]["bids"][0]["price"], "10");
    assert_eq!(rows[3]["side"], "buy");
    assert_eq!(rows[3]["id"], "23");
    assert_eq!(rows[4]["reason"], "sequence");
    assert_eq!(rows[5]["reason"], "disconnect");
    assert_eq!(rows[7]["reason"], "malformed");
}

#[test]
fn malformed_messages_and_regressing_trades_end_the_segment() {
    let rows = run(
        "SOLUSDC",
        vec![
            start(),
            depth("{"),
            start(),
            trade(
                r#"{"e":"trade","s":"BTCUSDC","t":1,"p":"10","q":"1","T":1767225600200,"m":true}"#,
            ),
            start(),
            trade(
                r#"{"e":"trade","s":"SOLUSDC","t":2,"p":"10","q":"1","T":1767225600200,"m":true}"#,
            ),
            trade(
                r#"{"e":"trade","s":"SOLUSDC","t":3,"p":"10","q":"1","T":1767225600199,"m":true}"#,
            ),
            trade(
                r#"{"e":"trade","s":"SOLUSDC","t":4,"p":"10","q":"1","T":1767225600200,"m":true}"#,
            ),
        ],
    );
    assert_eq!(rows[1]["reason"], "malformed");
    assert_eq!(rows[3]["reason"], "malformed");
    assert_eq!(rows[6]["reason"], "sequence");
    assert_eq!(rows[7]["reason"], "sequence");
}

#[test]
fn rejects_bad_capture_envelopes_without_appending_a_partial_batch() {
    let dir = tempfile::tempdir().unwrap();
    let sources = Sources::load(None).unwrap();
    let start = json!({"received_ms":NOW,"observation":start()});
    let earlier = json!({"received_ms":NOW - 1,"observation":{"kind":"disconnect"}});
    let input = format!("{start}\n{earlier}");
    assert!(import(dir.path(), &sources, "BTCUSDC", NOW, input.as_bytes()).is_err());
    assert!(!dir.path().join(super::super::ARCHIVE).exists());
}

#[test]
fn spot_alias_import_accepts_native_trade() {
    let rows = run(
        "SOLUSDT-SPOT",
        vec![
            start(),
            trade(
                r#"{"e":"trade","s":"SOLUSDT","t":2,"p":"10","q":"1","T":1767225600200,"m":true}"#,
            ),
        ],
    );
    assert_eq!(rows[1]["kind"], "trade");
}
