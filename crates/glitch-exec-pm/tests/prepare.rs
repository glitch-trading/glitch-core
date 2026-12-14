#![allow(clippy::unwrap_used)]

use glitch_exec_pm::{Direction, Limits, Order, PrepareError, prepare_order};
use glitch_polymarket::{Book, Decimal, Level, Market, MarketSpec, Side};

const NOW: u64 = 10_000;

fn d(value: &str) -> Decimal {
    value.parse().unwrap()
}

fn market() -> Market {
    Market::new(MarketSpec {
        asset: "BTC".into(),
        condition_id: format!("0x{}", "a".repeat(64)),
        up_token: "123".into(),
        down_token: "456".into(),
        start_ms: 0,
        end_ms: 300_000,
        strike: d("100000"),
        oracle: "chainlink_twap60".into(),
        twap_seconds: 60,
        rule_hash: "b".repeat(64),
        tick_size: d("0.001"),
        min_shares: d("1"),
        fee_rate: d("0.07"),
        fee_exponent: 1,
        up_inclusive: true,
    })
    .unwrap()
}

fn book(market: &Market, token: &str, timestamp: u64, bids: bool) -> Book {
    Book::new(
        market.spec().condition_id.clone(),
        token.into(),
        timestamp,
        timestamp,
        if bids {
            vec![Level::new(d("0.4"), d("2")).unwrap()]
        } else {
            vec![]
        },
        vec![
            Level::new(d("0.5"), d("1")).unwrap(),
            Level::new(d("0.51"), d("1")).unwrap(),
            Level::new(d("0.52"), d("10")).unwrap(),
        ],
    )
    .unwrap()
}

fn order() -> Order<'static> {
    Order {
        client_id: "paper_001",
        outcome: Side::Up,
        direction: Direction::Buy,
        shares: d("2"),
        limit_price: d("0.51"),
    }
}

fn limits() -> Limits {
    Limits {
        max_order_cash: d("22"),
        max_total_position_shares: d("2"),
        max_fee_rate: d("0.09"),
        max_age_ms: 2_000,
        minimum_remaining_ms: 30_000,
    }
}

#[test]
fn reserves_limit_notional_and_conservative_fee_for_both_sides() {
    let market = market();
    let book = book(&market, "123", NOW, true);
    let buy = prepare_order(&market, &book, order(), limits(), NOW).unwrap();
    assert_eq!(buy.client_id(), "paper_001");
    assert_eq!(buy.token_id(), "123");
    assert_eq!(buy.rule_hash(), market.spec().rule_hash);
    assert_eq!(buy.order().shares, limits().max_total_position_shares);
    assert_eq!(buy.fee_reserve(), d("20"));
    assert_eq!(buy.cash_reserve(), d("21.02"));
    assert!(!buy.live_eligible());

    let sell = prepare_order(
        &market,
        &book,
        Order {
            direction: Direction::Sell,
            limit_price: d("0.4"),
            ..order()
        },
        Limits {
            max_total_position_shares: d("1"),
            ..limits()
        },
        NOW,
    )
    .unwrap();
    assert_eq!(sell.fee_reserve(), buy.fee_reserve());
    assert_eq!(sell.cash_reserve(), d("0"));
}

#[test]
fn rejects_paper_buy_larger_than_total_share_limit() {
    let market = market();
    let book = book(&market, "123", NOW, true);
    let limits = Limits {
        max_order_cash: d("10"),
        max_total_position_shares: d("1"),
        ..limits()
    };
    assert_eq!(
        prepare_order(&market, &book, order(), limits, NOW).unwrap_err(),
        PrepareError::ShareCap,
    );
}

#[test]
fn rejects_stale_future_wrong_token_and_one_sided_books() {
    let market = market();
    for (token, timestamp, bids) in [
        ("123", NOW - 2_001, true),
        ("123", NOW + 1, true),
        ("456", NOW, true),
        ("123", NOW, false),
    ] {
        let book = book(&market, token, timestamp, bids);
        assert!(prepare_order(&market, &book, order(), limits(), NOW).is_err());
    }
}

#[test]
fn rejects_out_of_limit_depth_bad_precision_and_invalid_id() {
    let market = market();
    let book = book(&market, "123", NOW, true);
    for order in [
        Order {
            limit_price: d("0.5"),
            ..order()
        },
        Order {
            limit_price: d("0.401"),
            direction: Direction::Sell,
            ..order()
        },
        Order {
            limit_price: d("0.5101"),
            ..order()
        },
        Order {
            shares: d("1.001"),
            ..order()
        },
        Order {
            client_id: "wrong/id",
            ..order()
        },
    ] {
        assert!(prepare_order(&market, &book, order, limits(), NOW).is_err());
    }
}

#[test]
fn rejects_insufficient_reserves_and_expiry_boundary() {
    let market = market();
    let now = market.spec().end_ms - limits().minimum_remaining_ms;
    let near_expiry = book(&market, "123", now, true);
    assert!(prepare_order(&market, &near_expiry, order(), limits(), now).is_err());

    let book = book(&market, "123", NOW, true);
    assert_eq!(
        prepare_order(
            &market,
            &book,
            order(),
            Limits {
                max_order_cash: d("21.01999"),
                ..limits()
            },
            NOW
        )
        .unwrap_err(),
        PrepareError::CashCap,
    );
    for limits in [
        Limits {
            max_fee_rate: d("0.06"),
            ..limits()
        },
        Limits {
            max_age_ms: 2_001,
            ..limits()
        },
        Limits {
            minimum_remaining_ms: 29_999,
            ..limits()
        },
        Limits {
            max_total_position_shares: d("0"),
            ..limits()
        },
    ] {
        assert!(prepare_order(&market, &book, order(), limits, NOW).is_err());
    }
}

#[test]
fn rejects_a_different_condition_even_with_the_expected_token() {
    let market = market();
    let wrong = Book::new(
        format!("0x{}", "c".repeat(64)),
        "123".into(),
        NOW,
        NOW,
        vec![Level::new(d("0.4"), d("2")).unwrap()],
        vec![Level::new(d("0.51"), d("2")).unwrap()],
    )
    .unwrap();
    assert_eq!(
        prepare_order(&market, &wrong, order(), limits(), NOW).unwrap_err(),
        PrepareError::Book(glitch_polymarket::Error::Identity),
    );
}

#[test]
fn reserves_rounded_fees_at_six_decimal_fill_precision() {
    let market = market();
    let book = book(&market, "123", NOW, true);
    let buy = prepare_order(
        &market,
        &book,
        Order {
            shares: d("1.01"),
            ..order()
        },
        Limits {
            max_order_cash: d("10.6151"),
            ..limits()
        },
        NOW,
    )
    .unwrap();
    assert_eq!(buy.fee_reserve(), d("10.10"));
    assert_eq!(buy.cash_reserve(), d("10.6151"));
}

#[test]
fn rejects_cash_cap_that_cannot_cover_four_independently_rounded_fragments() {
    let market = market();
    let book = book(&market, "123", NOW, true);
    let order = Order {
        shares: d("1"),
        limit_price: d("0.50"),
        ..order()
    };
    let limits = Limits {
        max_order_cash: d("0.51751"),
        max_fee_rate: d("0.07"),
        ..limits()
    };
    let fragments = ["0.01", "0.01", "0.01", "0.97"];
    let mut total_fee = d("0");
    let mut context = dec::Context::<Decimal>::default();
    for size in fragments {
        let fee = glitch_polymarket::fee_for(&market, d(size), d("0.5")).unwrap();
        context.add(&mut total_fee, &fee);
    }
    assert_eq!(total_fee, d("0.01752"));
    assert_eq!(
        prepare_order(&market, &book, order, limits, NOW).unwrap_err(),
        PrepareError::CashCap,
    );
}

#[test]
fn aggregate_depth_can_contain_sub_cent_share_fills() {
    let market = market();
    let book = book(&market, "123", NOW, true);
    let prepared = prepare_order(
        &market,
        &book,
        Order {
            shares: d("1"),
            limit_price: d("0.5"),
            ..order()
        },
        Limits {
            max_order_cash: d("10.5"),
            max_fee_rate: d("0.07"),
            ..limits()
        },
        NOW,
    )
    .unwrap();
    let atom_fee = glitch_polymarket::fee_for(&market, d("0.000001"), d("0.5")).unwrap();
    assert_eq!(atom_fee, d("0.00001"));
    let mut total_fee = atom_fee;
    dec::Context::<Decimal>::default().mul(&mut total_fee, &d("1000000"));
    assert_eq!(prepared.fee_reserve(), total_fee);
    assert_eq!(prepared.cash_reserve(), d("10.5"));
}

fn observation(market: &Market) -> glitch_polymarket::MarketObservation<'_> {
    glitch_polymarket::MarketObservation {
        condition_id: &market.spec().condition_id,
        source_ms: NOW,
        active: true,
        closed: false,
        accepting_orders: true,
        resolution: glitch_polymarket::ResolutionStatus::Unavailable,
    }
}

fn binding(market: &Market) -> glitch_exec_pm::OutcomeBinding<'_> {
    glitch_exec_pm::OutcomeBinding {
        market,
        network: "fixture-network",
        account: "fixture-account",
        token: "123",
    }
}

fn snapshot<'a>(market: &'a Market, book: &'a Book) -> glitch_exec_pm::OutcomeSnapshot<'a> {
    glitch_exec_pm::OutcomeSnapshot {
        market,
        book,
        network: "fixture-network",
        observation: observation(market),
        inventory: glitch_exec_pm::ConfirmedInventory {
            account: "fixture-account",
            network: "fixture-network",
            condition: &market.spec().condition_id,
            token: book.token_id(),
            source_ms: NOW,
            held: d("0"),
            sellable: d("0"),
        },
    }
}

#[test]
fn guarded_prepare_pins_outcome_and_rejects_replaced_identity() {
    use glitch_exec_pm::{OutcomeBinding, OutcomeSnapshot, prepare_outcome};

    let market = market();
    let up_book = book(&market, "123", NOW, true);
    let down_book = book(&market, "456", NOW, true);
    let pin = binding(&market);
    let up = snapshot(&market, &up_book);
    let down = snapshot(&market, &down_book);
    assert_eq!(
        prepare_outcome(pin, Some(up), order(), limits(), NOW)
            .unwrap()
            .token_id(),
        "123"
    );
    let down_order = Order {
        outcome: Side::Down,
        ..order()
    };
    assert_eq!(
        prepare_outcome(
            OutcomeBinding {
                token: "456",
                ..pin
            },
            Some(down),
            down_order,
            limits(),
            NOW
        )
        .unwrap()
        .token_id(),
        "456"
    );
    assert_eq!(
        prepare_outcome(pin, Some(down), down_order, limits(), NOW).unwrap_err(),
        PrepareError::Outcome
    );

    let mut changed_spec = market.spec().clone();
    changed_spec.condition_id = format!("0x{}", "c".repeat(64));
    let changed = Market::new(changed_spec).unwrap();
    let changed_book = book(&changed, "123", NOW, true);
    for observed in [
        snapshot(&changed, &changed_book),
        OutcomeSnapshot {
            network: "other-network",
            ..up
        },
    ] {
        assert_eq!(
            prepare_outcome(pin, Some(observed), order(), limits(), NOW).unwrap_err(),
            PrepareError::Outcome
        );
    }
}

#[test]
fn guarded_prepare_reuses_existing_order_constraints() {
    use glitch_exec_pm::prepare_outcome;

    let market = market();
    let book = book(&market, "123", NOW, true);
    let pin = binding(&market);
    let observed = Some(snapshot(&market, &book));
    for rejected in [
        Order {
            limit_price: d("0"),
            ..order()
        },
        Order {
            limit_price: d("1"),
            ..order()
        },
        Order {
            limit_price: d("0.5101"),
            ..order()
        },
        Order {
            shares: d("1.001"),
            ..order()
        },
        Order {
            shares: d("0.99"),
            ..order()
        },
    ] {
        assert_eq!(
            prepare_outcome(pin, observed, rejected, limits(), NOW).unwrap_err(),
            PrepareError::Precision
        );
    }
    let low_fee_ceiling = Limits {
        max_fee_rate: d("0.06"),
        ..limits()
    };
    assert_eq!(
        prepare_outcome(pin, observed, order(), low_fee_ceiling, NOW).unwrap_err(),
        PrepareError::FeeCeiling
    );
}

#[test]
fn guarded_prepare_blocks_unavailable_and_closed_market_data() {
    use glitch_exec_pm::{OutcomeSnapshot, prepare_outcome};

    let market = market();
    let book = book(&market, "123", NOW, true);
    let snapshot = snapshot(&market, &book);
    let pin = binding(&market);
    assert_eq!(
        prepare_outcome(pin, None, order(), limits(), NOW).unwrap_err(),
        PrepareError::Unavailable
    );
    for observed in [
        glitch_polymarket::MarketObservation {
            accepting_orders: false,
            ..snapshot.observation
        },
        glitch_polymarket::MarketObservation {
            source_ms: NOW - 2_001,
            ..snapshot.observation
        },
    ] {
        assert!(
            prepare_outcome(
                pin,
                Some(OutcomeSnapshot {
                    observation: observed,
                    ..snapshot
                }),
                order(),
                limits(),
                NOW,
            )
            .is_err()
        );
    }
    assert!(prepare_outcome(pin, Some(snapshot), order(), limits(), 300_000).is_err());
}

#[test]
fn guarded_prepare_checks_scoped_inventory_and_existing_buy_exposure() {
    use glitch_exec_pm::{ConfirmedInventory, OutcomeSnapshot, prepare_outcome};

    let market = market();
    let book = book(&market, "123", NOW, true);
    let snapshot = snapshot(&market, &book);
    let pin = binding(&market);
    let sell = Order {
        direction: Direction::Sell,
        limit_price: d("0.4"),
        ..order()
    };
    let confirmed = ConfirmedInventory {
        held: d("2"),
        sellable: d("2"),
        ..snapshot.inventory
    };
    assert!(
        prepare_outcome(
            pin,
            Some(OutcomeSnapshot {
                inventory: confirmed,
                ..snapshot
            }),
            sell,
            limits(),
            NOW,
        )
        .is_ok()
    );
    for inventory in [
        ConfirmedInventory {
            account: "other-account",
            ..confirmed
        },
        ConfirmedInventory {
            network: "other-network",
            ..confirmed
        },
        ConfirmedInventory {
            condition: "other-condition",
            ..confirmed
        },
        ConfirmedInventory {
            token: "456",
            ..confirmed
        },
        ConfirmedInventory {
            source_ms: NOW + 1,
            ..confirmed
        },
        ConfirmedInventory {
            sellable: d("1.99"),
            ..confirmed
        },
        ConfirmedInventory {
            sellable: d("2.01"),
            ..confirmed
        },
        ConfirmedInventory {
            held: d("NaN"),
            ..confirmed
        },
    ] {
        assert_eq!(
            prepare_outcome(
                pin,
                Some(OutcomeSnapshot {
                    inventory,
                    ..snapshot
                }),
                sell,
                limits(),
                NOW
            )
            .unwrap_err(),
            PrepareError::Inventory
        );
    }
    assert_eq!(
        prepare_outcome(
            pin,
            Some(OutcomeSnapshot {
                inventory: confirmed,
                ..snapshot
            }),
            order(),
            limits(),
            NOW
        )
        .unwrap_err(),
        PrepareError::ShareCap
    );
}
