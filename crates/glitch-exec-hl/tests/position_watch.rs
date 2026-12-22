#![allow(clippy::unwrap_used, reason = "synthetic fixtures")]

use glitch_exec_hl::{Fill, FillWatch, FillWatchError, Positions, parse_fills, parse_positions};
use glitch_journal::{Binding, Error, Intent, Journal, Market, Side};
use glitch_num::Dec;
use tempfile::{TempDir, tempdir};

const ACCOUNT: &str = "0x0000000000000000000000000000000000000001";

fn journal(dir: &TempDir) -> Journal {
    let binding = Binding::new(Market::Hyperliquid, "testnet", ACCOUNT).unwrap();
    Journal::open(&dir.path().join("journal.db"), &binding).unwrap()
}

fn fill(tid: u64, side: &str, size: &str, time: i64) -> String {
    format!(
        r#"{{"coin":"BTC","px":"40000.0","sz":"{size}","side":"{side}","time":{time},"oid":7,"tid":{tid},"fee":"0.1"}}"#
    )
}

fn fills(items: &[String]) -> Vec<Fill> {
    parse_fills(format!("[{}]", items.join(",")).as_bytes()).unwrap()
}

fn state(time: i64, btc: Option<&str>) -> String {
    let positions = btc.map_or(String::new(), |szi| {
        format!(
            r#"{{"type":"oneWay","position":{{"coin":"BTC","szi":"{szi}","entryPx":"40000.0","leverage":{{"type":"cross","value":5}}}}}}"#
        )
    });
    format!(
        r#"{{"time":{time},"withdrawable":"100.0","assetPositions":[{positions}],"marginSummary":{{"accountValue":"100.0"}}}}"#
    )
}

fn positions(time: i64, btc: Option<&str>) -> Positions {
    parse_positions(state(time, btc).as_bytes()).unwrap()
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

fn streamed(journal: &mut Journal, baseline: Positions, items: &[String]) -> FillWatch {
    let mut watch = FillWatch::with_baseline(baseline).unwrap();
    for item in fills(items) {
        watch.record(journal, item).unwrap();
    }
    watch
}

#[test]
fn venue_position_differing_from_stream_halts_the_account() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let watch = streamed(
        &mut journal,
        positions(1_000, Some("0.01")),
        &[fill(1, "B", "0.02", 1_500), fill(2, "A", "0.01", 1_600)],
    );
    assert!(matches!(
        watch.check_positions(&mut journal, &positions(2_000, Some("0.03")), 0),
        Err(FillWatchError::Mismatch)
    ));
    assert_eq!(
        journal.halt_reason().unwrap().as_deref(),
        Some("venue position differs from the account stream")
    );
    assert!(matches!(
        journal.record_intent(&intent()),
        Err(Error::Halted)
    ));
    drop(journal);
    let mut journal = self::journal(&dir);
    assert!(matches!(
        journal.record_intent(&intent()),
        Err(Error::Halted)
    ));
}

#[test]
fn closed_or_unknown_positions_halt_the_account() {
    for (baseline, snapshot, items) in [
        (
            Some("0.01"),
            Some("0.01"),
            vec![fill(1, "A", "0.01", 1_500)],
        ),
        (None, Some("0.01"), vec![]),
        (Some("-0.01"), None, vec![]),
    ] {
        let dir = tempdir().unwrap();
        let mut journal = journal(&dir);
        let watch = streamed(&mut journal, positions(1_000, baseline), &items);
        assert!(matches!(
            watch.check_positions(&mut journal, &positions(2_000, snapshot), 0),
            Err(FillWatchError::Mismatch)
        ));
        assert!(journal.halt_reason().unwrap().is_some());
    }
}

#[test]
fn matching_and_lagging_positions_keep_running() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let watch = streamed(
        &mut journal,
        positions(1_000, Some("0.01")),
        &[
            fill(0, "B", "5", 1_000),
            fill(1, "B", "0.02", 1_500),
            fill(2, "A", "0.04", 1_900),
            fill(3, "B", "1", 2_500),
        ],
    );
    for (snapshot, lag) in [
        (positions(2_000, Some("-0.010")), 0),
        (positions(2_000, Some("0.03")), 200),
        (positions(1_950, Some("-0.01")), 0),
    ] {
        watch.check_positions(&mut journal, &snapshot, lag).unwrap();
    }
    watch
        .check_positions(&mut journal, &positions(1_950, Some("0.03")), 100)
        .unwrap();
    assert_eq!(journal.halt_reason().unwrap(), None);
    drop(journal.record_intent(&intent()).unwrap());
}

#[test]
fn lag_window_does_not_cover_older_positions() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let watch = streamed(
        &mut journal,
        positions(1_000, None),
        &[fill(1, "B", "0.02", 1_500), fill(2, "A", "0.04", 1_900)],
    );
    assert!(matches!(
        watch.check_positions(&mut journal, &positions(2_000, Some("0")), 50),
        Err(FillWatchError::Mismatch)
    ));
}

#[test]
fn same_millisecond_fills_count_as_one_boundary() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let watch = streamed(
        &mut journal,
        positions(1_000, None),
        &[fill(1, "B", "0.02", 1_500), fill(2, "A", "0.01", 1_500)],
    );
    assert!(matches!(
        watch.check_positions(&mut journal, &positions(2_000, Some("0.02")), 1_000),
        Err(FillWatchError::Mismatch)
    ));
}

#[test]
fn position_checks_need_a_current_baseline() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    assert!(matches!(
        FillWatch::new(0).check_positions(&mut journal, &positions(2_000, None), 0),
        Err(FillWatchError::NoBaseline)
    ));
    let watch = streamed(&mut journal, positions(1_000, None), &[]);
    assert!(matches!(
        watch.check_positions(&mut journal, &positions(999, None), 0),
        Err(FillWatchError::StaleSnapshot)
    ));
    assert_eq!(journal.halt_reason().unwrap(), None);
}

#[test]
fn malformed_position_snapshots_are_rejected() {
    let duplicate = state(1_000, Some("0.01")).replace(
        r#"}}]"#,
        r#"}},{"type":"oneWay","position":{"coin":"BTC","szi":"0.02"}}]"#,
    );
    for body in [
        "[]".to_owned(),
        state(-1, None),
        state(1_000, Some("abc")),
        state(1_000, Some("0.01")).replace("oneWay", "hedge"),
        state(1_000, Some("0.01")).replace(r#""coin":"BTC""#, r#""coin":"""#),
        state(1_000, Some("0.01")).replace(r#","szi":"0.01""#, ""),
        state(1_000, None).replace(r#""time":1000,"#, ""),
        duplicate,
    ] {
        assert!(
            matches!(
                parse_positions(body.as_bytes()),
                Err(FillWatchError::Malformed)
            ),
            "{body}"
        );
    }
}
