#![allow(clippy::unwrap_used, reason = "synthetic fixtures")]

use glitch_exec_hl::{
    CHECKED_FILL_CAPACITY, ExchangeTime, Fill, FillWatch, FillWatchError, Recorded, parse_fills,
};
use glitch_journal::{Binding, Error, Intent, Journal, Market, Side};
use glitch_num::Dec;
use tempfile::{TempDir, tempdir};

const ACCOUNT: &str = "0x0000000000000000000000000000000000000001";
const START_MS: i64 = 1_000;
const GRACE_MS: i64 = 5_000;
const LATER_MS: i64 = 10_000;
const MAX_JUMP_MS: i64 = 100_000;

fn journal(dir: &TempDir) -> Journal {
    let binding = Binding::new(Market::Hyperliquid, "testnet", ACCOUNT).unwrap();
    Journal::open(&dir.path().join("journal.db"), &binding).unwrap()
}

fn fill(tid: u64, size: &str, time: i64) -> String {
    fill_with_fee(tid, size, time, "0.1")
}

fn fill_with_fee(tid: u64, size: &str, time: i64, fee: &str) -> String {
    format!(
        r#"{{"coin":"BTC","px":"40000.0","sz":"{size}","side":"B","time":{time},"startPosition":"0","dir":"Open Long","closedPnl":"0","hash":"0x00","oid":7,"crossed":true,"fee":"{fee}","tid":{tid},"feeToken":"USDC"}}"#
    )
}

fn at(ms: i64) -> ExchangeTime {
    ExchangeTime::from_clearinghouse_state(
        format!(r#"{{"assetPositions":[],"time":{ms}}}"#).as_bytes(),
    )
    .unwrap()
}

fn watch(journal: &Journal) -> FillWatch {
    FillWatch::open(journal, START_MS, GRACE_MS, MAX_JUMP_MS).unwrap()
}

fn assert_halted<T>(result: Result<T, FillWatchError>, journal: &Journal, reason: &str) {
    assert!(matches!(result, Err(FillWatchError::Mismatch)));
    assert_eq!(journal.halt_reason().unwrap().as_deref(), Some(reason));
}

fn assert_jump_halted(result: Result<(), FillWatchError>, journal: &Journal, reason: &str) {
    let error = result.unwrap_err();
    assert!(matches!(error, FillWatchError::ClockJump));
    assert!(!error.to_string().contains("disagree"));
    assert_eq!(journal.halt_reason().unwrap().as_deref(), Some(reason));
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
    let mut watch = self::watch(&journal);
    for streamed in fills(&[fill(1, "0.01", 1_500)]) {
        assert_eq!(
            watch.record(&mut journal, streamed).unwrap(),
            Recorded::Pending
        );
    }

    let snapshot = fills(&[fill(1, "0.01", 1_500), fill(2, "0.02", 1_600)]);
    assert!(matches!(
        watch.check_snapshot(&mut journal, &snapshot, at(LATER_MS)),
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
        watch.check_snapshot(&mut journal, &snapshot, at(LATER_MS)),
        Err(FillWatchError::Journal(Error::Halted))
    ));
}

#[test]
fn matching_snapshot_and_lagging_snapshot_keep_running() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = self::watch(&journal);
    for streamed in fills(&[fill(1, "0.01", 1_500), fill(2, "0.02", 4_000)]) {
        assert_eq!(
            watch.record(&mut journal, streamed).unwrap(),
            Recorded::Pending
        );
    }
    for streamed in fills(&[fill(1, "0.010", 1_500)]) {
        assert_eq!(
            watch.record(&mut journal, streamed).unwrap(),
            Recorded::Repeated
        );
    }
    let snapshot = fills(&[fill(0, "0.05", 900), fill(1, "0.01", 1_500)]);
    watch
        .check_snapshot(&mut journal, &snapshot, at(7_000))
        .unwrap();
    assert_eq!(journal.halt_reason().unwrap(), None);
    drop(journal.record_intent(&intent()).unwrap());
}

#[test]
fn differing_fill_details_halt_the_account() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = self::watch(&journal);
    for streamed in fills(&[fill(1, "0.01", 1_500)]) {
        assert_eq!(
            watch.record(&mut journal, streamed).unwrap(),
            Recorded::Pending
        );
    }
    assert!(matches!(
        watch.check_snapshot(
            &mut journal,
            &fills(&[fill(1, "0.02", 1_500)]),
            at(LATER_MS)
        ),
        Err(FillWatchError::Mismatch)
    ));
    assert_eq!(
        journal.halt_reason().unwrap().as_deref(),
        Some("venue fill differs from the account stream")
    );

    let dir = tempdir().unwrap();
    let mut journal = self::journal(&dir);
    let mut watch = self::watch(&journal);
    let mut repeated = fills(&[fill(1, "0.01", 1_500), fill(1, "0.01", 1_501)]).into_iter();
    assert_eq!(
        watch
            .record(&mut journal, repeated.next().unwrap())
            .unwrap(),
        Recorded::Pending
    );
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
    let mut watch = self::watch(&journal);
    assert!(
        watch
            .check_snapshot(
                &mut journal,
                &fills(&[fill(3, "0.01", 2_000)]),
                at(LATER_MS)
            )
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
        format!(
            "[{}]",
            fill(1, "0.01", 1_500).replace(r#""fee":"0.1""#, r#""fee":"x""#)
        ),
        format!(
            "[{}]",
            fill(1, "0.01", 1_500).replace(r#""feeToken":"USDC""#, r#""feeToken":"""#)
        ),
        r#"[{"coin":"BTC","px":"1","sz":"1","side":"B","time":1,"oid":1,"tid":1}]"#.to_owned(),
        r#"[{"coin":"BTC","px":"1","sz":"1","side":"B","time":1,"oid":1}]"#.to_owned(),
    ] {
        assert!(
            matches!(parse_fills(body.as_bytes()), Err(FillWatchError::Malformed)),
            "{body}"
        );
    }
}

#[test]
fn snapshot_fill_halts_only_once_older_than_the_grace_cutoff() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = self::watch(&journal);
    let snapshot = fills(&[fill(1, "0.01", 3_000)]);
    watch
        .check_snapshot(&mut journal, &snapshot, at(7_999))
        .unwrap();
    assert_eq!(journal.halt_reason().unwrap(), None);
    assert_eq!(watch.since_ms(), 2_999);

    assert_halted(
        watch.check_snapshot(&mut journal, &snapshot, at(8_001)),
        &journal,
        "venue fill is missing from the account stream",
    );
}

#[test]
fn stream_fill_unconfirmed_past_the_grace_window_halts() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = self::watch(&journal);
    for streamed in fills(&[fill(1, "0.01", 3_000)]) {
        assert_eq!(
            watch.record(&mut journal, streamed).unwrap(),
            Recorded::Pending
        );
    }
    watch.check_snapshot(&mut journal, &[], at(7_999)).unwrap();
    assert_eq!(journal.halt_reason().unwrap(), None);

    assert_halted(
        watch.check_snapshot(&mut journal, &[], at(8_001)),
        &journal,
        "account stream fill is missing from venue fills",
    );
}

#[test]
fn restart_covers_fills_made_while_the_process_was_down() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = self::watch(&journal);
    for streamed in fills(&[fill(1, "0.01", 1_500)]) {
        assert_eq!(
            watch.record(&mut journal, streamed).unwrap(),
            Recorded::Pending
        );
    }
    watch
        .check_snapshot(
            &mut journal,
            &fills(&[fill(1, "0.01", 1_500)]),
            at(LATER_MS),
        )
        .unwrap();
    assert_eq!(journal.fill_watermark().unwrap(), Some(LATER_MS - GRACE_MS));
    drop(watch);
    drop(journal);
    let downtime = fills(&[fill(1, "0.01", 1_500), fill(2, "0.02", 30_000)]);
    let mut journal = self::journal(&dir);
    let mut watch = FillWatch::open(&journal, 60_000, GRACE_MS, MAX_JUMP_MS).unwrap();
    assert_eq!(watch.since_ms(), LATER_MS - GRACE_MS);
    assert_halted(
        watch.check_snapshot(&mut journal, &downtime, at(60_000)),
        &journal,
        "venue fill is missing from the account stream",
    );
    let dir = tempdir().unwrap();
    let mut journal = self::journal(&dir);
    journal.advance_fill_watermark(LATER_MS - GRACE_MS).unwrap();
    let mut watch = FillWatch::open(&journal, 60_000, GRACE_MS, MAX_JUMP_MS).unwrap();
    let outcomes: Vec<_> = downtime
        .clone()
        .into_iter()
        .map(|replayed| watch.record(&mut journal, replayed).unwrap())
        .collect();
    assert_eq!(outcomes, [Recorded::Unverified, Recorded::Pending]);
    watch
        .check_snapshot(&mut journal, &downtime, at(60_000))
        .unwrap();
    assert_eq!(journal.fill_watermark().unwrap(), Some(55_000));
}

#[test]
fn fee_mismatch_on_an_otherwise_matching_fill_halts() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = self::watch(&journal);
    for streamed in fills(&[fill_with_fee(1, "0.01", 1_500, "0.10")]) {
        assert_eq!(
            watch.record(&mut journal, streamed).unwrap(),
            Recorded::Pending
        );
    }
    watch
        .check_snapshot(
            &mut journal,
            &fills(&[fill_with_fee(1, "0.01", 1_500, "0.1")]),
            at(2_000),
        )
        .unwrap();
    assert_halted(
        watch.check_snapshot(
            &mut journal,
            &fills(&[fill_with_fee(1, "0.01", 1_500, "-0.1")]),
            at(2_000),
        ),
        &journal,
        "venue fill differs from the account stream",
    );

    let dir = tempdir().unwrap();
    let mut journal = self::journal(&dir);
    let mut watch = self::watch(&journal);
    let usdc = fills(&[fill(1, "0.01", 1_500)]);
    let hype = fills(&[fill(1, "0.01", 1_500).replace("USDC", "HYPE")]);
    assert_eq!(
        watch
            .record(&mut journal, usdc.into_iter().next().unwrap())
            .unwrap(),
        Recorded::Pending
    );
    assert_halted(
        watch.check_snapshot(&mut journal, &hype, at(2_000)),
        &journal,
        "venue fill differs from the account stream",
    );
}

#[test]
fn checked_fills_are_pruned_and_the_watermark_only_advances() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = self::watch(&journal);
    for streamed in fills(&[fill(1, "0.01", 1_500), fill(2, "0.01", 9_000)]) {
        assert_eq!(
            watch.record(&mut journal, streamed).unwrap(),
            Recorded::Pending
        );
    }
    let both = fills(&[fill(1, "0.01", 1_500), fill(2, "0.01", 9_000)]);
    watch
        .check_snapshot(&mut journal, &both, at(LATER_MS))
        .unwrap();
    assert_eq!(watch.since_ms(), 5_000);
    watch
        .check_snapshot(&mut journal, &fills(&[fill(2, "0.01", 9_000)]), at(20_000))
        .unwrap();
    assert_eq!(watch.since_ms(), 15_000);
    watch.check_snapshot(&mut journal, &[], at(3_000)).unwrap();
    assert_eq!(journal.fill_watermark().unwrap(), Some(15_000));
    assert!(matches!(
        journal.advance_fill_watermark(14_999),
        Err(Error::InvalidInput)
    ));
    assert!(matches!(
        FillWatch::open(&journal, START_MS, -1, MAX_JUMP_MS),
        Err(FillWatchError::InvalidWindow)
    ));
}

#[test]
fn venue_duplicate_with_different_details_halts() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = self::watch(&journal);
    let snapshot = fills(&[fill(1, "0.01", 9_000), fill(1, "0.02", 9_000)]);
    assert_halted(
        watch.check_snapshot(&mut journal, &snapshot, at(LATER_MS)),
        &journal,
        "venue repeated a fill with different details",
    );
}

fn one(item: String) -> Fill {
    fills(&[item]).into_iter().next().unwrap()
}

#[test]
fn replayed_checked_fill_with_different_details_halts() {
    for changed in [
        fill(1, "0.02", 1_500),
        fill_with_fee(1, "0.01", 1_500, "0.2"),
        fill(1, "0.01", 1_400),
    ] {
        let dir = tempdir().unwrap();
        let mut journal = journal(&dir);
        let mut watch = self::watch(&journal);
        assert_eq!(
            watch
                .record(&mut journal, one(fill(1, "0.01", 1_500)))
                .unwrap(),
            Recorded::Pending
        );
        watch
            .check_snapshot(
                &mut journal,
                &fills(&[fill(1, "0.01", 1_500)]),
                at(LATER_MS),
            )
            .unwrap();
        assert_eq!(
            watch
                .record(&mut journal, one(fill(1, "0.010", 1_500)))
                .unwrap(),
            Recorded::Repeated
        );
        assert_eq!(watch.unverified_replays(), 0);
        assert_halted(
            watch.record(&mut journal, one(changed)),
            &journal,
            "account stream repeated a fill with different details",
        );
    }
}

#[test]
fn replay_older_than_the_retained_digest_is_counted() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    journal.advance_fill_watermark(LATER_MS).unwrap();
    let mut watch = self::watch(&journal);
    assert_eq!(
        watch
            .record(&mut journal, one(fill(1, "0.01", 1_500)))
            .unwrap(),
        Recorded::Unverified
    );
    assert_eq!(watch.unverified_replays(), 1);
    assert_eq!(journal.halt_reason().unwrap(), None);

    let dir = tempdir().unwrap();
    let mut journal = self::journal(&dir);
    let mut watch = self::watch(&journal);
    let streamed: Vec<_> = (0..=CHECKED_FILL_CAPACITY as u64)
        .map(|tid| fill(tid, "0.01", 2_000 + i64::try_from(tid).unwrap()))
        .collect();
    let snapshot = fills(&streamed);
    for fill in snapshot.clone() {
        assert_eq!(watch.record(&mut journal, fill).unwrap(), Recorded::Pending);
    }
    watch
        .check_snapshot(&mut journal, &snapshot, at(100_000))
        .unwrap();
    assert_eq!(
        watch
            .record(&mut journal, one(fill(0, "0.02", 2_000)))
            .unwrap(),
        Recorded::Unverified
    );
    assert_eq!(watch.unverified_replays(), 1);
    assert_eq!(journal.halt_reason().unwrap(), None);
    assert_halted(
        watch.record(&mut journal, one(fill(1, "0.02", 2_001))),
        &journal,
        "account stream repeated a fill with different details",
    );
}

#[test]
fn negative_start_is_rejected() {
    let dir = tempdir().unwrap();
    let journal = journal(&dir);
    assert!(matches!(
        FillWatch::open(&journal, -1, GRACE_MS, MAX_JUMP_MS),
        Err(FillWatchError::InvalidWindow)
    ));
    assert!(matches!(
        FillWatch::open(&journal, START_MS, GRACE_MS, -1),
        Err(FillWatchError::InvalidWindow)
    ));
    assert!(FillWatch::open(&journal, 0, 0, 1).is_ok());
}

#[test]
fn a_zero_jump_bound_is_rejected() {
    let dir = tempdir().unwrap();
    let journal = journal(&dir);
    assert!(matches!(
        FillWatch::open(&journal, START_MS, GRACE_MS, 0),
        Err(FillWatchError::InvalidWindow)
    ));
}

#[test]
fn watermark_rejects_a_negative_value_and_a_halted_journal() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    assert!(matches!(
        journal.advance_fill_watermark(-1),
        Err(Error::InvalidInput)
    ));
    assert_eq!(journal.fill_watermark().unwrap(), None);
    journal.advance_fill_watermark(0).unwrap();

    journal.halt("operator review").unwrap();
    assert!(matches!(
        journal.advance_fill_watermark(LATER_MS),
        Err(Error::Halted)
    ));
    assert_eq!(journal.fill_watermark().unwrap(), Some(0));
}

#[test]
fn replay_after_restart_is_compared_with_the_journal_digest() {
    let dir = tempdir().unwrap();
    {
        let mut journal = journal(&dir);
        let mut watch = self::watch(&journal);
        let streamed: Vec<_> = (0..=CHECKED_FILL_CAPACITY as u64)
            .map(|tid| fill(tid, "0.01", 2_000 + i64::try_from(tid).unwrap()))
            .collect();
        let snapshot = fills(&streamed);
        for fill in snapshot.clone() {
            assert_eq!(watch.record(&mut journal, fill).unwrap(), Recorded::Pending);
        }
        watch
            .check_snapshot(&mut journal, &snapshot, at(100_000))
            .unwrap();
    }

    let mut journal = journal(&dir);
    let mut watch = self::watch(&journal);
    assert_eq!(
        watch
            .record(&mut journal, one(fill(1, "0.010", 2_001)))
            .unwrap(),
        Recorded::Repeated
    );
    assert_eq!(
        watch
            .record(&mut journal, one(fill(0, "0.02", 2_000)))
            .unwrap(),
        Recorded::Unverified
    );
    assert_eq!(watch.unverified_replays(), 1);
    assert_eq!(journal.halt_reason().unwrap(), None);
    assert_halted(
        watch.record(&mut journal, one(fill(2, "0.02", 2_002))),
        &journal,
        "account stream repeated a fill with different details",
    );
}

#[test]
fn corrupt_journal_digest_is_rejected_on_replay() {
    for detail in [
        r#"{"coin":"BTC","side":"X","px":"1","sz":"1","time":1,"fee":"0","fee_token":"USDC"}"#,
        r#"{"coin":"BTC","side":"B","px":"1","sz":"1","time":1,"fee":"0","fee_token":"USDC","extra":1}"#,
        r#"{"coin":"BTC","side":"B","px":"one","sz":"1","time":1,"fee":"0","fee_token":"USDC"}"#,
    ] {
        let dir = tempdir().unwrap();
        let mut journal = journal(&dir);
        journal
            .confirm_fills(
                LATER_MS,
                &[("1:7".into(), detail.into())],
                CHECKED_FILL_CAPACITY,
            )
            .unwrap();
        let mut watch = self::watch(&journal);
        assert!(matches!(
            watch.record(&mut journal, one(fill(1, "0.01", 1_500))),
            Err(FillWatchError::Journal(Error::Format))
        ));
        assert_eq!(watch.unverified_replays(), 0);
    }
}

#[test]
fn exchange_time_is_read_from_the_venue_account_state_only() {
    assert_eq!(at(0).ms(), 0);
    assert_eq!(at(LATER_MS).ms(), LATER_MS);
    assert_eq!(
        ExchangeTime::from_clearinghouse_state(b" \n{\"time\":1}")
            .unwrap()
            .ms(),
        1
    );
    for body in [
        "",
        "[]",
        "{}",
        r#"{"time":null}"#,
        r#"{"time":"10000"}"#,
        r#"{"time":10000.5}"#,
        r#"{"time":-1}"#,
        r#"{"time":10000,"time":20000}"#,
        "[10000]",
        r#"[{"time":10000}]"#,
    ] {
        assert!(
            matches!(
                ExchangeTime::from_clearinghouse_state(body.as_bytes()),
                Err(FillWatchError::MalformedClock)
            ),
            "{body}"
        );
    }
}

#[test]
fn a_venue_time_past_the_allowed_skew_halts_instead_of_skipping_later_fills() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = self::watch(&journal);
    assert_jump_halted(
        watch.check_snapshot(&mut journal, &[], at(LATER_MS * 1_000)),
        &journal,
        "venue time jumped past the allowed skew",
    );
    assert_eq!(journal.fill_watermark().unwrap(), None);
    assert_eq!(watch.since_ms(), START_MS);
    let real = fills(&[fill(1, "0.01", 20_000)]);
    assert!(matches!(
        watch.record(&mut journal, real.first().unwrap().clone()),
        Err(FillWatchError::Journal(Error::Halted))
    ));
    assert!(matches!(
        watch.check_snapshot(&mut journal, &real, at(25_000)),
        Err(FillWatchError::Journal(Error::Halted))
    ));
    assert_eq!(watch.unverified_replays(), 0);
    drop(watch);
    drop(journal);
    let journal = self::journal(&dir);
    assert!(journal.halt_reason().unwrap().is_some());
    assert_eq!(journal.fill_watermark().unwrap(), None);
}

#[test]
fn the_jump_bound_is_measured_from_the_persisted_watermark() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    journal.advance_fill_watermark(LATER_MS).unwrap();
    let mut watch = FillWatch::open(&journal, START_MS, GRACE_MS, MAX_JUMP_MS).unwrap();
    let limit = LATER_MS + MAX_JUMP_MS + GRACE_MS;
    watch.check_snapshot(&mut journal, &[], at(limit)).unwrap();
    assert_eq!(
        journal.fill_watermark().unwrap(),
        Some(LATER_MS + MAX_JUMP_MS)
    );
    assert_jump_halted(
        watch.check_snapshot(&mut journal, &[], at(limit + MAX_JUMP_MS + 1)),
        &journal,
        "venue time jumped past the allowed skew",
    );
    assert_eq!(
        journal.fill_watermark().unwrap(),
        Some(LATER_MS + MAX_JUMP_MS)
    );
}

#[test]
fn a_microsecond_start_halts_at_the_first_check() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let start_us = LATER_MS * 1_000;
    let mut watch = FillWatch::open(&journal, start_us, GRACE_MS, MAX_JUMP_MS).unwrap();
    assert_jump_halted(
        watch.check_snapshot(&mut journal, &[], at(LATER_MS)),
        &journal,
        "fill watermark is ahead of venue time past the allowed skew",
    );
    assert_eq!(journal.fill_watermark().unwrap(), None);
    assert!(matches!(
        watch.record(&mut journal, one(fill(1, "0.01", 20_000))),
        Err(FillWatchError::Journal(Error::Halted))
    ));
    assert_eq!(watch.unverified_replays(), 0);
}

#[test]
fn a_venue_ms_start_within_the_bound_of_venue_time_keeps_running() {
    let start = LATER_MS + MAX_JUMP_MS;
    let (dir, past_dir) = (tempdir().unwrap(), tempdir().unwrap());
    let mut past = journal(&past_dir);
    let mut journal = journal(&dir);
    let mut watch = FillWatch::open(&journal, start, GRACE_MS, MAX_JUMP_MS).unwrap();
    watch
        .check_snapshot(&mut journal, &[], at(LATER_MS))
        .unwrap();
    assert_eq!(journal.halt_reason().unwrap(), None);
    assert_eq!(watch.since_ms(), start);
    let mut watch = FillWatch::open(&past, start + 1, GRACE_MS, MAX_JUMP_MS).unwrap();
    assert_jump_halted(
        watch.check_snapshot(&mut past, &[], at(LATER_MS)),
        &past,
        "fill watermark is ahead of venue time past the allowed skew",
    );
}

#[test]
fn a_start_at_venue_time_runs_when_the_grace_exceeds_the_jump_bound() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let start = 1_766_000_000_000;
    let mut watch = FillWatch::open(&journal, start, 5_000, 1_000).unwrap();
    watch.check_snapshot(&mut journal, &[], at(start)).unwrap();
    assert_eq!(journal.halt_reason().unwrap(), None);
    assert_eq!(watch.since_ms(), start);
}

#[test]
fn a_zero_start_halts_at_the_first_real_venue_time() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    let mut watch = FillWatch::open(&journal, 0, GRACE_MS, MAX_JUMP_MS).unwrap();
    assert_jump_halted(
        watch.check_snapshot(&mut journal, &[], at(1_766_000_000_000)),
        &journal,
        "venue time jumped past the allowed skew",
    );
}

#[test]
fn an_outage_past_the_bound_recovers_only_by_reopening_with_a_larger_bound() {
    let dir = tempdir().unwrap();
    let mut journal = journal(&dir);
    journal.advance_fill_watermark(LATER_MS).unwrap();
    let outage_end = LATER_MS + 2 * MAX_JUMP_MS;
    let downtime = fills(&[fill(1, "0.01", LATER_MS + MAX_JUMP_MS)]);
    let mut watch = FillWatch::open(&journal, START_MS, GRACE_MS, MAX_JUMP_MS).unwrap();
    assert_jump_halted(
        watch.check_snapshot(&mut journal, &downtime, at(outage_end)),
        &journal,
        "venue time jumped past the allowed skew",
    );
    let reason = journal.halt_reason().unwrap().unwrap();
    journal
        .confirm_halt_release(&reason, "operator reviewed the outage")
        .unwrap()
        .release_halt()
        .unwrap();
    assert_jump_halted(
        watch.check_snapshot(&mut journal, &downtime, at(outage_end)),
        &journal,
        "venue time jumped past the allowed skew",
    );
    let reason = journal.halt_reason().unwrap().unwrap();
    journal
        .confirm_halt_release(&reason, "operator reviewed the outage")
        .unwrap()
        .release_halt()
        .unwrap();
    let wider = 3 * MAX_JUMP_MS;
    let mut watch = FillWatch::open(&journal, START_MS, GRACE_MS, wider).unwrap();
    assert_halted(
        watch.check_snapshot(&mut journal, &downtime, at(outage_end)),
        &journal,
        "venue fill is missing from the account stream",
    );
    let reason = journal.halt_reason().unwrap().unwrap();
    journal
        .confirm_halt_release(&reason, "operator reviewed the outage")
        .unwrap()
        .release_halt()
        .unwrap();
    let mut watch = FillWatch::open(&journal, START_MS, GRACE_MS, wider).unwrap();
    for replayed in downtime.clone() {
        assert_eq!(
            watch.record(&mut journal, replayed).unwrap(),
            Recorded::Pending
        );
    }
    watch
        .check_snapshot(&mut journal, &downtime, at(outage_end))
        .unwrap();
    assert_eq!(
        journal.fill_watermark().unwrap(),
        Some(outage_end - GRACE_MS)
    );
}
