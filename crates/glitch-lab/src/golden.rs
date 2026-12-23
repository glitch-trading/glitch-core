use std::{io, path::Path};

use glitch_canon::{Jcs, Strict, sha256_hex};
use glitch_engine::contract::{
    CANDLE_PERP_V1, CostModel as EngineCosts, Engine, EngineResult, EngineSpec, Event,
    FundingPolicy, Side, TerminalPolicy, check_conformance,
};
use glitch_engine::hourly_paper::{
    self, Bar, CandleEngine, CandleFeed, CandlePipeline, Config, Funding, Replay,
};
use glitch_num::{Dec, RoundingMode};
use serde::Deserialize;
use serde_json::{Value, json};

const HOUR: u64 = 3_600_000;
const WEEK: usize = 168;
const MODULE: &str = "hourly-replay";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestEntry {
    module: String,
    file: String,
    sha256: String,
    created_in_commit: String,
    python_source_sha256: Option<String>,
    rust_source_sha256: Option<String>,
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    fixture_id: String,
    engine_id: String,
    pipeline: Pipeline,
    cost_model: CostModel,
    expected_input_sha256: String,
    expected_result_sha256: String,
    expected_summary: Summary,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pipeline {
    kind: PipelineKind,
    seed: u32,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PipelineKind {
    WeeklyLongShortV1,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CostModel {
    initial_cash: String,
    exposure: String,
    min_notional: String,
    size_decimals: u8,
    fee_bps: String,
    slippage_bps: String,
    credit_funding: bool,
}

impl CostModel {
    fn config(&self) -> Result<Config> {
        Ok(Config {
            initial_cash: Dec::parse(&self.initial_cash)?,
            exposure: Dec::parse(&self.exposure)?,
            min_notional: Dec::parse(&self.min_notional)?,
            size_decimals: self.size_decimals,
            fee_bps: Dec::parse(&self.fee_bps)?,
            slippage_bps: Dec::parse(&self.slippage_bps)?,
            credit_funding: self.credit_funding,
        })
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Summary {
    net_return: String,
    max_drawdown: String,
    fills: usize,
}

struct Inputs {
    bars: Vec<Bar>,
    funding: Vec<Funding>,
    signals: Vec<i8>,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn canonical_digest(value: &Value) -> Result<String> {
    let value = Strict::value(&serde_json::to_vec(value)?)?;
    Ok(sha256_hex(Jcs::encode(&value)?.as_bytes()))
}

fn build(pipeline: Pipeline) -> Result<Inputs> {
    const START: u64 = 1_704_067_200_000;
    let mut state = pipeline.seed;
    let mut inputs = Inputs {
        bars: Vec::new(),
        funding: Vec::new(),
        signals: Vec::new(),
    };
    let mut open = 42_000i64;
    for index in 0..6 * WEEK {
        let start_ms = START + index as u64 * HOUR;
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let close = open + i64::from((state >> 16) % 161) - 80;
        inputs.bars.push(Bar {
            start_ms,
            open: Dec::parse(&open.to_string())?,
            high: Dec::parse(&(open.max(close) + 10).to_string())?,
            low: Dec::parse(&(open.min(close) - 10).to_string())?,
            close: Dec::parse(&close.to_string())?,
        });
        inputs.funding.push(Funding {
            time_ms: start_ms,
            rate: Dec::parse(if index % 8 < 4 { "0.00001" } else { "-0.00001" })?,
        });
        inputs.signals.push(match pipeline.kind {
            PipelineKind::WeeklyLongShortV1 if (index / WEEK).is_multiple_of(2) => 1,
            PipelineKind::WeeklyLongShortV1 => -1,
        });
        open = close;
    }
    Ok(inputs)
}

impl Inputs {
    fn digest(&self) -> Result<String> {
        let bars: Vec<_> = self
            .bars
            .iter()
            .map(|bar| {
                json!({
                    "start_ms": bar.start_ms,
                    "open": bar.open.to_canonical_string(),
                    "high": bar.high.to_canonical_string(),
                    "low": bar.low.to_canonical_string(),
                    "close": bar.close.to_canonical_string(),
                })
            })
            .collect();
        let funding: Vec<_> = self
            .funding
            .iter()
            .map(|event| {
                json!({
                    "time_ms": event.time_ms,
                    "rate": event.rate.to_canonical_string(),
                })
            })
            .collect();
        canonical_digest(&json!({"bars": bars, "funding": funding, "signals": self.signals}))
    }
}

fn result_digest(replay: &Replay) -> Result<String> {
    let equity: Vec<_> = replay.equity.iter().map(Dec::to_canonical_string).collect();
    let closed_pnl: Vec<_> = replay
        .closed_pnl
        .iter()
        .map(Dec::to_canonical_string)
        .collect();
    let fills: Vec<_> = replay
        .fills
        .iter()
        .map(|fill| {
            json!({
                "time_ms": fill.time_ms,
                "direction": fill.direction,
                "quantity": fill.quantity.to_canonical_string(),
                "price": fill.price.to_canonical_string(),
                "fee": fill.fee.to_canonical_string(),
                "reduce_only": fill.reduce_only,
            })
        })
        .collect();
    canonical_digest(&json!({
        "equity": equity,
        "fills": fills,
        "funding_paid": replay.funding_paid.to_canonical_string(),
        "skipped_entries": replay.skipped_entries,
        "closed_pnl": closed_pnl,
    }))
}

fn summary(replay: &Replay) -> Result<Summary> {
    let (Some(first), Some(last)) = (replay.equity.first(), replay.equity.last()) else {
        return Err(invalid("empty replay equity").into());
    };
    let mut peak = *first;
    let mut drawdown = Dec::parse("0")?;
    for equity in &replay.equity {
        if equity.compare(&peak).is_gt() {
            peak = *equity;
        }
        let decline = peak
            .checked_sub(equity)?
            .div_round(&peak, -12, RoundingMode::HalfEven)?;
        if decline.compare(&drawdown).is_gt() {
            drawdown = decline;
        }
    }
    Ok(Summary {
        net_return: last
            .checked_sub(first)?
            .div_round(first, -12, RoundingMode::HalfEven)?
            .to_canonical_string(),
        max_drawdown: drawdown.to_canonical_string(),
        fills: replay.fills.len(),
    })
}

fn candle_report<E>(engine: &E, inputs: &Inputs, config: Config, seed: u32) -> Result<EngineResult>
where
    E: Engine<Feed = CandleFeed, Pipeline = CandlePipeline>,
{
    let spec = EngineSpec {
        engine: engine.engine_id().into(),
        costs: EngineCosts {
            fee_bps_taker: Some(config.fee_bps),
            slippage_bps: config.slippage_bps,
            funding_policy: if config.credit_funding {
                FundingPolicy::CreditAndDebit
            } else {
                FundingPolicy::DiscardReceipts
            },
            taker_delay_ms: 0,
            regime_tag: None,
        },
        terminal_policy: TerminalPolicy::LastCoveredOpenAfterBoundaryFundingNoNewEntry,
        reconciliation_tolerance: Dec::parse("0")?,
        seed: Some(seed.into()),
    };
    Ok(check_conformance(engine, &spec, || {
        (
            CandleFeed::new("BTC".into(), inputs.bars.clone(), inputs.funding.clone()),
            CandlePipeline {
                signals: inputs.signals.clone(),
                initial_cash: config.initial_cash,
                exposure: config.exposure,
                min_notional: config.min_notional,
                size_decimals: config.size_decimals,
            },
        )
    })?)
}

fn check_candle_adapter(inputs: &Inputs, config: Config, seed: u32, replay: &Replay) -> Result<()> {
    let zero = Dec::parse("0")?;
    let report = candle_report(&CandleEngine, inputs, config, seed)?;
    let ledger = report.ledger();
    let mut fills = Vec::new();
    let mut funding_paid = zero;
    for event in &ledger.events {
        match event {
            Event::Fill(fill) => fills.push(fill),
            Event::Funding(funding) => funding_paid = funding_paid.checked_add(&funding.paid)?,
            _ => return Err(invalid("unexpected candle adapter event").into()),
        }
    }
    if ledger.equity.len() != replay.equity.len()
        || ledger
            .equity
            .iter()
            .zip(&replay.equity)
            .any(|(point, equity)| point.equity.compare(equity).is_ne())
        || fills.len() != replay.fills.len()
        || fills.iter().zip(&replay.fills).any(|(fill, expected)| {
            fill.time.effective_ms != expected.time_ms
                || fill.side
                    != if expected.direction > 0 {
                        Side::Buy
                    } else {
                        Side::Sell
                    }
                || fill.price.compare(&expected.price).is_ne()
                || fill.quantity.compare(&expected.quantity).is_ne()
                || fill.fee.compare(&expected.fee).is_ne()
        })
        || funding_paid.compare(&replay.funding_paid).is_ne()
        || !ledger.censored_positions.is_empty()
    {
        return Err(invalid("candle adapter differs from hourly golden replay").into());
    }
    Ok(())
}

fn check_fixture(fixture: &Fixture) -> Result<String> {
    if fixture.engine_id != hourly_paper::ENGINE_ID {
        return Err(invalid(format!("unsupported engine {}", fixture.engine_id)).into());
    }
    let inputs = build(fixture.pipeline)?;
    let input_digest = inputs.digest()?;
    let config = fixture.cost_model.config()?;
    let replay = hourly_paper::simulate(&inputs.bars, &inputs.funding, &inputs.signals, config)?;
    let result_digest = result_digest(&replay)?;
    let summary = summary(&replay)?;
    if input_digest != fixture.expected_input_sha256
        || result_digest != fixture.expected_result_sha256
        || summary != fixture.expected_summary
    {
        return Err(invalid(format!(
            "{} golden mismatch: input {input_digest}, result {result_digest}, summary {summary:?}",
            fixture.fixture_id,
        ))
        .into());
    }
    check_candle_adapter(&inputs, config, fixture.pipeline.seed, &replay)?;
    Ok(format!(
        "{} {} input={input_digest} result={result_digest} {CANDLE_PERP_V1} conformant",
        fixture.fixture_id, fixture.engine_id
    ))
}

fn is_hex(value: &str, width: usize) -> bool {
    value.len() == width
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn check(root: &Path) -> Result<Vec<String>> {
    let entries: Vec<ManifestEntry> = Strict::decode(&std::fs::read(root.join("MANIFEST.json"))?)?;
    let mut output = Vec::new();
    for entry in entries.iter().filter(|entry| entry.module == MODULE) {
        let version = output.len() + 1;
        let path = format!("{MODULE}/{version:04}-{}.json", entry.sha256);
        if !is_hex(&entry.sha256, 64)
            || entry.file != path
            || !is_hex(&entry.created_in_commit, 40)
            || entry.python_source_sha256.is_some()
            || !entry
                .rust_source_sha256
                .as_deref()
                .is_some_and(|value| is_hex(value, 64))
            || (version > 1
                && entry
                    .reason
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty()))
        {
            return Err(invalid(format!("invalid {MODULE} manifest entry {version}")).into());
        }
        let path = root.join(path);
        if path.is_symlink() || root.join(MODULE).is_symlink() {
            return Err(invalid(format!("symlink in fixture path {}", path.display())).into());
        }
        let blob = std::fs::read(&path)?;
        if sha256_hex(&blob) != entry.sha256 {
            return Err(invalid(format!("snapshot digest mismatch for {}", path.display())).into());
        }
        let fixture: Fixture = Strict::decode(&blob)?;
        output.push(check_fixture(&fixture)?);
    }
    if output.is_empty() {
        return Err(invalid("no hourly replay fixtures in manifest").into());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use glitch_engine::contract::CANDLE_PERP_LEVERAGED_V1;
    use glitch_engine::hourly_paper::{
        LEVERAGED_ENGINE_ID, LeveragedCandleEngine, MarginMode, MarginSpec, MarginTier,
        simulate_leveraged,
    };

    #[test]
    fn leveraged_candle_adapter_reproduces_the_one_x_contract_ledger() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../golden/hourly-replay");
        let mut checked = 0;
        for entry in std::fs::read_dir(root)? {
            let fixture: Fixture = Strict::decode(&std::fs::read(entry?.path())?)?;
            let inputs = build(fixture.pipeline)?;
            let config = fixture.cost_model.config()?;
            let seed = fixture.pipeline.seed;
            let expected = candle_report(&CandleEngine, &inputs, config, seed)?;
            let tiers = [MarginTier {
                lower_bound: Dec::parse("0")?,
                max_leverage: 40,
            }];
            for mode in [MarginMode::Cross, MarginMode::Isolated] {
                let margin = MarginSpec::hyperliquid(mode, &tiers, Dec::parse("4.5")?)?;
                let engine = LeveragedCandleEngine(margin);
                let report = candle_report(&engine, &inputs, config, seed)?;
                assert_eq!(report.spec().engine, CANDLE_PERP_LEVERAGED_V1);
                assert_eq!(
                    serde_json::to_vec(report.ledger())?,
                    serde_json::to_vec(expected.ledger())?
                );
            }
            checked += 1;
        }
        assert!(checked > 0);
        Ok(())
    }

    #[test]
    fn leveraged_engine_reproduces_the_committed_one_x_ledger() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../golden/hourly-replay");
        let mut checked = 0;
        for entry in std::fs::read_dir(root)? {
            let fixture: Fixture = Strict::decode(&std::fs::read(entry?.path())?)?;
            let inputs = build(fixture.pipeline)?;
            let tiers = [MarginTier {
                lower_bound: Dec::parse("0")?,
                max_leverage: 40,
            }];
            for mode in [MarginMode::Cross, MarginMode::Isolated] {
                let margin = MarginSpec::hyperliquid(mode, &tiers, Dec::parse("4.5")?)?;
                let replay = simulate_leveraged(
                    &inputs.bars,
                    &inputs.funding,
                    &inputs.signals,
                    fixture.cost_model.config()?,
                    &margin,
                )?;
                assert_eq!(replay.engine_id, LEVERAGED_ENGINE_ID);
                assert!(replay.liquidations.is_empty());
                assert_eq!(result_digest(&replay)?, fixture.expected_result_sha256);
                assert_eq!(summary(&replay)?, fixture.expected_summary);
            }
            checked += 1;
        }
        assert!(checked > 0);
        Ok(())
    }

    #[test]
    fn seeded_inputs_repeat_and_closed_session_is_rejected() -> Result<()> {
        let pipeline = Pipeline {
            kind: PipelineKind::WeeklyLongShortV1,
            seed: 141,
        };
        let mut inputs = build(pipeline)?;
        assert_eq!(inputs.digest()?, build(pipeline)?.digest()?);
        assert_eq!(inputs.bars.len(), 1008);
        assert_eq!(inputs.funding.len(), 1008);
        for bar in inputs.bars.iter_mut().skip(5 * 24) {
            bar.start_ms += 48 * HOUR;
        }
        for event in inputs.funding.iter_mut().skip(5 * 24) {
            event.time_ms += 48 * HOUR;
        }
        let config = Config {
            initial_cash: Dec::parse("10000")?,
            exposure: Dec::parse("0.5")?,
            min_notional: Dec::parse("10")?,
            size_decimals: 5,
            fee_bps: Dec::parse("4.5")?,
            slippage_bps: Dec::parse("5")?,
            credit_funding: true,
        };
        assert!(matches!(
            hourly_paper::simulate(&inputs.bars, &inputs.funding, &inputs.signals, config),
            Err(hourly_paper::Error::InvalidInput)
        ));
        Ok(())
    }
}
