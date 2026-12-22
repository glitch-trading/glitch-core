#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Barrier;
use std::thread;

use glitch_num::Dec;
use glitch_risk::gap_stress::{
    DEFAULT_ESTIMATOR, DEFAULT_ESTIMATOR_LAMBDA, DEFAULT_GAP_SIGMAS, GapBudget, GapError,
    GapLimits, GapRejection, GapRequest, GapScenario, Leg, PeriodReturn, Product, Scope, Side,
    Volatility,
};
use glitch_risk::paper_reservations::Admission;

const NOW: u64 = 10_000_000;
const MAX_AGE: u64 = 3_600_000;
const ESTIMATOR: &str = "ewma-0.94-hourly";

fn dec(text: &str) -> Dec {
    Dec::parse(text).unwrap()
}

fn assert_dec(actual: Dec, expected: &str) {
    assert!(
        actual.compare(&dec(expected)).is_eq(),
        "{actual:?} != {expected}"
    );
}

fn scenario() -> GapScenario {
    GapScenario::new("gap-v1", ESTIMATOR, dec(DEFAULT_GAP_SIGMAS), MAX_AGE).unwrap()
}

fn vol(sigma: &str, as_of_ms: u64) -> Option<Volatility> {
    Some(Volatility {
        sigma: dec(sigma),
        estimator: ESTIMATOR.into(),
        as_of_ms,
    })
}

fn linear(product: Product, side: Side, notional: &str, stop: Option<&str>, sigma: &str) -> Leg {
    Leg::Linear {
        product,
        side,
        notional: dec(notional),
        stop: stop.map(dec),
        volatility: vol(sigma, NOW - 60_000),
        max_loss: None,
    }
}

fn perp(side: Side, notional: &str, stop: &str, sigma: &str) -> Leg {
    linear(Product::Perpetual, side, notional, Some(stop), sigma)
}

fn request(strategy: &str, group: &str, legs: Vec<Leg>) -> GapRequest {
    GapRequest {
        strategy: strategy.into(),
        group: group.into(),
        legs,
    }
}

fn budget(account_pct: &str, strategies: &[(&str, &str)], groups: &[(&str, &str)]) -> GapBudget {
    let map = |entries: &[(&str, &str)]| {
        entries
            .iter()
            .map(|(name, pct)| ((*name).to_string(), dec(pct)))
            .collect::<BTreeMap<_, _>>()
    };
    GapBudget::new(
        scenario(),
        dec("10000"),
        GapLimits {
            account_pct: dec(account_pct),
            strategy_pct: map(strategies),
            group_pct: map(groups),
        },
    )
    .unwrap()
}

fn err(result: Result<Dec, GapError>) -> GapError {
    result.unwrap_err()
}

fn exceeded<T: std::fmt::Debug>(result: Result<T, GapError>) -> GapRejection {
    match result.unwrap_err() {
        GapError::Exceeded(rejection) => *rejection,
        other => unreachable!("expected a gap-limit rejection, got {other:?}"),
    }
}

#[test]
fn computes_gap_loss_for_each_leg_kind() {
    let scenario = scenario();
    let cases = [
        (perp(Side::Long, "1000", "0.02", "0.01"), "50"),
        (perp(Side::Short, "1000", "0.02", "0.01"), "50"),
        (
            linear(Product::Spot, Side::Long, "1000", Some("0.02"), "0.01"),
            "50",
        ),
        (
            linear(Product::Spot, Side::Long, "1000", Some("0.5"), "0.3"),
            "1000",
        ),
        (perp(Side::Long, "1000", "0.5", "0.3"), "1000"),
        (perp(Side::Short, "1000", "0.5", "0.3"), "1400"),
        (
            Leg::Linear {
                product: Product::Perpetual,
                side: Side::Short,
                notional: dec("1000"),
                stop: None,
                volatility: None,
                max_loss: None,
            },
            "1000",
        ),
        (
            Leg::Binary {
                max_loss: dec("37.5"),
            },
            "37.5",
        ),
    ];
    for (leg, expected) in cases {
        assert_dec(scenario.group_loss(&[leg], NOW).unwrap(), expected);
    }
    assert_dec(
        scenario
            .group_loss(
                &[perp(Side::Long, "1", "0.1", "0.0000000000000000000000001")],
                NOW,
            )
            .unwrap(),
        "0.100000000000000000000001",
    );
}

fn capped(side: Side, stop: Option<&str>, volatility: Option<Volatility>, cap: &str) -> Leg {
    Leg::Linear {
        product: Product::Perpetual,
        side,
        notional: dec("1000"),
        stop: stop.map(dec),
        volatility,
        max_loss: Some(dec(cap)),
    }
}

#[test]
fn a_declared_cap_bounds_the_leg_but_never_waives_the_stop_inputs() {
    let scenario = scenario();
    let fresh = || vol("0.3", NOW - 60_000);
    for (leg, expected) in [
        (capped(Side::Short, None, None, "200"), "200"),
        (capped(Side::Long, None, None, "1500"), "1000"),
        (capped(Side::Short, Some("0.5"), fresh(), "300"), "300"),
        (capped(Side::Short, Some("0.5"), fresh(), "1400"), "1400"),
        (
            capped(Side::Short, Some("0.02"), vol("0.01", NOW), "2000"),
            "50",
        ),
    ] {
        assert_dec(scenario.group_loss(&[leg], NOW).unwrap(), expected);
    }
    for (leg, error) in [
        (
            capped(Side::Long, Some("0.02"), None, "10"),
            GapError::MissingVolatility(0),
        ),
        (
            capped(Side::Long, Some("0.02"), vol("0.01", 0), "10"),
            GapError::StaleVolatility(0),
        ),
        (capped(Side::Long, None, None, "0"), GapError::InvalidLeg(0)),
        (
            capped(Side::Long, None, None, "-1"),
            GapError::InvalidLeg(0),
        ),
    ] {
        assert_eq!(err(scenario.group_loss(&[leg], NOW)), error);
    }

    let budget = budget("5", &[("s", "5")], &[("g", "5")]);
    let uncapped = request(
        "s",
        "g",
        vec![linear(
            Product::Perpetual,
            Side::Short,
            "1000",
            None,
            "0.01",
        )],
    );
    let rejection = exceeded(budget.reserve(1, &uncapped, NOW));
    assert_dec(rejection.computed, "1000");
    assert_dec(rejection.limit, "500");
    let within = request("s", "g", vec![capped(Side::Short, None, None, "500")]);
    assert_eq!(budget.reserve(2, &within, NOW), Ok(Admission::Reserved));
    let changed = request("s", "g", vec![capped(Side::Short, None, None, "400")]);
    assert_eq!(budget.reserve(2, &changed, NOW), Err(GapError::Conflict));
}

#[test]
fn sums_legs_alone_and_gives_an_unfilled_hedge_no_credit() {
    let scenario = scenario();
    let long = perp(Side::Long, "1000", "0.02", "0.01");
    let hedge = perp(Side::Short, "1000", "0.02", "0.01");
    let binary = Leg::Binary {
        max_loss: dec("20"),
    };
    assert_dec(
        scenario.group_loss(&[long, hedge, binary], NOW).unwrap(),
        "120",
    );
}

#[test]
fn rejects_invalid_legs_and_scenarios() {
    let scenario = scenario();
    for leg in [
        linear(Product::Spot, Side::Short, "1000", Some("0.02"), "0.01"),
        perp(Side::Long, "0", "0.02", "0.01"),
        perp(Side::Long, "1000", "0", "0.01"),
        perp(Side::Long, "1000", "1", "0.01"),
        Leg::Binary { max_loss: dec("0") },
    ] {
        assert_eq!(
            err(scenario.group_loss(&[leg], NOW)),
            GapError::InvalidLeg(0)
        );
    }
    assert_eq!(err(scenario.group_loss(&[], NOW)), GapError::InvalidLeg(0));
    for (version, estimator, k, age) in [
        ("", ESTIMATOR, "3", MAX_AGE),
        ("gap-v1", " ", "3", MAX_AGE),
        ("gap-v1", ESTIMATOR, "0", MAX_AGE),
        ("gap-v1", ESTIMATOR, "3", 0),
    ] {
        assert!(matches!(
            GapScenario::new(version, estimator, dec(k), age),
            Err(GapError::InvalidScenario)
        ));
    }
}

#[test]
fn stale_or_missing_volatility_fails_closed() {
    let scenario = scenario();
    let with = |volatility| Leg::Linear {
        product: Product::Perpetual,
        side: Side::Long,
        notional: dec("1000"),
        stop: Some(dec("0.02")),
        volatility,
        max_loss: None,
    };
    let other_estimator = Some(Volatility {
        sigma: dec("0.01"),
        estimator: "realized-daily".into(),
        as_of_ms: NOW,
    });
    let good = perp(Side::Long, "1", "0.02", "0.01");
    for (leg, error) in [
        (with(None), GapError::MissingVolatility(1)),
        (with(other_estimator), GapError::MissingVolatility(1)),
        (with(vol("0", NOW)), GapError::MissingVolatility(1)),
        (
            with(vol("0.01", NOW - MAX_AGE - 1)),
            GapError::StaleVolatility(1),
        ),
        (with(vol("0.01", NOW + 1)), GapError::StaleVolatility(1)),
    ] {
        assert_eq!(err(scenario.group_loss(&[good.clone(), leg], NOW)), error);
    }
    assert_dec(
        scenario
            .group_loss(&[with(vol("0.01", NOW - MAX_AGE))], NOW)
            .unwrap(),
        "50",
    );

    let budget = budget("5", &[("s", "5")], &[("g", "5")]);
    let stale = request("s", "g", vec![with(vol("0.01", 0))]);
    assert_eq!(
        budget.reserve(1, &stale, NOW),
        Err(GapError::StaleVolatility(0))
    );
    assert_eq!(
        budget.reserve(1, &stale, NOW),
        Err(GapError::StaleVolatility(0))
    );
}

#[test]
fn admits_at_the_limit_and_rejects_above_it_with_the_reason() {
    let budget = budget("1", &[("s", "5")], &[("g", "5")]);
    let at_limit = request("s", "g", vec![perp(Side::Long, "2000", "0.02", "0.01")]);
    assert_dec(budget.preview(&at_limit, NOW).unwrap(), "100");
    let above = request(
        "s",
        "g",
        vec![perp(Side::Long, "2000.0002", "0.02", "0.01")],
    );
    let rejection = exceeded(budget.preview(&above, NOW));
    assert_eq!(rejection.scope, Scope::Account);
    assert_eq!(rejection.scenario, "gap-v1");
    assert_eq!(rejection.estimator, ESTIMATOR);
    assert_dec(rejection.gap_sigmas, "3");
    assert_dec(rejection.max_gap_loss_pct, "1");
    assert_dec(rejection.limit, "100");
    assert_dec(rejection.current, "0");
    assert_dec(rejection.computed, "100.00001");

    assert_eq!(budget.reserve(1, &at_limit, NOW), Ok(Admission::Reserved));
    let more = request(
        "s",
        "g",
        vec![Leg::Binary {
            max_loss: dec("0.01"),
        }],
    );
    let rejection = exceeded(budget.reserve(2, &more, NOW));
    assert_dec(rejection.current, "100");
    assert_dec(rejection.computed, "0.01");
    assert_eq!(
        budget.reserve(2, &more, NOW),
        Err(GapError::Exceeded(Box::new(rejection)))
    );
    assert_eq!(budget.reserve(1, &at_limit, NOW), Ok(Admission::Replay));
    assert_eq!(budget.reserve(1, &more, NOW), Err(GapError::Conflict));

    budget.release(1).unwrap();
    assert_eq!(budget.reserve(3, &more, NOW), Ok(Admission::Reserved));
    assert_eq!(budget.release(2), Err(GapError::UnknownDecision));
}

#[test]
fn applies_the_strictest_scope_and_rejects_missing_limits() {
    let budget = budget("10", &[("s", "2")], &[("g", "0.5")]);
    let leg = || perp(Side::Long, "1200", "0.02", "0.01");
    assert_eq!(
        exceeded(budget.preview(&request("s", "g", vec![leg()]), NOW)).scope,
        Scope::Group("g".into())
    );
    assert_eq!(
        err(budget.preview(&request("unknown", "g", vec![leg()]), NOW)),
        GapError::InvalidLimit
    );
    assert_eq!(
        err(budget.preview(&request("s", "unknown", vec![leg()]), NOW)),
        GapError::InvalidLimit
    );
    for pct in ["0", "100.1"] {
        assert!(matches!(
            GapBudget::new(
                scenario(),
                dec("10000"),
                GapLimits {
                    account_pct: dec(pct),
                    strategy_pct: BTreeMap::new(),
                    group_pct: BTreeMap::new(),
                },
            ),
            Err(GapError::InvalidLimit)
        ));
    }
}

#[test]
fn two_strategies_within_their_own_limits_cannot_both_exceed_the_shared_limit() {
    let budget = budget(
        "1.5",
        &[("a", "1"), ("b", "1")],
        &[("ga", "1"), ("gb", "1")],
    );
    let first = request("a", "ga", vec![perp(Side::Long, "2000", "0.02", "0.01")]);
    let second = request("b", "gb", vec![perp(Side::Short, "2000", "0.02", "0.01")]);
    assert!(budget.preview(&first, NOW).is_ok());
    assert!(budget.preview(&second, NOW).is_ok());

    let barrier = Barrier::new(2);
    let [one, two] = thread::scope(|scope| {
        let run = |id, request: &GapRequest| {
            barrier.wait();
            budget.reserve(id, request, NOW)
        };
        let handle = scope.spawn(move || run(1, &first));
        let two = run(2, &second);
        [handle.join().unwrap(), two]
    });
    let outcomes = [&one, &two];
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| ***outcome == Ok(Admission::Reserved))
            .count(),
        1
    );
    let rejected = outcomes
        .into_iter()
        .find(|outcome| outcome.is_err())
        .unwrap()
        .clone();
    let rejection = exceeded(rejected);
    assert_eq!(rejection.scope, Scope::Account);
    assert_dec(rejection.limit, "150");
    assert_dec(rejection.current, "100");
    assert_dec(rejection.computed, "100");
}

#[test]
fn revalues_on_volatility_change_and_blocks_further_increases() {
    let budget = budget("1", &[("s", "1")], &[("g", "1")]);
    let held = request("s", "g", vec![perp(Side::Long, "1000", "0.02", "0.01")]);
    assert_eq!(budget.reserve(1, &held, NOW), Ok(Admission::Reserved));

    let small = request(
        "s",
        "g",
        vec![Leg::Binary {
            max_loss: dec("50"),
        }],
    );
    assert!(budget.preview(&small, NOW).is_ok());
    assert_eq!(
        err(budget.revalue(1, &[vol("0.03", 0)], NOW)),
        GapError::StaleVolatility(0)
    );
    assert_eq!(err(budget.preview(&small, NOW)), GapError::Unverified(1));

    let rejection = exceeded(budget.revalue(1, &[vol("0.03", NOW)], NOW));
    assert_dec(rejection.computed, "110");
    assert_eq!(rejection.scope, Scope::Strategy("s".into()));
    assert_dec(exceeded(budget.preview(&small, NOW)).current, "110");

    assert_dec(budget.revalue(1, &[vol("0.01", NOW)], NOW).unwrap(), "50");
    assert!(budget.preview(&small, NOW).is_ok());
    assert_eq!(err(budget.revalue(1, &[], NOW)), GapError::Conflict);
    assert_eq!(
        err(budget.revalue(9, &[vol("0.01", NOW)], NOW)),
        GapError::UnknownDecision
    );
}

#[test]
fn a_seed_above_the_limit_is_held_and_blocks_increases_without_an_id() {
    let budget = budget("1", &[("s", "100")], &[("g", "100")]);
    let held = request("s", "g", vec![perp(Side::Long, "4000", "0.02", "0.01")]);
    assert_dec(budget.seed(&held, NOW).unwrap(), "200");
    let small = request("s", "g", vec![perp(Side::Long, "100", "0.02", "0.01")]);
    let rejection = exceeded(budget.reserve(1, &small, NOW));
    assert_eq!(rejection.scope, Scope::Account);
    assert_dec(rejection.current, "200");
    assert_eq!(
        err(budget.revalue(0, &[vol("0.01", NOW)], NOW)),
        GapError::UnknownDecision
    );
    assert_eq!(budget.release(0), Err(GapError::UnknownDecision));
    let stale = request("s", "g", vec![perp(Side::Long, "1", "0.02", "0.01")]);
    assert_eq!(
        err(budget.seed(&stale, NOW + MAX_AGE)),
        GapError::StaleVolatility(0)
    );
}

#[test]
fn an_unverified_hold_blocks_increases_until_revalued_or_released() {
    let budget = budget("5", &[("s", "5"), ("t", "5")], &[("g", "5"), ("h", "5")]);
    let held = request("s", "g", vec![perp(Side::Long, "1000", "0.02", "0.01")]);
    let other = request("t", "h", vec![perp(Side::Long, "100", "0.02", "0.01")]);
    assert_eq!(budget.reserve(1, &held, NOW), Ok(Admission::Reserved));

    assert_eq!(
        err(budget.revalue(1, &[None], NOW)),
        GapError::MissingVolatility(0)
    );
    assert_eq!(err(budget.preview(&other, NOW)), GapError::Unverified(1));
    assert_eq!(budget.reserve(2, &other, NOW), Err(GapError::Unverified(1)));
    assert_eq!(budget.reserve(2, &other, NOW), Err(GapError::Unverified(1)));

    assert_dec(budget.revalue(1, &[vol("0.02", NOW)], NOW).unwrap(), "80");
    assert_eq!(budget.reserve(3, &other, NOW), Ok(Admission::Reserved));

    assert_eq!(
        err(budget.revalue(1, &[vol("0.02", NOW + 1)], NOW)),
        GapError::StaleVolatility(0)
    );
    assert_eq!(err(budget.preview(&other, NOW)), GapError::Unverified(1));
    budget.release(1).unwrap();
    assert_eq!(budget.reserve(4, &other, NOW), Ok(Admission::Reserved));
}

#[test]
fn a_retried_reservation_replays_after_revalue() {
    let budget = budget("5", &[("s", "5")], &[("g", "5")]);
    let held = request("s", "g", vec![perp(Side::Long, "1000", "0.02", "0.01")]);
    assert_eq!(budget.reserve(1, &held, NOW), Ok(Admission::Reserved));
    assert_dec(budget.revalue(1, &[vol("0.02", NOW)], NOW).unwrap(), "80");
    assert_eq!(budget.reserve(1, &held, NOW), Ok(Admission::Replay));
    let revalued = request(
        "s",
        "g",
        vec![Leg::Linear {
            product: Product::Perpetual,
            side: Side::Long,
            notional: dec("1000"),
            stop: Some(dec("0.02")),
            volatility: vol("0.02", NOW),
            max_loss: None,
        }],
    );
    assert_eq!(budget.reserve(1, &revalued, NOW), Err(GapError::Conflict));
    let small = request(
        "s",
        "g",
        vec![Leg::Binary {
            max_loss: dec("421"),
        }],
    );
    assert_dec(exceeded(budget.preview(&small, NOW)).current, "80");
}

#[test]
fn rejects_invalid_revalues() {
    let budget = budget("5", &[("s", "5")], &[("g", "5")]);
    let held = request(
        "s",
        "g",
        vec![
            perp(Side::Long, "1000", "0.02", "0.01"),
            Leg::Binary {
                max_loss: dec("10"),
            },
        ],
    );
    assert_eq!(budget.reserve(1, &held, NOW), Ok(Admission::Reserved));
    assert_eq!(
        err(budget.revalue(1, &[vol("0.02", NOW), vol("0.02", NOW)], NOW)),
        GapError::InvalidLeg(1)
    );
    assert!(budget.reserve(2, &held, NOW).is_ok());
    budget.release(1).unwrap();
    assert_eq!(
        err(budget.revalue(1, &[vol("0.02", NOW), None], NOW)),
        GapError::UnknownDecision
    );
}

#[test]
fn rejects_invalid_budgets() {
    let limits = |strategy: &str, group: &str| GapLimits {
        account_pct: dec("5"),
        strategy_pct: BTreeMap::from([("s".to_string(), dec(strategy))]),
        group_pct: BTreeMap::from([("g".to_string(), dec(group))]),
    };
    for equity in ["0", "-1"] {
        assert!(matches!(
            GapBudget::new(scenario(), dec(equity), limits("5", "5")),
            Err(GapError::InvalidLimit)
        ));
    }
    for (strategy, group) in [("0", "5"), ("100.1", "5"), ("5", "0"), ("5", "100.1")] {
        assert!(matches!(
            GapBudget::new(scenario(), dec("10000"), limits(strategy, group)),
            Err(GapError::InvalidLimit)
        ));
    }
    assert!(GapBudget::new(scenario(), dec("10000"), limits("100", "100")).is_ok());
}

fn returns(samples: &[(&str, u64)]) -> Vec<PeriodReturn> {
    samples
        .iter()
        .map(|(value, closed_ms)| PeriodReturn {
            value: dec(value),
            closed_ms: *closed_ms,
        })
        .collect()
}

#[test]
fn the_default_estimator_feeds_the_scenario_from_completed_returns() {
    let closed = NOW - 60_000;
    let estimate = Volatility::ewma(dec("0.0001"), &returns(&[("0.01", closed)]), NOW).unwrap();
    assert_dec(estimate.sigma, "0.01");
    assert_eq!(estimate.estimator, DEFAULT_ESTIMATOR);
    assert_eq!(estimate.as_of_ms, closed);

    let default = GapScenario::new(
        "gap-v1",
        DEFAULT_ESTIMATOR,
        dec(DEFAULT_GAP_SIGMAS),
        MAX_AGE,
    )
    .unwrap();
    let leg = |volatility: Volatility| Leg::Linear {
        product: Product::Perpetual,
        side: Side::Long,
        notional: dec("1000"),
        stop: Some(dec("0.02")),
        volatility: Some(volatility),
        max_loss: None,
    };
    assert_dec(
        default.group_loss(&[leg(estimate.clone())], NOW).unwrap(),
        "50",
    );
    assert_eq!(
        default
            .group_loss(&[leg(estimate.clone())], closed + MAX_AGE + 1)
            .err(),
        Some(GapError::StaleVolatility(0))
    );
    assert_eq!(
        scenario().group_loss(&[leg(estimate)], NOW).err(),
        Some(GapError::MissingVolatility(0))
    );
}

#[test]
fn the_default_estimator_rounds_sigma_up() {
    let samples = returns(&[("0.02", NOW - 2), ("-0.01", NOW - 1)]);
    let sigma = Volatility::ewma(dec("0.0001"), &samples, NOW)
        .unwrap()
        .sigma;
    let variance = dec("0.00011692");
    let below = sigma.checked_sub(&dec("1e-24")).unwrap();
    assert!(
        sigma
            .checked_mul(&sigma)
            .unwrap()
            .compare(&variance)
            .is_ge()
    );
    assert!(
        below
            .checked_mul(&below)
            .unwrap()
            .compare(&variance)
            .is_lt()
    );
}

#[test]
fn the_default_estimator_rejects_unusable_history() {
    let rejected = |seed: &str, samples: &[(&str, u64)]| {
        assert_eq!(
            Volatility::ewma(dec(seed), &returns(samples), NOW).map(|_| ()),
            Err(GapError::InvalidVolatility),
            "seed {seed}, samples {samples:?}"
        );
    };
    rejected("0.0001", &[]);
    rejected("0.0001", &[("0.01", NOW + 1)]);
    rejected("0.0001", &[("0.01", NOW - 1), ("0.01", NOW - 1)]);
    rejected("0.0001", &[("0.01", NOW - 1), ("0.01", NOW - 2)]);
    rejected("-0.0001", &[("0.01", NOW - 1)]);
    rejected("0", &[("0", NOW - 1)]);
}

#[test]
fn the_default_estimator_accepts_a_return_closing_at_the_decision() {
    let estimate = Volatility::ewma(dec("0.0001"), &returns(&[("0.01", NOW)]), NOW).unwrap();
    assert_dec(estimate.sigma, "0.01");
    assert_eq!(estimate.as_of_ms, NOW);
}

#[test]
fn the_default_estimator_keeps_an_arithmetic_failure_distinct() {
    assert_eq!(
        Volatility::ewma(dec("0.0001"), &returns(&[("1e60", NOW - 1)]), NOW).map(|_| ()),
        Err(GapError::Arithmetic)
    );
}

#[test]
fn the_default_estimator_id_names_its_lambda() {
    assert_eq!(
        DEFAULT_ESTIMATOR,
        format!("ewma-lambda-{DEFAULT_ESTIMATOR_LAMBDA}-v1")
    );
}
