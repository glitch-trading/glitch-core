#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::{Arc, Barrier};

use glitch_engine::portfolio::{
    AccountBook, Exposure, Limit, Metric, PendingExposure, Rejection, Scope, Valuation,
};
use glitch_engine::position_plan::{InstrumentId, Product};
use glitch_num::Dec;
use glitch_risk::gap_stress::{
    self, DEFAULT_GAP_SIGMAS, GapBudget, GapError, GapLimits, GapRequest, GapScenario, Leg, Side,
    Volatility,
};
use glitch_risk::paper_reservations::Admission;

const NOW: u64 = 15;
const ESTIMATOR: &str = "ewma-0.94-hourly";

fn dec(value: &str) -> Dec {
    Dec::parse(value).unwrap()
}

fn instrument() -> InstrumentId {
    InstrumentId {
        venue: "paper".into(),
        network: "simulation".into(),
        native_id: "asset".into(),
        product: Product::Perpetual {},
    }
}

fn pending(strategy: &str, quantity: &str) -> Vec<PendingExposure> {
    vec![PendingExposure {
        exposure: Exposure {
            instrument: instrument(),
            strategy: strategy.into(),
            group: "group".into(),
            leg: "leg".into(),
            quantity: dec(quantity),
            margin: dec("1"),
            committed_cash: dec("0"),
        },
        fill_price_ceiling: dec("1"),
    }]
}

// keep: Notional 6000, stop 0.02 and 3 x sigma 0.01 model a gap loss of 300.
fn gap(strategy: &str, notional: &str, as_of_ms: u64) -> GapRequest {
    GapRequest {
        strategy: strategy.into(),
        group: "group".into(),
        legs: vec![Leg::Linear {
            product: gap_stress::Product::Perpetual,
            side: Side::Long,
            notional: dec(notional),
            stop: Some(dec("0.02")),
            volatility: Some(Volatility {
                sigma: dec("0.01"),
                estimator: ESTIMATOR.into(),
                as_of_ms,
            }),
            max_loss: None,
        }],
    }
}

// keep: Equity 10000: each strategy may hold 400 of gap loss, the account 500.
fn book(account_gross: &str) -> AccountBook {
    let scenario = GapScenario::new("gap-v1", ESTIMATOR, dec(DEFAULT_GAP_SIGMAS), 3).unwrap();
    let strategies = ["first", "second"].map(|name| (name.to_string(), dec("4")));
    let budget = GapBudget::new(
        scenario,
        dec("10000"),
        GapLimits {
            account_pct: dec("5"),
            strategy_pct: BTreeMap::from(strategies),
            group_pct: BTreeMap::from([("group".to_string(), dec("100"))]),
        },
    )
    .unwrap();
    let valuation = Valuation {
        quote_price: dec("1"),
        quote_to_account_fx: Some(dec("1")),
        observed_ms: 10,
    };
    AccountBook::new(
        10..=20,
        BTreeMap::from([(instrument(), valuation)]),
        vec![],
        vec![],
        vec![Limit {
            scope: Scope::Account,
            metric: Metric::Gross,
            maximum: dec(account_gross),
        }],
    )
    .unwrap()
    .with_gap_budget(budget)
}

fn gap_error(result: Result<Admission, Rejection>) -> GapError {
    match result {
        Err(Rejection::Gap(error)) => error,
        other => unreachable!("expected a gap rejection, got {other:?}"),
    }
}

#[test]
fn strategies_within_their_own_gap_limits_share_one_account_gap_limit() {
    let book = book("100");
    let start = Arc::new(Barrier::new(2));
    std::thread::scope(|threads| {
        let run = |id, strategy| {
            let (start, book) = (Arc::clone(&start), &book);
            threads.spawn(move || {
                start.wait();
                book.reserve_with_gap(NOW, pending(strategy, "1"), id, &gap(strategy, "6000", 14))
            })
        };
        let results = [run(1, "first"), run(2, "second")].map(|worker| worker.join().unwrap());
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let rejection = results.into_iter().find(Result::is_err).unwrap();
        let GapError::Exceeded(breach) = gap_error(rejection) else {
            unreachable!("expected the shared gap limit");
        };
        assert_eq!(breach.scope, gap_stress::Scope::Account);
        assert_eq!(breach.scenario, "gap-v1");
        for (actual, expected) in [
            (breach.limit, "500"),
            (breach.current, "300"),
            (breach.computed, "300"),
        ] {
            assert!(actual.compare(&dec(expected)).is_eq(), "{actual:?}");
        }
    });
}

#[test]
fn an_exposure_rejection_leaves_no_gap_hold() {
    let book = book("10");
    let request = gap("first", "6000", 14);
    assert!(matches!(
        book.reserve_with_gap(NOW, pending("first", "11"), 1, &request),
        Err(Rejection::LimitExceeded(_))
    ));
    assert_eq!(
        book.reserve_with_gap(NOW, pending("first", "5"), 1, &request)
            .unwrap(),
        Admission::Reserved
    );
    assert_eq!(
        book.reserve_with_gap(NOW, pending("second", "5"), 2, &gap("second", "4000", 14))
            .unwrap(),
        Admission::Reserved
    );
}

#[test]
fn a_gap_rejection_leaves_no_pending_exposure() {
    let book = book("10");
    assert!(matches!(
        gap_error(book.reserve_with_gap(NOW, pending("first", "10"), 1, &gap("first", "8020", 14))),
        GapError::Exceeded(breach) if breach.scope == gap_stress::Scope::Strategy("first".into())
    ));
    assert_eq!(
        book.reserve_with_gap(NOW, pending("first", "10"), 2, &gap("first", "8000", 14))
            .unwrap(),
        Admission::Reserved
    );
}

#[test]
fn a_replayed_reservation_adds_no_exposure() {
    let book = book("10");
    let request = gap("first", "2000", 14);
    for expected in [Admission::Reserved, Admission::Replay] {
        let admission = book.reserve_with_gap(NOW, pending("first", "6"), 1, &request);
        assert_eq!(admission.unwrap(), expected);
    }
    let next = gap("second", "2000", 14);
    assert!(
        book.reserve_with_gap(NOW, pending("second", "4"), 2, &next)
            .is_ok()
    );
    assert!(matches!(
        book.reserve_with_gap(NOW, pending("second", "1"), 3, &next),
        Err(Rejection::LimitExceeded(_))
    ));
}

#[test]
fn stale_volatility_and_bypasses_fail_closed() {
    let book = book("10");
    assert_eq!(
        gap_error(book.reserve_with_gap(NOW, pending("first", "1"), 1, &gap("first", "6000", 11))),
        GapError::StaleVolatility(0)
    );
    assert!(matches!(
        book.reserve(NOW, pending("first", "1")),
        Err(Rejection::GapRequestRequired)
    ));
    assert!(matches!(
        book.reserve_with_gap(NOW, pending("second", "1"), 2, &gap("first", "6000", 14)),
        Err(Rejection::InvalidExposure)
    ));
    let plain = AccountBook::new(10..=20, BTreeMap::new(), vec![], vec![], book_limits()).unwrap();
    assert!(matches!(
        plain.reserve_with_gap(NOW, pending("first", "1"), 3, &gap("first", "6000", 14)),
        Err(Rejection::InvalidPolicy)
    ));
}

fn book_limits() -> Vec<Limit> {
    vec![Limit {
        scope: Scope::Account,
        metric: Metric::Gross,
        maximum: dec("10"),
    }]
}
