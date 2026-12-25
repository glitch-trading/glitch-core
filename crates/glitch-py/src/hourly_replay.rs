use glitch_engine::hourly_paper::{
    Bar, Config, ExitLimits, Funding, ImpactModel, LEVERAGED_ENGINE_ID,
    LEVERAGED_MODELED_ENGINE_ID, LIMITS_ENGINE_ID, LimitExit, MODELED_ENGINE_ID, MarginMode,
    MarginSpec, MarginTier, PaperModels, Replay, VolatilitySizing, VolatilityTarget,
    simulate_leveraged_with_models, simulate_with_models,
};
use glitch_num::{Dec, NumError, RoundingMode};
use pyo3::{exceptions::PyValueError, prelude::*};
use serde::Deserialize;
use serde_json::json;

type BarRow = (u64, String, String, String, String);

#[pyfunction]
#[pyo3(signature = (bars, funding, signals, *, initial_cash, exposure, min_notional, size_decimals, fee_bps, slippage_bps, credit_funding, statistics=false, paper_models_json=None, margin_json=None))]
#[expect(
    clippy::too_many_arguments,
    reason = "each replay assumption is an explicit keyword"
)]
pub(crate) fn replay_hourly(
    py: Python<'_>,
    bars: Vec<BarRow>,
    funding: Vec<(u64, String)>,
    signals: Vec<i8>,
    initial_cash: &str,
    exposure: &str,
    min_notional: &str,
    size_decimals: u8,
    fee_bps: &str,
    slippage_bps: &str,
    credit_funding: bool,
    statistics: bool,
    paper_models_json: Option<&str>,
    margin_json: Option<&str>,
) -> PyResult<String> {
    let bars = bars
        .into_iter()
        .map(|(start_ms, open, high, low, close)| {
            Ok(Bar {
                start_ms,
                open: decimal(&open)?,
                high: decimal(&high)?,
                low: decimal(&low)?,
                close: decimal(&close)?,
            })
        })
        .collect::<PyResult<Vec<_>>>()?;
    let funding = funding
        .into_iter()
        .map(|(time_ms, rate)| {
            Ok(Funding {
                time_ms,
                rate: decimal(&rate)?,
            })
        })
        .collect::<PyResult<Vec<_>>>()?;
    let config = Config {
        initial_cash: decimal(initial_cash)?,
        exposure: decimal(exposure)?,
        min_notional: decimal(min_notional)?,
        size_decimals,
        fee_bps: decimal(fee_bps)?,
        slippage_bps: decimal(slippage_bps)?,
        credit_funding,
    };
    let margin = margin_json.map(parse_margin).transpose()?;
    let max_leverage = decimal(
        &margin
            .as_ref()
            .map_or(1, MarginSpec::max_leverage)
            .to_string(),
    )?;
    let models = paper_models_json.map_or_else(
        || Ok(PaperModels::default()),
        |text| parse_models(text, config.exposure, max_leverage),
    )?;
    if margin.is_some() && models.exit_limits.is_some() {
        return Err(PyValueError::new_err(
            "exit limits cannot be combined with a margin declaration",
        ));
    }
    let replay = py
        .detach(move || match &margin {
            Some(margin) => {
                simulate_leveraged_with_models(&bars, &funding, &signals, config, models, margin)
            }
            None => simulate_with_models(&bars, &funding, &signals, config, models),
        })
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let leveraged = [LEVERAGED_ENGINE_ID, LEVERAGED_MODELED_ENGINE_ID].contains(&replay.engine_id);
    let modeled = [
        MODELED_ENGINE_ID,
        LIMITS_ENGINE_ID,
        LEVERAGED_MODELED_ENGINE_ID,
    ]
    .contains(&replay.engine_id);
    let fills: Vec<_> = replay
        .fills
        .iter()
        .map(|fill| {
            let mut row = json!({
                "time_ms": fill.time_ms,
                "direction": fill.direction,
                "quantity": fill.quantity.to_canonical_string(),
                "price": fill.price.to_canonical_string(),
                "fee": fill.fee.to_canonical_string(),
                "reduce_only": fill.reduce_only,
            });
            if modeled {
                row["impact_cost"] = json!(fill.impact_cost.to_canonical_string());
            }
            if replay.engine_id == LIMITS_ENGINE_ID {
                row["exit"] = json!(fill.exit.map(|exit| match exit {
                    LimitExit::StopLoss => "stop_loss",
                    LimitExit::TakeProfit => "take_profit",
                }));
            }
            if leveraged {
                row["liquidation"] = json!(fill.liquidation);
            }
            row
        })
        .collect();
    let mut result = json!({
        "engine_id": replay.engine_id,
        "live_eligible": false,
        "equity": replay.equity.iter().map(Dec::to_canonical_string).collect::<Vec<_>>(),
        "fills": fills,
        "funding_paid": replay.funding_paid.to_canonical_string(),
        "skipped_entries": replay.skipped_entries,
    });
    if replay.engine_id == LIMITS_ENGINE_ID {
        result["stop_and_target_bars"] = json!(replay.stop_and_target_bars);
    }
    if leveraged {
        result["margin_rejections"] = json!(replay.margin_rejections);
        result["liquidations"] = replay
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
    }
    if statistics {
        result["statistics"] =
            summarize(&replay).map_err(|error| PyValueError::new_err(error.to_string()))?;
    }
    Ok(result.to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelDeclaration {
    volatility_target: Option<VolatilityDeclaration>,
    impact: Option<ImpactDeclaration>,
    exit_limits: Option<ExitDeclaration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExitDeclaration {
    stop_loss_pct: Option<String>,
    take_profit_pct: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VolatilityDeclaration {
    target: String,
    seed_variance: String,
    annual_excess_return: String,
    lambda: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImpactDeclaration {
    coefficient: String,
    daily_volatility: String,
    daily_volume: String,
}

fn parse_models(text: &str, exposure: Dec, max_leverage: Dec) -> PyResult<PaperModels> {
    let declaration: ModelDeclaration = serde_json::from_str(text)
        .map_err(|error| PyValueError::new_err(format!("invalid paper models: {error}")))?;
    if declaration.volatility_target.is_none()
        && declaration.impact.is_none()
        && declaration.exit_limits.is_none()
    {
        return Err(PyValueError::new_err(
            "declare volatility_target, impact or exit_limits",
        ));
    }
    let invalid = |error: NumError| PyValueError::new_err(error.to_string());
    let volatility_target = declaration
        .volatility_target
        .map(|model| {
            let lambda = model.lambda.as_deref().map(decimal).transpose()?;
            Ok::<_, PyErr>(VolatilitySizing {
                target: VolatilityTarget::leveraged(
                    decimal(&model.target)?,
                    if exposure.compare(&max_leverage).is_gt() {
                        max_leverage
                    } else {
                        exposure
                    },
                    max_leverage,
                    lambda,
                )
                .map_err(invalid)?,
                seed_variance: decimal(&model.seed_variance)?,
                annual_excess_return: decimal(&model.annual_excess_return)?,
            })
        })
        .transpose()?;
    let impact = declaration
        .impact
        .map(|model| {
            ImpactModel::new(
                decimal(&model.coefficient)?,
                decimal(&model.daily_volatility)?,
                decimal(&model.daily_volume)?,
            )
            .map_err(invalid)
        })
        .transpose()?;
    let exit_limits = declaration
        .exit_limits
        .map(|limits| {
            Ok::<_, PyErr>(ExitLimits {
                stop_loss_pct: limits.stop_loss_pct.as_deref().map(decimal).transpose()?,
                take_profit_pct: limits.take_profit_pct.as_deref().map(decimal).transpose()?,
            })
        })
        .transpose()?;
    Ok(PaperModels {
        volatility_target,
        impact,
        exit_limits,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ModeDeclaration {
    Cross,
    Isolated,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MarginDeclaration {
    mode: ModeDeclaration,
    tiers: Vec<TierDeclaration>,
    liquidation_fee_bps: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TierDeclaration {
    lower_bound: String,
    max_leverage: u32,
}

fn parse_margin(text: &str) -> PyResult<MarginSpec> {
    let declaration: MarginDeclaration = serde_json::from_str(text)
        .map_err(|error| PyValueError::new_err(format!("invalid margin declaration: {error}")))?;
    let mode = match declaration.mode {
        ModeDeclaration::Cross => MarginMode::Cross,
        ModeDeclaration::Isolated => MarginMode::Isolated,
    };
    let tiers = declaration
        .tiers
        .iter()
        .enumerate()
        .map(|(index, tier)| {
            Ok(MarginTier {
                lower_bound: margin_decimal(
                    &format!("tiers[{index}].lower_bound"),
                    &tier.lower_bound,
                )?,
                max_leverage: tier.max_leverage,
            })
        })
        .collect::<PyResult<Vec<_>>>()?;
    let liquidation_fee_bps =
        margin_decimal("liquidation_fee_bps", &declaration.liquidation_fee_bps)?;
    MarginSpec::hyperliquid(mode, &tiers, liquidation_fee_bps)
        .map_err(|error| PyValueError::new_err(format!("invalid margin declaration: {error}")))
}

fn margin_decimal(field: &str, text: &str) -> PyResult<Dec> {
    Dec::parse(text).map_err(|error| {
        PyValueError::new_err(format!("invalid margin declaration: {field}: {error}"))
    })
}

fn decimal(text: &str) -> PyResult<Dec> {
    Dec::parse(text).map_err(|error| PyValueError::new_err(format!("invalid decimal: {error}")))
}

fn summarize(replay: &Replay) -> Result<serde_json::Value, NumError> {
    let zero = Dec::parse("0")?;
    let hundred = Dec::parse("100")?;
    let percent = |delta: Dec, basis: Dec| {
        delta
            .mul_round(&hundred, -24, RoundingMode::HalfEven)?
            .div_round(&basis, -24, RoundingMode::HalfEven)
    };
    let initial = replay.equity[0];
    let mut peak = initial;
    let mut drawdown = zero;
    let mut latest = initial;
    for &equity in &replay.equity {
        if equity.compare(&peak).is_gt() {
            peak = equity;
        }
        let current = percent(equity.checked_sub(&peak)?, peak)?;
        if current.compare(&drawdown).is_lt() {
            drawdown = current;
        }
        latest = equity;
    }
    let mut gains = zero;
    let mut losses = zero;
    for pnl in &replay.closed_pnl {
        if pnl.compare(&zero).is_gt() {
            gains = gains.checked_add(pnl)?;
        } else {
            losses = losses.checked_sub(pnl)?;
        }
    }
    let profit_factor = if losses.compare(&zero).is_gt() {
        Some(
            gains
                .div_round(&losses, -24, RoundingMode::HalfEven)?
                .to_canonical_string(),
        )
    } else {
        None
    };
    let fees = replay
        .fills
        .iter()
        .try_fold(zero, |total, fill| total.checked_add(&fill.fee))?;
    let mut summary = json!({
        "trades": replay.closed_pnl.len(),
        "closed_pnl": replay.closed_pnl.iter().map(Dec::to_canonical_string).collect::<Vec<_>>(),
        "return_pct": percent(latest.checked_sub(&initial)?, initial)?.to_canonical_string(),
        "drawdown_pct": drawdown.to_canonical_string(),
        "profit_factor": profit_factor,
        "fees_usdc": fees.to_canonical_string(),
        "funding_paid_usdc": replay.funding_paid.to_canonical_string(),
        "skipped_entries": replay.skipped_entries,
    });
    if replay.engine_id == LIMITS_ENGINE_ID {
        summary["stop_and_target_bars"] = json!(replay.stop_and_target_bars);
    }
    Ok(summary)
}
