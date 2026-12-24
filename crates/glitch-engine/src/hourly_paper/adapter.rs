use glitch_num::Dec;

use super::{
    Bar, Config, Error, Execution, Funding, HOUR, MarginSpec, PaperModels, simulate_recorded,
};
use crate::contract::{
    CANDLE_PERP_LEVERAGED_V1, CANDLE_PERP_V1, Depth, Engine, EngineError, EngineSpec, EquityPoint,
    Event, EventTime, Fill, FillSource, FundingEvent, FundingPolicy, Liquidity, PitFeed, RunLedger,
    Side, TerminalPolicy,
};

pub struct CandleEngine;

pub struct LeveragedCandleEngine(pub MarginSpec);

pub struct CandleFeed {
    instrument: String,
    bars: Vec<Bar>,
    funding: Vec<Funding>,
}

impl CandleFeed {
    pub fn new(instrument: String, bars: Vec<Bar>, funding: Vec<Funding>) -> Self {
        Self {
            instrument,
            bars,
            funding,
        }
    }
}

impl PitFeed for CandleFeed {
    fn depth(&self, _: &str) -> Option<Depth> {
        None
    }

    fn next_open_ms(&self, instrument: &str, decision_ms: u64) -> Option<u64> {
        if self.instrument != instrument {
            return None;
        }
        let next = self.bars.partition_point(|bar| bar.start_ms <= decision_ms);
        self.bars.get(next).map(|bar| bar.start_ms)
    }
}

pub struct CandlePipeline {
    pub signals: Vec<i8>,
    pub initial_cash: Dec,
    pub exposure: Dec,
    pub min_notional: Dec,
    pub size_decimals: u8,
}

impl Engine for CandleEngine {
    type Feed = CandleFeed;
    type Pipeline = CandlePipeline;

    fn engine_id(&self) -> &'static str {
        CANDLE_PERP_V1
    }

    fn evaluate(
        &self,
        spec: &EngineSpec,
        feed: &CandleFeed,
        pipeline: &CandlePipeline,
    ) -> Result<RunLedger, EngineError> {
        evaluate(spec, feed, pipeline, None)
    }
}

impl Engine for LeveragedCandleEngine {
    type Feed = CandleFeed;
    type Pipeline = CandlePipeline;

    fn engine_id(&self) -> &'static str {
        CANDLE_PERP_LEVERAGED_V1
    }

    fn evaluate(
        &self,
        spec: &EngineSpec,
        feed: &CandleFeed,
        pipeline: &CandlePipeline,
    ) -> Result<RunLedger, EngineError> {
        evaluate(spec, feed, pipeline, Some(&self.0))
    }
}

fn evaluate(
    spec: &EngineSpec,
    feed: &CandleFeed,
    pipeline: &CandlePipeline,
    margin: Option<&MarginSpec>,
) -> Result<RunLedger, EngineError> {
    if feed.instrument.trim().is_empty() {
        return Err(EngineError::Invalid("missing candle instrument"));
    }
    let Some(fee_bps) = spec.costs.fee_bps_taker else {
        return Err(EngineError::Invalid("missing candle taker fee"));
    };
    if spec.costs.taker_delay_ms != 0
        || !matches!(
            spec.terminal_policy,
            TerminalPolicy::LastCoveredOpenAfterBoundaryFundingNoNewEntry
        )
    {
        return Err(EngineError::Invalid(
            "unsupported candle delay or terminal policy",
        ));
    }
    let config = Config {
        initial_cash: pipeline.initial_cash,
        exposure: pipeline.exposure,
        min_notional: pipeline.min_notional,
        size_decimals: pipeline.size_decimals,
        fee_bps,
        slippage_bps: spec.costs.slippage_bps,
        credit_funding: matches!(spec.costs.funding_policy, FundingPolicy::CreditAndDebit),
    };
    let mut events = Vec::new();
    let replay = simulate_recorded(
        &feed.bars,
        &feed.funding,
        &pipeline.signals,
        config,
        PaperModels::default(),
        margin,
        |execution| {
            let instrument = feed.instrument.clone();
            let regime_tag = spec.costs.regime_tag.clone();
            events.push(match execution {
                Execution::Fill(fill, pnl) => Event::Fill(Fill {
                    time: if source(fill) == FillSource::CandleOpen {
                        event_time(fill.time_ms - 1, fill.time_ms)
                    } else {
                        event_time(fill.time_ms, fill.time_ms)
                    },
                    instrument,
                    side: if fill.direction > 0 {
                        Side::Buy
                    } else {
                        Side::Sell
                    },
                    price: fill.price,
                    quantity: fill.quantity,
                    fee: fill.fee,
                    pnl,
                    liquidity: Liquidity::Taker,
                    source: source(fill),
                    depth_id: None,
                    regime_tag,
                }),
                Execution::Funding(time, paid) => Event::Funding(FundingEvent {
                    time: event_time(time, time),
                    instrument,
                    paid,
                    regime_tag,
                }),
            });
        },
    )
    .map_err(|error| match error {
        Error::InvalidInput => EngineError::Invalid("invalid hourly replay inputs"),
        Error::ExitLimit(message) => EngineError::Invalid(message),
        Error::Insolvent | Error::Leverage { .. } => EngineError::Rejected(error.to_string()),
        Error::Numeric(error) => EngineError::Decimal(error),
    })?;
    let first = feed
        .bars
        .first()
        .ok_or(EngineError::Invalid("missing candle bars"))?;
    let timestamps =
        std::iter::once(first.start_ms).chain(feed.bars.iter().map(|bar| bar.start_ms + HOUR - 1));
    let equity = timestamps
        .zip(replay.equity)
        .map(|(effective_ms, equity)| EquityPoint {
            effective_ms,
            equity,
        })
        .collect();
    Ok(RunLedger {
        equity,
        events,
        censored_positions: Vec::new(),
    })
}

fn source(fill: &super::Fill) -> FillSource {
    if fill.liquidation {
        FillSource::Liquidation
    } else if fill.exit.is_some() {
        FillSource::LimitExit
    } else {
        FillSource::CandleOpen
    }
}

fn event_time(decision_ms: u64, effective_ms: u64) -> EventTime {
    EventTime {
        source_ms: decision_ms,
        received_ms: decision_ms,
        decision_ms,
        effective_ms,
    }
}

#[cfg(test)]
mod tests {
    use glitch_num::Dec;

    use super::{
        Bar, CandleFeed, CandlePipeline, Error, HOUR, LeveragedCandleEngine, MarginSpec, source,
    };
    use crate::contract::{
        CANDLE_PERP_LEVERAGED_V1, CostModel, EngineSpec, Event, FillSource, FundingPolicy, Side,
        TerminalPolicy, check_conformance,
    };
    use crate::hourly_paper::{Fill, LimitExit, MarginMode, MarginTier};

    fn dec(text: &str) -> Result<Dec, Error> {
        Ok(Dec::parse(text)?)
    }

    fn bar(index: u64, open: &str, high: &str, low: &str, close: &str) -> Result<Bar, Error> {
        Ok(Bar {
            start_ms: index * HOUR,
            open: dec(open)?,
            high: dec(high)?,
            low: dec(low)?,
            close: dec(close)?,
        })
    }

    #[test]
    fn adapter_ledger_records_the_liquidation_fill() -> Result<(), Box<dyn std::error::Error>> {
        let margin = MarginSpec::hyperliquid(
            MarginMode::Cross,
            &[MarginTier {
                lower_bound: dec("0")?,
                max_leverage: 40,
            }],
            dec("50")?,
        )?;
        let bars = vec![
            bar(0, "100", "101", "99", "100")?,
            bar(1, "100", "101", "99", "100")?,
            bar(2, "100", "101", "90", "95")?,
            bar(3, "100", "101", "99", "100")?,
        ];
        let (cash, exposure, min_notional) = (dec("100")?, dec("10")?, dec("10")?);
        let inputs = || {
            (
                CandleFeed::new("BTC".into(), bars.clone(), Vec::new()),
                CandlePipeline {
                    signals: vec![1; 4],
                    initial_cash: cash,
                    exposure,
                    min_notional,
                    size_decimals: 2,
                },
            )
        };
        let spec = EngineSpec {
            engine: CANDLE_PERP_LEVERAGED_V1.into(),
            costs: CostModel {
                fee_bps_taker: Some(dec("10")?),
                slippage_bps: dec("0")?,
                funding_policy: FundingPolicy::CreditAndDebit,
                taker_delay_ms: 0,
                regime_tag: Some("paper".into()),
            },
            terminal_policy: TerminalPolicy::LastCoveredOpenAfterBoundaryFundingNoNewEntry,
            reconciliation_tolerance: dec("0")?,
            seed: None,
        };
        let report = check_conformance(&LeveragedCandleEngine(margin), &spec, inputs)?;
        let [Event::Fill(entry), Event::Fill(liquidation)] = report.ledger().events.as_slice()
        else {
            return Err("expected entry and liquidation fills".into());
        };
        assert_eq!(
            (entry.side, entry.source, entry.time.effective_ms),
            (Side::Buy, FillSource::CandleOpen, HOUR)
        );
        assert_eq!(
            (
                liquidation.side,
                liquidation.source,
                liquidation.time.decision_ms,
                liquidation.time.effective_ms
            ),
            (Side::Sell, FillSource::Liquidation, 2 * HOUR, 2 * HOUR)
        );
        assert!(liquidation.quantity.compare(&dec("9.99")?).is_eq());
        assert!(
            liquidation
                .price
                .compare(&dec("91.230369610116445559483535")?)
                .is_eq()
        );
        assert!(
            liquidation
                .fee
                .compare(&dec("4.556956962025316455696203")?)
                .is_eq()
        );
        let reconciliation = report.reconciliation();
        assert!(
            reconciliation
                .ledger_change
                .compare(&reconciliation.equity_change)
                .is_eq()
        );
        assert!(
            reconciliation
                .equity_change
                .compare(&dec("-93.164564556962025316455688")?)
                .is_eq()
        );
        Ok(())
    }

    #[test]
    fn limit_exits_are_labelled_at_their_level_not_the_open() -> Result<(), Error> {
        let fill = |exit, liquidation| -> Result<Fill, Error> {
            Ok(Fill {
                time_ms: HOUR,
                direction: -1,
                quantity: dec("1")?,
                price: dec("98")?,
                fee: dec("0")?,
                impact_cost: dec("0")?,
                reduce_only: true,
                exit,
                liquidation,
            })
        };
        assert_eq!(source(&fill(None, false)?), FillSource::CandleOpen);
        assert_eq!(source(&fill(None, true)?), FillSource::Liquidation);
        for exit in [LimitExit::StopLoss, LimitExit::TakeProfit] {
            assert_eq!(source(&fill(Some(exit), false)?), FillSource::LimitExit);
        }
        Ok(())
    }
}
