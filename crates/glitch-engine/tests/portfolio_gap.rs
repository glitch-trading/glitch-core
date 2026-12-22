#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::{Arc, Barrier};

use glitch_engine::portfolio::{
    AccountBook, Exposure, GapPolicy, Limit, Metric, PendingExposure, Rejection, Scope, Valuation,
};
use glitch_engine::position_plan::{InstrumentId, Product};
use glitch_num::Dec;
use glitch_risk::gap_stress::{
    self, DEFAULT_GAP_SIGMAS, GapBudget, GapError, GapLimits, GapScenario, Volatility,
};
use glitch_risk::paper_reservations::Admission;

const NOW: u64 = 15;
const ESTIMATOR: &str = "ewma-0.94-hourly";
const STOP: Option<&str> = Some("0.02");

fn dec(value: &str) -> Dec {
    Dec::parse(value).unwrap()
}

fn instrument(product: Product) -> InstrumentId {
    InstrumentId {
        venue: "paper".into(),
        network: "simulation".into(),
        native_id: "asset".into(),
        product,
    }
}

fn perp() -> InstrumentId {
    instrument(Product::Perpetual {})
}

fn on(id: InstrumentId, strategy: &str, quantity: &str) -> PendingExposure {
    PendingExposure {
        exposure: Exposure {
            instrument: id,
            strategy: strategy.into(),
            group: "group".into(),
            leg: "leg".into(),
            quantity: dec(quantity),
            margin: dec("1"),
            committed_cash: dec("0"),
        },
        fill_price_ceiling: dec("1"),
    }
}

// keep: Price 1 makes notional equal quantity; with stop 0.02 and 3 x feed sigma 0.01 the gap loss is 5% of it.
fn pending(strategy: &str, quantity: &str) -> Vec<PendingExposure> {
    vec![on(perp(), strategy, quantity)]
}

fn stops(stop: Option<&str>) -> Vec<Option<Dec>> {
    vec![stop.map(dec)]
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

fn plain_book(
    account_gross: &str,
    confirmed: Vec<Exposure>,
    open_orders: Vec<PendingExposure>,
) -> AccountBook {
    let products = [
        Product::Perpetual {},
        Product::Spot {},
        Product::Future { expiry_ms: 100 },
        Product::Binary {
            condition_id: "condition".into(),
            outcome_token: "yes".into(),
        },
    ];
    let valuations = products.map(|product| {
        let valuation = Valuation {
            quote_price: dec("1"),
            quote_to_account_fx: Some(dec("1")),
            observed_ms: 10,
        };
        (instrument(product), valuation)
    });
    AccountBook::new(
        10..=20,
        BTreeMap::from(valuations),
        confirmed,
        open_orders,
        vec![Limit {
            scope: Scope::Account,
            metric: Metric::Gross,
            maximum: dec(account_gross),
        }],
    )
    .unwrap()
}

fn policy(account: &str, as_of_ms: Option<u64>, held_stops: Vec<Option<Dec>>) -> GapPolicy {
    let feed = as_of_ms.map(|as_of_ms| {
        let sigma = Volatility {
            sigma: dec("0.01"),
            estimator: ESTIMATOR.into(),
            as_of_ms,
        };
        [perp(), instrument(Product::Spot {})].map(|id| (id, sigma.clone()))
    });
    GapPolicy {
        account: account.into(),
        budget: budget(),
        volatility: feed.map(BTreeMap::from).unwrap_or_default(),
        held_stops,
        now_ms: NOW,
    }
}

fn book(account: &str, account_gross: &str) -> AccountBook {
    plain_book(account_gross, vec![], vec![])
        .with_gap_budget(policy(account, Some(14), vec![]))
        .unwrap()
}

fn in_group(group: &str, mut rows: Vec<PendingExposure>) -> Vec<PendingExposure> {
    for row in &mut rows {
        row.exposure.group = group.into();
    }
    rows
}

fn gap_error(result: Result<Admission, Rejection>) -> GapError {
    match result {
        Err(Rejection::Gap(error)) => error,
        other => unreachable!("expected a gap rejection, got {other:?}"),
    }
}

fn exceeded(result: Result<Admission, Rejection>) -> gap_stress::GapRejection {
    match gap_error(result) {
        GapError::Exceeded(breach) => *breach,
        other => unreachable!("expected a gap limit breach, got {other:?}"),
    }
}

fn assert_dec(actual: Dec, expected: &str) {
    assert!(actual.compare(&dec(expected)).is_eq(), "{actual:?}");
}

#[test]
fn strategies_within_their_own_gap_limits_share_one_account_gap_limit() {
    let book = book("shared", "100000");
    let start = Arc::new(Barrier::new(2));
    std::thread::scope(|threads| {
        let run = |id, strategy| {
            let (start, book) = (Arc::clone(&start), &book);
            threads.spawn(move || {
                start.wait();
                book.reserve_with_gap(NOW, pending(strategy, "6000"), id, &stops(STOP))
            })
        };
        let results = [run(1, "first"), run(2, "second")].map(|worker| worker.join().unwrap());
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let breach = exceeded(results.into_iter().find(Result::is_err).unwrap());
        assert_eq!(breach.scope, gap_stress::Scope::Account);
        assert_eq!(breach.scenario, "gap-v1");
        assert_dec(breach.limit, "500");
        assert_dec(breach.current, "300");
        assert_dec(breach.computed, "300");
    });
}

#[test]
fn an_exposure_rejection_leaves_no_gap_hold() {
    let book = book("exposure-rejection", "10000");
    assert!(matches!(
        book.reserve_with_gap(NOW, pending("first", "11000"), 1, &stops(Some("0.0001"))),
        Err(Rejection::LimitExceeded(_))
    ));
    assert_eq!(
        book.reserve_with_gap(NOW, pending("first", "6000"), 1, &stops(STOP))
            .unwrap(),
        Admission::Reserved
    );
    assert_eq!(
        book.reserve_with_gap(NOW, pending("second", "4000"), 2, &stops(STOP))
            .unwrap(),
        Admission::Reserved
    );
}

#[test]
fn a_gap_rejection_leaves_no_pending_exposure() {
    let book = book("gap-rejection", "8000");
    let breach =
        exceeded(book.reserve_with_gap(NOW, pending("first", "7000"), 1, &stops(Some("0.03"))));
    assert_eq!(breach.scope, gap_stress::Scope::Strategy("first".into()));
    assert_eq!(
        book.reserve_with_gap(NOW, pending("first", "8000"), 2, &stops(STOP))
            .unwrap(),
        Admission::Reserved
    );
}

#[test]
fn a_replayed_reservation_adds_no_exposure() {
    let book = book("replay", "10000");
    for expected in [Admission::Reserved, Admission::Replay] {
        let admission = book.reserve_with_gap(NOW, pending("first", "4000"), 1, &stops(STOP));
        assert_eq!(admission.unwrap(), expected);
    }
    assert_eq!(
        book.reserve_with_gap(NOW, pending("second", "6000"), 2, &stops(STOP))
            .unwrap(),
        Admission::Reserved
    );
}

#[test]
fn stale_volatility_and_bypasses_fail_closed() {
    let book = plain_book("10000", vec![], vec![])
        .with_gap_budget(policy("stale", Some(11), vec![]))
        .unwrap();
    assert_eq!(
        gap_error(book.reserve_with_gap(NOW, pending("first", "100"), 1, &stops(STOP))),
        GapError::StaleVolatility(0)
    );
    assert!(matches!(
        book.reserve(NOW, pending("first", "1")),
        Err(Rejection::GapRequestRequired)
    ));
    let mut mixed = pending("first", "1");
    mixed.extend(pending("second", "1"));
    let rejected = [
        book.reserve_with_gap(NOW, mixed, 2, &[None, None]),
        book.reserve_with_gap(NOW, pending("first", "1"), 3, &[]),
        book.reserve_with_gap(NOW, vec![], 4, &[]),
    ];
    for result in rejected {
        assert!(
            matches!(result, Err(Rejection::InvalidExposure)),
            "{result:?}"
        );
    }
    let plain = plain_book("10000", vec![], vec![]);
    assert!(matches!(
        plain.reserve_with_gap(NOW, pending("first", "1"), 5, &stops(STOP)),
        Err(Rejection::InvalidPolicy)
    ));
}

#[test]
fn callers_cannot_shrink_the_gap_loss_below_the_book_feed() {
    let book = book("understated", "1000000");
    let breach = exceeded(book.reserve_with_gap(
        NOW,
        pending("first", "900000"),
        1,
        &stops(Some("0.000001")),
    ));
    assert_dec(breach.computed, "27000.9");
    assert_dec(breach.limit, "400");
    let breach = exceeded(book.reserve_with_gap(NOW, pending("first", "900000"), 2, &stops(None)));
    assert_dec(breach.computed, "900000");
    assert_eq!(
        gap_error(book.reserve_with_gap(NOW, pending("first", "-100"), 3, &stops(Some("0")))),
        GapError::InvalidLeg(0)
    );
    let unfed = plain_book("10000", vec![], vec![])
        .with_gap_budget(policy("unfed", None, vec![]))
        .unwrap();
    assert_eq!(
        gap_error(unfed.reserve_with_gap(NOW, pending("first", "100"), 1, &stops(STOP))),
        GapError::MissingVolatility(0)
    );
}

#[test]
fn short_perpetuals_spot_buys_and_spot_sells_are_supported_but_other_rows_are_rejected() {
    let book = book("products", "100000");
    let short = book.reserve_with_gap(NOW, pending("first", "-4000"), 1, &stops(STOP));
    assert_eq!(short.unwrap(), Admission::Reserved);
    let spot = instrument(Product::Spot {});
    let buy = book.reserve_with_gap(
        NOW,
        vec![on(spot.clone(), "second", "4000")],
        2,
        &stops(STOP),
    );
    assert_eq!(buy.unwrap(), Admission::Reserved);
    let unsupported = [
        on(
            instrument(Product::Future { expiry_ms: 100 }),
            "second",
            "1",
        ),
        on(
            instrument(Product::Binary {
                condition_id: "condition".into(),
                outcome_token: "yes".into(),
            }),
            "second",
            "1",
        ),
    ];
    for (id, row) in (3..).zip(unsupported) {
        let expected = row.exposure.instrument.clone();
        let result = book.reserve_with_gap(NOW, vec![row], id, &stops(STOP));
        assert!(
            matches!(&result, Err(Rejection::UnsupportedGapLeg(id)) if **id == expected),
            "{result:?}"
        );
    }
}

// keep: Seeds hold 5% of the 6000 spot long (300 of the 500 account limit); the sell and flat row hold nothing.
#[test]
fn spot_sells_reduce_without_a_gap_hold_and_flat_rows_seed_nothing() {
    let spot = instrument(Product::Spot {});
    let long = on(spot.clone(), "first", "6000").exposure;
    let flat = on(perp(), "second", "0").exposure;
    let resting_stop = on(spot.clone(), "first", "-6000");
    let book = plain_book("20000", vec![long, flat], vec![resting_stop])
        .with_gap_budget(policy("spot-reduce", Some(14), vec![STOP.map(dec); 3]))
        .unwrap();
    let breach = exceeded(book.reserve_with_gap(NOW, pending("second", "6000"), 1, &stops(STOP)));
    assert_dec(breach.current, "300");

    let sell = vec![on(spot.clone(), "first", "-1000")];
    for expected in [Admission::Reserved, Admission::Replay] {
        let admission = book.reserve_with_gap(NOW, sell.clone(), 2, &stops(None));
        assert_eq!(admission.unwrap(), expected);
    }
    let changed = vec![on(spot.clone(), "first", "-2000")];
    assert_eq!(
        gap_error(book.reserve_with_gap(NOW, changed, 2, &stops(None))),
        GapError::Conflict
    );
    let oversized = vec![on(spot, "first", "-100000")];
    assert!(matches!(
        book.reserve_with_gap(NOW, oversized, 3, &stops(None)),
        Err(Rejection::LimitExceeded(_))
    ));
    let rest = book.reserve_with_gap(NOW, pending("second", "4000"), 4, &stops(STOP));
    assert_eq!(rest.unwrap(), Admission::Reserved);
}

#[test]
fn a_replay_with_different_exposure_conflicts() {
    let book = book("conflict", "100000");
    assert_eq!(
        book.reserve_with_gap(NOW, pending("first", "6000"), 1, &stops(STOP))
            .unwrap(),
        Admission::Reserved
    );
    for (quantity, stop) in [("500000", STOP), ("6000", Some("0.01"))] {
        let replay = book.reserve_with_gap(NOW, pending("first", quantity), 1, &stops(stop));
        assert_eq!(gap_error(replay), GapError::Conflict);
    }
    assert_eq!(
        book.reserve_with_gap(NOW, pending("second", "4000"), 2, &stops(STOP))
            .unwrap(),
        Admission::Reserved
    );
}

#[test]
fn the_group_gap_limit_applies_through_the_book() {
    let book = book("group", "100000");
    let rows = in_group("tight", pending("first", "3000"));
    assert_eq!(
        book.reserve_with_gap(NOW, rows, 1, &stops(STOP)).unwrap(),
        Admission::Reserved
    );
    let rows = in_group("tight", pending("second", "2000"));
    let breach = exceeded(book.reserve_with_gap(NOW, rows, 2, &stops(STOP)));
    assert_eq!(breach.scope, gap_stress::Scope::Group("tight".into()));
}

#[test]
fn one_live_gap_book_per_account_and_rebuilt_snapshots_seed_existing_exposure() {
    let account = "lifecycle";
    let first = book(account, "100000");
    let fill = pending("first", "6000");
    let admitted = first.reserve_with_gap(NOW, fill.clone(), 1, &stops(STOP));
    assert_eq!(admitted.unwrap(), Admission::Reserved);
    let second =
        plain_book("100000", vec![], vec![]).with_gap_budget(policy(account, Some(14), vec![]));
    assert!(matches!(second, Err(Rejection::AccountInUse)));
    drop(first);

    let mismatched = plain_book("100000", vec![], fill.clone()).with_gap_budget(policy(
        account,
        Some(14),
        vec![],
    ));
    assert!(matches!(mismatched, Err(Rejection::InvalidExposure)));

    let open = plain_book("100000", vec![], fill.clone())
        .with_gap_budget(policy(account, Some(14), stops(STOP)))
        .unwrap();
    let breach = exceeded(open.reserve_with_gap(NOW, pending("second", "6000"), 1, &stops(STOP)));
    assert_eq!(breach.scope, gap_stress::Scope::Account);
    assert_dec(breach.current, "300");
    let rest = open.reserve_with_gap(NOW, pending("second", "4000"), 2, &stops(STOP));
    assert_eq!(rest.unwrap(), Admission::Reserved);
    drop(open);

    let position = fill.into_iter().map(|row| row.exposure).collect();
    let unstopped = plain_book("100000", position, vec![])
        .with_gap_budget(policy(account, Some(14), stops(None)))
        .unwrap();
    let breach = exceeded(unstopped.reserve_with_gap(NOW, pending("second", "1"), 1, &stops(STOP)));
    assert_dec(breach.current, "6000");
    drop(unstopped);

    let flat = book(account, "100000");
    let admitted = flat.reserve_with_gap(NOW, pending("first", "6000"), 1, &stops(STOP));
    assert_eq!(admitted.unwrap(), Admission::Reserved);
}
