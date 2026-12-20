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

// keep: Equity 10000: each strategy may hold 400 of gap loss, group "tight" 200, the account 500.
fn budget() -> GapBudget {
    let scenario = GapScenario::new("gap-v1", ESTIMATOR, dec(DEFAULT_GAP_SIGMAS), 3).unwrap();
    let strategies = ["first", "second"].map(|name| (name.to_string(), dec("4")));
    GapBudget::new(
        scenario,
        dec("10000"),
        GapLimits {
            account_pct: dec("5"),
            strategy_pct: BTreeMap::from(strategies),
            group_pct: BTreeMap::from([
                ("group".to_string(), dec("100")),
                ("tight".to_string(), dec("2")),
            ]),
        },
    )
    .unwrap()
}

fn plain_book(account_gross: &str, open_orders: Vec<PendingExposure>) -> AccountBook {
    let valuation = Valuation {
        quote_price: dec("1"),
        quote_to_account_fx: Some(dec("1")),
        observed_ms: 10,
    };
    AccountBook::new(
        10..=20,
        BTreeMap::from([(instrument(), valuation)]),
        vec![],
        open_orders,
        vec![Limit {
            scope: Scope::Account,
            metric: Metric::Gross,
            maximum: dec(account_gross),
        }],
    )
    .unwrap()
}

fn book(account_gross: &str) -> AccountBook {
    plain_book(account_gross, vec![])
        .with_gap_budget(budget())
        .unwrap()
}

fn in_group(
    group: &str,
    mut rows: Vec<PendingExposure>,
    mut request: GapRequest,
) -> (Vec<PendingExposure>, GapRequest) {
    for row in &mut rows {
        row.exposure.group = group.into();
    }
    request.group = group.into();
    (rows, request)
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

#[test]
fn gap_legs_must_cover_the_proposed_exposure() {
    let book = book("1000000");
    let understated =
        book.reserve_with_gap(NOW, pending("first", "900000"), 1, &gap("first", "1", 14));
    assert!(matches!(understated, Err(Rejection::InvalidExposure)));
    let short = book.reserve_with_gap(NOW, pending("first", "-100"), 2, &gap("first", "6000", 14));
    assert!(matches!(short, Err(Rejection::InvalidExposure)));
    let mut two_rows = pending("first", "100");
    two_rows.extend(pending("first", "100"));
    let missing_leg = book.reserve_with_gap(NOW, two_rows, 3, &gap("first", "6000", 14));
    assert!(matches!(missing_leg, Err(Rejection::InvalidExposure)));
    let mut spot = gap("first", "6000", 14);
    for leg in &mut spot.legs {
        if let Leg::Linear { product, .. } = leg {
            *product = gap_stress::Product::Spot;
        }
    }
    let wrong_product = book.reserve_with_gap(NOW, pending("first", "100"), 4, &spot);
    assert!(matches!(wrong_product, Err(Rejection::InvalidExposure)));
    // keep: Rejected bindings hold neither budget, so the exact exposure still fits the full strategy limit.
    assert_eq!(
        book.reserve_with_gap(NOW, pending("first", "8000"), 1, &gap("first", "8000", 14))
            .unwrap(),
        Admission::Reserved
    );
}

#[test]
fn a_replay_with_different_exposure_conflicts() {
    let book = book("10000");
    let request = gap("first", "6000", 14);
    assert_eq!(
        book.reserve_with_gap(NOW, pending("first", "6000"), 1, &request)
            .unwrap(),
        Admission::Reserved
    );
    assert_eq!(
        gap_error(book.reserve_with_gap(NOW, pending("first", "500000"), 1, &request)),
        GapError::Conflict
    );
    assert_eq!(
        book.reserve_with_gap(
            NOW,
            pending("second", "4000"),
            2,
            &gap("second", "4000", 14)
        )
        .unwrap(),
        Admission::Reserved
    );
}

#[test]
fn a_gap_budget_refuses_a_book_with_existing_exposure() {
    let refused = plain_book("10000", pending("first", "1")).with_gap_budget(budget());
    assert!(matches!(refused, Err(Rejection::UnseededGapBudget)));
}

#[test]
fn the_group_gap_limit_applies_through_the_book() {
    let book = book("100000");
    let (rows, request) = in_group("tight", pending("first", "3000"), gap("first", "3000", 14));
    assert_eq!(
        book.reserve_with_gap(NOW, rows, 1, &request).unwrap(),
        Admission::Reserved
    );
    let (rows, request) = in_group(
        "tight",
        pending("second", "2000"),
        gap("second", "2000", 14),
    );
    assert!(matches!(
        gap_error(book.reserve_with_gap(NOW, rows, 2, &request)),
        GapError::Exceeded(breach) if breach.scope == gap_stress::Scope::Group("tight".into())
    ));
}
