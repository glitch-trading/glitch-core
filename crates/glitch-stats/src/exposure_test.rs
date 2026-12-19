#![allow(
    clippy::unwrap_used,
    clippy::disallowed_types,
    clippy::float_arithmetic,
    clippy::cast_precision_loss
)]

use glitch_num::Dec;

use super::{TailError, regress, tails, utc_month};

const DAY_MS: u64 = 86_400_000;
const JAN_30_2024_UTC_MS: u64 = 1_706_572_800_000;

fn decimals(values: &[&str]) -> Vec<Dec> {
    values
        .iter()
        .map(|value| Dec::parse(value).unwrap())
        .collect()
}

fn close(actual: f64, expected: f64, tolerance: f64) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "{actual} differs from {expected} by more than {tolerance}"
    );
}

#[test]
fn hand_computed_regression_matches() {
    let fit = regress(&[1.0, 3.0, 2.0, 5.0], &[1.0, 2.0, 3.0, 4.0]).unwrap();
    close(fit.beta, 1.1, 1e-12);
    close(fit.alpha, 0.0, 1e-12);
    close(fit.beta_t.unwrap(), 1.1 / 0.27_f64.sqrt(), 1e-9);
    close(fit.alpha_t.unwrap(), 0.0, 1e-9);
    assert_eq!(fit.observations, 4);
}

#[test]
fn synthetic_beta_and_alpha_are_recovered_within_tolerance() {
    let mut seed = 7_u32;
    let mut uniform = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(seed >> 8) / f64::from(1_u32 << 24) - 0.5
    };
    let (beta, alpha) = (1.5, 0.0002);
    let mut reference = Vec::new();
    let mut strategy = Vec::new();
    for _ in 0..5_000 {
        let market = 0.02 * uniform();
        reference.push(market);
        strategy.push(alpha + beta * market + 0.002 * uniform());
    }
    let fit = regress(&strategy, &reference).unwrap();
    close(fit.beta, beta, 0.01);
    close(fit.alpha, alpha, 5e-5);
    assert!(fit.beta_t.unwrap() > 100.0);
    assert!(fit.alpha_t.unwrap() > 5.0);
}

#[test]
fn flat_strategy_has_zero_beta_and_no_t_statistics() {
    let fit = regress(&[0.0; 5], &[0.01, -0.02, 0.03, 0.0, -0.01]).unwrap();
    assert_eq!((fit.beta, fit.alpha), (0.0, 0.0));
    assert_eq!((fit.beta_t, fit.alpha_t), (None, None));
}

#[test]
fn undefined_regressions_are_rejected_without_division() {
    assert_eq!(regress(&[0.01, -0.02, 0.03], &[0.5; 3]), None);
    assert_eq!(regress(&[0.0; 3], &[0.0; 3]), None);
    assert_eq!(regress(&[1.0, 2.0], &[1.0, 2.0]), None);
    assert_eq!(regress(&[1.0, 2.0, 3.0], &[1.0, 2.0]), None);
    assert_eq!(regress(&[1.0, f64::NAN, 3.0], &[1.0, 2.0, 3.0]), None);
}

#[test]
fn hand_computed_tails_include_an_unrecovered_drawdown() {
    let net = decimals(&["1", "-2", "-1", "3", "1", "-4"]);
    let ends: Vec<_> = (1..=6)
        .map(|day| JAN_30_2024_UTC_MS + day * DAY_MS)
        .collect();
    let result = tails(&net, &ends, &Dec::parse("0.5").unwrap()).unwrap();
    let drawdown = &result.max_drawdown;
    assert_eq!(drawdown.depth, "4");
    assert_eq!((drawdown.peak_bar, drawdown.trough_bar), (5, 6));
    assert_eq!(drawdown.underwater_bars, 1);
    assert!(!drawdown.recovered);
    assert_eq!(result.longest_underwater_bars, 2);
    assert_eq!(result.worst_month.month, "2024-02");
    assert_eq!(result.worst_month.net, "-3");
    assert_eq!(result.expected_shortfall_bars, 3);
    assert_eq!(result.expected_shortfall, "-2.333333333333333334");
}

#[test]
fn recovered_drawdown_and_initial_losses_are_measured_from_the_start() {
    let net = decimals(&["-1", "-2", "4", "-1", "2"]);
    let ends = vec![JAN_30_2024_UTC_MS; 5];
    let result = tails(&net, &ends, &Dec::parse("0.05").unwrap()).unwrap();
    let drawdown = &result.max_drawdown;
    assert_eq!(drawdown.depth, "3");
    assert_eq!((drawdown.peak_bar, drawdown.trough_bar), (0, 2));
    assert_eq!(drawdown.underwater_bars, 2);
    assert!(drawdown.recovered);
    assert_eq!(result.longest_underwater_bars, 2);
    assert_eq!(result.worst_month.net, "2");
    assert_eq!(result.expected_shortfall_bars, 1);
    assert_eq!(result.expected_shortfall, "-2.000000000000000000");
}

#[test]
fn flat_series_has_no_drawdown() {
    let result = tails(
        &decimals(&["0", "0", "0"]),
        &[JAN_30_2024_UTC_MS; 3],
        &Dec::parse("0.1").unwrap(),
    )
    .unwrap();
    assert_eq!(result.max_drawdown.depth, "0");
    assert_eq!(result.max_drawdown.underwater_bars, 0);
    assert!(result.max_drawdown.recovered);
    assert_eq!(result.longest_underwater_bars, 0);
}

#[test]
fn invalid_tail_inputs_are_rejected() {
    let level = Dec::parse("0.05").unwrap();
    assert!(matches!(tails(&[], &[], &level), Err(TailError::Input)));
    assert!(matches!(
        tails(&decimals(&["1"]), &[], &level),
        Err(TailError::Input)
    ));
    for bad in ["0", "1", "-0.1", "1.5"] {
        assert!(matches!(
            tails(&decimals(&["1"]), &[0], &Dec::parse(bad).unwrap()),
            Err(TailError::Level)
        ));
    }
}

#[test]
fn utc_months_cross_year_and_leap_boundaries() {
    assert_eq!(utc_month(0), "1970-01");
    assert_eq!(utc_month(JAN_30_2024_UTC_MS + DAY_MS), "2024-01");
    assert_eq!(utc_month(JAN_30_2024_UTC_MS + 2 * DAY_MS), "2024-02");
    assert_eq!(utc_month(1_709_251_199_999), "2024-02");
    assert_eq!(utc_month(1_709_251_200_000), "2024-03");
    assert_eq!(utc_month(1_704_067_199_999), "2023-12");
    assert_eq!(utc_month(1_704_067_200_000), "2024-01");
}
