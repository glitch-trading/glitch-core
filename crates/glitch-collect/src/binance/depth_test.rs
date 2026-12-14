#![allow(clippy::unwrap_used)]

use super::*;

const SNAPSHOT: &[u8] =
    br#"{"lastUpdateId":10,"bids":[["98","5"],["99.00","3"]],"asks":[["101","4"],["102","6"]]}"#;
const SPOT_OLD: &[u8] =
    br#"{"e":"depthUpdate","E":1000,"s":"BTCUSDC","U":8,"u":10,"b":[["105","9"]],"a":[]}"#;
const SPOT_DIFF: &[u8] = br#"{"e":"depthUpdate","E":1001,"s":"BTCUSDC","U":11,"u":12,"b":[["99","0"],["98.5","0.123456789012345678"]],"a":[["101","2"]]}"#;
const FUTURES_BRIDGE: &[u8] =
    br#"{"e":"depthUpdate","E":1000,"T":999,"s":"BTCUSDT","U":9,"u":10,"pu":8,"b":[],"a":[]}"#;

#[test]
fn spot_replays_buffer_and_resets_after_gap() {
    let mut book = Depth::new(Market::Spot, "BTCUSDC", 1).unwrap();
    assert_eq!(book.snapshot(SNAPSHOT, SPOT_DIFF), Err(Gap::Sequence));
    book.snapshot(SNAPSHOT, SPOT_OLD).unwrap();
    assert!(book.apply(SPOT_OLD, 2000).unwrap().is_none());
    let top = book.apply(SPOT_DIFF, 2001).unwrap().unwrap();
    assert_eq!(book.sequence(), Some(12));
    assert_eq!((top.venue_ms, top.received_ms), (1001, 2001));
    let (price, size) = top.bids.first().unwrap();
    assert_eq!(price.to_canonical_string(), "98.5");
    assert_eq!(size.to_canonical_string(), "0.123456789012345678");
    assert_eq!(top.asks.first().unwrap().1.to_canonical_string(), "2");
    let gap = br#"{"e":"depthUpdate","E":1002,"s":"BTCUSDC","U":14,"u":15,"b":[],"a":[]}"#;
    assert_eq!(book.apply(gap, 2002).unwrap_err(), Gap::Sequence);
    assert_eq!(book.sequence(), None);
    assert_eq!(book.apply(SPOT_DIFF, 2003).unwrap_err(), Gap::Sequence);
    book.snapshot(SNAPSHOT, SPOT_OLD).unwrap();
    assert!(book.apply(SPOT_DIFF, 2004).unwrap().is_some());
}

#[test]
fn futures_requires_inclusive_bridge_and_previous_id() {
    let mut book = Depth::new(Market::UsdM, "BTCUSDT", 2).unwrap();
    let next = br#"{"e":"depthUpdate","E":1001,"T":1001,"s":"BTCUSDT","U":11,"u":12,"pu":10,"b":[],"a":[]}"#;
    book.snapshot(SNAPSHOT, FUTURES_BRIDGE).unwrap();
    assert_eq!(book.apply(next, 2000).unwrap_err(), Gap::Sequence);
    book.snapshot(SNAPSHOT, FUTURES_BRIDGE).unwrap();
    assert!(book.apply(FUTURES_BRIDGE, 2000).unwrap().is_some());
    assert!(book.apply(next, 2001).unwrap().is_some());
    let gap = br#"{"e":"depthUpdate","E":1002,"s":"BTCUSDT","U":13,"u":14,"pu":11,"b":[],"a":[]}"#;
    assert_eq!(book.apply(gap, 2002).unwrap_err(), Gap::Sequence);
}

#[test]
fn rejects_crosses_bad_input_clock_reversal_and_oversized_messages() {
    let mut book = Depth::new(Market::Spot, "BTCUSDC", 1).unwrap();
    let crossed =
        br#"{"e":"depthUpdate","E":1002,"s":"BTCUSDC","U":13,"u":13,"b":[["101","1"]],"a":[]}"#;
    let wrong_symbol = br#"{"e":"depthUpdate","E":1002,"s":"ETHUSDC","U":13,"u":13,"b":[],"a":[]}"#;
    let float =
        br#"{"e":"depthUpdate","E":1002,"s":"BTCUSDC","U":13,"u":13,"b":[["99",1.5]],"a":[]}"#;
    let reversed = br#"{"e":"depthUpdate","E":1000,"s":"BTCUSDC","U":13,"u":13,"b":[],"a":[]}"#;
    let oversize = vec![b' '; MAX_MESSAGE_BYTES + 1];
    for (payload, error) in [
        (crossed.as_slice(), Gap::Malformed),
        (wrong_symbol.as_slice(), Gap::Malformed),
        (float.as_slice(), Gap::Malformed),
        (reversed.as_slice(), Gap::Clock),
        (oversize.as_slice(), Gap::Overflow),
    ] {
        book.snapshot(SNAPSHOT, SPOT_OLD).unwrap();
        book.apply(SPOT_DIFF, 2001).unwrap();
        assert_eq!(book.apply(payload, 2002).unwrap_err(), error);
        assert!(book.state.is_none());
    }
}

#[test]
fn full_snapshot_cannot_certify_levels_beyond_its_boundary() {
    let mut book = Depth::new(Market::UsdM, "BTCUSDT", 2).unwrap();
    let bids: Vec<_> = (2..=1001)
        .rev()
        .map(|price| [price.to_string(), "1".into()])
        .collect();
    let snapshot =
        serde_json::json!({"lastUpdateId":10,"bids":bids,"asks":[["1002","1"],["1003","1"]]})
            .to_string();
    book.snapshot(snapshot.as_bytes(), FUTURES_BRIDGE).unwrap();
    book.apply(FUTURES_BRIDGE, 2001).unwrap();
    let mut removals: Vec<_> = (3..=1001)
        .map(|price| [price.to_string(), "0".into()])
        .collect();
    removals.push(["1".into(), "1".into()]);
    let delta = serde_json::json!({"e":"depthUpdate","E":1001,"s":"BTCUSDT","U":11,"u":11,"pu":10,"b":removals,"a":[]}).to_string();
    assert_eq!(
        book.apply(delta.as_bytes(), 2002).unwrap_err(),
        Gap::SnapshotBoundary
    );
}
