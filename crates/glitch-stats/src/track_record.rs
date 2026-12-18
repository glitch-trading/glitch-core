use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use glitch_num::{Dec, NumError, RoundingMode};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const DEFAULT_MIN_RESOLVED: u32 = 20;
const SCALE: i32 = -18;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("probability, reference, cost and margin must be decimals in [0, 1]")]
    Probability,
    #[error("identities must be nonempty")]
    Identity,
    #[error("minimum resolved count, prior strength and bins must be positive")]
    Config,
    #[error("decision {0} was already recorded with different contents")]
    DecisionConflict(String),
    #[error("resolution names unknown decision {0}")]
    UnknownDecision(String),
    #[error("decision {0} was already resolved differently")]
    ResolutionConflict(String),
    #[error("resolution of {0} precedes its forecast")]
    Chronology(String),
    #[error("track record line {line}: {source}")]
    Malformed {
        line: usize,
        source: serde_json::Error,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("decimal arithmetic: {0}")]
    Num(#[from] NumError),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceKind {
    MarketPrice,
    BaseRate,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub decision_id: String,
    pub strategy_version: String,
    pub forecast_at_ms: i64,
    #[serde(with = "probability_text")]
    pub probability: Dec,
    pub reference_kind: ReferenceKind,
    #[serde(with = "probability_text")]
    pub reference: Dec,
}

impl PartialEq for Decision {
    fn eq(&self, other: &Self) -> bool {
        self.decision_id == other.decision_id
            && self.strategy_version == other.strategy_version
            && self.forecast_at_ms == other.forecast_at_ms
            && self.probability.compare(&other.probability).is_eq()
            && self.reference_kind == other.reference_kind
            && self.reference.compare(&other.reference).is_eq()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Yes,
    No,
    Void,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Resolution {
    pub decision_id: String,
    pub outcome: Outcome,
    pub resolved_at_ms: i64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    Decision(Decision),
    Resolution(Resolution),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Applied {
    Recorded,
    Duplicate,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackRecord {
    decisions: BTreeMap<String, (Decision, Option<Resolution>)>,
}

impl TrackRecord {
    pub fn apply(&mut self, event: &Event) -> Result<Applied, Error> {
        match event {
            Event::Decision(decision) => {
                if decision.decision_id.is_empty() || decision.strategy_version.is_empty() {
                    return Err(Error::Identity);
                }
                probability(&decision.probability)?;
                probability(&decision.reference)?;
                match self.decisions.get(&decision.decision_id) {
                    Some((existing, _)) if existing == decision => Ok(Applied::Duplicate),
                    Some(_) => Err(Error::DecisionConflict(decision.decision_id.clone())),
                    None => {
                        self.decisions
                            .insert(decision.decision_id.clone(), (decision.clone(), None));
                        Ok(Applied::Recorded)
                    }
                }
            }
            Event::Resolution(resolution) => {
                let id = &resolution.decision_id;
                let (decision, slot) = self
                    .decisions
                    .get_mut(id)
                    .ok_or_else(|| Error::UnknownDecision(id.clone()))?;
                if resolution.resolved_at_ms < decision.forecast_at_ms {
                    return Err(Error::Chronology(id.clone()));
                }
                match slot {
                    Some(existing) if existing == resolution => Ok(Applied::Duplicate),
                    Some(_) => Err(Error::ResolutionConflict(id.clone())),
                    None => {
                        *slot = Some(resolution.clone());
                        Ok(Applied::Recorded)
                    }
                }
            }
        }
    }

    #[allow(clippy::disallowed_types, clippy::float_arithmetic)]
    pub fn report(
        &self,
        strategy_version: &str,
        config: &Config,
        as_of_ms: i64,
    ) -> Result<Report, Error> {
        let mut report = Report {
            strategy_version: strategy_version.to_owned(),
            as_of_ms,
            decisions: 0,
            unresolved: 0,
            voided: 0,
            resolved: 0,
            brier: None,
            log_loss: None,
            reliability: Vec::new(),
            shrinkage_weight: zero()?,
            proven: false,
        };
        let mut squared_error = zero()?;
        let mut log_loss = 0.0;
        let mut bins = BTreeMap::<u16, (Dec, u32, u32)>::new();
        for (decision, resolution) in self.decisions.values() {
            if decision.strategy_version != strategy_version || decision.forecast_at_ms > as_of_ms {
                continue;
            }
            report.decisions += 1;
            let outcome = match resolution {
                Some(resolution) if resolution.resolved_at_ms <= as_of_ms => resolution.outcome,
                _ => {
                    report.unresolved += 1;
                    continue;
                }
            };
            let won = match outcome {
                Outcome::Void => {
                    report.voided += 1;
                    continue;
                }
                Outcome::Yes => true,
                Outcome::No => false,
            };
            report.resolved += 1;
            let p = &decision.probability;
            let error = p.checked_sub(&Dec::parse(if won { "1" } else { "0" })?)?;
            squared_error = squared_error.checked_add(&error.checked_mul(&error)?)?;
            log_loss += float_log_loss(p, won)?;
            let bin = bins
                .entry(bin_index(p, config.bins)?)
                .or_insert((zero()?, 0, 0));
            bin.0 = bin.0.checked_add(p)?;
            bin.1 += 1;
            bin.2 += u32::from(won);
        }
        if report.resolved > 0 {
            let count = count_dec(report.resolved)?;
            report.brier = Some(squared_error.div_round(&count, SCALE, RoundingMode::Up)?);
            report.log_loss = Some(log_loss / f64::from(report.resolved));
        }
        for (bin_index, (sum, count, wins)) in bins {
            let n = count_dec(count)?;
            report.reliability.push(ReliabilityBin {
                bin_index,
                count,
                mean_probability: sum.div_round(&n, SCALE, RoundingMode::HalfEven)?,
                observed_rate: count_dec(wins)?.div_round(&n, SCALE, RoundingMode::HalfEven)?,
            });
        }
        report.proven = report.resolved >= config.min_resolved;
        if report.proven {
            let n = count_dec(report.resolved)?;
            let total = count_dec(report.resolved.saturating_add(config.prior_strength))?;
            report.shrinkage_weight = n.div_round(&total, SCALE, RoundingMode::Down)?;
        }
        Ok(report)
    }

    pub fn correct(
        &self,
        strategy_version: &str,
        config: &Config,
        as_of_ms: i64,
        quote: &Quote,
    ) -> Result<Correction, Error> {
        for value in [&quote.probability, &quote.reference, &quote.cost] {
            probability(value)?;
        }
        let report = self.report(strategy_version, config, as_of_ms)?;
        let weight = report.shrinkage_weight;
        let zero = zero()?;
        let deviation = quote.probability.checked_sub(&quote.reference)?;
        let shrunk = quote.reference.checked_add(&weight.mul_round(
            &deviation,
            SCALE,
            RoundingMode::Floor,
        )?)?;
        let humble = max(shrunk.checked_sub(&config.humility_margin)?, zero);
        let raw_edge = max(quote.probability.checked_sub(&quote.cost)?, zero);
        // keep: The correction only shrinks the raw edge, and an unproven version has none.
        let edge = if report.proven {
            min(max(humble.checked_sub(&quote.cost)?, zero), raw_edge)
        } else {
            zero
        };
        Ok(Correction {
            shrinkage_weight: weight,
            probability: humble,
            raw_edge,
            edge,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    min_resolved: u32,
    prior_strength: u32,
    humility_margin: Dec,
    bins: u16,
}

impl Config {
    pub fn new(
        min_resolved: u32,
        prior_strength: u32,
        humility_margin: Dec,
        bins: u16,
    ) -> Result<Self, Error> {
        if min_resolved == 0 || prior_strength == 0 || bins == 0 {
            return Err(Error::Config);
        }
        probability(&humility_margin)?;
        Ok(Self {
            min_resolved,
            prior_strength,
            humility_margin,
            bins,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Quote {
    pub probability: Dec,
    pub reference: Dec,
    pub cost: Dec,
}

#[derive(Clone, Debug)]
pub struct Correction {
    pub shrinkage_weight: Dec,
    pub probability: Dec,
    pub raw_edge: Dec,
    pub edge: Dec,
}

impl Correction {
    pub fn cap_size(&self, requested: &Dec, exponent: i32) -> Result<Dec, Error> {
        let zero = zero()?;
        if requested.compare(&zero).is_le() || self.raw_edge.compare(&zero).is_le() {
            return Ok(zero.quantize(exponent, RoundingMode::Down)?);
        }
        let scaled = requested.checked_mul(&self.edge)?.div_round(
            &self.raw_edge,
            exponent,
            RoundingMode::Down,
        )?;
        Ok(min(
            scaled,
            requested.quantize(exponent, RoundingMode::Down)?,
        ))
    }
}

#[derive(Clone, Debug)]
pub struct ReliabilityBin {
    pub bin_index: u16,
    pub count: u32,
    pub mean_probability: Dec,
    pub observed_rate: Dec,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub strategy_version: String,
    pub as_of_ms: i64,
    pub decisions: u32,
    pub unresolved: u32,
    pub voided: u32,
    pub resolved: u32,
    pub brier: Option<Dec>,
    #[allow(clippy::disallowed_types)]
    pub log_loss: Option<f64>,
    pub reliability: Vec<ReliabilityBin>,
    pub shrinkage_weight: Dec,
    pub proven: bool,
}

pub struct Journal {
    file: File,
    record: TrackRecord,
}

impl Journal {
    pub fn open(path: &Path) -> Result<Self, Error> {
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(path)?;
        let mut record = TrackRecord::default();
        for (index, line) in BufReader::new(&file).lines().enumerate() {
            let event = serde_json::from_str(&line?).map_err(|source| Error::Malformed {
                line: index + 1,
                source,
            })?;
            record.apply(&event)?;
        }
        Ok(Self { file, record })
    }

    pub fn append(&mut self, event: &Event) -> Result<Applied, Error> {
        // keep: Apply only after the line is durable so memory never diverges from the file.
        let mut staged = self.record.clone();
        if staged.apply(event)? == Applied::Duplicate {
            return Ok(Applied::Duplicate);
        }
        let mut line = serde_json::to_vec(event)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.sync_data()?;
        self.record = staged;
        Ok(Applied::Recorded)
    }

    pub fn record(&self) -> &TrackRecord {
        &self.record
    }
}

fn zero() -> Result<Dec, Error> {
    Ok(Dec::parse("0")?)
}

fn count_dec(count: u32) -> Result<Dec, Error> {
    Ok(Dec::parse(&count.to_string())?)
}

fn max(left: Dec, right: Dec) -> Dec {
    if left.compare(&right).is_ge() {
        left
    } else {
        right
    }
}

fn min(left: Dec, right: Dec) -> Dec {
    if left.compare(&right).is_le() {
        left
    } else {
        right
    }
}

fn probability(value: &Dec) -> Result<(), Error> {
    let zero = zero()?;
    let one = Dec::parse("1")?;
    if value.compare(&zero).is_lt() || value.compare(&one).is_gt() {
        return Err(Error::Probability);
    }
    Ok(())
}

fn bin_index(p: &Dec, bins: u16) -> Result<u16, Error> {
    let scaled = p
        .checked_mul(&count_dec(u32::from(bins))?)?
        .quantize(0, RoundingMode::Ceiling)?;
    let index = scaled
        .to_canonical_string()
        .parse::<u16>()
        .map_err(|_| Error::Probability)?;
    Ok(index.saturating_sub(1))
}

#[allow(clippy::disallowed_types)]
fn float_log_loss(p: &Dec, won: bool) -> Result<f64, Error> {
    let p = p
        .to_canonical_string()
        .parse::<f64>()
        .map_err(|_| Error::Probability)?;
    Ok(crate::scoring::log_loss(p, won))
}

mod probability_text {
    use super::*;

    pub fn serialize<S: Serializer>(value: &Dec, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_canonical_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Dec, D::Error> {
        let text = String::deserialize(deserializer)?;
        let value = Dec::parse(&text).map_err(serde::de::Error::custom)?;
        probability(&value).map_err(serde::de::Error::custom)?;
        Ok(value)
    }
}
