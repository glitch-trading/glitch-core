use glitch_canon::{Jcs, Strict, sha256_hex};
use glitch_data::tick::bars::Threshold;
use glitch_stats::validation::{self, Config, Interval, Plan};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::splitter::{NamedSplitter, SplitError, SplitPlan, SplitWindow, Splitter};

mod order_flow;

pub use order_flow::{
    FeatureKind, OrderFlowFeatureError, OrderFlowFoldFeatures, OrderFlowFoldForecasts,
    OrderFlowForecastError, OrderFlowForecastInput, OrderFlowForecastSlot, OrderFlowInput,
    OrderFlowPairedRow, OrderFlowQueueProbe, OrderFlowRowError, OrderFlowStudy, OrderFlowTarget,
};

pub type Cell = BTreeMap<String, String>;

#[derive(Debug, thiserror::Error)]
pub enum StudyError {
    #[error(transparent)]
    Toml(#[from] toml::de::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Encoding(#[from] glitch_canon::EncodeError),
    #[error("declared {declared} trials but the grid yields {actual}")]
    TrialCount { declared: u32, actual: u32 },
    #[error("expected nonblank distinct values in {0}")]
    InvalidValues(String),
    #[error("duplicate trial cell or supplemental cell with different axes")]
    InvalidSupplement,
    #[error("a declaration may contain at most 100,000 trial cells")]
    GridTooLarge,
    #[error("factorial grid yields {actual} cells, above max_cells {limit}")]
    CellLimit { actual: usize, limit: u32 },
    #[error("trial layer needs a primary and may be listed only once: {0}")]
    InvalidTrialLayer(&'static str),
    #[error("explicit grid axis collides with pipeline layer: {0}")]
    LayerAxisCollision(&'static str),
    #[error("challengers require a trial axis for layer: {0}")]
    UncountedChallengers(&'static str),
    #[error("factorial grids cannot include supplemental cells")]
    FactorialSupplement,
    #[error("sensitivity or control cannot be a trial axis: {0}")]
    NonTrialAxis(String),
    #[error("accounting is deterministic and cannot declare challengers or guards")]
    AccountingAlternatives,
    #[error("unsupported study declaration version {0}")]
    Version(u8),
    #[error("the selected label-based splitter requires a validation configuration")]
    MissingValidation,
    #[error("validation configuration requires a label-based splitter")]
    UnexpectedValidation,
    #[error("invalid order-flow settings, controls, validation plan, or trial cell")]
    OrderFlow,
    #[error(
        "the frozen order-flow schedule must have at least one occupied 10-minute bin per validation group"
    )]
    OrderFlowInsufficientBins,
    #[error("invalid activity bar threshold: {0}")]
    ActivityBars(glitch_data::tick::bars::BarError),
    #[error(transparent)]
    Validation(#[from] validation::Error),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    #[serde(default = "version")]
    version: u8,
    id: String,
    declared_trials: Option<u32>,
    inherited_trials: Option<u32>,
    splitter: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    validation: Option<Config>,
    cost_cases: Vec<String>,
    delays: Vec<String>,
    controls: Vec<String>,
    thresholds: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gate: Option<crate::gate::Declaration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_flow: Option<OrderFlowStudy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    activity_bars: Option<Threshold>,
    #[serde(default)]
    grid: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    factorial: Option<Factorial>,
    #[serde(default)]
    supplemental: Vec<Cell>,
    layers: BTreeMap<Layer, Techniques>,
}

fn version() -> u8 {
    1
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Factorial {
    trial_layers: Vec<Layer>,
    max_cells: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Layer {
    Accounting,
    Data,
    Probability,
    Filter,
    Sizing,
    Execution,
    Risk,
    Evaluation,
}

impl Layer {
    const ALL: [Self; 8] = [
        Self::Accounting,
        Self::Data,
        Self::Probability,
        Self::Filter,
        Self::Sizing,
        Self::Execution,
        Self::Risk,
        Self::Evaluation,
    ];

    fn axis(self) -> &'static str {
        match self {
            Self::Accounting => "accounting",
            Self::Data => "data",
            Self::Probability => "probability",
            Self::Filter => "filter",
            Self::Sizing => "sizing",
            Self::Execution => "execution",
            Self::Risk => "risk",
            Self::Evaluation => "evaluation",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Techniques {
    primary: Option<String>,
    challengers: Vec<String>,
    guards: Vec<String>,
}

#[derive(Debug)]
pub struct StudyDeclaration {
    fields: Fields,
    cells: Vec<Cell>,
    axis_sizes: Vec<usize>,
    declared_trials: u32,
    canonical: String,
    digest: String,
}

impl StudyDeclaration {
    pub fn from_toml(input: &str) -> Result<Self, StudyError> {
        Self::freeze(toml::from_str(input)?)
    }

    pub fn from_json(input: &[u8]) -> Result<Self, StudyError> {
        Self::freeze(Strict::decode(input)?)
    }

    fn freeze(mut fields: Fields) -> Result<Self, StudyError> {
        if fields.version != version() {
            return Err(StudyError::Version(fields.version));
        }
        validate_values("id", [&fields.id])?;
        validate_values("splitter", [&fields.splitter])?;
        match (fields.splitter.as_str(), fields.validation) {
            ("label_intervals" | "purged_walk_forward" | "cpcv", Some(config)) => {
                config.validate()?
            }
            ("label_intervals" | "purged_walk_forward" | "cpcv", None) => {
                return Err(StudyError::MissingValidation);
            }
            (_, Some(_)) => return Err(StudyError::UnexpectedValidation),
            (_, None) => {}
        }
        if fields.cost_cases.is_empty() || fields.thresholds.is_empty() {
            return Err(StudyError::InvalidValues("cost_cases or thresholds".into()));
        }
        validate_values("cost_cases", &fields.cost_cases)?;
        validate_values("delays", &fields.delays)?;
        validate_values("controls", &fields.controls)?;
        for (name, value) in &fields.thresholds {
            validate_values("threshold key", [name])?;
            validate_values(name, [value])?;
        }
        for (layer, techniques) in &fields.layers {
            if *layer == Layer::Accounting
                && (!techniques.challengers.is_empty() || !techniques.guards.is_empty())
            {
                return Err(StudyError::AccountingAlternatives);
            }
            validate_values(
                &format!("{layer:?} techniques"),
                techniques
                    .primary
                    .iter()
                    .chain(&techniques.challengers)
                    .chain(&techniques.guards),
            )?;
        }
        if let Some(threshold) = &fields.activity_bars {
            threshold.validate().map_err(StudyError::ActivityBars)?;
        }
        let grid = fields.trial_grid()?;
        if grid.is_empty() {
            return Err(StudyError::InvalidValues("grid".into()));
        }
        let count = grid.iter().try_fold(1_usize, |count, (name, values)| {
            validate_values("axis name", [name])?;
            validate_values(name, values)?;
            if values.is_empty() {
                return Err(StudyError::InvalidValues(name.clone()));
            }
            count
                .checked_mul(values.len())
                .filter(|n| *n <= 100_000)
                .ok_or(StudyError::GridTooLarge)
        })?;
        if let Some(factorial) = &fields.factorial
            && count > factorial.max_cells as usize
        {
            return Err(StudyError::CellLimit {
                actual: count,
                limit: factorial.max_cells,
            });
        }
        let actual = count
            .checked_add(fields.supplemental.len())
            .filter(|n| *n <= 100_000)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(StudyError::GridTooLarge)?;
        match fields.declared_trials {
            Some(declared) if actual != declared => {
                return Err(StudyError::TrialCount { declared, actual });
            }
            None if fields.factorial.is_none() => {
                return Err(StudyError::InvalidValues("declared_trials".into()));
            }
            _ => fields.declared_trials = Some(actual),
        }
        let mut cells = vec![Cell::new()];
        for (axis, values) in &grid {
            cells = cells
                .into_iter()
                .flat_map(|cell| {
                    values.iter().map(move |value| {
                        let mut cell = cell.clone();
                        cell.insert(axis.clone(), value.clone());
                        cell
                    })
                })
                .collect();
        }
        let mut unique: BTreeSet<_> = cells.into_iter().collect();
        for cell in &fields.supplemental {
            if !cell.keys().eq(grid.keys()) || !unique.insert(cell.clone()) {
                return Err(StudyError::InvalidSupplement);
            }
            for value in cell.values() {
                validate_values("supplemental value", [value])?;
            }
        }
        if let Some(flow) = &fields.order_flow {
            let valid_split = fields.splitter == "purged_walk_forward"
                && fields.validation.is_some_and(|config| {
                    config.max_label_horizon_ms == flow.horizon_ms()
                        && config
                            .embargo_ms
                            .is_multiple_of(order_flow::EMBARGO_UNIT_MS)
                });
            let valid_controls = fields.controls.len() == order_flow::CONTROLS.len()
                && fields
                    .controls
                    .iter()
                    .all(|control| order_flow::CONTROLS.contains(&control.as_str()));
            if !flow.valid()
                || !valid_split
                || !valid_controls
                || !fields.delays.is_empty()
                || unique.iter().any(|cell| flow.variant(cell).is_none())
            {
                return Err(StudyError::OrderFlow);
            }
        }
        let canonical = canonical_json(&fields)?;
        let digest = sha256_hex(canonical.as_bytes());
        Ok(Self {
            fields,
            cells: unique.into_iter().collect(),
            axis_sizes: grid.values().map(Vec::len).collect(),
            declared_trials: actual,
            canonical,
            digest,
        })
    }

    pub fn split_plan(
        &self,
        window: SplitWindow,
        labels: Option<&[Interval]>,
    ) -> Result<SplitPlan, SplitError> {
        NamedSplitter::resolve(&self.fields.splitter, self.fields.validation)?.folds(window, labels)
    }

    pub fn validation_plan(&self, labels: &[Interval]) -> Result<Plan, StudyError> {
        let config = self
            .fields
            .validation
            .ok_or(StudyError::MissingValidation)?;
        Ok(validation::plan(config, labels)?)
    }

    pub(crate) fn validation_config(&self) -> Option<Config> {
        self.fields.validation
    }

    pub(crate) fn gate(&self) -> Option<&crate::gate::Declaration> {
        self.fields.gate.as_ref()
    }

    pub(crate) fn thresholds(&self) -> &BTreeMap<String, String> {
        &self.fields.thresholds
    }

    pub fn order_flow(&self) -> Option<&OrderFlowStudy> {
        self.fields.order_flow.as_ref()
    }

    pub fn activity_bars(&self) -> Option<&Threshold> {
        self.fields.activity_bars.as_ref()
    }

    pub fn order_flow_split_plan(&self) -> Result<SplitPlan, StudyError> {
        let flow = self.order_flow().ok_or(StudyError::OrderFlow)?;
        let config = self
            .validation_config()
            .ok_or(StudyError::MissingValidation)?;
        flow.split_plan(config)
    }

    pub fn order_flow_variant(
        &self,
        cell: &Cell,
    ) -> Option<(FeatureKind, glitch_stats::order_flow_challenger::Variant)> {
        self.cells.binary_search(cell).ok()?;
        self.order_flow()?.variant(cell)
    }

    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    pub fn declared_trial_count(&self) -> u32 {
        self.declared_trials
    }

    pub fn id(&self) -> &str {
        &self.fields.id
    }

    pub fn trial_arithmetic(&self) -> String {
        let product = self
            .axis_sizes
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join(" × ");
        let supplemental = self.fields.supplemental.len();
        if supplemental == 0 {
            product
        } else {
            format!("{product} + {supplemental}")
        }
    }

    pub fn inherited_trial_count(&self) -> Option<u32> {
        self.fields.inherited_trials
    }

    pub fn canonical_json(&self) -> &str {
        &self.canonical
    }

    pub fn sha256(&self) -> &str {
        &self.digest
    }
}

impl Fields {
    fn trial_grid(&self) -> Result<BTreeMap<String, Vec<String>>, StudyError> {
        let mut grid = self.grid.clone();
        let Some(factorial) = &self.factorial else {
            return Ok(grid);
        };
        if !self.supplemental.is_empty() {
            return Err(StudyError::FactorialSupplement);
        }
        for layer in Layer::ALL {
            if grid.contains_key(layer.axis()) {
                return Err(StudyError::LayerAxisCollision(layer.axis()));
            }
        }
        for axis in ["costs", "cost_cases", "delay_bars", "delays", "controls"] {
            if grid.contains_key(axis) {
                return Err(StudyError::NonTrialAxis(axis.into()));
            }
        }
        let mut selected = BTreeSet::new();
        for layer in &factorial.trial_layers {
            let axis = layer.axis();
            let Some(techniques) = self.layers.get(layer) else {
                return Err(StudyError::InvalidTrialLayer(axis));
            };
            let Some(primary) = &techniques.primary else {
                return Err(StudyError::InvalidTrialLayer(axis));
            };
            if !selected.insert(layer) || *layer == Layer::Accounting {
                return Err(StudyError::InvalidTrialLayer(axis));
            }
            grid.insert(
                axis.into(),
                std::iter::once(primary)
                    .chain(&techniques.challengers)
                    .cloned()
                    .collect(),
            );
        }
        for (layer, techniques) in &self.layers {
            if !techniques.challengers.is_empty() && !selected.contains(layer) {
                return Err(StudyError::UncountedChallengers(layer.axis()));
            }
        }
        Ok(grid)
    }
}

fn validate_values<'a>(
    field: &str,
    values: impl IntoIterator<Item = &'a String>,
) -> Result<(), StudyError> {
    let mut seen = BTreeSet::new();
    if values
        .into_iter()
        .any(|value| value.trim().is_empty() || !seen.insert(value))
    {
        return Err(StudyError::InvalidValues(field.to_owned()));
    }
    Ok(())
}

pub(crate) fn canonical_json(value: &impl Serialize) -> Result<String, StudyError> {
    Ok(Jcs::encode(&Strict::value(&serde_json::to_vec(value)?)?)?)
}
