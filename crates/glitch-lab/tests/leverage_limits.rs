#![allow(clippy::unwrap_used)]

use glitch_lab::promotion::{Bounds, Error};
use glitch_num::Dec;
use glitch_risk::leverage::{
    InstrumentMargin, LeverageError, LeverageSetting, MarginMode, check_liquidation_drift,
};

const BASE: &str = r#"
[operator]
max_leverage = "10"
max_position_notional_usd = "1000"
max_daily_loss_usd = "100"

[venue_max_leverage]
BTC = "40"
"#;

const LEVERAGE: &str = r#"
[leverage]
max_margin_usage = "0.8"
min_liquidation_distance = "0.02"
liquidation_drift_tolerance = "0.001"
"#;

fn d(text: &str) -> Dec {
    Dec::parse(text).unwrap()
}

fn btc() -> InstrumentMargin {
    InstrumentMargin::new("BTC", 40, d("0.0125")).unwrap()
}

fn cross(leverage: u32) -> LeverageSetting {
    LeverageSetting {
        mode: MarginMode::Cross,
        leverage,
    }
}

#[test]
fn leverage_table_without_a_setting_cap_allows_the_venue_maximum() {
    let live = Bounds::parse(&format!("{BASE}{LEVERAGE}"))
        .unwrap()
        .leverage()
        .unwrap();
    let accepted = live.limits.accept_target(cross(20), &btc()).unwrap();
    assert_eq!(
        (accepted.instrument(), accepted.setting()),
        ("BTC", cross(20))
    );
    live.limits.accept_target(cross(40), &btc()).unwrap();
    assert_eq!(
        live.limits.accept_target(cross(50), &btc()).unwrap_err(),
        LeverageError::AboveVenueMax {
            target: 50,
            venue_max: 40
        }
    );
    assert!(
        live.liquidation_drift_tolerance
            .compare(&d("0.001"))
            .is_eq()
    );
    check_liquidation_drift(&d("1000"), &d("1001"), &live.liquidation_drift_tolerance).unwrap();
    assert!(
        check_liquidation_drift(&d("1000"), &d("1001.1"), &live.liquidation_drift_tolerance)
            .is_err()
    );
}

#[test]
fn operator_setting_cap_lowers_the_accepted_leverage() {
    let text = format!(
        "{BASE}{}",
        LEVERAGE.replace("[leverage]", "[leverage]\nmax_leverage_setting = 10")
    );
    let live = Bounds::parse(&text).unwrap().leverage().unwrap();
    live.limits.accept_target(cross(10), &btc()).unwrap();
    assert_eq!(
        live.limits.accept_target(cross(20), &btc()).unwrap_err(),
        LeverageError::AboveOperatorCap {
            target: 20,
            operator_max: 10
        }
    );
}

#[test]
fn missing_leverage_table_keeps_promotion_bounds_but_refuses_live_leverage() {
    let bounds = Bounds::parse(BASE).unwrap();
    assert!(matches!(bounds.leverage(), Err(Error::MissingLeverage)));
}

#[test]
fn invalid_leverage_tables_are_rejected() {
    let full = format!("{BASE}{LEVERAGE}");
    for text in [
        full.replace("[leverage]", "[leverage]\nmax_leverage_setting = 0"),
        full.replace("[leverage]", "[leverage]\nmax_leverage_setting = -1"),
        full.replace("[leverage]", "[leverage]\nextra = 1"),
        full.replace("max_margin_usage = \"0.8\"", "max_margin_usage = \"0\""),
        full.replace("max_margin_usage = \"0.8\"", "max_margin_usage = \"1.01\""),
        full.replace("max_margin_usage = \"0.8\"", "max_margin_usage = \"NaN\""),
        full.replace("max_margin_usage = \"0.8\"\n", ""),
        full.replace(
            "min_liquidation_distance = \"0.02\"",
            "min_liquidation_distance = \"-0.01\"",
        ),
        full.replace(
            "min_liquidation_distance = \"0.02\"",
            "min_liquidation_distance = \"1\"",
        ),
        full.replace(
            "liquidation_drift_tolerance = \"0.001\"",
            "liquidation_drift_tolerance = \"-0.001\"",
        ),
        full.replace(
            "liquidation_drift_tolerance = \"0.001\"",
            "liquidation_drift_tolerance = \"1\"",
        ),
        full.replace(
            "liquidation_drift_tolerance = \"0.001\"",
            "liquidation_drift_tolerance = \"x\"",
        ),
        full.replace("liquidation_drift_tolerance = \"0.001\"\n", ""),
    ] {
        assert!(Bounds::parse(&text).is_err(), "{text}");
    }
}
