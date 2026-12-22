#![allow(clippy::unwrap_used)]

use std::cmp::Ordering;

use glitch_num::Dec;
use glitch_risk::account::Side;
use glitch_risk::leverage::{
    InstrumentMargin, LeverageError, LeverageGate, LeverageLimits, LeverageSetting, MarginMode,
    Projection, check_liquidation_drift, check_pre_trade,
};

fn d(value: &str) -> Dec {
    Dec::parse(value).unwrap()
}

fn equal(actual: &Dec, expected: &str) {
    assert_eq!(actual.compare(&d(expected)), Ordering::Equal, "{actual:?}");
}

fn instrument() -> InstrumentMargin {
    InstrumentMargin::new(40, d("0.0125")).unwrap()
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

#[test]
fn target_up_to_venue_max_sizes_at_that_leverage() {
    let accepted = open_limits()
        .accept_target(cross(20), &instrument())
        .unwrap();
    assert_eq!(accepted, cross(20));
    equal(&accepted.notional_capacity(&d("1000")).unwrap(), "20000");
    assert_eq!(
        open_limits().accept_target(cross(40), &instrument()),
        Ok(cross(40))
    );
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
    assert!(gate.request("BTC", cross(20), 10).is_ok());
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
        limits.accept_target(cross(10), &instrument()),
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
    assert!(InstrumentMargin::new(0, d("0.01")).is_err());
    assert!(InstrumentMargin::new(40, d("0")).is_err());
    assert!(InstrumentMargin::new(40, d("1")).is_err());
}

#[test]
fn entry_requires_a_fresh_matching_snapshot_after_the_set_request() {
    let mut gate = LeverageGate::default();
    let setting = gate.request("BTC", cross(20), 100).unwrap();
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
    gate.request("BTC", cross(20), 100).unwrap();
    let halted = LeverageError::Halted {
        instrument: "BTC".into(),
        expected: cross(20),
        observed: cross(10),
    };
    assert_eq!(gate.observe("BTC", cross(10), 101), Err(halted.clone()));
    assert_eq!(gate.admit_entry("BTC"), Err(halted.clone()));
    assert_eq!(gate.request("BTC", cross(10), 200), Err(halted.clone()));
    assert_eq!(gate.observe("BTC", cross(20), 201), Err(halted));

    gate.request("ETH", cross(5), 100).unwrap();
    let isolated = LeverageSetting {
        mode: MarginMode::Isolated,
        leverage: 5,
    };
    assert!(matches!(
        gate.observe("ETH", isolated, 101),
        Err(LeverageError::Halted { .. })
    ));
    gate.request("SOL", cross(3), 100).unwrap();
    gate.observe("SOL", cross(3), 101).unwrap();
    assert_eq!(gate.admit_entry("SOL"), Ok(cross(3)));
}

#[test]
fn verified_setting_is_superseded_by_a_new_request() {
    let mut gate = LeverageGate::default();
    gate.request("BTC", cross(20), 100).unwrap();
    gate.observe("BTC", cross(20), 101).unwrap();
    gate.request("BTC", cross(10), 200).unwrap();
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
    assert!(matches!(
        check_pre_trade(&long_projection(), cross(50), &instrument(), &open_limits()),
        Err(LeverageError::AboveVenueMax {
            target: 50,
            venue_max: 40
        })
    ));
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
}
