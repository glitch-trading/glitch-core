#![allow(clippy::unwrap_used, reason = "synthetic fixtures")]

use glitch_exec_hl::{Fill, FillWatch, FillWatchError, parse_fills};
use glitch_journal::{Binding, Error, Intent, Journal, Market, Side};
use glitch_num::Dec;
use tempfile::{TempDir, tempdir};

const ACCOUNT: &str = "0x0000000000000000000000000000000000000001";
const START_MS: i64 = 1_000;

fn journal(dir: &TempDir) -> Journal {
    let binding = Binding::new(Market::Hyperliquid, "testnet", ACCOUNT).unwrap();
    Journal::open(&dir.path().join("journal.db"), &binding).unwrap()
}

fn fill(tid: u64, size: &str, time: i64) -> String {
    format!(
        r#"{{"coin":"BTC","px":"40000.0","sz":"{size}","side":"B","time":{time},"startPosition":"0","dir":"Open Long","closedPnl":"0","hash":"0x00","oid":7,"crossed":true,"fee":"0.1","tid":{tid},"feeToken":"USDC"}}"#
    )
}

fn fills(items: &[String]) -> Vec<Fill> {
    parse_fills(format!("[{}]", items.join(",")).as_bytes()).unwrap()
}

fn intent() -> Intent {
    let dec = |text| Dec::parse(text).unwrap();
    Intent::new(
        "client-1",
        "BTC",
        Side::Buy,
        dec("40000"),
        dec("0.01"),
        false,
    )
    .unwrap()
}

#[test]
fn snapshot_fill_missing_from_stream_halts_the_account() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = FillWatch::new(START_MS);
    for streamed in fills(&[fill(1, "0.01", 1_500)]) {
        watch.record(&mut journal, streamed).unwrap();
    }

    let snapshot = fills(&[fill(1, "0.01", 1_500), fill(2, "0.02", 1_600)]);
    assert!(matches!(
        watch.check_snapshot(&mut journal, &snapshot),
        Err(FillWatchError::Mismatch)
    ));
    assert_eq!(
        journal.halt_reason().unwrap().as_deref(),
        Some("venue fill is missing from the account stream")
    );
    assert!(matches!(
        journal.record_intent(&intent()),
        Err(Error::Halted)
    ));
    assert!(matches!(
        watch.check_snapshot(&mut journal, &snapshot),
        Err(FillWatchError::Journal(Error::Halted))
    ));
}

#[test]
fn matching_snapshot_and_lagging_snapshot_keep_running() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = FillWatch::new(START_MS);
    for streamed in fills(&[fill(1, "0.01", 1_500), fill(2, "0.02", 1_600)]) {
        watch.record(&mut journal, streamed).unwrap();
    }
    for streamed in fills(&[fill(1, "0.010", 1_500)]) {
        watch.record(&mut journal, streamed).unwrap();
    }
    let snapshot = fills(&[fill(0, "0.05", 900), fill(1, "0.01", 1_500)]);
    watch.check_snapshot(&mut journal, &snapshot).unwrap();
    assert_eq!(journal.halt_reason().unwrap(), None);
    drop(journal.record_intent(&intent()).unwrap());
}

#[test]
fn differing_fill_details_halt_the_account() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = FillWatch::new(START_MS);
    for streamed in fills(&[fill(1, "0.01", 1_500)]) {
        watch.record(&mut journal, streamed).unwrap();
    }
    assert!(matches!(
        watch.check_snapshot(&mut journal, &fills(&[fill(1, "0.02", 1_500)])),
        Err(FillWatchError::Mismatch)
    ));
    assert_eq!(
        journal.halt_reason().unwrap().as_deref(),
        Some("venue fill differs from the account stream")
    );

    let dir = tempdir().unwrap();
    let mut journal = self::journal(&dir);
    let mut watch = FillWatch::new(START_MS);
    let mut repeated = fills(&[fill(1, "0.01", 1_500), fill(1, "0.01", 1_501)]).into_iter();
    watch
        .record(&mut journal, repeated.next().unwrap())
        .unwrap();
    assert!(matches!(
        watch.record(&mut journal, repeated.next().unwrap()),
        Err(FillWatchError::Mismatch)
    ));
    assert!(journal.halt_reason().unwrap().is_some());
}

#[test]
fn halt_survives_restart() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let watch = FillWatch::new(START_MS);
    assert!(
        watch
            .check_snapshot(&mut journal, &fills(&[fill(3, "0.01", 2_000)]))
            .is_err()
    );
    drop(journal);
    let mut journal = self::journal(&dir);
    assert!(journal.halt_reason().unwrap().is_some());
    assert!(matches!(
        journal.record_intent(&intent()),
        Err(Error::Halted)
    ));
}

#[test]
fn malformed_fill_lists_are_rejected() {
    for body in [
        "{}".to_owned(),
        format!("[{}]", fill(1, "0", 1_500)),
        format!("[{}]", fill(1, "-0.01", 1_500)),
        format!("[{}]", fill(1, "abc", 1_500)),
        format!("[{}]", fill(1, "0.01", -1)),
        format!(
            "[{}]",
            fill(1, "0.01", 1_500).replace(r#""side":"B""#, r#""side":"X""#)
        ),
        format!(
            "[{}]",
            fill(1, "0.01", 1_500).replace(r#""coin":"BTC""#, r#""coin":"""#)
        ),
        format!(
            "[{}]",
            fill(1, "0.01", 1_500).replace(r#""tid":1"#, r#""tid":"1""#)
        ),
        r#"[{"coin":"BTC","px":"1","sz":"1","side":"B","time":1,"oid":1}]"#.to_owned(),
    ] {
        assert!(
            matches!(parse_fills(body.as_bytes()), Err(FillWatchError::Malformed)),
            "{body}"
        );
    }
}
