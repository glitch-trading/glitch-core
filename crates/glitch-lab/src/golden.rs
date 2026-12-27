use std::{io, path::Path};

use glitch_canon::{Jcs, Strict, sha256_hex};
use glitch_engine::contract::{
    CANDLE_PERP_V1, CostModel as EngineCosts, Engine, EngineResult, EngineSpec, Event,
    FundingPolicy, Side, TerminalPolicy, check_conformance,
};
use glitch_engine::hourly_paper::{
    self, Bar, CandleEngine, CandleFeed, CandlePipeline, Config, ExitLimits, Funding, ImpactModel,
    LeveragedCandleEngine, LimitExit, MarginMode, MarginSpec, MarginTier, PaperModels, Replay,
    VolatilitySizing, VolatilityTarget,
};
use glitch_num::{Dec, RoundingMode};
use serde::Deserialize;
use serde_json::{Map, Value, json};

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
    margin: Option<Margin>,
    exit_limits: Option<Limits>,
    impact: Option<Impact>,
    volatility_target: Option<Volatility>,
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
    WeeklyLongShortShocksV1,
}

struct Shock {
    bar: usize,
    gap_pct: i64,
    wick_below_pct: i64,
    wick_above_pct: i64,
}

const fn shock(bar: usize, gap_pct: i64, wick_below_pct: i64, wick_above_pct: i64) -> Shock {
    Shock {
        bar,
        gap_pct,
        wick_below_pct,
        wick_above_pct,
    }
}

const SHOCKS: [Shock; 5] = [
    shock(24, 0, 8, 0),
    shock(WEEK + 24, 7, 0, 0),
    shock(2 * WEEK + 24, 0, 8, 10),
    shock(3 * WEEK + 24, 0, 10, 0),
    shock(4 * WEEK + 24, 10, 0, 0),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Margin {
    mode: Mode,
    max_leverage: u32,
    liquidation_fee_bps: String,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Cross,
    Isolated,
}

impl Margin {
    fn spec(&self) -> Result<MarginSpec> {
        let tiers = [MarginTier {
            lower_bound: Dec::parse("0")?,
            max_leverage: self.max_leverage,
        }];
        let mode = match self.mode {
            Mode::Cross => MarginMode::Cross,
            Mode::Isolated => MarginMode::Isolated,
        };
        Ok(MarginSpec::hyperliquid(
            mode,
            &tiers,
            Dec::parse(&self.liquidation_fee_bps)?,
        )?)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    stop_loss_pct: Option<String>,
    take_profit_pct: Option<String>,
}

impl Limits {
    fn spec(&self) -> Result<ExitLimits> {
        let parse = |pct: &Option<String>| pct.as_deref().map(Dec::parse).transpose();
        Ok(ExitLimits {
            stop_loss_pct: parse(&self.stop_loss_pct)?,
            take_profit_pct: parse(&self.take_profit_pct)?,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Impact {
    coefficient: String,
    daily_volatility: String,
    daily_volume: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Volatility {
    target: String,
    seed_variance: String,
    annual_excess_return: String,
    lambda: Option<String>,
}

impl Fixture {
    fn models(&self) -> Result<PaperModels> {
        let impact = self
            .impact
            .as_ref()
            .map(|model| {
                ImpactModel::new(
                    Dec::parse(&model.coefficient)?,
                    Dec::parse(&model.daily_volatility)?,
                    Dec::parse(&model.daily_volume)?,
                )
            })
            .transpose()?;
        let volatility_target = self
            .volatility_target
            .as_ref()
            .map(|model| {
                let max_leverage = self.margin.as_ref().map_or(1, |margin| margin.max_leverage);
                let max_leverage = Dec::parse(&max_leverage.to_string())?;
                let exposure = Dec::parse(&self.cost_model.exposure)?;
                let cap = if exposure.compare(&max_leverage).is_gt() {
                    max_leverage
                } else {
                    exposure
                };
                let lambda = model.lambda.as_deref().map(Dec::parse).transpose()?;
                Ok::<_, Box<dyn std::error::Error>>(VolatilitySizing {
                    target: VolatilityTarget::leveraged(
                        Dec::parse(&model.target)?,
                        cap,
                        max_leverage,
                        lambda,
                    )?,
                    seed_variance: Dec::parse(&model.seed_variance)?,
                    annual_excess_return: Dec::parse(&model.annual_excess_return)?,
                })
            })
            .transpose()?;
        Ok(PaperModels {
            volatility_target,
            impact,
            exit_limits: self.exit_limits.as_ref().map(Limits::spec).transpose()?,
        })
    }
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
    liquidations: Option<usize>,
    limit_exits: Option<usize>,
    stop_and_target_bars: Option<usize>,
    impact_cost: Option<String>,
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
        let (gap, below, above) = match pipeline.kind {
            PipelineKind::WeeklyLongShortV1 => (0, 0, 0),
            PipelineKind::WeeklyLongShortShocksV1 => SHOCKS
                .iter()
                .find(|shock| shock.bar == index)
                .map_or((0, 0, 0), |shock| {
                    (shock.gap_pct, shock.wick_below_pct, shock.wick_above_pct)
                }),
        };
        open += open * gap / 100;
        let close = open + i64::from((state >> 16) % 161) - 80;
        inputs.bars.push(Bar {
            start_ms,
            open: Dec::parse(&open.to_string())?,
            high: Dec::parse(&(open.max(close) + 10 + open * above / 100).to_string())?,
            low: Dec::parse(&(open.min(close) - 10 - open * below / 100).to_string())?,
            close: Dec::parse(&close.to_string())?,
        });
        inputs.funding.push(Funding {
            time_ms: start_ms,
            rate: Dec::parse(if index % 8 < 4 { "0.00001" } else { "-0.00001" })?,
        });
        inputs.signals.push(if (index / WEEK).is_multiple_of(2) {
            1
        } else {
            -1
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

fn result_digest(replay: &Replay, extended: bool, impact: bool) -> Result<String> {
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
            let mut value = Map::from_iter([
                ("time_ms".into(), json!(fill.time_ms)),
                ("direction".into(), json!(fill.direction)),
                (
                    "quantity".into(),
                    json!(fill.quantity.to_canonical_string()),
                ),
                ("price".into(), json!(fill.price.to_canonical_string())),
                ("fee".into(), json!(fill.fee.to_canonical_string())),
                ("reduce_only".into(), json!(fill.reduce_only)),
            ]);
            if extended {
                let exit = fill.exit.map(|exit| match exit {
                    LimitExit::StopLoss => "stop_loss",
                    LimitExit::TakeProfit => "take_profit",
                });
                value.insert("exit".into(), json!(exit));
                value.insert("liquidation".into(), json!(fill.liquidation));
            }
            if impact {
                value.insert(
                    "impact_cost".into(),
                    json!(fill.impact_cost.to_canonical_string()),
                );
            }
            Value::Object(value)
        })
        .collect();
    let mut value = Map::from_iter([
        ("equity".into(), json!(equity)),
        ("fills".into(), json!(fills)),
        (
            "funding_paid".into(),
            json!(replay.funding_paid.to_canonical_string()),
        ),
        ("skipped_entries".into(), json!(replay.skipped_entries)),
        ("closed_pnl".into(), json!(closed_pnl)),
    ]);
    if extended {
        let liquidations: Vec<_> = replay
            .liquidations
            .iter()
            .map(|liquidation| {
                json!({
                    "time_ms": liquidation.time_ms,
                    "trigger": liquidation.trigger.to_canonical_string(),
                    "price": liquidation.price.to_canonical_string(),
                    "at_open": liquidation.at_open,
                    "gap_loss": liquidation.gap_loss.to_canonical_string(),
                    "shortfall": liquidation.shortfall.to_canonical_string(),
                })
            })
            .collect();
        value.insert("liquidations".into(), json!(liquidations));
        value.insert("margin_rejections".into(), json!(replay.margin_rejections));
        value.insert(
            "stop_and_target_bars".into(),
            json!(replay.stop_and_target_bars),
        );
    }
    canonical_digest(&Value::Object(value))
}

fn summary(replay: &Replay, margin: bool, limits: bool, impact: bool) -> Result<Summary> {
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
    let mut impact_cost = Dec::parse("0")?;
    for fill in &replay.fills {
        impact_cost = impact_cost.checked_add(&fill.impact_cost)?;
    }
    Ok(Summary {
        net_return: last
            .checked_sub(first)?
            .div_round(first, -12, RoundingMode::HalfEven)?
            .to_canonical_string(),
        max_drawdown: drawdown.to_canonical_string(),
        fills: replay.fills.len(),
        liquidations: margin.then_some(replay.liquidations.len()),
        limit_exits: limits.then(|| {
            replay
                .fills
                .iter()
                .filter(|fill| fill.exit.is_some())
                .count()
        }),
        stop_and_target_bars: limits.then_some(replay.stop_and_target_bars),
        impact_cost: impact.then(|| impact_cost.to_canonical_string()),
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

fn check_candle_adapter<E>(
    engine: &E,
    inputs: &Inputs,
    config: Config,
    seed: u32,
    replay: &Replay,
) -> Result<()>
where
    E: Engine<Feed = CandleFeed, Pipeline = CandlePipeline>,
{
    let zero = Dec::parse("0")?;
    let report = candle_report(engine, inputs, config, seed)?;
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

fn replay_fixture(fixture: &Fixture, inputs: &Inputs) -> Result<Replay> {
    let config = fixture.cost_model.config()?;
    let (bars, funding, signals) = (&inputs.bars, &inputs.funding, &inputs.signals);
    let models = fixture.models()?;
    let replay = match &fixture.margin {
        Some(_) if fixture.exit_limits.is_some() => {
            return Err(invalid(format!(
                "{} combines a margin declaration with exit limits",
                fixture.fixture_id
            ))
            .into());
        }
        Some(margin) => hourly_paper::simulate_leveraged_with_models(
            bars,
            funding,
            signals,
            config,
            models,
            &margin.spec()?,
        )?,
        None => hourly_paper::simulate_with_models(bars, funding, signals, config, models)?,
    };
    if replay.engine_id != fixture.engine_id {
        return Err(invalid(format!(
            "{} declares engine {} but its inputs select {}",
            fixture.fixture_id, fixture.engine_id, replay.engine_id
        ))
        .into());
    }
    Ok(replay)
}

fn check_fixture(fixture: &Fixture) -> Result<String> {
    let inputs = build(fixture.pipeline)?;
    let input_digest = inputs.digest()?;
    let config = fixture.cost_model.config()?;
    let replay = replay_fixture(fixture, &inputs)?;
    let result_digest = result_digest(
        &replay,
        replay.engine_id != hourly_paper::ENGINE_ID,
        fixture.impact.is_some(),
    )?;
    let summary = summary(
        &replay,
        fixture.margin.is_some(),
        fixture.exit_limits.is_some(),
        fixture.impact.is_some(),
    )?;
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
    let seed = fixture.pipeline.seed;
    let adapter = match &fixture.margin {
        _ if fixture.exit_limits.is_some()
            || fixture.impact.is_some()
            || fixture.volatility_target.is_some() =>
        {
            return Ok(format!(
                "{} {} input={input_digest} result={result_digest} no candle adapter",
                fixture.fixture_id, fixture.engine_id
            ));
        }
        None => {
            check_candle_adapter(&CandleEngine, &inputs, config, seed, &replay)?;
            CANDLE_PERP_V1
        }
        Some(margin) => {
            let engine = LeveragedCandleEngine(margin.spec()?);
            check_candle_adapter(&engine, &inputs, config, seed, &replay)?;
            engine.engine_id()
        }
    };
    Ok(format!(
        "{} {} input={input_digest} result={result_digest} {adapter} conformant",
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
    use glitch_engine::hourly_paper::{LEVERAGED_ENGINE_ID, simulate_leveraged};

    fn fixtures() -> Result<Vec<Fixture>> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../golden/hourly-replay");
        let mut fixtures = Vec::new();
        for entry in std::fs::read_dir(root)? {
            fixtures.push(Strict::decode(&std::fs::read(entry?.path())?)?);
        }
        Ok(fixtures)
    }

    fn one_x_fixtures() -> Result<Vec<Fixture>> {
        Ok(fixtures()?
            .into_iter()
            .filter(|fixture| fixture.engine_id == hourly_paper::ENGINE_ID)
            .collect())
    }

    #[test]
    fn leveraged_candle_adapter_reproduces_the_one_x_contract_ledger() -> Result<()> {
        let mut checked = 0;
        for fixture in one_x_fixtures()? {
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
        let mut checked = 0;
        for fixture in one_x_fixtures()? {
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
                assert_eq!(
                    result_digest(&replay, false, false)?,
                    fixture.expected_result_sha256
                );
                assert_eq!(
                    summary(&replay, false, false, false)?,
                    fixture.expected_summary
                );
            }
            checked += 1;
        }
        assert!(checked > 0);
        Ok(())
    }

    fn fixture(id: &str) -> Result<Fixture> {
        fixtures()?
            .into_iter()
            .find(|fixture| fixture.fixture_id == id)
            .ok_or_else(|| invalid(format!("missing fixture {id}")).into())
    }

    #[test]
    fn limits_fixture_pins_wick_gap_and_both_touched_fills() -> Result<()> {
        let fixture = fixture("btc-hourly-limits-v1")?;
        let inputs = build(fixture.pipeline)?;
        let replay = replay_fixture(&fixture, &inputs)?;
        let hundred = Dec::parse("100")?;
        let (stop_pct, target_pct) = (Dec::parse("2")?, Dec::parse("3")?);
        let mut reference = None;
        let mut exits = Vec::new();
        for fill in &replay.fills {
            let bar = inputs
                .bars
                .iter()
                .find(|bar| bar.start_ms == fill.time_ms)
                .ok_or_else(|| invalid("fill outside the bars"))?;
            if !fill.reduce_only {
                reference = Some(bar.open);
            }
            let Some(exit) = fill.exit else {
                continue;
            };
            let reference = reference.ok_or_else(|| invalid("exit before an entry"))?;
            let slipped = Dec::parse(if fill.direction > 0 {
                "1.0005"
            } else {
                "0.9995"
            })?;
            let at_open = fill.price.compare(&bar.open.checked_mul(&slipped)?).is_eq();
            if !at_open {
                let below = (exit == LimitExit::StopLoss) == (fill.direction < 0);
                let pct = match exit {
                    LimitExit::StopLoss => stop_pct,
                    LimitExit::TakeProfit => target_pct,
                };
                let factor = if below {
                    hundred.checked_sub(&pct)?
                } else {
                    hundred.checked_add(&pct)?
                };
                let level = reference.checked_mul(&factor)?.div_round(
                    &hundred,
                    -24,
                    RoundingMode::HalfEven,
                )?;
                let expected = level.checked_mul(&slipped)?;
                assert!(
                    fill.price.compare(&expected).is_eq(),
                    "{exit:?} at {} filled at {} instead of its level {}",
                    fill.time_ms,
                    fill.price.to_canonical_string(),
                    expected.to_canonical_string()
                );
            }
            exits.push((exit, at_open));
        }
        for case in [
            (LimitExit::StopLoss, false),
            (LimitExit::StopLoss, true),
            (LimitExit::TakeProfit, false),
            (LimitExit::TakeProfit, true),
        ] {
            assert!(exits.contains(&case), "missing {case:?} in {exits:?}");
        }
        assert_eq!(replay.stop_and_target_bars, 1);
        Ok(())
    }

    #[test]
    fn modeled_leveraged_fixture_liquidates_and_charges_impact() -> Result<()> {
        let fixture = fixture("btc-hourly-leveraged-modeled-v1")?;
        let inputs = build(fixture.pipeline)?;
        let replay = replay_fixture(&fixture, &inputs)?;
        assert_eq!(replay.engine_id, hourly_paper::LEVERAGED_MODELED_ENGINE_ID);
        assert!(!replay.liquidations.is_empty());
        assert!(replay.fills.iter().any(|fill| fill.liquidation));
        let zero = Dec::parse("0")?;
        assert!(
            replay
                .fills
                .iter()
                .all(|fill| fill.impact_cost.compare(&zero).is_gt())
        );
        let mut impact_only = fixture;
        impact_only.volatility_target = None;
        let unscaled = replay_fixture(&impact_only, &inputs)?;
        assert_eq!(
            unscaled.engine_id,
            hourly_paper::LEVERAGED_MODELED_ENGINE_ID
        );
        assert_ne!(
            result_digest(&unscaled, true, true)?,
            result_digest(&replay, true, true)?
        );
        Ok(())
    }

    #[test]
    fn leveraged_fixtures_liquidate_on_a_wick_and_a_gap_in_both_modes() -> Result<()> {
        let mut digests = std::collections::BTreeSet::new();
        for id in [
            "btc-hourly-leveraged-cross-v1",
            "btc-hourly-leveraged-isolated-v1",
        ] {
            let fixture = fixture(id)?;
            let replay = replay_fixture(&fixture, &build(fixture.pipeline)?)?;
            let at_open: Vec<_> = replay.liquidations.iter().map(|l| l.at_open).collect();
            assert!(
                at_open.contains(&true) && at_open.contains(&false),
                "{at_open:?}"
            );
            let zero = Dec::parse("0")?;
            assert!(
                replay
                    .liquidations
                    .iter()
                    .all(|liquidation| liquidation.shortfall.compare(&zero).is_eq())
            );
            digests.insert(result_digest(&replay, true, false)?);
        }
        assert_eq!(digests.len(), 2);
        Ok(())
    }

    #[test]
    fn fixture_declarations_must_match_the_engine() -> Result<()> {
        let mut combined = fixture("btc-hourly-leveraged-cross-v1")?;
        combined.exit_limits = fixture("btc-hourly-limits-v1")?.exit_limits;
        let inputs = build(combined.pipeline)?;
        let error = replay_fixture(&combined, &inputs)
            .err()
            .map(|e| e.to_string());
        assert_eq!(
            error.as_deref(),
            Some("btc-hourly-leveraged-cross-v1 combines a margin declaration with exit limits")
        );
        let mut relabelled = fixture("btc-hourly-limits-v1")?;
        relabelled.engine_id = hourly_paper::ENGINE_ID.into();
        let error = replay_fixture(&relabelled, &inputs)
            .err()
            .map(|e| e.to_string());
        assert_eq!(
            error.as_deref(),
            Some(
                "btc-hourly-limits-v1 declares engine hourly-paper-v1 but its inputs select hourly-paper-v4"
            )
        );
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
