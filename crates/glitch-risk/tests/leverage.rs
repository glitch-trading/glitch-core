#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use std::cmp::Ordering;
use std::collections::BTreeMap;

use glitch_num::Dec;
use glitch_risk::account::{
    AccountSnapshot, Binding, ClockEvidence, ClockSample, CrossMargin, Network, Side, Venue,
};
use glitch_risk::leverage::{
    AcceptedLeverage, InstrumentMargin, LeverageError, LeverageGate, LeverageLimits,
    LeverageReading, LeverageSetting, LiquidationCheck, MarginMode, PositionMargin, Projection,
    check_liquidation_drift, check_pre_trade, reconcile_liquidation,
};

fn d(value: &str) -> Dec {
    Dec::parse(value).unwrap()
}

fn equal(actual: &Dec, expected: &str) {
    assert_eq!(actual.compare(&d(expected)), Ordering::Equal, "{actual:?}");
}

fn margin(name: &str) -> InstrumentMargin {
    InstrumentMargin::new(name, 40, d("0.0125")).unwrap()
}

fn instrument() -> InstrumentMargin {
    margin("BTC")
}

fn open_limits() -> LeverageLimits {
    LeverageLimits::new(None, d("1"), d("0")).unwrap()
}

fn cross(leverage: u32) -> LeverageSetting {
    LeverageSetting {
        mode: MarginMode::Cross,
        leverage,
    }
}

fn accepted(name: &str, setting: LeverageSetting) -> AcceptedLeverage {
    open_limits().accept_target(setting, &margin(name)).unwrap()
}

#[test]
fn target_up_to_venue_max_sizes_at_that_leverage() {
    let setting = accepted("BTC", cross(20)).setting();
    assert_eq!(setting, cross(20));
    equal(&setting.notional_capacity(&d("1000")).unwrap(), "20000");
    equal(&setting.notional_capacity(&d("0")).unwrap(), "0");
    assert_eq!(
        setting.notional_capacity(&d("-0.01")).err(),
        Some(LeverageError::InvalidProjection)
    );
    assert_eq!(accepted("BTC", cross(40)).setting(), cross(40));
}

#[test]
fn target_above_venue_max_is_rejected_before_any_order() {
    let mut gate = LeverageGate::default();
    let rejected = open_limits().accept_target(cross(50), &instrument());
    assert_eq!(
        rejected,
        Err(LeverageError::AboveVenueMax {
            target: 50,
            venue_max: 40
        })
    );
    assert_eq!(
        gate.admit_entry("BTC"),
        Err(LeverageError::Unverified("BTC".into()))
    );
    assert_eq!(
        open_limits().accept_target(cross(0), &instrument()),
        Err(LeverageError::InvalidTarget)
    );
    assert_eq!(gate.request(accepted("BTC", cross(20)), 10), Ok(cross(20)));
}

#[test]
fn operator_cap_lowers_the_venue_max() {
    let limits = LeverageLimits::new(Some(10), d("1"), d("0")).unwrap();
    assert_eq!(
        limits.accept_target(cross(20), &instrument()),
        Err(LeverageError::AboveOperatorCap {
            target: 20,
            operator_max: 10
        })
    );
    assert_eq!(
        limits
            .accept_target(cross(10), &instrument())
            .map(|target| target.setting()),
        Ok(cross(10))
    );
    assert_eq!(
        LeverageLimits::new(Some(0), d("1"), d("0")).err(),
        Some(LeverageError::InvalidLimits)
    );
    assert_eq!(
        LeverageLimits::new(None, d("1.01"), d("0")).err(),
        Some(LeverageError::InvalidLimits)
    );
    assert_eq!(
        LeverageLimits::new(None, d("1"), d("1")).err(),
        Some(LeverageError::InvalidLimits)
    );
    assert!(InstrumentMargin::new("BTC", 0, d("0.01")).is_err());
    assert!(InstrumentMargin::new("BTC", 40, d("0")).is_err());
    assert!(InstrumentMargin::new("BTC", 40, d("1")).is_err());
}

#[test]
fn accepted_target_is_requested_only_for_its_own_instrument() {
    let eth = accepted("ETH", cross(20));
    assert_eq!(eth.instrument(), "ETH");
    let mut gate = LeverageGate::default();
    assert_eq!(gate.request(eth, 100), Ok(cross(20)));
    assert_eq!(
        gate.observe("BTC", cross(20), 101),
        Err(LeverageError::Unverified("BTC".into()))
    );
    assert_eq!(
        gate.admit_entry("BTC"),
        Err(LeverageError::Unverified("BTC".into()))
    );
    gate.observe("ETH", cross(20), 101).unwrap();
    assert_eq!(gate.admit_entry("ETH"), Ok(cross(20)));
    assert_eq!(
        InstrumentMargin::new("", 40, d("0.0125")).err(),
        Some(LeverageError::InvalidInstrument)
    );
}

#[test]
fn limits_reject_non_positive_margin_usage_and_negative_liquidation_distance() {
    for usage in ["0", "-0.5"] {
        assert_eq!(
            LeverageLimits::new(None, d(usage), d("0")).err(),
            Some(LeverageError::InvalidLimits)
        );
    }
    assert_eq!(
        LeverageLimits::new(None, d("1"), d("-0.01")).err(),
        Some(LeverageError::InvalidLimits)
    );
    assert!(LeverageLimits::new(None, d("0.000001"), d("0")).is_ok());
}

#[test]
fn maintenance_must_stay_below_initial_margin_at_the_venue_max() {
    assert_eq!(
        InstrumentMargin::new("BTC", 40, d("0.025")).err(),
        Some(LeverageError::InvalidInstrument)
    );
    assert!(InstrumentMargin::new("BTC", 40, d("0.024999")).is_ok());
    for at_max in ["0.333333333333333333333333", "0.3333333333333333333333334"] {
        assert_eq!(
            InstrumentMargin::new("BTC", 3, d(at_max)).err(),
            Some(LeverageError::InvalidInstrument)
        );
    }
    assert!(InstrumentMargin::new("BTC", 3, d("0.333333333333333333333332")).is_ok());
}

#[test]
fn entry_requires_a_fresh_matching_snapshot_after_the_set_request() {
    let mut gate = LeverageGate::default();
    let setting = gate.request(accepted("BTC", cross(20)), 100).unwrap();
    assert_eq!(setting, cross(20));
    assert_eq!(
        gate.admit_entry("BTC"),
        Err(LeverageError::Unverified("BTC".into()))
    );
    assert_eq!(
        gate.observe("BTC", cross(20), 100),
        Err(LeverageError::StaleSnapshot("BTC".into()))
    );
    assert_eq!(
        gate.admit_entry("BTC"),
        Err(LeverageError::Unverified("BTC".into()))
    );
    gate.observe("BTC", cross(20), 101).unwrap();
    assert_eq!(gate.admit_entry("BTC"), Ok(cross(20)));
    assert_eq!(
        gate.observe("ETH", cross(20), 101),
        Err(LeverageError::Unverified("ETH".into()))
    );
}

#[test]
fn snapshot_with_different_leverage_or_mode_halts_the_instrument() {
    let mut gate = LeverageGate::default();
    gate.request(accepted("BTC", cross(20)), 100).unwrap();
    let halted = LeverageError::Halted {
        instrument: "BTC".into(),
        expected: cross(20),
        observed: cross(10),
    };
    assert_eq!(gate.observe("BTC", cross(10), 101), Err(halted.clone()));
    assert_eq!(gate.admit_entry("BTC"), Err(halted.clone()));
    assert_eq!(
        gate.request(accepted("BTC", cross(10)), 200),
        Err(halted.clone())
    );
    assert_eq!(gate.observe("BTC", cross(20), 201), Err(halted));

    gate.request(accepted("ETH", cross(5)), 100).unwrap();
    let isolated = LeverageSetting {
        mode: MarginMode::Isolated,
        leverage: 5,
    };
    assert!(matches!(
        gate.observe("ETH", isolated, 101),
        Err(LeverageError::Halted { .. })
    ));
    gate.request(accepted("SOL", cross(3)), 100).unwrap();
    gate.observe("SOL", cross(3), 101).unwrap();
    assert_eq!(gate.admit_entry("SOL"), Ok(cross(3)));
}

#[test]
fn verified_setting_is_superseded_by_a_new_request() {
    let mut gate = LeverageGate::default();
    gate.request(accepted("BTC", cross(20)), 100).unwrap();
    gate.observe("BTC", cross(20), 101).unwrap();
    gate.request(accepted("BTC", cross(10)), 200).unwrap();
    assert_eq!(
        gate.admit_entry("BTC"),
        Err(LeverageError::Unverified("BTC".into()))
    );
    assert!(matches!(
        gate.observe("BTC", cross(20), 201),
        Err(LeverageError::Halted { .. })
    ));
}

fn long_projection() -> Projection {
    Projection {
        side: Side::Buy,
        size: d("1"),
        mark: d("100"),
        equity: d("10"),
        margin_used: d("0"),
        maintenance_used: d("0"),
    }
}

#[test]
fn pre_trade_projects_margin_usage_and_isolated_liquidation() {
    let setting = LeverageSetting {
        mode: MarginMode::Isolated,
        leverage: 20,
    };
    let checked =
        check_pre_trade(&long_projection(), setting, &instrument(), &open_limits()).unwrap();
    equal(&checked.margin_usage, "0.5");
    equal(
        checked.liquidation_price.as_ref().unwrap(),
        "96.202531645569620253164557",
    );
    equal(&checked.liquidation_distance, "0.037974683544303797468354");

    let short = Projection {
        side: Side::Sell,
        ..long_projection()
    };
    let checked = check_pre_trade(&short, setting, &instrument(), &open_limits()).unwrap();
    equal(
        checked.liquidation_price.as_ref().unwrap(),
        "103.703703703703703703703703",
    );
}

#[test]
fn pre_trade_projects_cross_liquidation_from_account_equity() {
    let projection = Projection {
        equity: d("50"),
        margin_used: d("10"),
        maintenance_used: d("2"),
        ..long_projection()
    };
    let checked = check_pre_trade(&projection, cross(20), &instrument(), &open_limits()).unwrap();
    equal(&checked.margin_usage, "0.3");
    equal(
        checked.liquidation_price.as_ref().unwrap(),
        "52.658227848101265822784811",
    );

    let deep = Projection {
        equity: d("200"),
        ..long_projection()
    };
    let checked = check_pre_trade(&deep, cross(20), &instrument(), &open_limits()).unwrap();
    assert!(checked.liquidation_price.is_none());
    equal(&checked.liquidation_distance, "1");
}

#[test]
fn pre_trade_rejects_margin_usage_and_liquidation_distance_beyond_limits() {
    let isolated = LeverageSetting {
        mode: MarginMode::Isolated,
        leverage: 20,
    };
    let tight = LeverageLimits::new(None, d("0.4"), d("0")).unwrap();
    assert!(matches!(
        check_pre_trade(&long_projection(), isolated, &instrument(), &tight),
        Err(LeverageError::MarginUsage { .. })
    ));
    let distant = LeverageLimits::new(None, d("1"), d("0.05")).unwrap();
    assert!(matches!(
        check_pre_trade(&long_projection(), isolated, &instrument(), &distant),
        Err(LeverageError::LiquidationDistance { .. })
    ));
    let underwater = Projection {
        equity: d("1"),
        maintenance_used: d("0"),
        ..long_projection()
    };
    assert!(matches!(
        check_pre_trade(&underwater, cross(20), &instrument(), &open_limits()),
        Err(LeverageError::MarginUsage { usage, maximum }) if usage.starts_with('5') && maximum == "1"
    ));
    let invalid = Projection {
        size: d("0"),
        ..long_projection()
    };
    assert!(matches!(
        check_pre_trade(&invalid, cross(20), &instrument(), &open_limits()),
        Err(LeverageError::InvalidProjection)
    ));
    let maintenance_above_margin = Projection {
        margin_used: d("2"),
        maintenance_used: d("2.01"),
        ..long_projection()
    };
    assert!(matches!(
        check_pre_trade(
            &maintenance_above_margin,
            cross(20),
            &instrument(),
            &open_limits()
        ),
        Err(LeverageError::InvalidProjection)
    ));
    assert!(matches!(
        check_pre_trade(&long_projection(), cross(50), &instrument(), &open_limits()),
        Err(LeverageError::AboveVenueMax {
            target: 50,
            venue_max: 40
        })
    ));
}

#[test]
fn pre_trade_rejects_a_position_with_no_maintenance_buffer() {
    let dust = Projection {
        size: d("0.000000000001"),
        mark: d("0.000000000001"),
        ..long_projection()
    };
    let isolated = LeverageSetting {
        mode: MarginMode::Isolated,
        leverage: 20,
    };
    assert_eq!(
        check_pre_trade(&dust, isolated, &instrument(), &open_limits()).err(),
        Some(LeverageError::Liquidatable)
    );
    let full = Projection {
        equity: d("1"),
        margin_used: d("0.999999999999999999999999"),
        maintenance_used: d("0.999999999999999999999999"),
        ..dust
    };
    assert_eq!(
        check_pre_trade(&full, cross(20), &instrument(), &open_limits()).err(),
        Some(LeverageError::Liquidatable)
    );
}

#[test]
fn reconciliation_flags_liquidation_drift_beyond_tolerance() {
    assert_eq!(
        check_liquidation_drift(&d("96.2"), &d("96.25"), &d("0.001")),
        Ok(())
    );
    assert!(matches!(
        check_liquidation_drift(&d("96.2"), &d("97"), &d("0.001")),
        Err(LeverageError::LiquidationDrift { .. })
    ));
    assert_eq!(
        check_liquidation_drift(&d("0"), &d("97"), &d("0.001")),
        Err(LeverageError::InvalidProjection)
    );
    assert_eq!(
        check_liquidation_drift(&d("96.2"), &d("96.2"), &d("-0.001")),
        Err(LeverageError::InvalidProjection)
    );
    assert_eq!(
        check_liquidation_drift(&d("96.2"), &d("96.2"), &d("0")),
        Ok(())
    );
}

fn snapshot(at: i64, margins: &[(&str, LeverageSetting)]) -> AccountSnapshot {
    let clock = ClockSample {
        unix_micros: at * 1000,
        monotonic_micros: 0,
    };
    AccountSnapshot {
        binding: Binding::new(
            Network::Mainnet,
            "0x00000000000000000000000000000000000000ab",
        )
        .unwrap(),
        venue: Venue::Default,
        equity: d("1000"),
        positions: margins
            .iter()
            .map(|(symbol, _)| ((*symbol).to_owned(), d("1")))
            .collect(),
        orders: Vec::new(),
        marks: margins
            .iter()
            .map(|(symbol, _)| ((*symbol).to_owned(), d("100")))
            .collect(),
        margins: margins
            .iter()
            .map(|(symbol, setting)| {
                let margin = PositionMargin {
                    setting: *setting,
                    max_leverage: 40,
                    position_value: d("100"),
                    liquidation_price: Some(d("60")),
                };
                ((*symbol).to_owned(), margin)
            })
            .collect(),
        cross: CrossMargin {
            account_value: d("1000"),
            maintenance_used: d("0"),
        },
        daily_pnl: None,
        started: clock,
        clock: ClockEvidence {
            exchange_ms: at,
            received: clock,
        },
        withdrawable: d("1000"),
        opening_equity: None,
    }
}

#[test]
fn account_snapshot_verifies_tracked_instruments_only() {
    let mut gate = LeverageGate::default();
    gate.request(accepted("BTC", cross(20)), 100).unwrap();
    gate.request(accepted("ETH", cross(5)), 100).unwrap();
    let errors = gate
        .observe_snapshot(&snapshot(101, &[("BTC", cross(20)), ("SOL", cross(3))]))
        .unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(gate.admit_entry("BTC"), Ok(cross(20)));
    // keep: No position row means no venue evidence, so ETH stays unverified.
    assert_eq!(
        gate.admit_entry("ETH"),
        Err(LeverageError::Unverified("ETH".into()))
    );
    assert_eq!(
        gate.admit_entry("SOL"),
        Err(LeverageError::Unverified("SOL".into()))
    );
}

#[test]
fn account_snapshot_with_different_leverage_halts_only_that_instrument() {
    let mut gate = LeverageGate::default();
    gate.request(accepted("BTC", cross(20)), 100).unwrap();
    gate.request(accepted("ETH", cross(5)), 100).unwrap();
    let errors = gate
        .observe_snapshot(&snapshot(101, &[("BTC", cross(10)), ("ETH", cross(5))]))
        .unwrap();
    let halted = LeverageError::Halted {
        instrument: "BTC".into(),
        expected: cross(20),
        observed: cross(10),
    };
    assert_eq!(errors, BTreeMap::from([("BTC".to_owned(), halted.clone())]));
    assert_eq!(gate.admit_entry("BTC"), Err(halted));
    assert_eq!(gate.admit_entry("ETH"), Ok(cross(5)));
}

#[test]
fn account_snapshot_not_after_the_set_request_is_stale() {
    let mut gate = LeverageGate::default();
    gate.request(accepted("BTC", cross(20)), 100).unwrap();
    let errors = gate.observe_snapshot(&snapshot(100, &[("BTC", cross(20))]));
    assert_eq!(
        errors,
        Ok(BTreeMap::from([(
            "BTC".to_owned(),
            LeverageError::StaleSnapshot("BTC".into())
        )]))
    );
    assert_eq!(
        gate.admit_entry("BTC"),
        Err(LeverageError::Unverified("BTC".into()))
    );
}

#[test]
fn account_snapshot_before_the_epoch_is_rejected_without_changing_the_gate() {
    let mut gate = LeverageGate::default();
    gate.request(accepted("BTC", cross(20)), 100).unwrap();
    for at in [-1, -86_400_000] {
        assert_eq!(
            gate.observe_snapshot(&snapshot(at, &[("BTC", cross(10))])),
            Err(LeverageError::InvalidSnapshotClock(at))
        );
    }
    assert_eq!(
        gate.admit_entry("BTC"),
        Err(LeverageError::Unverified("BTC".into()))
    );
    let errors = gate.observe_snapshot(&snapshot(101, &[("BTC", cross(20))]));
    assert_eq!(errors, Ok(BTreeMap::new()));
    assert_eq!(gate.admit_entry("BTC"), Ok(cross(20)));
}

fn reading(instrument: &str, setting: LeverageSetting, at: i64) -> LeverageReading {
    let received = ClockSample {
        unix_micros: at * 1000,
        monotonic_micros: 0,
    };
    LeverageReading {
        instrument: instrument.into(),
        setting,
        clock: ClockEvidence {
            exchange_ms: at,
            received,
        },
    }
}

#[test]
fn user_leverage_reading_verifies_a_flat_instrument_before_entry() {
    let mut gate = LeverageGate::default();
    gate.request(accepted("ETH", cross(20)), 100).unwrap();
    // keep: A snapshot without an ETH position row leaves the flat instrument unverified.
    assert_eq!(
        gate.observe_snapshot(&snapshot(101, &[])),
        Ok(BTreeMap::new())
    );
    assert_eq!(
        gate.admit_entry("ETH"),
        Err(LeverageError::Unverified("ETH".into()))
    );
    assert_eq!(
        gate.observe_reading(&reading("ETH", cross(20), 101)),
        Ok(())
    );
    assert_eq!(gate.admit_entry("ETH"), Ok(cross(20)));
}

#[test]
fn user_leverage_reading_rejects_stale_mismatched_and_pre_epoch_evidence() {
    let mut gate = LeverageGate::default();
    gate.request(accepted("ETH", cross(20)), 100).unwrap();
    assert_eq!(
        gate.observe_reading(&reading("ETH", cross(20), 100)),
        Err(LeverageError::StaleSnapshot("ETH".into()))
    );
    assert_eq!(
        gate.observe_reading(&reading("ETH", cross(20), -1)),
        Err(LeverageError::InvalidSnapshotClock(-1))
    );
    assert_eq!(
        gate.admit_entry("ETH"),
        Err(LeverageError::Unverified("ETH".into()))
    );
    let isolated = LeverageSetting {
        mode: MarginMode::Isolated,
        leverage: 20,
    };
    let halted = LeverageError::Halted {
        instrument: "ETH".into(),
        expected: cross(20),
        observed: isolated,
    };
    assert_eq!(
        gate.observe_reading(&reading("ETH", isolated, 101)),
        Err(halted.clone())
    );
    assert_eq!(gate.admit_entry("ETH"), Err(halted));
    assert_eq!(
        gate.observe_reading(&reading("SOL", cross(20), 101)),
        Err(LeverageError::Unverified("SOL".into()))
    );
}

fn position(
    account: &mut AccountSnapshot,
    instrument: &str,
    size: &str,
    margin: (MarginMode, u32, &str, Option<&str>),
) {
    let (mode, max_leverage, value, liquidation) = margin;
    account.positions.insert(instrument.into(), d(size));
    account.margins.insert(
        instrument.into(),
        PositionMargin {
            setting: LeverageSetting { mode, leverage: 5 },
            max_leverage,
            position_value: d(value),
            liquidation_price: liquidation.map(d),
        },
    );
}

fn cross_account(account_value: &str, maintenance_used: &str) -> AccountSnapshot {
    let mut account = snapshot(101, &[]);
    account.cross = CrossMargin {
        account_value: d(account_value),
        maintenance_used: d(maintenance_used),
    };
    account
}

#[test]
fn reconciliation_computes_cross_liquidation_from_the_venue_mark() {
    let mut account = cross_account("1000", "50");
    // keep: Available 950. BTC: 50000 - 950 / 0.9875 = 49037.97; ETH: 3000 + 950 / 2 / 1.02 = 3465.69.
    position(
        &mut account,
        "BTC",
        "1",
        (MarginMode::Cross, 40, "50000", Some("49038")),
    );
    position(
        &mut account,
        "ETH",
        "-2",
        (MarginMode::Cross, 25, "6000", Some("3465.69")),
    );
    position(
        &mut account,
        "SOL",
        "10",
        (MarginMode::Isolated, 20, "1500", Some("140")),
    );
    // keep: A higher midpoint in the snapshot marks must not move the engine liquidation price.
    account.marks.insert("BTC".into(), d("50100"));
    let checks = reconcile_liquidation(&account, &d("0.0001")).unwrap();
    assert_eq!(
        checks,
        BTreeMap::from([
            ("BTC".to_owned(), LiquidationCheck::Within),
            ("ETH".to_owned(), LiquidationCheck::Within),
            ("SOL".to_owned(), LiquidationCheck::IsolatedUnchecked),
        ])
    );
}

#[test]
fn reconciliation_flags_venue_liquidation_drift_per_instrument() {
    let mut account = cross_account("1000", "50");
    position(
        &mut account,
        "BTC",
        "1",
        (MarginMode::Cross, 40, "50000", Some("48000")),
    );
    position(
        &mut account,
        "ETH",
        "-2",
        (MarginMode::Cross, 25, "6000", Some("3465.69")),
    );
    let checks = reconcile_liquidation(&account, &d("0.0001")).unwrap();
    assert!(matches!(
        &checks["BTC"],
        LiquidationCheck::Failed(LeverageError::LiquidationDrift { .. })
    ));
    assert_eq!(checks["ETH"], LiquidationCheck::Within);
}

#[test]
fn reconciliation_flags_a_liquidation_price_present_on_only_one_side() {
    let mut account = cross_account("1000", "50");
    position(
        &mut account,
        "BTC",
        "1",
        (MarginMode::Cross, 40, "50000", None),
    );
    let checks = reconcile_liquidation(&account, &d("0.0001")).unwrap();
    let LiquidationCheck::Failed(LeverageError::LiquidationPresence { venue, engine }) =
        &checks["BTC"]
    else {
        panic!("{checks:?}");
    };
    assert_eq!(venue, &None);
    assert!(
        engine
            .as_deref()
            .unwrap()
            .starts_with("49037.97468354430379746835")
    );

    // keep: Available 99950 / 0.9875 exceeds the 50000 mark, so a long cannot be liquidated.
    let mut account = cross_account("100000", "50");
    position(
        &mut account,
        "BTC",
        "1",
        (MarginMode::Cross, 40, "50000", None),
    );
    position(
        &mut account,
        "ETH",
        "1",
        (MarginMode::Cross, 25, "3000", Some("1")),
    );
    let checks = reconcile_liquidation(&account, &d("0.0001")).unwrap();
    assert_eq!(checks["BTC"], LiquidationCheck::Within);
    assert_eq!(
        checks["ETH"],
        LiquidationCheck::Failed(LeverageError::LiquidationPresence {
            venue: Some("1".into()),
            engine: None,
        })
    );
}

#[test]
fn reconciliation_rejects_invalid_inputs() {
    let mut account = cross_account("50", "50");
    position(
        &mut account,
        "BTC",
        "1",
        (MarginMode::Cross, 40, "50000", Some("49900")),
    );
    assert_eq!(
        reconcile_liquidation(&account, &d("0.0001")).unwrap()["BTC"],
        LiquidationCheck::Failed(LeverageError::Liquidatable)
    );
    assert_eq!(
        reconcile_liquidation(&account, &d("-0.0001")),
        Err(LeverageError::InvalidProjection)
    );
    let mut account = cross_account("1000", "50");
    position(
        &mut account,
        "BTC",
        "1",
        (MarginMode::Cross, 40, "50000", Some("49038")),
    );
    account.positions.remove("BTC");
    assert_eq!(
        reconcile_liquidation(&account, &d("0.0001")).unwrap()["BTC"],
        LiquidationCheck::Failed(LeverageError::InvalidProjection)
    );
}

#[test]
fn reconciliation_rejects_a_zero_size_or_non_positive_position_value() {
    for (size, value) in [("0", "50000"), ("1", "0"), ("-1", "0"), ("1", "-50000")] {
        let mut account = cross_account("1000", "50");
        position(
            &mut account,
            "BTC",
            size,
            (MarginMode::Cross, 40, value, Some("49038")),
        );
        assert_eq!(
            reconcile_liquidation(&account, &d("0.0001")).unwrap()["BTC"],
            LiquidationCheck::Failed(LeverageError::InvalidProjection),
            "size {size}, value {value}"
        );
    }
}
