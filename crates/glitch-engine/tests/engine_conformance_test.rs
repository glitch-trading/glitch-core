#![allow(clippy::unwrap_used)]

use glitch_engine::contract::*;
use glitch_num::Dec;

fn dec(text: &str) -> Dec {
    Dec::parse(text).unwrap()
}

const WHEN: EventTime = EventTime {
    source_ms: 10,
    received_ms: 11,
    decision_ms: 11,
    effective_ms: 61,
};

struct Feed;

impl PitFeed for Feed {
    fn depth(&self, id: &str) -> Option<Depth> {
        matches!(id, "snapshot-1:ask-0" | "future:ask-0").then(|| Depth {
            regime_tag: Some("fee-v1".into()),
            source_ms: 10,
            received_ms: 11,
            available_ms: if id == "future:ask-0" { 62 } else { 61 },
            valid_through_ms: 62,
            instrument: "up".into(),
            side: Side::Buy,
            price: dec("0.5"),
            quantity: dec("2"),
        })
    }

    fn next_open_ms(&self, instrument: &str, decision_ms: u64) -> Option<u64> {
        (instrument == "BTC" && (11..61).contains(&decision_ms)).then_some(61)
    }
}

struct Mock(Fault, std::cell::Cell<bool>);

#[derive(Clone, Copy)]
enum Fault {
    None,
    Source,
    Early,
    Delay,
    Order,
    Depth,
    MissingDepth,
    DepthPrice,
    FutureDepth,
    Accounting,
    Regime,
    Nondeterminism,
    Insolvency,
}

impl Engine for Mock {
    type Feed = Feed;
    type Pipeline = ();

    fn engine_id(&self) -> &'static str {
        BINARY_BOOK_V1
    }

    fn evaluate(&self, _: &EngineSpec, _: &Feed, _: &()) -> Result<RunLedger, EngineError> {
        let mut fill = Fill {
            time: WHEN,
            instrument: "up".into(),
            side: Side::Buy,
            price: dec("0.5"),
            quantity: dec("1"),
            fee: dec("0.10"),
            pnl: dec("0"),
            liquidity: Liquidity::Taker,
            source: FillSource::BookWalk,
            depth_id: Some("snapshot-1:ask-0".into()),
            regime_tag: Some("fee-v1".into()),
        };
        match self.0 {
            Fault::Source => fill.time.source_ms = 12,
            Fault::Early => fill.time.effective_ms = 10,
            Fault::Delay => fill.time.effective_ms = 60,
            Fault::Depth => fill.quantity = dec("1.01"),
            Fault::MissingDepth => fill.depth_id = Some("unknown".into()),
            Fault::DepthPrice => fill.price = dec("0.6"),
            Fault::FutureDepth => fill.depth_id = Some("future:ask-0".into()),
            Fault::Regime => fill.regime_tag = None,
            Fault::Nondeterminism if self.1.replace(true) => fill.pnl = dec("0.00001"),
            Fault::Insolvency => return Err(EngineError::Rejected("insolvency".into())),
            _ => {}
        }
        let mut events = vec![Event::Fill(fill.clone()), Event::Fill(fill)];
        events.push(Event::Settlement(Settlement {
            regime_tag: Some("fee-v1".into()),
            time: WHEN,
            instrument: "up".into(),
            quantity: dec("2"),
            pnl: dec("0.50"),
        }));
        if matches!(self.0, Fault::Order) {
            events.push(Event::Decision(Decision {
                time: EventTime {
                    effective_ms: 11,
                    ..WHEN
                },
                instrument: "up".into(),
            }));
        }
        Ok(RunLedger {
            equity: vec![
                EquityPoint {
                    effective_ms: 0,
                    equity: dec("10.00"),
                },
                EquityPoint {
                    effective_ms: 61,
                    equity: dec(if matches!(self.0, Fault::Accounting) {
                        "10.31"
                    } else {
                        "10.30"
                    }),
                },
            ],
            events,
            censored_positions: vec![CensoredPosition {
                instrument: "other".into(),
                quantity: dec("-1"),
                unrealized_pnl: dec("-0.00"),
            }],
        })
    }
}

fn spec() -> EngineSpec {
    EngineSpec {
        engine: BINARY_BOOK_V1.into(),
        costs: CostModel {
            fee_bps_taker: None,
            slippage_bps: dec("0"),
            funding_policy: FundingPolicy::CreditAndDebit,
            taker_delay_ms: 50,
            regime_tag: Some("fee-v1".into()),
        },
        terminal_policy: TerminalPolicy::LeaveOpenCensored,
        reconciliation_tolerance: dec("0.0001"),
        seed: None,
    }
}

#[test]
fn broken_engines_fail_the_corresponding_rule() {
    for (fault, reason) in [
        (Fault::Source, "timestamp"),
        (Fault::Early, "timestamp"),
        (Fault::Delay, "delay"),
        (Fault::Order, "event order"),
        (Fault::Depth, "depth"),
        (Fault::MissingDepth, "depth"),
        (Fault::DepthPrice, "depth"),
        (Fault::FutureDepth, "depth"),
        (Fault::Accounting, "reconciliation"),
        (Fault::Regime, "regime"),
        (Fault::Nondeterminism, "determinism"),
        (Fault::Insolvency, "insolvency"),
    ] {
        let err =
            check_conformance(&Mock(fault, false.into()), &spec(), || (Feed, ())).unwrap_err();
        assert!(err.to_string().contains(reason), "{err} != {reason}");
    }
}

#[test]
fn valid_engine_repeats_and_round_trips_exact_decimal_strings() {
    let report =
        check_conformance(&Mock(Fault::None, false.into()), &spec(), || (Feed, ())).unwrap();
    let json = report.to_canonical_json().unwrap();
    let text = std::str::from_utf8(&json).unwrap();
    assert!(text.contains(r#""equity":"10.00""#));
    assert!(text.contains(r#""unrealized_pnl":"-0.00""#));
    assert_eq!(
        EngineResult::from_json(&json)
            .unwrap()
            .to_canonical_json()
            .unwrap(),
        json
    );
    for malformed in [
        text.replace(r#""equity":"10.00""#, r#""equity":10.00"#),
        text.replace(r#""equity":"10.00""#, r#""equity":"10.00","extra":0"#),
        text.replace(
            r#""equity":"10.00""#,
            r#""equity":"10.00","equity":"10.00""#,
        ),
        text.replace(r#""equity":"10.30""#, r#""equity":"10.31""#),
        text.replace(r#""fee_bps_taker":null,"#, ""),
        text.replace(r#""seed":null,"#, ""),
    ] {
        assert!(EngineResult::from_json(malformed.as_bytes()).is_err());
    }
}

struct Candle {
    engine: &'static str,
    source: FillSource,
    open_ms: u64,
    funding: Dec,
}

impl Engine for Candle {
    type Feed = Feed;
    type Pipeline = ();

    fn engine_id(&self) -> &'static str {
        self.engine
    }

    fn evaluate(&self, _: &EngineSpec, _: &Feed, _: &()) -> Result<RunLedger, EngineError> {
        let time = if matches!(self.source, FillSource::Liquidation | FillSource::LimitExit) {
            EventTime {
                source_ms: self.open_ms,
                received_ms: self.open_ms,
                decision_ms: self.open_ms,
                effective_ms: self.open_ms,
            }
        } else {
            EventTime {
                source_ms: 11,
                effective_ms: self.open_ms,
                ..WHEN
            }
        };
        Ok(RunLedger {
            equity: vec![
                EquityPoint {
                    effective_ms: 0,
                    equity: dec("10.00"),
                },
                EquityPoint {
                    effective_ms: 61,
                    equity: dec("10.92"),
                },
            ],
            events: vec![
                Event::Funding(FundingEvent {
                    time,
                    instrument: "BTC".into(),
                    paid: self.funding,
                    regime_tag: None,
                }),
                Event::Fill(Fill {
                    time,
                    instrument: "BTC".into(),
                    side: Side::Sell,
                    price: dec("100"),
                    quantity: dec("1"),
                    fee: dec("0.10"),
                    pnl: dec("1.00"),
                    liquidity: Liquidity::Taker,
                    source: self.source,
                    depth_id: None,
                    regime_tag: None,
                }),
            ],
            censored_positions: vec![],
        })
    }
}

fn candle_spec(engine: &str) -> EngineSpec {
    let mut spec = spec();
    spec.engine = engine.into();
    spec.costs.fee_bps_taker = Some(dec("10"));
    spec.costs.taker_delay_ms = 0;
    spec.costs.regime_tag = None;
    spec.terminal_policy = TerminalPolicy::LastCoveredOpenAfterBoundaryFundingNoNewEntry;
    spec
}

#[test]
fn candle_requires_a_covered_open_and_honors_funding_policy() {
    let mut spec = candle_spec(CANDLE_PERP_V1);
    let mut candle = Candle {
        engine: CANDLE_PERP_V1,
        source: FillSource::CandleOpen,
        open_ms: 61,
        funding: dec("-0.02"),
    };
    let report = check_conformance(&candle, &spec, || (Feed, ())).unwrap();
    assert_eq!(
        report.reconciliation().ledger_change.to_canonical_string(),
        "0.92"
    );
    spec.costs.funding_policy = FundingPolicy::DiscardReceipts;
    assert!(matches!(
        run(&candle, &spec, &Feed, &()),
        Err(EngineError::Invalid("funding policy discards receipts"))
    ));

    spec.costs.funding_policy = FundingPolicy::CreditAndDebit;
    candle.open_ms = 60;
    assert!(matches!(
        run(&candle, &spec, &Feed, &()),
        Err(EngineError::Invalid(
            "candle fill is outside the covered next open"
        ))
    ));
}

#[test]
fn liquidation_fills_belong_to_the_leveraged_candle_engine_at_a_covered_bar() {
    let spec = candle_spec(CANDLE_PERP_LEVERAGED_V1);
    let mut candle = Candle {
        engine: CANDLE_PERP_LEVERAGED_V1,
        source: FillSource::Liquidation,
        open_ms: 61,
        funding: dec("-0.02"),
    };
    let report = check_conformance(&candle, &spec, || (Feed, ())).unwrap();
    assert_eq!(
        report.reconciliation().ledger_change.to_canonical_string(),
        "0.92"
    );

    candle.open_ms = 60;
    assert!(matches!(
        run(&candle, &spec, &Feed, &()),
        Err(EngineError::Invalid(
            "liquidation fill is outside a covered bar"
        ))
    ));

    candle.open_ms = 61;
    candle.engine = CANDLE_PERP_V1;
    assert!(matches!(
        run(&candle, &candle_spec(CANDLE_PERP_V1), &Feed, &()),
        Err(EngineError::Invalid(
            "invalid fill source, liquidity or depth reference"
        ))
    ));

    candle.engine = CANDLE_PERP_LEVERAGED_V1;
    candle.source = FillSource::CandleOpen;
    assert!(
        run(&candle, &spec, &Feed, &()).is_ok(),
        "the leveraged engine still reports ordinary next-open fills"
    );
}

#[test]
fn limit_exit_fills_sit_inside_a_covered_candle_bar() {
    for engine in [CANDLE_PERP_V1, CANDLE_PERP_LEVERAGED_V1] {
        let spec = candle_spec(engine);
        let mut candle = Candle {
            engine,
            source: FillSource::LimitExit,
            open_ms: 61,
            funding: dec("-0.02"),
        };
        assert!(check_conformance(&candle, &spec, || (Feed, ())).is_ok());

        candle.open_ms = 60;
        assert!(matches!(
            run(&candle, &spec, &Feed, &()),
            Err(EngineError::Invalid(
                "limit-exit fill is outside a covered bar"
            ))
        ));
    }
}
