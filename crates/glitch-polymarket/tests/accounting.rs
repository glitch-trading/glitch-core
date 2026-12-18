#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use glitch_polymarket::{
    Book, Decimal, Error, Level, Market, MarketLifecycle, MarketObservation, MarketSpec, QuoteTime,
    ResolutionStatus, complete_set, estimate_buy, fee_for, threshold_dominance,
};

fn d(value: &str) -> Decimal {
    value.parse().unwrap()
}

fn spec() -> MarketSpec {
    MarketSpec {
        asset: "BTC".into(),
        condition_id: format!("0x{}", "a".repeat(64)),
        up_token: "1".into(),
        down_token: "2".into(),
        start_ms: 0,
        end_ms: 300_000,
        strike: d("100"),
        oracle: "chainlink_twap60".into(),
        twap_seconds: 60,
        rule_hash: "b".repeat(64),
        tick_size: d("0.01"),
        min_shares: d("1"),
        fee_rate: d("0.07"),
        fee_exponent: 1,
        up_inclusive: true,
    }
}

fn book(market: &Market, token: &str, timestamp: u64, asks: &[(&str, &str)]) -> Book {
    Book::new(
        market.spec().condition_id.clone(),
        token.into(),
        timestamp,
        timestamp,
        vec![],
        asks.iter()
            .map(|(price, size)| Level::new(d(price), d(size)).unwrap())
            .collect(),
    )
    .unwrap()
}

const NOW: QuoteTime = QuoteTime {
    now_ms: 10_000,
    max_age_ms: 2_000,
};

#[test]
fn rejects_pre_session_book_at_entry() {
    let market = Market::new(MarketSpec {
        start_ms: 10_000,
        end_ms: 310_000,
        ..spec()
    })
    .unwrap();
    let quote = book(&market, "1", 9_999, &[("0.4", "5")]);
    assert_eq!(
        estimate_buy(&market, &quote, d("5"), NOW),
        Err(Error::Timing)
    );
}

fn active_observation(market: &Market) -> MarketObservation<'_> {
    MarketObservation {
        condition_id: &market.spec().condition_id,
        source_ms: NOW.now_ms,
        active: true,
        closed: false,
        accepting_orders: true,
        resolution: ResolutionStatus::Unavailable,
    }
}

#[test]
fn entry_requires_fresh_status_and_book_for_the_pinned_outcome() {
    use glitch_polymarket::Side;

    let market = Market::new(spec()).unwrap();
    let observation = active_observation(&market);
    let quote = book(&market, "1", NOW.now_ms, &[("0.4", "5")]);
    let estimate = market
        .estimate_entry(observation, Side::Up, &quote, d("5"), NOW)
        .unwrap();
    assert_eq!(estimate.token_id, "1");
    assert_eq!(estimate.total_cost, d("2.084"));

    for blocked in [
        MarketObservation {
            closed: true,
            ..observation
        },
        MarketObservation {
            active: false,
            ..observation
        },
        MarketObservation {
            accepting_orders: false,
            ..observation
        },
    ] {
        assert_eq!(
            market.estimate_entry(blocked, Side::Up, &quote, d("5"), NOW),
            Err(Error::EntryClosed(MarketLifecycle::Suspended)),
        );
    }

    let stale = NOW.now_ms - NOW.max_age_ms - 1;
    let stale_status = MarketObservation {
        source_ms: stale,
        ..observation
    };
    assert_eq!(
        market.estimate_entry(stale_status, Side::Up, &quote, d("5"), NOW),
        Err(Error::Timing),
    );
    let stale_book = book(&market, "1", stale, &[("0.4", "5")]);
    assert_eq!(
        market.estimate_entry(observation, Side::Up, &stale_book, d("5"), NOW),
        Err(Error::Timing),
    );
    assert_eq!(
        market.estimate_entry(observation, Side::Down, &quote, d("5"), NOW),
        Err(Error::Identity),
    );
    let other = Market::new(MarketSpec {
        condition_id: format!("0x{}", "f".repeat(64)),
        ..spec()
    })
    .unwrap();
    assert_eq!(
        market.estimate_entry(active_observation(&other), Side::Up, &quote, d("5"), NOW),
        Err(Error::Identity),
    );
    let other_book = book(&other, "1", NOW.now_ms, &[("0.4", "5")]);
    assert_eq!(
        market.estimate_entry(observation, Side::Up, &other_book, d("5"), NOW),
        Err(Error::Identity),
    );
    assert_eq!(
        market.estimate_entry(observation, Side::Up, &quote, d("0.99"), NOW),
        Err(Error::OrderSize),
    );
}

#[test]
fn cutoff_closes_entry_and_resolution_states_require_post_cutoff_evidence() {
    use glitch_polymarket::Side;

    let market = Market::new(spec()).unwrap();
    let cutoff = market.spec().end_ms;
    let quote = book(&market, "1", cutoff - 1, &[("0.4", "5")]);
    let time = QuoteTime {
        now_ms: cutoff,
        ..NOW
    };
    let observation = MarketObservation {
        source_ms: cutoff - 1,
        ..active_observation(&market)
    };
    for (resolution, state) in [
        (ResolutionStatus::Unavailable, MarketLifecycle::Expired),
        (
            ResolutionStatus::Pending,
            MarketLifecycle::PendingResolution,
        ),
        (ResolutionStatus::Final, MarketLifecycle::Settled),
    ] {
        let observed_at_cutoff = MarketObservation {
            source_ms: cutoff,
            resolution,
            ..observation
        };
        assert_eq!(market.lifecycle(observed_at_cutoff, cutoff), Ok(state));
        assert_eq!(
            market.estimate_entry(observed_at_cutoff, Side::Up, &quote, d("5"), time),
            Err(Error::EntryClosed(state)),
        );
    }
    assert_eq!(
        market.lifecycle(
            MarketObservation {
                resolution: ResolutionStatus::Final,
                ..observation
            },
            cutoff
        ),
        Err(Error::Settlement),
    );
    assert_eq!(
        market.lifecycle(
            MarketObservation {
                source_ms: cutoff + 1,
                ..observation
            },
            cutoff
        ),
        Err(Error::Timing),
    );
    let scheduled = Market::new(MarketSpec {
        start_ms: 10_001,
        end_ms: 310_001,
        ..spec()
    })
    .unwrap();
    assert_eq!(
        scheduled.lifecycle(active_observation(&scheduled), NOW.now_ms),
        Ok(MarketLifecycle::Scheduled),
    );
}

#[test]
fn walks_depth_and_reserves_per_level_fees_and_notional() {
    let market = Market::new(spec()).unwrap();
    let up = book(
        &market,
        "1",
        10_000,
        &[("0.40", "1.00000001"), ("0.45", "4")],
    );
    let result = estimate_buy(&market, &up, d("5"), NOW).unwrap();
    assert_eq!(result.notional.to_string(), "2.200001");
    assert_eq!(result.fee.to_string(), "0.08611");
    assert_eq!(result.total_cost.to_string(), "2.286111");
    assert_eq!(result.limit_price.to_string(), "0.45");
    assert_eq!(
        fee_for(&market, d("1E-18"), d("0.4")).unwrap().to_string(),
        "0.00001"
    );
}

#[test]
fn rejects_stale_future_wrong_token_off_tick_and_thin_books() {
    let market = Market::new(spec()).unwrap();
    for (token, timestamp, price, size, error) in [
        ("1", 7_999, "0.4", "5", Error::Timing),
        ("1", 10_001, "0.4", "5", Error::Timing),
        ("3", 10_000, "0.4", "5", Error::Identity),
        ("1", 10_000, "0.401", "5", Error::Tick),
        ("1", 10_000, "0.4", "4.99", Error::Depth),
    ] {
        let quote = book(&market, token, timestamp, &[(price, size)]);
        assert_eq!(estimate_buy(&market, &quote, d("5"), NOW), Err(error));
    }
}

#[test]
fn complete_set_requires_two_distinct_outcomes_and_reserves_buffer_after_fees() {
    let market = Market::new(spec()).unwrap();
    let up = book(&market, "1", 10_000, &[("0.40", "5")]);
    let down = book(&market, "2", 10_000, &[("0.50", "5")]);
    let plan = complete_set(&market, &up, &down, d("5"), d("0.01"), NOW)
        .unwrap()
        .unwrap();
    assert_eq!(plan.net_floor.to_string(), "0.328500");
    assert!(!plan.live_eligible() && !plan.atomic());
    assert_eq!(
        complete_set(&market, &up, &down, d("5"), d("0.07"), NOW),
        Ok(None)
    );
    assert_eq!(
        complete_set(&market, &up, &up, d("5"), d("0.01"), NOW),
        Err(Error::Identity)
    );
}

#[test]
fn threshold_dominance_rejects_mismatched_ties() {
    let low = Market::new(spec()).unwrap();
    let mut high = spec();
    high.condition_id = format!("0x{}", "c".repeat(64));
    high.up_token = "3".into();
    high.down_token = "4".into();
    high.strike = d("200");
    let up = book(&low, "1", 10_000, &[("0.40", "5")]);
    let down = book(
        &Market::new(high.clone()).unwrap(),
        "4",
        10_000,
        &[("0.50", "5")],
    );
    assert!(
        threshold_dominance(
            (&low, &up),
            (&Market::new(high.clone()).unwrap(), &down),
            d("5"),
            d("0.01"),
            NOW
        )
        .unwrap()
        .is_some()
    );
    high.up_inclusive = false;
    assert_eq!(
        threshold_dominance(
            (&low, &up),
            (&Market::new(high).unwrap(), &down),
            d("5"),
            d("0.01"),
            NOW
        ),
        Err(Error::Rules)
    );
}

#[test]
fn portfolio_reserves_cash_and_requires_fresh_strengthening_edge() {
    use glitch_polymarket::{PaperPortfolio, ProbabilityBounds, Side, incremental_entry};

    let market = Market::new(spec()).unwrap();
    let bounds = |now, lower| {
        ProbabilityBounds::new(
            market.spec().condition_id.clone(),
            market.spec().rule_hash.clone(),
            now,
            d(lower),
            d("0.90"),
        )
        .unwrap()
    };
    let decide = |portfolio: &PaperPortfolio, now, lower| {
        let quote = book(&market, "1", now, &[("0.50", "5")]);
        incremental_entry(
            &market,
            &quote,
            &bounds(now, lower),
            portfolio,
            Side::Up,
            now,
        )
        .unwrap()
    };
    let empty = PaperPortfolio::new(d("6"), vec![], false).unwrap();
    let (one, buy) = decide(&empty, 10_000, "0.61");
    assert!(buy.is_some());
    assert_eq!(one.spent().to_string(), "2.587500");
    assert!(decide(&one, 69_999, "0.65").1.is_none());
    assert!(decide(&one, 70_000, "0.61").1.is_none());
    let (two, buy) = decide(&one, 70_000, "0.65");
    assert!(buy.is_some());
    assert_eq!(two.spent().to_string(), "5.175000");
    assert!(decide(&two, 130_000, "0.69").1.is_none());
    assert!(PaperPortfolio::new(d("5"), two.entries().to_vec(), false).is_err());
    let pending = PaperPortfolio::new(d("6"), vec![], true).unwrap();
    assert!(decide(&pending, 10_000, "0.65").1.is_none());
    let quote = book(&market, "1", 20_000, &[("0.50", "5")]);
    assert!(matches!(
        incremental_entry(
            &market,
            &quote,
            &bounds(10_000, "0.65"),
            &empty,
            Side::Up,
            20_000
        ),
        Err(Error::Timing)
    ));
}

#[test]
fn rejects_invalid_payoff_identity_and_book_structure() {
    let mut invalid = spec();
    invalid.oracle = "binance_candle".into();
    assert!(matches!(Market::new(invalid), Err(Error::Rules)));
    let mut invalid = spec();
    invalid.down_token = "01".into();
    assert!(matches!(Market::new(invalid), Err(Error::Identity)));
    let mut invalid = spec();
    invalid.fee_exponent = 5;
    assert!(matches!(Market::new(invalid), Err(Error::Rules)));

    let market = Market::new(spec()).unwrap();
    let level = Level::new(d("0.4"), d("5")).unwrap();
    for (bids, asks) in [(vec![level], vec![level]), (vec![], vec![level, level])] {
        assert!(matches!(
            Book::new(
                market.spec().condition_id.clone(),
                "1".into(),
                100,
                100,
                bids,
                asks
            ),
            Err(Error::Book)
        ));
    }
    assert!(matches!(Level::new(d("NaN"), d("5")), Err(Error::Decimal)));
    assert!(matches!(
        estimate_buy(
            &market,
            &book(&market, "1", 10_000, &[("0.40", "5")]),
            d("1.001"),
            NOW
        ),
        Err(Error::OrderSize)
    ));
}

#[test]
fn cost_grid_matches_golden_fee_curve_at_every_cent() {
    use glitch_polymarket::{CostGrid, CostRole};

    let mut previous = vec![d("0"); 99];
    for (rate, rate_bps, examples) in [
        ("0.01", 100usize, ["0.05048", "0.50250", "0.95048"]),
        ("0.05", 500, ["0.05238", "0.51250", "0.95238"]),
        ("0.07", 700, ["0.05333", "0.51750", "0.95333"]),
    ] {
        let market = Market::new(MarketSpec {
            fee_rate: d(rate),
            ..spec()
        })
        .unwrap();
        let grid = CostGrid::new(
            &market,
            rate,
            vec![60_000, 300_000],
            d("0.005"),
            d("0"),
            CostRole::Taker,
        )
        .unwrap();
        let report = grid.evaluate();
        assert_eq!(report.regime_tag, rate);
        let rows = report.rows;
        assert_eq!(rows.len(), 198);
        for (expiry, band) in [60_000, 300_000].into_iter().zip(rows.as_chunks::<99>().0) {
            for (index, row) in band.iter().enumerate() {
                let metrics = row.outcome.as_ref().unwrap();
                let cents = index + 1;
                let units = (rate_bps * cents * (100 - cents)).div_ceil(1000);
                assert_eq!(row.price, d(&format!("0.{cents:02}")));
                assert_eq!(metrics.fee_per_share, d(&format!("{units}e-5")));
                assert_eq!(
                    metrics.fee_per_share,
                    fee_for(&market, d("1"), row.price).unwrap()
                );
                assert_eq!(
                    metrics.minimum_calibration_edge,
                    d(&format!("{}e-5", units + 500))
                );
                assert_eq!(row.expiry_ms, expiry);
                assert!(metrics.break_even >= previous[index]);
                previous[index] = metrics.break_even;
            }
            for (index, expected) in [4, 49, 94].into_iter().zip(examples) {
                assert_eq!(
                    band[index].outcome.as_ref().unwrap().break_even,
                    d(expected)
                );
            }
        }
    }
}

#[test]
fn cost_grid_rejects_missing_tag_and_bad_assumptions() {
    use glitch_polymarket::{CostGrid, CostRole};

    let market = Market::new(spec()).unwrap();
    let maker = |charge| CostRole::MakerAssumption {
        fee_per_share: d("0"),
        adverse_selection: charge,
    };
    let grid = |tag, expiry, role| CostGrid::new(&market, tag, expiry, d("0.005"), d("0.01"), role);
    assert!(grid(" ", vec![1], CostRole::Taker).is_err());
    assert!(grid("fixture", vec![2, 1], CostRole::Taker).is_err());
    assert!(grid("fixture", vec![1, 1], CostRole::Taker).is_err());
    assert!(grid("fixture", vec![300_001], CostRole::Taker).is_err());
    assert!(grid("fixture", vec![1], maker(d("-0.01"))).is_err());
    assert!(grid("fixture", vec![1], maker(d("1.01"))).is_err());
    let grid = grid("fixture", vec![1], maker(d("0.02"))).unwrap();
    let report = grid.evaluate();
    let last = report.rows.last().unwrap();
    let metrics = last.outcome.as_ref().unwrap();
    assert_eq!(last.role, maker(d("0.02")));
    assert_eq!(last.role.label(), "assumption");
    assert_eq!(metrics.break_even, d("1.02"));
    assert!(!metrics.positive_edge_possible);
}

#[test]
fn depth_net_edge_matches_paper_entry_for_both_sides() {
    use glitch_polymarket::{
        PaperPortfolio, ProbabilityBounds, Side, incremental_entry, net_buy_edge,
    };

    let market = Market::new(spec()).unwrap();
    let bounds = ProbabilityBounds::new(
        market.spec().condition_id.clone(),
        market.spec().rule_hash.clone(),
        NOW.now_ms,
        d("0.65"),
        d("0.70"),
    )
    .unwrap();
    for (side, expected) in [(Side::Up, "0.1927778"), (Side::Down, "-0.1572222")] {
        let quote = book(
            &market,
            market.token_for(side),
            NOW.now_ms,
            &[("0.40", "1.00000001"), ("0.45", "4")],
        );
        let edge = net_buy_edge(&market, &quote, &bounds, side, d("5"), d("0"), NOW).unwrap();
        assert_eq!(edge, d(expected));
        assert_eq!(
            net_buy_edge(&market, &quote, &bounds, side, d("5"), d("0.01"), NOW).unwrap(),
            d(if side == Side::Up {
                "0.1827778"
            } else {
                "-0.1672222"
            })
        );
        let empty = PaperPortfolio::new(d("10"), vec![], false).unwrap();
        let (updated, _) =
            incremental_entry(&market, &quote, &bounds, &empty, side, NOW.now_ms).unwrap();
        if side == Side::Up {
            assert_eq!(updated.entries()[0].net_edge(), Some(edge));
        } else {
            assert!(updated.entries().is_empty());
        }
    }
}

fn terms(lag_ms: u64, rate: &str, haircut: &str) -> glitch_polymarket::SettlementTerms {
    glitch_polymarket::SettlementTerms {
        annual_rate: d(rate),
        redemption_lag_ms: lag_ms,
        dispute_tail_ms: 20_000,
        oracle_haircut: d(haircut),
    }
}

fn policy(lag_ms: u64, rate: &str) -> glitch_polymarket::SettlementPolicy {
    use glitch_polymarket::SettlementPolicy;
    let chainlink = terms(lag_ms, rate, "0");
    SettlementPolicy::new(chainlink, chainlink, terms(lag_ms, rate, "0.02"), chainlink).unwrap()
}

#[test]
fn settlement_edge_includes_expiry_lag_tail_and_family_haircut() {
    let market = Market::new(spec()).unwrap();
    let score = |lag, rate| {
        policy(lag, rate)
            .score(&market, 10_000, d("0.70"), d("0.50"))
            .unwrap()
    };
    let neutral = score(0, "0");
    assert_eq!(neutral.raw_edge, d("0.20"));
    assert_eq!(neutral.adjusted_edge, neutral.raw_edge);
    let base = score(10_000, "0.1");
    assert_eq!(base.lock_ms, 320_000);
    assert!(score(20_000, "0.1").adjusted_edge < base.adjusted_edge);
    assert!(score(10_000, "0.2").adjusted_edge < base.adjusted_edge);

    let hourly = Market::new(MarketSpec {
        end_ms: 3_600_000,
        oracle: "binance_candle".into(),
        twap_seconds: 0,
        ..spec()
    })
    .unwrap();
    let hourly_score = policy(0, "0")
        .score(&hourly, 10_000, d("0.01"), d("0.5"))
        .unwrap();
    assert_eq!(hourly_score.adjusted_edge, d("-0.50"));
    assert_eq!(hourly_score.oracle_haircut, d("0.02"));
    let neutral_terms = terms(0, "0", "0");
    assert!(
        glitch_polymarket::SettlementPolicy::new(
            neutral_terms,
            neutral_terms,
            neutral_terms,
            neutral_terms
        )
        .is_err()
    );
    assert!(
        glitch_polymarket::SettlementPolicy::new(
            terms(0, "NaN", "0"),
            neutral_terms,
            terms(0, "0", "0.02"),
            neutral_terms
        )
        .is_err()
    );
}

#[test]
fn settlement_reserves_cash_across_conditions_until_final_full_redemption() {
    use glitch_polymarket::{
        Error, LiabilityStatus, PaperPortfolio, ProbabilityBounds, SettlementEvent, Side,
        settlement_entry,
    };

    let first = Market::new(spec()).unwrap();
    let second = Market::new(MarketSpec {
        condition_id: format!("0x{}", "c".repeat(64)),
        up_token: "3".into(),
        down_token: "4".into(),
        start_ms: 300_000,
        end_ms: 600_000,
        ..spec()
    })
    .unwrap();
    let policy = policy(10_000, "0");
    let decide = |market: &Market, ledger: &PaperPortfolio, at| {
        let quote = book(market, market.token_for(Side::Up), at, &[("0.50", "5")]);
        let bounds = ProbabilityBounds::new(
            market.spec().condition_id.clone(),
            market.spec().rule_hash.clone(),
            at,
            d("0.65"),
            d("0.90"),
        )
        .unwrap();
        settlement_entry(market, &quote, &bounds, ledger, Side::Up, at, &policy)
    };
    let empty = PaperPortfolio::new(d("3.50"), vec![], false).unwrap();
    let (mut ledger, accepted) = decide(&first, &empty, 10_000).unwrap();
    assert!(accepted.is_some());
    let expiry = first.spec().end_ms;
    assert_eq!(
        first.lifecycle(active_observation(&first), expiry),
        Ok(MarketLifecycle::Expired),
    );
    let unresolved = ledger.liabilities_at(expiry).unwrap();
    assert_eq!(
        unresolved.first().unwrap().status,
        LiabilityStatus::Unresolved
    );
    assert_eq!(unresolved.first().unwrap().cost, d("2.5875"));
    assert!(decide(&second, &ledger, 300_000).unwrap().1.is_none());
    assert_eq!(
        ledger.apply_settlement(&first, 300_000, SettlementEvent::Redeemed(d("5"))),
        Err(Error::Settlement)
    );
    ledger
        .apply_settlement(&first, 300_000, SettlementEvent::Proposed)
        .unwrap();
    ledger
        .apply_settlement(&first, 301_000, SettlementEvent::Disputed)
        .unwrap();
    let liabilities = ledger.liabilities_at(301_000).unwrap();
    let liability = liabilities.first().unwrap();
    assert_eq!(liability.status, LiabilityStatus::Disputed);
    assert_eq!(liability.cost, d("2.5875"));
    assert!(decide(&second, &ledger, 331_000).unwrap().1.is_none());

    ledger
        .apply_settlement(
            &first,
            302_000,
            SettlementEvent::ProtocolFinal { up_payout: d("1") },
        )
        .unwrap();
    assert_eq!(
        ledger.apply_settlement(
            &first,
            302_000,
            SettlementEvent::ProtocolFinal {
                up_payout: d("1.00")
            },
        ),
        Ok(())
    );
    assert_eq!(
        ledger.apply_settlement(
            &first,
            302_000,
            SettlementEvent::ProtocolFinal { up_payout: d("0") },
        ),
        Err(Error::Settlement)
    );
    assert_eq!(
        ledger.liabilities_at(302_000).unwrap()[0].status,
        LiabilityStatus::ProtocolFinal
    );
    assert!(decide(&second, &ledger, 302_000).unwrap().1.is_none());
    let mut partial = ledger.clone();
    partial
        .apply_settlement(
            &first,
            331_000,
            SettlementEvent::ProtocolFinal {
                up_payout: d("1.00"),
            },
        )
        .unwrap();
    assert_eq!(
        partial.apply_settlement(&first, 330_000, SettlementEvent::Redeemed(d("2"))),
        Ok(())
    );
    assert_eq!(partial.liabilities_at(330_000).unwrap().len(), 1);
    assert!(decide(&second, &partial, 330_000).unwrap().1.is_none());
    assert_eq!(
        partial.apply_settlement(&first, 329_999, SettlementEvent::Redeemed(d("5"))),
        Err(Error::Timing)
    );
    let replaced = Market::new(MarketSpec {
        up_token: "7".into(),
        ..first.spec().clone()
    })
    .unwrap();
    assert_eq!(
        ledger.apply_settlement(&replaced, 303_000, SettlementEvent::Redeemed(d("5"))),
        Err(Error::Identity)
    );
    ledger
        .apply_settlement(&first, 303_000, SettlementEvent::Redeemed(d("2")))
        .unwrap();
    assert!(decide(&second, &ledger, 329_999).unwrap().1.is_none());
    ledger
        .apply_settlement(&first, 304_000, SettlementEvent::Redeemed(d("5")))
        .unwrap();
    assert_eq!(
        ledger.apply_settlement(&first, 304_000, SettlementEvent::Redeemed(d("4"))),
        Err(Error::Settlement)
    );
    assert!(decide(&second, &ledger, 329_999).unwrap().1.is_none());
    assert!(decide(&second, &ledger, 330_000).unwrap().1.is_some());
    assert!(matches!(
        decide(&second, &ledger, 303_999),
        Err(Error::Timing)
    ));
    assert_eq!(
        ledger.apply_settlement(&first, 330_000, SettlementEvent::Redeemed(d("6"))),
        Err(Error::Settlement)
    );
    assert_eq!(
        ledger
            .liabilities_at(304_000)
            .unwrap()
            .first()
            .unwrap()
            .cost,
        d("2.5875")
    );
    assert!(ledger.liabilities_at(330_000).unwrap().is_empty());
    ledger
        .apply_settlement(
            &first,
            330_000,
            SettlementEvent::ProtocolFinal { up_payout: d("1") },
        )
        .unwrap();
    ledger
        .apply_settlement(&first, 330_000, SettlementEvent::Redeemed(d("5.00")))
        .unwrap();
    assert!(ledger.liabilities_at(330_000).unwrap().is_empty());
    for (condition, up, down, affordable) in [
        ('c', "3", "4", true),
        ('d', "7", "8", true),
        ('e', "9", "10", false),
    ] {
        let market = Market::new(MarketSpec {
            condition_id: format!("0x{}", condition.to_string().repeat(64)),
            up_token: up.into(),
            down_token: down.into(),
            ..second.spec().clone()
        })
        .unwrap();
        let (updated, entry) = decide(&market, &ledger, 330_000).unwrap();
        assert_eq!(entry.is_some(), affordable);
        ledger = updated;
    }
}

#[test]
fn settlement_replays_keep_the_ledger_clock() {
    use glitch_polymarket::{
        LiabilityStatus, PaperPortfolio, ProbabilityBounds, SettlementEvent, Side, settlement_entry,
    };

    let market = Market::new(spec()).unwrap();
    let quote = book(&market, "1", 10_000, &[("0.50", "5")]);
    let bounds = ProbabilityBounds::new(
        market.spec().condition_id.clone(),
        market.spec().rule_hash.clone(),
        10_000,
        d("0.65"),
        d("0.90"),
    )
    .unwrap();
    let empty = PaperPortfolio::new(d("3.50"), vec![], false).unwrap();
    let (opened, entry) = settlement_entry(
        &market,
        &quote,
        &bounds,
        &empty,
        Side::Up,
        10_000,
        &policy(10_000, "0"),
    )
    .unwrap();
    assert!(entry.is_some());

    let mut proposed = opened.clone();
    proposed
        .apply_settlement(&market, 300_000, SettlementEvent::Proposed)
        .unwrap();
    proposed
        .apply_settlement(&market, 310_000, SettlementEvent::Proposed)
        .unwrap();
    assert_eq!(
        proposed.apply_settlement(&market, 305_000, SettlementEvent::Disputed),
        Ok(())
    );
    assert_eq!(
        proposed.liabilities_at(305_000).unwrap()[0].status,
        LiabilityStatus::Disputed
    );

    let mut redeemed = opened;
    redeemed
        .apply_settlement(
            &market,
            300_000,
            SettlementEvent::ProtocolFinal { up_payout: d("1") },
        )
        .unwrap();
    redeemed
        .apply_settlement(&market, 301_000, SettlementEvent::Redeemed(d("2")))
        .unwrap();
    redeemed
        .apply_settlement(&market, 310_000, SettlementEvent::Redeemed(d("2.00")))
        .unwrap();
    assert_eq!(
        redeemed.apply_settlement(&market, 305_000, SettlementEvent::Redeemed(d("5"))),
        Ok(())
    );
    assert!(redeemed.liabilities_at(330_000).unwrap().is_empty());
    assert_eq!(
        redeemed.apply_settlement(&market, 304_999, SettlementEvent::Redeemed(d("5"))),
        Err(Error::Timing)
    );
}

#[test]
fn settlement_entry_applies_lock_charge_before_admitting_a_tranche() {
    use glitch_polymarket::{PaperPortfolio, ProbabilityBounds, Side, settlement_entry};

    let market = Market::new(spec()).unwrap();
    let now = 10_000;
    let quote = book(&market, "1", now, &[("0.50", "5")]);
    let bounds = ProbabilityBounds::new(
        market.spec().condition_id.clone(),
        market.spec().rule_hash.clone(),
        now,
        d("0.558"),
        d("0.9"),
    )
    .unwrap();
    let portfolio = PaperPortfolio::new(d("3"), vec![], false).unwrap();
    let decide = |policy| {
        settlement_entry(&market, &quote, &bounds, &portfolio, Side::Up, now, &policy).unwrap()
    };
    assert!(decide(policy(0, "0")).1.is_some());
    assert!(decide(policy(31_536_000_000, "0.01")).1.is_none());
}

fn risk_book(market: &Market, token: &str, ask: &str, bids: &[(&str, &str)]) -> Book {
    Book::new(
        market.spec().condition_id.clone(),
        token.into(),
        NOW.now_ms,
        NOW.now_ms,
        bids.iter()
            .map(|(price, size)| Level::new(d(price), d(size)).unwrap())
            .collect(),
        vec![Level::new(d(ask), d("5")).unwrap()],
    )
    .unwrap()
}

fn risk_point(both: &str, first: &str, second: &str, revert: &str) -> glitch_polymarket::RiskPoint {
    glitch_polymarket::RiskPoint {
        both_settled: d(both),
        first_only: d(first),
        second_only: d(second),
        reverted: d(revert),
    }
}

#[test]
fn paired_risk_grid_preserves_net_floor_and_prices_each_stranded_exit() {
    use glitch_polymarket::{ExecutionRiskGrid, PairedBooks};
    let market = Market::new(spec()).unwrap();
    let up = risk_book(&market, "1", "0.40", &[("0.38", "2"), ("0.30", "3")]);
    let down = risk_book(&market, "2", "0.50", &[("0.45", "5")]);
    let points = vec![
        risk_point("1", "0", "0", "0"),
        risk_point("0.5", "0.2", "0.1", "0.1"),
        risk_point("0.5", "0.2", "0.1", "0.5"),
        risk_point("0", "0", "0", "0"),
    ];
    let report = ExecutionRiskGrid::new(points.clone(), d("0.2"))
        .unwrap()
        .evaluate(
            PairedBooks::CompleteSet(&market, &up, &down),
            d("5"),
            d("0.01"),
            NOW,
        );
    let plan = complete_set(&market, &up, &down, d("5"), d("0.01"), NOW)
        .unwrap()
        .unwrap();
    assert_eq!(
        report.rows.iter().map(|row| row.point).collect::<Vec<_>>(),
        points
    );
    let priced = report.pricing.as_ref().unwrap().as_ref().unwrap();
    assert_eq!(priced.plan, plan);
    assert!(!priced.plan.atomic() && !priced.plan.live_eligible());
    assert_eq!(priced.stranded_loss, [d("0.50109"), d("0.42413")]);
    assert_eq!(report.rows[0].expected_value, Ok(Some(plan.net_floor)));
    assert_eq!(report.rows[1].expected_value, Ok(Some(d("0.001619"))));
    assert_eq!(report.rows[2].expected_value, Ok(Some(d("-0.078381"))));
    assert_eq!(report.rows[3].expected_value, Ok(Some(d("0"))));
    assert!(report.rows[1].candidate());
    assert!(!report.rows[2].candidate());
    assert!(!report.rows[3].candidate());
}

#[test]
fn paired_risk_rejects_bad_declarations_and_keeps_unavailable_rows() {
    use glitch_polymarket::{ExecutionRiskGrid, PairedBooks};
    let certain = risk_point("1", "0", "0", "0");
    for points in [
        vec![],
        vec![certain, certain],
        vec![risk_point("0.9", "0.1", "1e-18", "0")],
        vec![risk_point("0.9", "0", "0", "0.100000000000000001")],
        vec![risk_point("0", "-0.1", "0", "0")],
        vec![risk_point("NaN", "0", "0", "0")],
    ] {
        assert!(ExecutionRiskGrid::new(points, d("0")).is_err());
    }
    assert!(ExecutionRiskGrid::new(vec![certain], d("-0.01")).is_err());
    let grid =
        ExecutionRiskGrid::new(vec![certain, risk_point("0", "0", "0", "0")], d("0")).unwrap();
    let low = Market::new(spec()).unwrap();
    let mut high = spec();
    high.condition_id = format!("0x{}", "c".repeat(64));
    high.up_token = "3".into();
    high.down_token = "4".into();
    high.strike = d("200");
    let high = Market::new(high).unwrap();
    let up = risk_book(&low, "1", "0.40", &[("0.38", "5")]);
    let thin = risk_book(&high, "4", "0.50", &[("0.45", "4.99")]);
    let full = risk_book(&high, "4", "0.50", &[("0.45", "5")]);
    let evaluate = |down, buffer| {
        grid.evaluate(
            PairedBooks::ThresholdDominance((&low, &up), (&high, down)),
            d("5"),
            d(buffer),
            NOW,
        )
    };
    let paired = threshold_dominance((&low, &up), (&high, &full), d("5"), d("0"), NOW)
        .unwrap()
        .unwrap();
    assert_eq!(
        evaluate(&full, "0").rows[0].expected_value,
        Ok(Some(paired.net_floor))
    );
    let unavailable = evaluate(&thin, "0");
    assert_eq!(unavailable.rows.len(), 2);
    for row in &unavailable.rows {
        assert_eq!(row.expected_value, Err(Error::ExitDepth));
        assert!(!row.candidate());
    }
    assert_eq!(evaluate(&full, "0.07").rows[0].expected_value, Ok(None));
}
