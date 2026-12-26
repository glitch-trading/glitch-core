#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use glitch_engine::contract::*;
use glitch_engine::tick_replay::*;
use glitch_num::Dec;

fn dec(text: &str) -> Dec {
    Dec::parse(text).unwrap()
}

fn levels(pairs: &[(&str, &str)]) -> Vec<Level> {
    pairs
        .iter()
        .map(|(price, size)| Level {
            price: dec(price),
            size: dec(size),
        })
        .collect()
}

fn snapshot(ms: u64, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> MarketEvent {
    MarketEvent::Snapshot(Snapshot {
        instrument: "BTC".into(),
        source_ms: ms,
        received_ms: ms,
        bids: levels(bids),
        asks: levels(asks),
    })
}

fn sell(ms: u64, price: &str, size: &str) -> MarketEvent {
    MarketEvent::Trade(Trade {
        instrument: "BTC".into(),
        source_ms: ms,
        received_ms: ms,
        aggressor: Side::Sell,
        price: dec(price),
        size: dec(size),
    })
}

fn feed(events: Vec<MarketEvent>) -> ReplayFeed {
    ReplayFeed {
        regime_tag: Some("hl-test".into()),
        max_snapshot_interval_ms: 1_000,
        depth_cap: 20,
        events,
    }
}

fn spec(seed: u64) -> EngineSpec {
    EngineSpec {
        engine: TICK_REPLAY_V1.into(),
        costs: CostModel {
            fee_bps_taker: Some(dec("4.5")),
            slippage_bps: dec("0"),
            funding_policy: FundingPolicy::CreditAndDebit,
            taker_delay_ms: 40,
            regime_tag: Some("hl-test".into()),
        },
        terminal_policy: TerminalPolicy::LeaveOpenCensored,
        reconciliation_tolerance: dec("0"),
        seed: Some(seed),
    }
}

fn pipeline(orders: Vec<OrderRequest>) -> Pipeline {
    Pipeline {
        start_ms: 0,
        end_ms: 10_000,
        initial_equity: dec("1000"),
        maker_fee_bps: dec("1.5"),
        latency: LatencyModel {
            submit: Latency {
                min_ms: 10,
                max_ms: 40,
            },
            cancel: Latency {
                min_ms: 5,
                max_ms: 25,
            },
        },
        orders,
    }
}

fn order(
    id: &str,
    decision_ms: u64,
    side: Side,
    limit: &str,
    quantity: &str,
    kind: OrderKind,
) -> OrderRequest {
    OrderRequest {
        id: id.into(),
        instrument: "BTC".into(),
        decision_ms,
        side,
        limit: dec(limit),
        quantity: dec(quantity),
        kind,
    }
}

const RESTING: OrderKind = OrderKind::Maker { cancel_ms: None };

fn replay(seed: u64, events: Vec<MarketEvent>, orders: Vec<OrderRequest>) -> EngineResult {
    check_conformance(&TickReplay, &spec(seed), || {
        (feed(events.clone()), pipeline(orders.clone()))
    })
    .unwrap()
}

fn fills(result: &EngineResult) -> Vec<&Fill> {
    result
        .ledger()
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Fill(fill) => Some(fill),
            _ => None,
        })
        .collect()
}

#[test]
fn maker_at_touch_fills_only_after_the_queue_ahead_trades() {
    let book = |ms| snapshot(ms, &[("100", "10"), ("99", "4")], &[("101", "3")]);
    let result = replay(
        7,
        vec![
            book(100),
            sell(300, "100", "4"),
            sell(400, "99", "50"),
            sell(500, "100", "5"),
            sell(600, "100", "3"),
            book(9_900),
        ],
        vec![order("m1", 150, Side::Buy, "100", "2", RESTING)],
    );
    let fills = fills(&result);
    assert_eq!(fills.len(), 1);
    let fill = fills[0];
    assert_eq!(fill.time.effective_ms, 600);
    assert_eq!(fill.quantity.to_canonical_string(), "2");
    assert_eq!(fill.liquidity, Liquidity::Maker);
    assert_eq!(fill.source, FillSource::QueueTrade);
    assert_eq!(fill.depth_id.as_deref(), Some("4:trade"));
    assert_eq!(fill.fee.to_canonical_string(), "0.03000");
    let censored = &result.ledger().censored_positions[0];
    assert_eq!(censored.quantity.to_canonical_string(), "2");
}

#[test]
fn snapshot_removals_are_assumed_behind_the_order() {
    let result = replay(
        7,
        vec![
            snapshot(100, &[("100", "10")], &[("101", "3")]),
            snapshot(300, &[("100", "12")], &[("101", "3")]),
            snapshot(400, &[("100", "6")], &[("101", "3")]),
            sell(500, "100", "6"),
            sell(600, "100", "1"),
            snapshot(9_900, &[("100", "6")], &[("101", "3")]),
        ],
        vec![order("m1", 150, Side::Buy, "100", "2", RESTING)],
    );
    let fills = fills(&result);
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].time.effective_ms, 600);
    assert_eq!(fills[0].quantity.to_canonical_string(), "1");
    assert!(result.ledger().events.iter().any(|event| matches!(
        event,
        Event::Remainder(remainder) if remainder.reason == "resting at replay end"
            && remainder.quantity.to_canonical_string() == "1"
    )));
}

#[test]
fn taker_beyond_visible_depth_fills_partially_and_records_the_remainder() {
    let result = replay(
        7,
        vec![
            snapshot(
                100,
                &[("99", "1")],
                &[("101", "1"), ("102", "2"), ("110", "9")],
            ),
            snapshot(9_900, &[("99", "1")], &[("110", "9")]),
        ],
        vec![order("t1", 200, Side::Buy, "105", "5", OrderKind::Taker)],
    );
    let fills = fills(&result);
    let walked: Vec<_> = fills
        .iter()
        .map(|fill| {
            (
                fill.price.to_canonical_string(),
                fill.quantity.to_canonical_string(),
                fill.depth_id.clone().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        walked,
        [
            ("101".into(), "1".into(), "0:ask:0".into()),
            ("102".into(), "2".into(), "0:ask:1".into()),
        ]
    );
    let remainder = result
        .ledger()
        .events
        .iter()
        .find_map(|event| match event {
            Event::Remainder(remainder) => Some(remainder),
            _ => None,
        })
        .unwrap();
    assert_eq!(remainder.quantity.to_canonical_string(), "2");
    assert_eq!(remainder.time.effective_ms, fills[0].time.effective_ms);
    assert_eq!(
        result.reconciliation().ledger_change.to_canonical_string(),
        "-8.13725"
    );
}

#[test]
fn a_second_taker_cannot_reuse_depth_already_taken() {
    let result = replay(
        7,
        vec![
            snapshot(100, &[("99", "1")], &[("101", "1")]),
            snapshot(9_900, &[("99", "1")], &[("102", "1")]),
        ],
        vec![
            order("t1", 200, Side::Buy, "101", "1", OrderKind::Taker),
            order("t2", 300, Side::Buy, "101", "1", OrderKind::Taker),
        ],
    );
    assert_eq!(fills(&result).len(), 1);
}

#[test]
fn same_seed_is_byte_identical_and_seeds_move_fills_only_within_latency_bounds() {
    let events = vec![
        snapshot(100, &[("99", "1")], &[("101", "50")]),
        snapshot(1_000, &[("99", "1")], &[("101", "50")]),
        snapshot(9_900, &[("99", "1")], &[("101", "50")]),
    ];
    let orders: Vec<_> = (0..5)
        .map(|n| {
            order(
                &format!("t{n}"),
                200 + n * 100,
                Side::Buy,
                "101",
                "1",
                OrderKind::Taker,
            )
        })
        .collect();
    let first = replay(11, events.clone(), orders.clone())
        .to_canonical_json()
        .unwrap();
    let second = replay(11, events.clone(), orders.clone())
        .to_canonical_json()
        .unwrap();
    assert_eq!(first, second);

    let mut delays = std::collections::BTreeSet::new();
    for seed in 0..20 {
        let result = replay(seed, events.clone(), orders.clone());
        let fills = fills(&result);
        assert_eq!(fills.len(), orders.len());
        for fill in fills {
            let delay = fill.time.effective_ms - fill.time.decision_ms;
            assert!((10..=40).contains(&delay), "delay {delay} outside bounds");
            delays.insert(delay);
        }
    }
    assert!(delays.len() > 1, "seeds never changed a fill time");
}

#[test]
fn snapshot_gap_during_a_resting_order_is_reported_without_fills_inside_it() {
    let result = replay(
        7,
        vec![
            snapshot(100, &[("100", "1")], &[("101", "3")]),
            sell(1_500, "100", "5"),
            snapshot(2_000, &[("100", "4")], &[("101", "3")]),
            sell(2_100, "100", "4"),
            sell(2_200, "100", "1"),
            snapshot(9_900, &[("100", "4")], &[("101", "3")]),
        ],
        vec![order("m1", 150, Side::Buy, "100", "1", RESTING)],
    );
    assert_eq!(
        gaps(&result)[1],
        (1_100, 2_000, "snapshot interval exceeded")
    );
    let fills = fills(&result);
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].time.effective_ms, 2_200);
    assert_no_fill_inside_gaps(&result);
}

#[test]
fn archived_gap_blocks_fills_until_the_next_snapshot() {
    let result = replay(
        7,
        vec![
            snapshot(100, &[("100", "1")], &[("101", "3")]),
            MarketEvent::Gap {
                instrument: "BTC".into(),
                received_ms: 300,
                reason: "websocket reconnect".into(),
            },
            sell(400, "100", "9"),
            snapshot(500, &[("100", "0.5")], &[("101", "3")]),
            sell(600, "100", "2"),
            snapshot(9_900, &[("100", "0.5")], &[("101", "3")]),
        ],
        vec![order("m1", 150, Side::Buy, "100", "1", RESTING)],
    );
    let fills = fills(&result);
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].time.effective_ms, 600);
    assert!(result.ledger().events.iter().any(|event| matches!(
        event,
        Event::Gap(gap) if gap.start_ms == 300 && gap.end_ms == 500 && gap.reason == "websocket reconnect"
    )));
}

#[test]
fn depth_cap_hiding_the_resting_price_is_a_gap() {
    let mut events = vec![snapshot(100, &[("100", "1"), ("99", "1")], &[("101", "1")])];
    let mut capped = feed(Vec::new());
    capped.depth_cap = 2;
    events.push(snapshot(
        300,
        &[("100.5", "1"), ("100.2", "1")],
        &[("101", "1")],
    ));
    events.push(sell(400, "99", "5"));
    events.push(snapshot(600, &[("100", "1"), ("99", "1")], &[("101", "1")]));
    capped.events = events;
    let orders = pipeline(vec![order("m1", 150, Side::Buy, "99", "1", RESTING)]);
    let result = run(&TickReplay, &spec(7), &capped, &orders).unwrap();
    assert!(fills(&result).is_empty());
    assert!(result.ledger().events.iter().any(|event| matches!(
        event,
        Event::Gap(gap) if gap.start_ms == 300 && gap.end_ms == 600
            && gap.reason == "depth cap hides resting price"
    )));
}

#[test]
fn cancel_latency_and_post_only_rejections_are_explicit() {
    let result = replay(
        7,
        vec![
            snapshot(100, &[("100", "1")], &[("101", "3")]),
            sell(2_000, "100", "5"),
        ],
        vec![
            order(
                "m1",
                150,
                Side::Buy,
                "100",
                "1",
                OrderKind::Maker {
                    cancel_ms: Some(500),
                },
            ),
            order("m2", 160, Side::Buy, "101", "1", RESTING),
        ],
    );
    assert!(fills(&result).is_empty());
    let events = &result.ledger().events;
    assert!(events.iter().any(|event| matches!(
        event,
        Event::Remainder(remainder) if remainder.reason == "cancelled"
            && (505..=525).contains(&remainder.time.effective_ms)
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        Event::Rejection(rejection) if rejection.reason == "post-only order would cross"
    )));
    let json = result.to_canonical_json().unwrap();
    assert_eq!(
        EngineResult::from_json(&json)
            .unwrap()
            .to_canonical_json()
            .unwrap(),
        json
    );
}

#[test]
fn invalid_specs_and_inputs_are_rejected() {
    let events = vec![snapshot(100, &[("99", "1")], &[("101", "1")])];
    let orders = pipeline(vec![order(
        "t1",
        200,
        Side::Buy,
        "101",
        "1",
        OrderKind::Taker,
    )]);
    let mut unseeded = spec(7);
    unseeded.seed = None;
    let mut latency = spec(7);
    latency.costs.taker_delay_ms = 50;
    let mut slippage = spec(7);
    slippage.costs.slippage_bps = dec("1");
    for bad in [unseeded, latency, slippage] {
        assert!(matches!(
            run(&TickReplay, &bad, &feed(events.clone()), &orders),
            Err(EngineError::Invalid(_))
        ));
    }
    let crossed = feed(vec![snapshot(100, &[("101", "1")], &[("101", "1")])]);
    assert!(run(&TickReplay, &spec(7), &crossed, &orders).is_err());
    let mut duplicate = orders.clone();
    duplicate.orders.push(duplicate.orders[0].clone());
    assert!(run(&TickReplay, &spec(7), &feed(events), &duplicate).is_err());
}

fn gaps(result: &EngineResult) -> Vec<(u64, u64, &str)> {
    result
        .ledger()
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Gap(gap) => Some((gap.start_ms, gap.end_ms, gap.reason.as_str())),
            _ => None,
        })
        .collect()
}

fn assert_no_fill_inside_gaps(result: &EngineResult) {
    for (start, end, _) in gaps(result) {
        for fill in fills(result) {
            assert!(
                !(start..end).contains(&fill.time.effective_ms),
                "fill at {} inside gap [{start}, {end})",
                fill.time.effective_ms
            );
        }
    }
}

#[test]
fn maker_trade_at_the_stale_boundary_is_inside_the_gap_and_does_not_fill() {
    let result = replay(
        7,
        vec![
            snapshot(100, &[("100", "1")], &[("101", "3")]),
            sell(1_100, "100", "5"),
            snapshot(3_000, &[("100", "1")], &[("101", "3")]),
        ],
        vec![order("m1", 150, Side::Buy, "100", "1", RESTING)],
    );
    assert!(fills(&result).is_empty());
    assert_eq!(
        gaps(&result)[1],
        (1_100, 3_000, "snapshot interval exceeded")
    );
    assert_no_fill_inside_gaps(&result);
}

#[test]
fn taker_arriving_at_the_stale_boundary_is_rejected() {
    let fixed = |decision_ms| {
        let mut pipeline = pipeline(vec![order(
            "t1",
            decision_ms,
            Side::Buy,
            "101",
            "1",
            OrderKind::Taker,
        )]);
        pipeline.latency.submit.min_ms = 40;
        pipeline
    };
    let events = vec![
        snapshot(100, &[("100", "1")], &[("101", "3")]),
        snapshot(3_000, &[("100", "1")], &[("101", "3")]),
        snapshot(9_900, &[("100", "1")], &[("101", "3")]),
    ];
    let run = |decision_ms| {
        check_conformance(&TickReplay, &spec(7), || {
            (feed(events.clone()), fixed(decision_ms))
        })
        .unwrap()
    };
    let last_valid = run(1_059);
    assert_eq!(fills(&last_valid).len(), 1);
    assert_eq!(fills(&last_valid)[0].time.effective_ms, 1_099);
    assert_no_fill_inside_gaps(&last_valid);
    let boundary = run(1_060);
    assert!(fills(&boundary).is_empty());
    assert!(boundary.ledger().events.iter().any(|event| matches!(
        event,
        Event::Rejection(rejection) if rejection.reason == "book unavailable at arrival"
    )));
    assert_no_fill_inside_gaps(&boundary);
}

#[test]
fn snapshot_depth_is_valid_until_the_gap_starts() {
    let depth = feed(vec![snapshot(100, &[("100", "1")], &[("101", "3")])])
        .depth("0:bid:0")
        .unwrap();
    assert_eq!(depth.valid_through_ms, 1_099);
}

#[test]
fn stale_interval_before_an_archived_gap_is_reported() {
    let archived = MarketEvent::Gap {
        instrument: "BTC".into(),
        received_ms: 3_000,
        reason: "websocket reconnect".into(),
    };
    let order = || vec![order("m1", 150, Side::Buy, "100", "1", RESTING)];
    let resumed = replay(
        7,
        vec![
            snapshot(100, &[("100", "1")], &[("101", "3")]),
            archived.clone(),
            snapshot(4_000, &[("100", "1")], &[("101", "3")]),
        ],
        order(),
    );
    assert_eq!(
        gaps(&resumed),
        vec![
            (0, 100, "no snapshot received"),
            (1_100, 3_000, "snapshot interval exceeded"),
            (3_000, 4_000, "websocket reconnect"),
            (5_000, 10_000, "snapshot interval exceeded")
        ]
    );
    let unresumed = replay(
        7,
        vec![snapshot(100, &[("100", "1")], &[("101", "3")]), archived],
        order(),
    );
    assert_eq!(
        gaps(&unresumed),
        vec![
            (0, 100, "no snapshot received"),
            (1_100, 3_000, "snapshot interval exceeded"),
            (3_000, 10_000, "websocket reconnect")
        ]
    );
}

#[test]
fn leading_and_never_snapshotted_instruments_are_reported_as_gaps() {
    let mut eth = order("t2", 300, Side::Buy, "101", "1", OrderKind::Taker);
    eth.instrument = "ETH".into();
    let result = replay(
        7,
        vec![
            snapshot(100, &[("99", "1")], &[("101", "1")]),
            snapshot(9_900, &[("99", "1")], &[("101", "1")]),
        ],
        vec![
            order("t1", 50, Side::Buy, "101", "1", OrderKind::Taker),
            eth,
        ],
    );
    let ledger_gaps: Vec<_> = result
        .ledger()
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Gap(gap) => Some((gap.instrument.as_str(), gap.start_ms, gap.end_ms)),
            _ => None,
        })
        .collect();
    assert!(ledger_gaps.contains(&("BTC", 0, 100)));
    assert!(ledger_gaps.contains(&("ETH", 0, 10_000)));
    assert!(fills(&result).is_empty());
    let rejected = result
        .ledger()
        .events
        .iter()
        .filter(|event| {
            matches!(event, Event::Rejection(rejection) if rejection.reason == "book unavailable at arrival")
        })
        .count();
    assert_eq!(rejected, 2);
    assert_no_fill_inside_gaps(&result);
}

#[test]
fn trade_through_the_limit_neither_fills_nor_advances_the_queue() {
    let result = replay(
        7,
        vec![
            snapshot(100, &[("100", "3")], &[("101", "3")]),
            sell(300, "99", "50"),
            sell(400, "100", "3"),
            sell(500, "100", "1"),
            snapshot(9_900, &[("100", "3")], &[("101", "3")]),
        ],
        vec![order("m1", 150, Side::Buy, "100", "1", RESTING)],
    );
    let fills = fills(&result);
    assert_eq!(fills.len(), 1);
    assert_eq!(fills[0].depth_id.as_deref(), Some("3:trade"));
}

#[test]
fn censored_position_without_a_valid_book_at_the_end_is_rejected() {
    let taker = || vec![order("t1", 200, Side::Buy, "101", "1", OrderKind::Taker)];
    let book = snapshot(100, &[("99", "1")], &[("101", "1")]);
    let archived = MarketEvent::Gap {
        instrument: "BTC".into(),
        received_ms: 9_950,
        reason: "websocket reconnect".into(),
    };
    for events in [
        vec![book.clone()],
        vec![
            book.clone(),
            snapshot(9_900, &[("99", "1")], &[("101", "1")]),
            archived,
        ],
    ] {
        let result = run(&TickReplay, &spec(7), &feed(events), &pipeline(taker()));
        assert!(matches!(
            result,
            Err(EngineError::Rejected(reason)) if reason == "censored position has no valid mark at replay end"
        ));
    }
}

struct EarlyFills;

impl Engine for EarlyFills {
    type Feed = ReplayFeed;
    type Pipeline = Pipeline;

    fn engine_id(&self) -> &'static str {
        TICK_REPLAY_V1
    }

    fn min_fill_delay_ms(&self, pipeline: &Pipeline) -> Option<u64> {
        Some(pipeline.latency.submit.max_ms + 1)
    }

    fn evaluate(
        &self,
        spec: &EngineSpec,
        feed: &ReplayFeed,
        pipeline: &Pipeline,
    ) -> Result<RunLedger, EngineError> {
        TickReplay.evaluate(spec, feed, pipeline)
    }
}

#[test]
fn fills_before_the_minimum_submit_latency_are_rejected() {
    let events = vec![
        snapshot(100, &[("99", "1")], &[("101", "1")]),
        snapshot(9_900, &[("99", "1")], &[("101", "1")]),
    ];
    let orders = pipeline(vec![order(
        "t1",
        200,
        Side::Buy,
        "101",
        "1",
        OrderKind::Taker,
    )]);
    assert!(run(&TickReplay, &spec(7), &feed(events.clone()), &orders).is_ok());
    assert!(matches!(
        run(&EarlyFills, &spec(7), &feed(events), &orders),
        Err(EngineError::Invalid("fill precedes the minimum latency"))
    ));
}
