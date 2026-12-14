#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::{Arc, Barrier};

use glitch_engine::portfolio::{
    AccountBook, Exposure, Limit, Metric, PendingExposure, Rejection, Scope, Valuation,
};
use glitch_engine::position_plan::{InstrumentId, Product};
use glitch_num::Dec;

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

fn exposure(strategy: &str, quantity: &str) -> Exposure {
    Exposure {
        instrument: instrument(Product::Perpetual {}),
        strategy: strategy.into(),
        group: "group".into(),
        leg: "leg".into(),
        quantity: dec(quantity),
        margin: dec("1"),
        committed_cash: dec("0"),
    }
}

fn pending(strategy: &str, quantity: &str, ceiling: &str) -> PendingExposure {
    PendingExposure {
        exposure: exposure(strategy, quantity),
        fill_price_ceiling: dec(ceiling),
    }
}

fn valuation(product: Product) -> (InstrumentId, Valuation) {
    (
        instrument(product),
        Valuation {
            quote_price: dec("1"),
            quote_to_account_fx: Some(dec("1")),
            observed_ms: 10,
        },
    )
}

fn limit(scope: Scope, metric: Metric, maximum: &str) -> Limit {
    Limit {
        scope,
        metric,
        maximum: dec(maximum),
    }
}

#[test]
fn conflicting_strategies_share_one_account_reservation_budget() {
    let book = AccountBook::new(
        10..=20,
        BTreeMap::from([valuation(Product::Perpetual {})]),
        vec![],
        vec![],
        vec![
            limit(Scope::Account, Metric::Gross, "10"),
            limit(Scope::Strategy("first".into()), Metric::Gross, "8"),
            limit(Scope::Strategy("second".into()), Metric::Gross, "8"),
        ],
    )
    .unwrap();
    let start = Arc::new(Barrier::new(2));
    std::thread::scope(|threads| {
        let run = |strategy| {
            let start = Arc::clone(&start);
            let book = &book;
            threads.spawn(move || {
                start.wait();
                book.reserve(15, vec![pending(strategy, "6", "1")])
            })
        };
        let results = [run("first"), run("second")].map(|worker| worker.join().unwrap());
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let rejection = results.into_iter().find_map(Result::err).unwrap();
        let Rejection::LimitExceeded(breach) = rejection else {
            unreachable!("expected account cap rejection");
        };
        assert_eq!(breach.limit.scope, Scope::Account);
        assert!(breach.current.compare(&dec("6")).is_eq());
        assert!(breach.delta.compare(&dec("6")).is_eq());
    });
}

#[test]
fn net_and_gross_include_pending_fills_without_assuming_they_offset() {
    let book = AccountBook::new(
        10..=20,
        BTreeMap::from([valuation(Product::Perpetual {})]),
        vec![exposure("first", "10"), exposure("second", "-8")],
        vec![pending("first", "-5", "1")],
        vec![
            limit(Scope::Account, Metric::Net, "4"),
            limit(Scope::Account, Metric::Gross, "24"),
        ],
    )
    .unwrap();
    book.reserve(15, vec![pending("third", "1", "1")]).unwrap();
    assert!(matches!(
        book.reserve(15, vec![pending("third", "1", "1")]),
        Err(Rejection::LimitExceeded(breach)) if breach.limit.metric == Metric::Gross
    ));
}

#[test]
fn same_native_name_across_products_never_offsets_net() {
    let mut spot = exposure("first", "8");
    spot.instrument = instrument(Product::Spot {});
    let book = AccountBook::new(
        10..=20,
        BTreeMap::from([
            valuation(Product::Perpetual {}),
            valuation(Product::Spot {}),
        ]),
        vec![spot, exposure("second", "-8")],
        vec![],
        vec![
            limit(Scope::Account, Metric::Gross, "100"),
            limit(Scope::Account, Metric::Net, "10"),
        ],
    )
    .unwrap();
    assert!(matches!(
        book.reserve(15, vec![pending("third", "1", "1")]),
        Err(Rejection::LimitExceeded(breach)) if breach.limit.metric == Metric::Net
    ));
}

#[test]
fn stale_and_unpriced_books_fail_closed() {
    let (id, mut quote) = valuation(Product::Perpetual {});
    quote.quote_to_account_fx = None;
    for (quotes, time, expected) in [
        (
            BTreeMap::new(),
            15,
            Rejection::MissingQuote(Box::new(id.clone())),
        ),
        (
            BTreeMap::from([(id.clone(), quote)]),
            15,
            Rejection::MissingFx(Box::new(id.clone())),
        ),
        (
            BTreeMap::from([valuation(Product::Perpetual {})]),
            21,
            Rejection::StaleAccount,
        ),
    ] {
        let book = AccountBook::new(
            10..=20,
            quotes,
            vec![],
            vec![],
            vec![limit(Scope::Account, Metric::Gross, "100")],
        )
        .unwrap();
        let rejection = book
            .reserve(time, vec![pending("first", "1", "1")])
            .unwrap_err();
        assert_eq!(
            std::mem::discriminant(&rejection),
            std::mem::discriminant(&expected)
        );
    }
}

#[test]
fn narrow_leg_cash_limit_rejects_the_whole_group() {
    let scoped_leg = Scope::Leg {
        strategy: "first".into(),
        group: "group".into(),
        leg: "leg".into(),
    };
    let book = AccountBook::new(
        10..=20,
        BTreeMap::from([valuation(Product::Perpetual {})]),
        vec![],
        vec![],
        vec![
            limit(Scope::Account, Metric::Gross, "10"),
            limit(scoped_leg.clone(), Metric::CommittedCash, "2"),
        ],
    )
    .unwrap();
    let mut over_cash = pending("first", "3", "1");
    over_cash.exposure.committed_cash = dec("3");
    let rejection = book
        .reserve(15, vec![pending("second", "6", "1"), over_cash])
        .unwrap_err();
    let Rejection::LimitExceeded(breach) = rejection else {
        unreachable!("expected leg cap rejection");
    };
    assert_eq!(breach.limit.scope, scoped_leg);
    assert_eq!(breach.limit.metric, Metric::CommittedCash);
    assert!(breach.current.compare(&dec("0")).is_eq());
    assert!(breach.delta.compare(&dec("3")).is_eq());
    book.reserve(15, vec![pending("second", "10", "1")])
        .unwrap();
}

#[test]
fn asset_gross_cap_counts_opposing_products_and_pending_fills() {
    let spot_id = instrument(Product::Spot {});
    let perpetual_id = instrument(Product::Perpetual {});
    let asset = Scope::Asset {
        asset: "asset".into(),
        instruments: [spot_id.clone(), perpetual_id].into(),
    };
    let mut spot = exposure("first", "4");
    spot.instrument = spot_id;
    let mut unrelated = exposure("third", "20");
    unrelated.instrument.network = "other".into();
    let mut quotes = BTreeMap::from([
        valuation(Product::Spot {}),
        valuation(Product::Perpetual {}),
    ]);
    quotes.insert(
        unrelated.instrument.clone(),
        valuation(Product::Perpetual {}).1,
    );
    let book = AccountBook::new(
        10..=20,
        quotes,
        vec![spot, unrelated],
        vec![pending("second", "-2", "1")],
        vec![
            limit(Scope::Account, Metric::Gross, "100"),
            limit(asset.clone(), Metric::Gross, "8"),
        ],
    )
    .unwrap();

    let rejection = book
        .reserve(15, vec![pending("second", "-3", "1")])
        .unwrap_err();
    let Rejection::LimitExceeded(breach) = rejection else {
        unreachable!("expected asset gross cap rejection");
    };
    assert_eq!(breach.limit.scope, asset);
    assert_eq!(breach.limit.metric, Metric::Gross);
    assert!(breach.current.compare(&dec("6")).is_eq());
    assert!(breach.delta.compare(&dec("3")).is_eq());
    book.reserve(15, vec![pending("second", "-2", "1")])
        .unwrap();
}

#[test]
fn rejects_empty_asset_scope() {
    let result = AccountBook::new(
        10..=20,
        BTreeMap::new(),
        vec![],
        vec![],
        vec![
            limit(Scope::Account, Metric::Gross, "100"),
            limit(
                Scope::Asset {
                    asset: "asset".into(),
                    instruments: Default::default(),
                },
                Metric::Gross,
                "8",
            ),
        ],
    );
    assert!(matches!(result, Err(Rejection::InvalidPolicy)));
}

#[test]
fn pending_orders_and_proposals_use_the_higher_of_mark_and_fill_bound() {
    let book = AccountBook::new(
        10..=20,
        BTreeMap::from([valuation(Product::Perpetual {})]),
        vec![exposure("first", "1")],
        vec![pending("first", "-2", "3")],
        vec![limit(Scope::Account, Metric::Gross, "10")],
    )
    .unwrap();

    let rejection = book
        .reserve(15, vec![pending("second", "2", "2")])
        .unwrap_err();
    let Rejection::LimitExceeded(breach) = rejection else {
        unreachable!("expected account cap rejection");
    };
    assert!(breach.current.compare(&dec("7")).is_eq());
    assert!(breach.delta.compare(&dec("4")).is_eq());
    book.reserve(15, vec![pending("second", "3", "0.5")])
        .unwrap();
    assert!(matches!(
        book.reserve(15, vec![pending("third", "1", "1")]),
        Err(Rejection::LimitExceeded(breach)) if breach.current.compare(&dec("10")).is_eq()
    ));
}

#[test]
fn rejects_nonpositive_pending_fill_bound_without_reserving() {
    let book = AccountBook::new(
        10..=20,
        BTreeMap::from([valuation(Product::Perpetual {})]),
        vec![],
        vec![],
        vec![limit(Scope::Account, Metric::Gross, "1")],
    )
    .unwrap();

    assert!(matches!(
        book.reserve(15, vec![pending("first", "1", "0")]),
        Err(Rejection::InvalidFillPrice(_))
    ));
    book.reserve(15, vec![pending("first", "1", "1")]).unwrap();
}
