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
BTC = 40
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
    let accepted = live.accept_target(cross(20), &btc()).unwrap();
    assert_eq!(
        (accepted.instrument(), accepted.setting()),
        ("BTC", cross(20))
    );
    live.accept_target(cross(40), &btc()).unwrap();
    assert!(matches!(
        live.accept_target(cross(50), &btc()).unwrap_err(),
        Error::Leverage(LeverageError::AboveVenueMax {
            target: 50,
            venue_max: 40
        })
    ));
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
    live.accept_target(cross(10), &btc()).unwrap();
    assert!(matches!(
        live.accept_target(cross(20), &btc()).unwrap_err(),
        Error::Leverage(LeverageError::AboveOperatorCap {
            target: 20,
            operator_max: 10
        })
    ));
}

#[test]
fn missing_leverage_table_keeps_promotion_bounds_but_refuses_live_leverage() {
    let bounds = Bounds::parse(BASE).unwrap();
    assert!(matches!(bounds.leverage(), Err(Error::MissingLeverage)));
}

enum Expected {
    Invalid(&'static str),
    Toml(&'static str),
    Limits,
}

impl Expected {
    fn matches(&self, error: &Error) -> bool {
        match (self, error) {
            (Self::Invalid(message), Error::Invalid(text)) => text == message,
            (Self::Toml(fragment), Error::Toml(inner)) => inner.to_string().contains(fragment),
            (Self::Limits, Error::Leverage(LeverageError::InvalidLimits)) => true,
            _ => false,
        }
    }
}

#[test]
fn invalid_leverage_tables_are_rejected() {
    let full = format!("{BASE}{LEVERAGE}");
    let tolerance = |value: &str| {
        full.replace(
            "liquidation_drift_tolerance = \"0.001\"",
            &format!("liquidation_drift_tolerance = \"{value}\""),
        )
    };
    let decimals = Expected::Invalid("leverage limits must be decimals");
    let drift_range =
        || Expected::Invalid("liquidation drift tolerance must be at least 0 and below 1");
    let cases = [
        (
            full.replace("[leverage]", "[leverage]\nmax_leverage_setting = 0"),
            Expected::Limits,
        ),
        (
            full.replace("[leverage]", "[leverage]\nmax_leverage_setting = -1"),
            Expected::Toml("invalid value: integer `-1`"),
        ),
        (
            full.replace("[leverage]", "[leverage]\nextra = 1"),
            Expected::Toml("unknown field `extra`"),
        ),
        (
            full.replace("max_margin_usage = \"0.8\"", "max_margin_usage = \"0\""),
            Expected::Limits,
        ),
        (
            full.replace("max_margin_usage = \"0.8\"", "max_margin_usage = \"1.01\""),
            Expected::Limits,
        ),
        (
            full.replace("max_margin_usage = \"0.8\"", "max_margin_usage = \"NaN\""),
            decimals,
        ),
        (
            full.replace("max_margin_usage = \"0.8\"\n", ""),
            Expected::Toml("missing field `max_margin_usage`"),
        ),
        (
            full.replace(
                "min_liquidation_distance = \"0.02\"",
                "min_liquidation_distance = \"-0.01\"",
            ),
            Expected::Limits,
        ),
        (
            full.replace(
                "min_liquidation_distance = \"0.02\"",
                "min_liquidation_distance = \"1\"",
            ),
            Expected::Limits,
        ),
        (tolerance("-0.001"), drift_range()),
        (tolerance("1"), drift_range()),
        (
            tolerance("x"),
            Expected::Invalid("leverage limits must be decimals"),
        ),
        (
            full.replace("liquidation_drift_tolerance = \"0.001\"\n", ""),
            Expected::Toml("missing field `liquidation_drift_tolerance`"),
        ),
    ];
    for (text, expected) in cases {
        let error = Bounds::parse(&text).unwrap_err();
        assert!(expected.matches(&error), "{error:?} for\n{text}");
    }
}

#[test]
fn zero_liquidation_drift_tolerance_is_accepted() {
    let text = format!(
        "{BASE}{}",
        LEVERAGE.replace(
            "liquidation_drift_tolerance = \"0.001\"",
            "liquidation_drift_tolerance = \"0\""
        )
    );
    let live = Bounds::parse(&text).unwrap().leverage().unwrap();
    assert!(live.liquidation_drift_tolerance.compare(&d("0")).is_eq());
    check_liquidation_drift(&d("1000"), &d("1000"), &live.liquidation_drift_tolerance).unwrap();
}

#[test]
fn venue_maximum_must_match_the_limits_file() {
    let live = Bounds::parse(&format!("{BASE}{LEVERAGE}"))
        .unwrap()
        .leverage()
        .unwrap();
    let venue = InstrumentMargin::new("BTC", 50, d("0.01")).unwrap();
    assert!(matches!(
        live.accept_target(cross(20), &venue).unwrap_err(),
        Error::VenueMaxMismatch { instrument, limits: 40, venue: 50 } if instrument == "BTC"
    ));
    let unknown = InstrumentMargin::new("ETH", 40, d("0.0125")).unwrap();
    assert!(matches!(
        live.accept_target(cross(20), &unknown).unwrap_err(),
        Error::UnknownInstrument(instrument) if instrument == "ETH"
    ));
}
