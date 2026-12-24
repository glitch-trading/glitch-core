#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "synthetic fixtures and simulated interruption"
)]

use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use glitch_exec_hl::{
    BtcPerpMeta, OrderOutcome, ReduceIoc, ReduceIocError, Side, reconcile_reduce_ioc,
    submit_reduce_ioc,
};
use glitch_journal::{Binding, Intent, Journal, Market, Observation, State, VenueStatus};
use glitch_num::{Dec, Price, Qty};
use glitch_risk::account::{
    AccountSnapshot, Binding as AccountBinding, ClockEvidence, ClockSample, CrossMargin, Network,
    Venue,
};

const ACCOUNT: &str = "0x0000000000000000000000000000000000000001";
const ID: &str = "0x00000000000000000000000000000001";
const NEXT: &str = "0x00000000000000000000000000000002";
const FILL: &[u8] = br#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"oid":1,"totalSz":"0.02","avgPx":"40000"}}]}}}"#;

const META: &[u8] = br#"{"universe":[{"name":"SOL","szDecimals":2},{"name":"APT","szDecimals":2},{"name":"ATOM","szDecimals":2},{"name":"BTC","szDecimals":5,"maxLeverage":50}]}"#;

const OUT_OF_PRECISION: &[(&str, &str)] = &[
    ("12345.6", "0.02"),
    ("0.15", "0.02"),
    ("40000.1", "0.02"),
    ("100000.5", "0.02"),
    ("100.001", "0.02"),
    ("40000", "0.000001"),
    ("40000", "0.020001"),
];

struct Fixture {
    dir: PathBuf,
    binding: Binding,
    account: AccountSnapshot,
    meta: BtcPerpMeta,
}

impl Fixture {
    fn new() -> Self {
        static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "glitch-reduce-ioc-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let now = ClockSample {
            unix_micros: 1_000_000,
            monotonic_micros: 1_000_000,
        };
        Self {
            meta: BtcPerpMeta::from_meta(META, Network::Testnet, now).unwrap(),
            dir,
            binding: Binding::new(Market::Hyperliquid, "testnet", ACCOUNT).unwrap(),
            account: AccountSnapshot {
                binding: AccountBinding::new(Network::Testnet, ACCOUNT).unwrap(),
                venue: Venue::Default,
                equity: dec("1000"),
                positions: [("BTC".into(), dec("0.04"))].into(),
                orders: vec![],
                marks: [("BTC".into(), dec("40000"))].into(),
                margins: [].into(),
                cross: CrossMargin {
                    account_value: dec("1000"),
                    maintenance_used: dec("0"),
                },
                daily_pnl: Some(dec("0")),
                started: now,
                clock: ClockEvidence {
                    received: now,
                    exchange_ms: 1000,
                },
                withdrawable: dec("1000"),
                opening_equity: Some(dec("1000")),
            },
        }
    }

    fn journal(&self) -> Journal {
        Journal::open(&self.dir.join("journal.db"), &self.binding).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

fn dec(value: &str) -> Dec {
    Dec::parse(value).unwrap()
}

#[test]
fn rejects_bad_inputs_before_recording_or_dispatching() {
    let fixture = Fixture::new();
    let mut stale = fixture.account.clone();
    stale.clock.received.monotonic_micros = 0;
    stale.clock.received.unix_micros = -6_000_000;
    let mut other = fixture.account.clone();
    other.binding = AccountBinding::new(Network::Mainnet, ACCOUNT).unwrap();
    let mut other_account = fixture.account.clone();
    other_account.binding = AccountBinding::new(
        Network::Testnet,
        "0x0000000000000000000000000000000000000002",
    )
    .unwrap();
    let mut flat = fixture.account.clone();
    flat.positions.clear();
    let mut no_btc = fixture.account.clone();
    no_btc.positions = [("ETH".into(), dec("0.04"))].into();
    let mut xyz = fixture.account.clone();
    xyz.venue = Venue::Xyz;
    let account = &fixture.account;
    for (snapshot, id, side, qty, price) in [
        (account, ID, Side::Buy, "0.02", "40000"),
        (account, ID, Side::Sell, "0.04001", "40000"),
        (account, "invalid", Side::Sell, "0.02", "40000"),
        (&stale, ID, Side::Sell, "0.02", "40000"),
        (&other, ID, Side::Sell, "0.02", "40000"),
        (&other_account, ID, Side::Sell, "0.02", "40000"),
        (&flat, ID, Side::Sell, "0.02", "40000"),
        (&no_btc, ID, Side::Sell, "0.02", "40000"),
        (&xyz, ID, Side::Sell, "0.02", "40000"),
    ]
    .into_iter()
    .chain(
        OUT_OF_PRECISION
            .iter()
            .map(|&(price, qty)| (account, ID, Side::Sell, qty, price)),
    ) {
        let mut journal = fixture.journal();
        let result = submit_reduce_ioc(
            &mut journal,
            snapshot,
            &fixture.meta,
            account.clock.received,
            ReduceIoc {
                client_id: id,
                side,
                quantity: Qty::new(dec(qty)).unwrap(),
                limit: Price::new(dec(price)).unwrap(),
            },
            |_| panic!("invalid exit reached dispatch"),
        );
        assert!(matches!(result, Err(ReduceIocError::Preflight)));
        assert!(matches!(
            journal.state(id),
            Err(glitch_journal::Error::Missing)
        ));
    }
}

#[test]
fn reconciliation_refuses_unsupported_journaled_orders_before_lookup() {
    for (instrument, reduce_only) in [("ETH", true), ("BTC", false)] {
        let fixture = Fixture::new();
        let mut journal = fixture.journal();
        let intent = Intent::new(
            ID,
            instrument,
            glitch_journal::Side::Sell,
            dec("40000"),
            dec("0.02"),
            reduce_only,
        )
        .unwrap();
        let _unsent = journal.record_intent(&intent).unwrap();

        assert!(matches!(
            reconcile_reduce_ioc(&mut journal, ID, |_, _| panic!(
                "unsupported intent reached lookup"
            )),
            Err(ReduceIocError::Preflight)
        ));
        assert_eq!(journal.history(ID).unwrap(), [State::Pending]);
        assert_eq!(journal.unresolved().unwrap(), [ID]);
    }
}

#[test]
fn exact_btc_prices_and_sizes_survive_submission_and_reconciliation() {
    for (price, size, wire_price, wire_size) in [
        ("9999.5", "0.020", "9999.5", "0.02"),
        ("0.5", "0.00001", "0.5", "0.00001"),
        ("40000.0", "0.020", "40000", "0.02"),
        ("123456", "0.02", "123456", "0.02"),
    ] {
        let fixture = Fixture::new();
        let mut journal = fixture.journal();
        let order = ReduceIoc {
            client_id: ID,
            side: Side::Sell,
            quantity: Qty::new(dec(size)).unwrap(),
            limit: Price::new(dec(price)).unwrap(),
        };
        let result = submit_reduce_ioc(
            &mut journal,
            &fixture.account,
            &fixture.meta,
            fixture.account.clock.received,
            order,
            |wire| {
                assert_eq!(wire["p"], wire_price);
                assert_eq!(wire["s"], wire_size);
                None
            },
        );
        assert!(matches!(result, Err(ReduceIocError::Unknown)));
        drop(journal);

        let mut journal = fixture.journal();
        let intent = journal.intent(ID).unwrap();
        reconcile_reduce_ioc(&mut journal, ID, |binding, id| {
            assert_eq!(id, ID);
            Some(Observation::new(
                binding.clone(),
                intent,
                VenueStatus::Canceled,
            ))
        })
        .unwrap();
        assert_eq!(
            journal.state(ID).unwrap(),
            State::Reconciled(VenueStatus::Canceled)
        );
    }
}

#[test]
fn reconciliation_refuses_out_of_precision_intents_before_lookup() {
    for &(price, quantity) in OUT_OF_PRECISION {
        let fixture = Fixture::new();
        let mut journal = fixture.journal();
        let intent = Intent::new(
            ID,
            "BTC",
            glitch_journal::Side::Sell,
            dec(price),
            dec(quantity),
            true,
        )
        .unwrap();
        let _unsent = journal.record_intent(&intent).unwrap();
        drop(journal);

        let mut journal = fixture.journal();
        assert!(matches!(
            reconcile_reduce_ioc(&mut journal, ID, |_, _| panic!(
                "out-of-precision intent reached lookup"
            )),
            Err(ReduceIocError::JournalPrecision)
        ));
        assert_eq!(journal.history(ID).unwrap(), [State::Pending]);
        assert_eq!(journal.unresolved().unwrap(), [ID]);
    }
}

#[test]
fn timeout_survives_restart_and_can_only_be_reconciled_by_client_id() {
    let fixture = Fixture::new();
    let mut journal = fixture.journal();
    let account = &fixture.account;
    let submit = |journal: &mut Journal, id, send: fn(&serde_json::Value) -> Option<Vec<u8>>| {
        submit_reduce_ioc(
            journal,
            account,
            &fixture.meta,
            account.clock.received,
            ReduceIoc {
                client_id: id,
                side: Side::Sell,
                quantity: Qty::new(dec("0.02000")).unwrap(),
                limit: Price::new(dec("40000.0")).unwrap(),
            },
            send,
        )
    };
    assert!(matches!(
        submit(&mut journal, ID, |wire| {
            assert_eq!(
                *wire,
                serde_json::json!({
                    "a": 3, "b": false, "p": "40000", "s": "0.02", "r": true,
                    "t": {"limit": {"tif": "Ioc"}}, "c": ID,
                })
            );
            None
        }),
        Err(ReduceIocError::Unknown)
    ));
    assert_eq!(
        journal.history(ID).unwrap(),
        [State::Pending, State::Unknown]
    );
    drop(journal);

    let mut journal = fixture.journal();
    assert!(matches!(
        submit(&mut journal, ID, |_| panic!(
            "timeout retry reached dispatch"
        )),
        Err(ReduceIocError::Journal(glitch_journal::Error::Duplicate))
    ));
    assert!(matches!(
        submit(&mut journal, NEXT, |_| panic!("unresolved order")),
        Err(ReduceIocError::Journal(glitch_journal::Error::Unresolved))
    ));
    assert!(matches!(
        reconcile_reduce_ioc(&mut journal, ID, |binding, id| {
            assert_eq!(binding, &fixture.binding);
            assert_eq!(id, ID);
            None
        }),
        Err(ReduceIocError::Unknown)
    ));
    assert_eq!(journal.state(ID).unwrap(), State::Unknown);
    let intent = Intent::new(
        ID,
        "BTC",
        glitch_journal::Side::Sell,
        dec("40000"),
        dec("0.02"),
        true,
    )
    .unwrap();
    reconcile_reduce_ioc(&mut journal, ID, |binding, _| {
        Some(Observation::new(
            binding.clone(),
            intent,
            VenueStatus::Canceled,
        ))
    })
    .unwrap();
    assert_eq!(
        journal.state(ID).unwrap(),
        State::Reconciled(VenueStatus::Canceled)
    );
    assert!(matches!(
        submit(&mut journal, ID, |_| panic!("duplicate order")),
        Err(ReduceIocError::Journal(glitch_journal::Error::Duplicate))
    ));
    submit(&mut journal, NEXT, |_| Some(FILL.to_vec())).unwrap();
    assert_eq!(
        journal.history(NEXT).unwrap(),
        [State::Pending, State::Accepted]
    );
}

#[test]
fn timeout_and_late_fill_produce_one_terminal_transition() {
    let fixture = Fixture::new();
    let account = &fixture.account;
    let mut journal = fixture.journal();
    let result = submit_reduce_ioc(
        &mut journal,
        account,
        &fixture.meta,
        account.clock.received,
        ReduceIoc {
            client_id: ID,
            side: Side::Sell,
            quantity: Qty::new(dec("0.02")).unwrap(),
            limit: Price::new(dec("40000")).unwrap(),
        },
        |_| None,
    );
    assert!(matches!(result, Err(ReduceIocError::Unknown)));
    drop(journal);

    let mut journal = fixture.journal();
    reconcile_reduce_ioc(&mut journal, ID, |binding, id| {
        let intent = Intent::new(
            id,
            "BTC",
            glitch_journal::Side::Sell,
            dec("40000"),
            dec("0.02"),
            true,
        )
        .unwrap();
        Some(Observation::new(
            binding.clone(),
            intent,
            VenueStatus::Filled,
        ))
    })
    .unwrap();
    assert!(matches!(
        reconcile_reduce_ioc(&mut journal, ID, |_, _| panic!(
            "terminal order reached lookup"
        )),
        Err(ReduceIocError::Preflight)
    ));
    assert_eq!(
        journal.history(ID).unwrap(),
        [
            State::Pending,
            State::Unknown,
            State::Reconciled(VenueStatus::Filled)
        ]
    );
}

#[test]
fn ioc_partial_reply_reports_only_the_executed_quantity() {
    let fixture = Fixture::new();
    let account = &fixture.account;
    let mut journal = fixture.journal();
    let filled = submit_reduce_ioc(
        &mut journal,
        account,
        &fixture.meta,
        account.clock.received,
        ReduceIoc {
            client_id: ID,
            side: Side::Sell,
            quantity: Qty::new(dec("0.04")).unwrap(),
            limit: Price::new(dec("40000")).unwrap(),
        },
        |_| Some(FILL.to_vec()),
    )
    .unwrap();
    assert!(matches!(
        filled,
        OrderOutcome::Filled { quantity, .. } if quantity.as_dec().compare(&dec("0.02")).is_eq()
    ));
    assert_eq!(
        journal.history(ID).unwrap(),
        [State::Pending, State::Accepted]
    );
    assert_eq!(journal.unresolved().unwrap(), [ID]);
}

#[test]
fn crash_at_dispatch_leaves_a_durable_pending_exit() {
    let fixture = Fixture::new();
    let account = &fixture.account;
    let mut journal = fixture.journal();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        submit_reduce_ioc(
            &mut journal,
            account,
            &fixture.meta,
            account.clock.received,
            ReduceIoc {
                client_id: ID,
                side: Side::Sell,
                quantity: Qty::new(dec("0.04")).unwrap(),
                limit: Price::new(dec("40000")).unwrap(),
            },
            |_| panic!("simulated interruption after intent commit"),
        )
    }));
    assert!(result.is_err());
    drop(journal);

    let mut journal = fixture.journal();
    assert_eq!(journal.history(ID).unwrap(), [State::Pending]);
    let wrong = Intent::new(
        ID,
        "BTC",
        glitch_journal::Side::Sell,
        dec("40000"),
        dec("0.03"),
        true,
    )
    .unwrap();
    assert!(matches!(
        reconcile_reduce_ioc(&mut journal, ID, |binding, _| {
            Some(Observation::new(
                binding.clone(),
                wrong,
                VenueStatus::Filled,
            ))
        }),
        Err(ReduceIocError::Journal(_))
    ));
    assert_eq!(journal.history(ID).unwrap(), [State::Pending]);
    assert!(journal.halt_reason().unwrap().is_some());
}

#[test]
fn short_exit_cannot_flip_and_conditional_ack_remains_unknown() {
    let mut fixture = Fixture::new();
    fixture.account.positions.insert("BTC".into(), dec("-0.02"));
    let account = &fixture.account;
    let mut journal = fixture.journal();
    let mut order = ReduceIoc {
        client_id: ID,
        side: Side::Buy,
        quantity: Qty::new(dec("0.02001")).unwrap(),
        limit: Price::new(dec("40000")).unwrap(),
    };
    assert!(matches!(
        submit_reduce_ioc(
            &mut journal,
            account,
            &fixture.meta,
            account.clock.received,
            order,
            |_| { panic!("oversized short exit reached dispatch") }
        ),
        Err(ReduceIocError::Preflight)
    ));
    order = ReduceIoc {
        client_id: ID,
        side: Side::Buy,
        quantity: Qty::new(dec("0.02")).unwrap(),
        limit: Price::new(dec("40000")).unwrap(),
    };
    let result = submit_reduce_ioc(
        &mut journal,
        account,
        &fixture.meta,
        account.clock.received,
        order,
        |wire| {
            assert_eq!(wire["b"], true);
            Some(br#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#.to_vec())
        },
    );
    assert!(matches!(result, Err(ReduceIocError::Unknown)));
    assert_eq!(journal.state(ID).unwrap(), State::Unknown);
}

#[test]
fn missing_or_unsupported_metadata_stops_before_recording_or_dispatching() {
    let fixture = Fixture::new();
    let now = fixture.account.clock.received;
    for body in [
        &b""[..],
        br#"{}"#,
        br#"{"universe":[]}"#,
        br#"{"universe":[{"name":"ETH","szDecimals":4}]}"#,
        br#"{"universe":[{"name":"BTC"}]}"#,
        br#"{"universe":[{"name":"BTC","szDecimals":"5"}]}"#,
        br#"{"universe":[{"name":"BTC","szDecimals":4}]}"#,
        br#"{"universe":[{"name":"BTC","szDecimals":5,"isDelisted":true}]}"#,
        br#"{"universe":[{"name":"BTC","szDecimals":5},{"name":"BTC","szDecimals":5}]}"#,
        br#"{"universe":[{"name":"BTC","szDecimals":5,"szDecimals":5}]}"#,
    ] {
        assert!(matches!(
            BtcPerpMeta::from_meta(body, Network::Testnet, now),
            Err(ReduceIocError::Metadata)
        ));
    }

    let mut later = fixture.account.clone();
    let shifted = ClockSample {
        unix_micros: now.unix_micros + 61_000_000,
        monotonic_micros: now.monotonic_micros + 61_000_000,
    };
    later.started = shifted;
    later.clock = ClockEvidence {
        received: shifted,
        exchange_ms: 62_000,
    };
    let mainnet = BtcPerpMeta::from_meta(META, Network::Mainnet, now).unwrap();
    let early = BtcPerpMeta::from_meta(META, Network::Testnet, shifted).unwrap();
    for (snapshot, meta) in [
        (&fixture.account, &mainnet),
        (&later, &fixture.meta),
        (&fixture.account, &early),
    ] {
        let mut journal = fixture.journal();
        let result = submit_reduce_ioc(
            &mut journal,
            snapshot,
            meta,
            snapshot.clock.received,
            ReduceIoc {
                client_id: ID,
                side: Side::Sell,
                quantity: Qty::new(dec("0.02")).unwrap(),
                limit: Price::new(dec("40000")).unwrap(),
            },
            |_| panic!("order without valid metadata reached dispatch"),
        );
        assert!(matches!(result, Err(ReduceIocError::Metadata)));
        assert!(matches!(
            journal.state(ID),
            Err(glitch_journal::Error::Missing)
        ));
    }
}
