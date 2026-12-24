#![allow(clippy::unwrap_used)]

use std::{collections::BTreeMap, fs, path::Path};

use glitch_exec_hl::baseline::{BaselineStore, Unverified};
use glitch_journal::{Binding as JournalBinding, Journal, Market};
use glitch_num::Dec;
use glitch_risk::account::{
    AccountSnapshot, Binding, ClockEvidence, ClockSample, CrossMargin, Network, Venue,
};
use serde_json::{Value, json};

const MIDNIGHT: i64 = 86_400_000;
const ADDRESS: &str = "0x00000000000000000000000000000000000000ab";

fn snapshot(at: i64, equity: &str) -> AccountSnapshot {
    let clock = ClockSample {
        unix_micros: at * 1000,
        monotonic_micros: 0,
    };
    AccountSnapshot {
        binding: Binding::new(Network::Mainnet, ADDRESS).unwrap(),
        venue: Venue::Default,
        clock: ClockEvidence {
            exchange_ms: at,
            received: clock,
        },
        started: clock,
        equity: Dec::parse(equity).unwrap(),
        withdrawable: Dec::parse(equity).unwrap(),
        positions: BTreeMap::new(),
        orders: Vec::new(),
        marks: BTreeMap::new(),
        margins: BTreeMap::new(),
        cross: CrossMargin {
            account_value: Dec::parse(equity).unwrap(),
            maintenance_used: Dec::parse("0").unwrap(),
        },
        daily_pnl: None,
        opening_equity: None,
    }
}

fn journal(path: &Path) -> Journal {
    Journal::open(
        path,
        &JournalBinding::new(Market::Hyperliquid, "mainnet", ADDRESS).unwrap(),
    )
    .unwrap()
}

fn seed(path: &Path, opening: &str) {
    fs::write(
        path,
        serde_json::to_vec(&json!({
            "network":"mainnet", "account_address":ADDRESS, "day":"1970-01-02",
            "opening_equity":opening, "net_transfers":"0",
            "transfers_through":"1970-01-02T00:00:00+00:00"
        }))
        .unwrap(),
    )
    .unwrap();
}

#[test]
fn first_seen_equity_has_no_daily_pnl_and_only_blocks_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seed.json");
    let store = BaselineStore::new(path);
    let mut account = snapshot(MIDNIGHT, "100");
    let outcome = store
        .apply(&mut account, None, |_, _| unreachable!())
        .unwrap();
    assert_eq!(outcome, Some(Unverified::MissingMidnight));
    assert!(account.daily_pnl.is_none());
    assert_eq!(
        account.daily_baseline_block(false),
        Some("awaiting_daily_baseline")
    );
    assert_eq!(account.daily_baseline_block(true), None);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn restart_and_strategy_switch_share_the_same_pin() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seed.json");
    let journal_path = dir.path().join("orders.db");
    seed(&path, "100");
    use glitch_journal::{Intent, Outcome, Side, State};

    let mut first = snapshot(MIDNIGHT, "103");
    let store = BaselineStore::new(path.clone());
    let mut original_journal = journal(&journal_path);
    let intent = Intent::new(
        "strategy-one-order",
        "BTC",
        Side::Buy,
        Dec::parse("10").unwrap(),
        Dec::parse("1").unwrap(),
        false,
    )
    .unwrap();
    {
        let _permit = original_journal.record_intent(&intent).unwrap();
    }
    original_journal
        .mark(intent.client_id(), Outcome::Rejected)
        .unwrap();
    store
        .apply(
            &mut first,
            Some(&mut original_journal),
            |_, _| unreachable!(),
        )
        .unwrap();
    assert_eq!(first.daily_pnl.unwrap().to_canonical_string(), "3");
    drop(original_journal);

    let mut replacement_journal = journal(&journal_path);
    assert_eq!(
        replacement_journal.state(intent.client_id()).unwrap(),
        State::Rejected
    );
    seed(&path, "100.0");
    let mut second = snapshot(MIDNIGHT + 1, "105");
    store
        .apply(&mut second, Some(&mut replacement_journal), |_, _| {
            Ok(json!([]))
        })
        .unwrap();
    assert!(
        second
            .daily_pnl
            .unwrap()
            .compare(&Dec::parse("5").unwrap())
            .is_eq()
    );
    seed(&path, "101");
    let error = store
        .apply(&mut second, Some(&mut replacement_journal), |_, _| {
            Ok(json!([]))
        })
        .unwrap_err();
    assert!(error.to_string().contains("immutable daily opening"));
    assert!(second.daily_pnl.is_none());
}

#[test]
fn rolls_over_only_after_all_three_empty_histories_and_reuses_archive_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = BaselineStore::new(dir.path().join("seed.json"));
    let journal_path = dir.path().join("orders.db");
    let mut journal = journal(&journal_path);
    store
        .apply(
            &mut snapshot(MIDNIGHT - 5, "100"),
            Some(&mut journal),
            |_, _| unreachable!(),
        )
        .unwrap();
    let requests = std::sync::Mutex::new(Vec::new());
    let mut after = snapshot(MIDNIGHT + 5, "100.0");
    assert_eq!(
        store
            .apply(&mut after, Some(&mut journal), |_, request| {
                requests.lock().unwrap().push(request.clone());
                assert_eq!(request["startTime"], MIDNIGHT - 5);
                assert_eq!(request["endTime"], MIDNIGHT + 5);
                Ok(json!([]))
            })
            .unwrap(),
        None
    );
    let requests: Vec<Value> = requests.into_inner().unwrap();
    assert_eq!(requests.len(), 3);
    for kind in [
        "userNonFundingLedgerUpdates",
        "userFillsByTime",
        "userFunding",
    ] {
        assert!(requests.iter().any(|request| request["type"] == kind));
    }
    let mut later = snapshot(MIDNIGHT + 10, "102");
    assert_eq!(
        store
            .apply(&mut later, None, |_, request| {
                assert_eq!(request["type"], "userNonFundingLedgerUpdates");
                assert_eq!(request["startTime"], MIDNIGHT + 6);
                Ok(json!([]))
            })
            .unwrap(),
        None
    );
    assert_eq!(later.daily_pnl.unwrap().to_canonical_string(), "2.0");
}

#[test]
fn rollover_rejects_activity_and_malformed_history() {
    for (kind, response, reason) in [
        (
            "userNonFundingLedgerUpdates",
            json!([{}]),
            Unverified::UnaccountedLedger,
        ),
        ("userFillsByTime", json!([{}]), Unverified::MissingMidnight),
        (
            "userFunding",
            json!({"data":[]}),
            Unverified::MissingMidnight,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = BaselineStore::new(dir.path().join("seed.json"));
        let mut journal = journal(&dir.path().join("orders.db"));
        store
            .apply(
                &mut snapshot(MIDNIGHT - 5, "100"),
                Some(&mut journal),
                |_, _| unreachable!(),
            )
            .unwrap();
        let mut account = snapshot(MIDNIGHT, "100");
        assert_eq!(
            store
                .apply(&mut account, Some(&mut journal), |_, request| {
                    assert!(
                        request["type"] != "userFillsByTime" || request["aggregateByTime"] == false
                    );
                    Ok(if request["type"] == kind {
                        response.clone()
                    } else {
                        json!([])
                    })
                })
                .unwrap(),
            Some(reason)
        );
        assert!(account.daily_pnl.is_none());
        assert!(!dir.path().join("seed.json.days/1970-01-02.json").exists());
    }
}

#[test]
fn skips_rollover_when_exposed_or_unresolved() {
    use glitch_journal::{Intent, Side, State};

    for unresolved in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = BaselineStore::new(dir.path().join("seed.json"));
        let mut journal = journal(&dir.path().join("orders.db"));
        store
            .apply(
                &mut snapshot(MIDNIGHT - 5, "100"),
                Some(&mut journal),
                |_, _| unreachable!(),
            )
            .unwrap();
        let mut account = snapshot(MIDNIGHT, "100");
        if unresolved {
            let id = "0x00000000000000000000000000000001";
            let intent = Intent::new(
                id,
                "BTC",
                Side::Buy,
                Dec::parse("10").unwrap(),
                Dec::parse("1").unwrap(),
                false,
            )
            .unwrap();
            let _permit = journal.record_intent(&intent).unwrap();
            assert_eq!(journal.state(id).unwrap(), State::Pending);
        } else {
            account
                .positions
                .insert("BTC".into(), Dec::parse("1").unwrap());
        }
        assert_eq!(
            store
                .apply(&mut account, Some(&mut journal), |_, _| unreachable!())
                .unwrap(),
            Some(Unverified::MissingMidnight)
        );
        let checkpoint: Value = serde_json::from_slice(
            &fs::read(dir.path().join("seed.json.days/checkpoint.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            checkpoint.get("at").and_then(Value::as_str),
            Some("1970-01-01T23:59:59.995Z")
        );
    }
}

#[test]
fn transport_failure_preserves_the_midnight_checkpoint_for_retry() {
    let dir = tempfile::tempdir().unwrap();
    let store = BaselineStore::new(dir.path().join("seed.json"));
    let mut journal = journal(&dir.path().join("orders.db"));
    store
        .apply(
            &mut snapshot(MIDNIGHT - 5, "100"),
            Some(&mut journal),
            |_, _| unreachable!(),
        )
        .unwrap();
    let mut account = snapshot(MIDNIGHT, "100");
    assert!(
        store
            .apply(&mut account, Some(&mut journal), |_, _| Err(
                "transport failure".into()
            ))
            .is_err()
    );
    assert_eq!(
        store
            .apply(&mut account, Some(&mut journal), |_, _| Ok(json!([])))
            .unwrap(),
        None
    );
}

#[test]
fn rejects_duplicate_seed_keys_and_symlink_paths() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seed.json");
    let store = BaselineStore::new(path.clone());
    fs::write(&path, r#"{"network":"mainnet","network":"mainnet"}"#).unwrap();
    let mut account = snapshot(MIDNIGHT, "100");
    assert!(
        store
            .apply(&mut account, None, |_, _| unreachable!())
            .unwrap_err()
            .to_string()
            .contains("duplicate field")
    );
    fs::remove_file(&path).unwrap();
    symlink("missing.json", &path).unwrap();
    assert!(
        store
            .apply(&mut account, None, |_, _| unreachable!())
            .is_err()
    );
    let link = dir.path().join("linked-parent");
    symlink(dir.path(), &link).unwrap();
    assert!(
        BaselineStore::new(link.join("none.json"))
            .apply(&mut account, None, |_, _| unreachable!())
            .is_err()
    );
}
