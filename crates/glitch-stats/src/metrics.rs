use std::collections::{BTreeMap, BTreeSet};

use glitch_engine::contract::{
    CANDLE_PERP_LEVERAGED_V1, CANDLE_PERP_V1, EngineResult, Event, FillSource,
};
use glitch_num::{
    Dec, NumError, RoundingMode,
    py_context::{PyContext, Traps},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderSpec {
    pub name: String,
    pub version: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricKind {
    Decimal,
    Int,
    FloatStat,
    Text,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Interval {
    pub level: String,
    pub lower: String,
    pub upper: String,
    pub method: String,
    pub n_effective: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Metric {
    pub name: String,
    pub kind: MetricKind,
    pub value: String,
    pub unit: String,
    pub interval: Option<Interval>,
    pub descriptive_only: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MetricRecord {
    pub provider: ProviderSpec,
    pub metric: Metric,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PeriodReturn {
    pub start_ms: u64,
    pub end_ms: u64,
    pub value: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MetricReport {
    pub metrics: Vec<MetricRecord>,
    pub period_returns_provider: ProviderSpec,
    pub period_returns: Vec<PeriodReturn>,
}

pub struct MetricContext<'a> {
    pub equity_unit: &'a str,
}

pub trait MetricProvider {
    fn spec(&self) -> ProviderSpec;
    fn inputs(&self) -> &'static [&'static str];
    fn compute(
        &self,
        result: &EngineResult,
        ctx: &MetricContext<'_>,
    ) -> Result<Vec<Metric>, MetricError>;
}

#[derive(Debug, thiserror::Error)]
pub enum MetricError {
    #[error("invalid provider identity or duplicate registered provider: {0:?}")]
    InvalidRegistration(ProviderSpec),
    #[error("unregistered metric provider or version: {0:?}")]
    UnknownProvider(ProviderSpec),
    #[error("provider selected more than once: {0}")]
    DuplicateProvider(String),
    #[error("equity unit must be supplied")]
    MissingEquityUnit,
    #[error("metric name is empty or duplicated: {0}")]
    InvalidMetric(String),
    #[error(transparent)]
    Decimal(#[from] NumError),
}

#[derive(Default)]
pub struct MetricRegistry {
    providers: BTreeMap<ProviderSpec, Box<dyn MetricProvider>>,
}

impl MetricRegistry {
    pub fn baseline() -> Self {
        let providers = [
            Baseline::Pnl,
            Baseline::Drawdown,
            Baseline::Turnover,
            Baseline::Coverage,
        ]
        .into_iter()
        .map(|provider| {
            (
                provider.spec(),
                Box::new(provider) as Box<dyn MetricProvider>,
            )
        })
        .collect();
        Self { providers }
    }

    pub fn register(&mut self, provider: impl MetricProvider + 'static) -> Result<(), MetricError> {
        let spec = provider.spec();
        if spec.name.trim().is_empty()
            || spec.name == "period_returns"
            || spec.version == 0
            || self.providers.contains_key(&spec)
        {
            return Err(MetricError::InvalidRegistration(spec));
        }
        self.providers.insert(spec, Box::new(provider));
        Ok(())
    }

    pub fn specs(&self) -> Vec<ProviderSpec> {
        self.providers.keys().cloned().collect()
    }

    pub fn validate(&self, specs: &[ProviderSpec]) -> Result<(), MetricError> {
        let mut selected = BTreeSet::new();
        for spec in specs {
            if !self.providers.contains_key(spec) {
                return Err(MetricError::UnknownProvider(spec.clone()));
            }
            if !selected.insert(&spec.name) {
                return Err(MetricError::DuplicateProvider(spec.name.clone()));
            }
        }
        Ok(())
    }

    pub fn compute(
        &self,
        specs: &[ProviderSpec],
        result: &EngineResult,
        ctx: &MetricContext<'_>,
    ) -> Result<MetricReport, MetricError> {
        self.validate(specs)?;
        if ctx.equity_unit.trim().is_empty() {
            return Err(MetricError::MissingEquityUnit);
        }
        let mut metrics = Vec::new();
        let mut names = BTreeSet::new();
        for spec in specs {
            let provider = self
                .providers
                .get(spec)
                .ok_or_else(|| MetricError::UnknownProvider(spec.clone()))?;
            for metric in provider.compute(result, ctx)? {
                if metric.name.trim().is_empty() || !names.insert(metric.name.clone()) {
                    return Err(MetricError::InvalidMetric(metric.name));
                }
                metrics.push(MetricRecord {
                    provider: spec.clone(),
                    metric,
                });
            }
        }
        Ok(MetricReport {
            metrics,
            period_returns_provider: provider_spec("period_returns"),
            period_returns: period_returns(result)?,
        })
    }
}

fn provider_spec(name: &str) -> ProviderSpec {
    ProviderSpec {
        name: name.into(),
        version: 1,
    }
}

#[derive(Clone, Copy)]
enum Baseline {
    Pnl,
    Drawdown,
    Turnover,
    Coverage,
}

impl MetricProvider for Baseline {
    fn spec(&self) -> ProviderSpec {
        provider_spec(match self {
            Self::Pnl => "pnl_net",
            Self::Drawdown => "drawdown_bar_close",
            Self::Turnover => "exposure_turnover",
            Self::Coverage => "coverage",
        })
    }

    fn inputs(&self) -> &'static [&'static str] {
        match self {
            Self::Pnl => &["equity", "fills", "funding"],
            Self::Drawdown => &["equity"],
            Self::Turnover => &["fills"],
            Self::Coverage => &["equity", "gaps"],
        }
    }

    fn compute(
        &self,
        result: &EngineResult,
        ctx: &MetricContext<'_>,
    ) -> Result<Vec<Metric>, MetricError> {
        Ok(match self {
            Self::Pnl => pnl(result, ctx.equity_unit)?,
            Self::Drawdown => vec![drawdown(result)?],
            Self::Turnover => vec![turnover(result, ctx.equity_unit)?],
            Self::Coverage => vec![
                count("equity_observations", result.ledger().equity.len()),
                count(
                    "gap_events",
                    result
                        .ledger()
                        .events
                        .iter()
                        .filter(|e| matches!(e, Event::Gap(_)))
                        .count(),
                ),
            ],
        })
    }
}

fn pnl(result: &EngineResult, unit: &str) -> Result<Vec<Metric>, NumError> {
    let zero = Dec::parse("0")?;
    let (mut fees, mut funding) = (zero, zero);
    let mut has_fill = false;
    for event in &result.ledger().events {
        match event {
            Event::Fill(fill) => {
                has_fill = true;
                fees = fees.checked_add(&fill.fee)?;
            }
            Event::Funding(event) => funding = funding.checked_add(&event.paid)?,
            _ => {}
        }
    }
    let net = result.reconciliation().equity_change;
    let before_costs = net.checked_add(&fees)?.checked_add(&funding)?;
    let equity = &result.ledger().equity;
    let first = equity
        .first()
        .ok_or(NumError::InvalidFinancialValue)?
        .equity;
    let last = equity.last().ok_or(NumError::InvalidFinancialValue)?.equity;
    Ok(vec![
        decimal("pnl_net", net, unit),
        decimal("ending_equity", last, unit),
        optional_ratio("total_return", legacy_return(last, first)?),
        decimal("fees", fees, unit),
        decimal("funding_paid", funding, unit),
        decimal("pnl_before_fees_and_funding", before_costs, unit),
        if has_fill {
            unavailable("slippage_cost", unit)
        } else {
            decimal("slippage_cost", zero, unit)
        },
    ])
}

fn drawdown(result: &EngineResult) -> Result<Metric, NumError> {
    if !matches!(
        result.spec().engine.as_str(),
        CANDLE_PERP_V1 | CANDLE_PERP_LEVERAGED_V1
    ) {
        return Ok(unavailable("max_drawdown", "ratio"));
    }
    let zero = Dec::parse("0")?;
    let (mut peak, mut worst) = (zero, None);
    for point in &result.ledger().equity {
        if point.equity.compare(&peak).is_gt() {
            peak = point.equity;
        }
        if let Some(value) = legacy_return(point.equity, peak)?
            && worst.is_none_or(|previous| value.compare(&previous).is_lt())
        {
            worst = Some(value);
        }
    }
    Ok(optional_ratio("max_drawdown", worst))
}

fn legacy_return(end: Dec, start: Dec) -> Result<Option<Dec>, NumError> {
    let context = PyContext::default28();
    if start.compare(&Dec::parse("0")?).is_eq() {
        return Ok(None);
    }
    Ok(Some(
        context.sub(&context.div(&end, &start)?, &Dec::parse("1")?)?,
    ))
}

fn turnover(result: &EngineResult, unit: &str) -> Result<Metric, NumError> {
    let exact = PyContext::new(
        96,
        RoundingMode::HalfEven,
        -999_999,
        999_999,
        Traps {
            inexact: true,
            ..Traps::default()
        },
    )?;
    let mut value = Dec::parse("0")?;
    for event in &result.ledger().events {
        if let Event::Fill(fill) = event
            && fill.source != FillSource::Settlement
        {
            value = value.checked_add(&exact.mul(&fill.price, &fill.quantity)?)?;
        }
    }
    Ok(decimal("executed_turnover", value, unit))
}

fn period_returns(result: &EngineResult) -> Result<Vec<PeriodReturn>, NumError> {
    let equity = &result.ledger().equity;
    let zero = Dec::parse("0")?;
    equity
        .iter()
        .zip(equity.iter().skip(1))
        .map(|(start, end)| {
            let value = if start.equity.compare(&zero).is_eq() {
                None
            } else {
                let delta = end.equity.checked_sub(&start.equity)?;
                Some(
                    PyContext::default28()
                        .div(&delta, &start.equity)?
                        .to_canonical_string(),
                )
            };
            Ok(PeriodReturn {
                start_ms: start.effective_ms,
                end_ms: end.effective_ms,
                value,
            })
        })
        .collect()
}

fn decimal(name: &str, value: Dec, unit: &str) -> Metric {
    metric(name, MetricKind::Decimal, value.to_canonical_string(), unit)
}

fn optional_ratio(name: &str, value: Option<Dec>) -> Metric {
    value.map_or_else(
        || unavailable(name, "ratio"),
        |value| decimal(name, value, "ratio"),
    )
}

fn unavailable(name: &str, unit: &str) -> Metric {
    metric(name, MetricKind::Text, "unavailable".into(), unit)
}

fn count(name: &str, value: usize) -> Metric {
    metric(name, MetricKind::Int, value.to_string(), "count")
}

fn metric(name: &str, kind: MetricKind, value: String, unit: &str) -> Metric {
    Metric {
        name: name.into(),
        kind,
        value,
        unit: unit.into(),
        interval: None,
        descriptive_only: false,
    }
}
