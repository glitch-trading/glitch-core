#![allow(clippy::unwrap_used)]

use glitch_num::{Dec, RoundingMode};
use glitch_risk::paper::{ImpactModel, VolatilityTarget};
use proptest::prelude::*;
use std::cmp::Ordering;

fn d(value: &str) -> Dec {
    Dec::parse(value).unwrap()
}

fn equal(actual: Dec, expected: &str) {
    assert_eq!(actual.compare(&d(expected)), Ordering::Equal);
}

#[test]
fn worked_kelly_example() {
    let target = VolatilityTarget::new(d("0.12"), d("0.5"), None).unwrap();
    let weight = target.weight(d("0.0576"), &[], 1, d("0.06")).unwrap();
    equal(weight, "0.260416666666666666666666");
    equal(weight.quantize(-2, RoundingMode::HalfEven).unwrap(), "0.26");
}

#[test]
fn ewma_updates_in_chronological_order_and_applies_the_lowest_bound() {
    let target = VolatilityTarget::new(d("0.1"), d("0.4"), None).unwrap();
    let returns = [d("0.1"), d("0.2")];
    let variance = target.period_variance(d("0.01"), &returns).unwrap();
    equal(variance, "0.0118");
    equal(
        target.weight(d("0.01"), &returns, 1, d("0.25")).unwrap(),
        "0.4",
    );
    equal(
        target.weight(d("0.01"), &returns, 1, d("-0.01")).unwrap(),
        "0",
    );

    let target = VolatilityTarget::new(d("0.12"), d("1"), Some(d("0"))).unwrap();
    equal(
        target.weight(d("0.09"), &[d("0.24")], 1, d("1")).unwrap(),
        "0.5",
    );
}

#[test]
fn leveraged_cap_allows_weights_up_to_the_venue_maximum() {
    let target = VolatilityTarget::leveraged(d("0.12"), d("40"), d("40"), Some(d("0"))).unwrap();
    equal(target.weight(d("0.0001"), &[], 1, d("1")).unwrap(), "12");
}

#[test]
fn invalid_declarations_fail_closed() {
    assert!(VolatilityTarget::new(d("0.1"), d("1.1"), None).is_err());
    assert!(VolatilityTarget::leveraged(d("0.1"), d("40.01"), d("40"), None).is_err());
    assert!(VolatilityTarget::new(d("0.1"), d("0.5"), Some(d("1"))).is_err());
    let target = VolatilityTarget::new(d("0.1"), d("0.5"), None).unwrap();
    assert!(target.weight(d("0"), &[], 252, d("0.1")).is_err());
    assert!(target.weight(d("0.1"), &[], 0, d("0.1")).is_err());

    assert!(ImpactModel::new(d("0"), d("0.04"), d("1000000")).is_err());
    assert!(ImpactModel::new(d("1"), d("0.04"), d("0")).is_err());
    let model = ImpactModel::new(d("1"), d("0.04"), d("1000000")).unwrap();
    assert!(model.estimate(d("-1"), d("0.01")).is_err());
}

#[test]
fn planned_notional_cost_and_capacity_use_the_same_impact_law() {
    let model = ImpactModel::new(d("0.5"), d("0.04"), d("1000000")).unwrap();
    let estimate = model.estimate(d("10000"), d("0.005")).unwrap();
    equal(estimate.impact_rate, "0.002");
    equal(estimate.impact_cost, "20");
    equal(estimate.capacity, "62500");
}

proptest! {
    #[test]
    fn estimated_cost_is_monotone_and_capacity_respects_budget(
        low in 0u32..1_000_000, extra in 0u32..1_000_000, bps in 1u32..100,
    ) {
        let model = ImpactModel::new(d("0.7"), d("0.032"), d("1000000")).unwrap();
        let budget = d(&format!("{bps}e-4"));
        let small = model.estimate(d(&low.to_string()), budget).unwrap();
        let large = model.estimate(d(&(low + extra).to_string()), budget).unwrap();
        prop_assert_ne!(small.impact_cost.compare(&large.impact_cost), Ordering::Greater);
        let at_capacity = model.estimate(small.capacity, budget).unwrap();
        prop_assert_ne!(at_capacity.impact_rate.compare(&budget), Ordering::Greater);
    }
}
