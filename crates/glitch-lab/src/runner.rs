pub mod guards;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use glitch_canon::{sha256_hex, sha256_parts};
use glitch_engine::contract::EngineResult;
use glitch_stats::metrics::{MetricContext, MetricError, MetricRegistry, ProviderSpec};
use glitch_store::{ArtifactStore, Record, Registry, Table};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::code_manifest::{BUILD_MANIFEST_SHA256, freeze_build};
use crate::worker::{Worker, WorkerCell};
use crate::{CatalogError, DatasetCatalog, DatasetRecord, verify_file};

const DECLARATION: &str = "study_declaration_v1";
const CELL_EVENT: &str = "study_cell_v1";
const ATTEMPT_EVENT: &str = "study_cell_attempt_v1";

#[derive(Debug, thiserror::Error)]
pub enum StudyError {
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Metrics(#[from] MetricError),
    #[error("expected a fresh study registry")]
    ExistingRegistry,
    #[error(transparent)]
    Registry(#[from] glitch_store::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("expected a study declaration at registry run {0}")]
    UnknownStudy(i64),
    #[error("a study requires at least one cell and unique nonempty cell IDs")]
    InvalidCells,
    #[error("input supplied for undeclared guard trial {0}")]
    UnknownGuardInput(String),
    #[error("guard trial {0} input identity must be a lowercase SHA-256 digest")]
    InvalidGuardInputDigest(String),
    #[error("evaluator identity must be a lowercase SHA-256 digest")]
    InvalidEvaluatorDigest,
    #[error("evaluator identity differs from the frozen declaration")]
    EvaluatorMismatch,
    #[error("build manifest differs from the frozen declaration")]
    BuildManifestMismatch,
    #[error("dataset {dataset_id} changed after declaration")]
    DatasetChanged { dataset_id: String },
    #[error("study declaration timestamp does not match the registry row")]
    InvalidDeclarationTimestamp,
    #[error("invalid or out-of-order outcome at registry event {0}")]
    InvalidCheckpoint(i64),
    #[error("cell {0} exceeded the supported number of attempts")]
    AttemptOverflow(String),
    #[error("cell {0} returned an empty failure reason")]
    EmptyReason(String),
    #[error("use the evaluator that matches the study declaration")]
    EvaluatorKind,
    #[error("cell {0} requires at least one dataset and unique dataset IDs")]
    InvalidDatasetBindings(String),
    #[error("worker I/O failed: {0}")]
    WorkerIo(#[from] io::Error),
    #[error("worker returned unsuccessfully: {0}")]
    WorkerExit(std::process::ExitStatus),
    #[error("worker exceeded the time or output limit")]
    WorkerLimit,
    #[error("the study declaration has no activity bar threshold")]
    MissingActivityBars,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cell {
    pub id: String,
    pub dataset: DatasetRecord,
    pub config: Value,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum DeclaredCell {
    Inline(Cell),
    Worker(WorkerCell),
}

impl DeclaredCell {
    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Inline(cell) => &cell.id,
            Self::Worker(cell) => &cell.id,
        }
    }

    pub(crate) fn datasets(&self) -> &[DatasetRecord] {
        match self {
            Self::Inline(cell) => std::slice::from_ref(&cell.dataset),
            Self::Worker(cell) => &cell.datasets,
        }
    }
}

enum Evaluator<F> {
    Inline(F),
    Worker(Worker),
}

pub type DatasetFiles = (PathBuf, PathBuf);

pub struct CellInput<'a> {
    pub cell: &'a Cell,
    pub data: &'a [u8],
    pub seed: &'a str,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    Completed { metrics: BTreeMap<String, Value> },
    Unavailable { reason: String },
    Untestable { reason: String },
}

impl Outcome {
    pub fn from_engine_result(
        registry: &MetricRegistry,
        specs: &[ProviderSpec],
        result: &EngineResult,
        context: &MetricContext<'_>,
    ) -> Result<Self, StudyError> {
        let report = registry.compute(specs, result, context)?;
        Ok(Self::Completed {
            metrics: BTreeMap::from([("engine_metrics_v1".into(), serde_json::to_value(report)?)]),
        })
    }

    fn valid(&self) -> bool {
        match self {
            Self::Completed { .. } => true,
            Self::Unavailable { reason } | Self::Untestable { reason } => !reason.trim().is_empty(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Declaration<C> {
    kind: String,
    pub(crate) cells: C,
    declared_at_ms: i64,
    pub(crate) evaluator_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) code_manifest_sha256: Option<String>,
}

impl<C> Declaration<C> {
    pub(crate) fn is_stale(&self, current_evaluator: Option<&str>) -> bool {
        current_evaluator != Some(self.evaluator_sha256.as_str())
            || self.code_manifest_sha256.as_deref() != Some(BUILD_MANIFEST_SHA256)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CellEvent {
    kind: String,
    study_id: String,
    declaration_sha256: String,
    cell_id: String,
    seed: String,
    live_execution_eligible: bool,
    outcome: Outcome,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AttemptState {
    Started,
    Aborted,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptEvent {
    kind: String,
    study_id: String,
    declaration_sha256: String,
    cell_id: String,
    attempt: u32,
    state: AttemptState,
}

#[derive(Default)]
struct Checkpoint {
    outcomes: Vec<Outcome>,
    attempt: Option<(u32, AttemptState)>,
}

pub fn declare_study(
    registry: &Registry,
    declared_at_ms: i64,
    evaluator_sha256: &str,
    cells: &[Cell],
) -> Result<i64, StudyError> {
    registry.with_writer_lock(|| {
        declare_locked(
            registry,
            declared_at_ms,
            evaluator_sha256,
            cells.iter().cloned().map(DeclaredCell::Inline).collect(),
        )
    })
}

pub fn declare_worker_study(
    registry: &Registry,
    declared_at_ms: i64,
    evaluator_sha256: &str,
    cells: Vec<WorkerCell>,
) -> Result<i64, StudyError> {
    registry.with_writer_lock(|| {
        declare_locked(
            registry,
            declared_at_ms,
            evaluator_sha256,
            cells.into_iter().map(DeclaredCell::Worker).collect(),
        )
    })
}

fn declare_locked(
    registry: &Registry,
    declared_at_ms: i64,
    evaluator_sha256: &str,
    cells: Vec<DeclaredCell>,
) -> Result<i64, StudyError> {
    validate_cells(&cells)?;
    validate_evaluator_digest(evaluator_sha256)?;
    let parent = registry
        .path()?
        .parent()
        .ok_or(glitch_store::Error::InvalidPath)?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let artifact_dir = parent.join("artifacts");
    fs::create_dir_all(&artifact_dir).map_err(glitch_store::Error::from)?;
    fs::File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(glitch_store::Error::from)?;
    let code_manifest_sha256 = freeze_build(&ArtifactStore::new(artifact_dir))?;
    let declaration = Declaration {
        kind: DECLARATION.into(),
        cells,
        declared_at_ms,
        evaluator_sha256: evaluator_sha256.into(),
        code_manifest_sha256: Some(code_manifest_sha256),
    };
    Ok(registry.append(
        Table::Runs,
        declared_at_ms,
        &serde_json::to_value(declaration)?,
    )?)
}

pub fn run_new_study(
    registry_path: &Path,
    declared_at_ms: i64,
    evaluator_sha256: &str,
    cells: &[Cell],
    files: &BTreeMap<String, DatasetFiles>,
    evaluate: impl FnMut(CellInput<'_>) -> Outcome,
) -> Result<Vec<String>, StudyError> {
    let mut catalog = DatasetCatalog::default();
    for cell in cells {
        let id = cell.dataset.id();
        if let Some((data, provenance)) = files.get(id)
            && catalog.get(id).is_none()
        {
            catalog.register(cell.dataset.clone(), data, provenance)?;
        }
    }
    let registry = Registry::open_rw(registry_path)?;
    registry.with_writer_lock(|| {
        if !registry.records(Table::Runs)?.is_empty() {
            return Err(StudyError::ExistingRegistry);
        }
        let id = declare_locked(
            &registry,
            declared_at_ms,
            evaluator_sha256,
            cells.iter().cloned().map(DeclaredCell::Inline).collect(),
        )?;
        run_locked(
            &registry,
            id,
            evaluator_sha256,
            &catalog,
            files,
            Evaluator::Inline(evaluate),
        )?;
        let mut outcomes = Vec::new();
        for row in registry.records(Table::RunEvents)? {
            let payload: Value = serde_json::from_str(&row.payload_json)?;
            if payload.get("kind").and_then(Value::as_str) == Some(CELL_EVENT) {
                outcomes.push(row.payload_json);
            }
        }
        Ok(outcomes)
    })
}

pub fn run_study(
    registry: &Registry,
    study_id: i64,
    evaluator_sha256: &str,
    catalog: &DatasetCatalog,
    files: &BTreeMap<String, DatasetFiles>,
    evaluate: impl FnMut(CellInput<'_>) -> Outcome,
) -> Result<(), StudyError> {
    registry.with_writer_lock(|| {
        run_locked(
            registry,
            study_id,
            evaluator_sha256,
            catalog,
            files,
            Evaluator::Inline(evaluate),
        )
    })
}

pub fn run_worker_study(
    registry: &Registry,
    study_id: i64,
    executable: &Path,
    catalog: &DatasetCatalog,
    files: &BTreeMap<String, DatasetFiles>,
) -> Result<(), StudyError> {
    let (worker, digest) = Worker::open(executable)?;
    registry.with_writer_lock(|| {
        run_locked::<fn(CellInput<'_>) -> Outcome>(
            registry,
            study_id,
            &digest,
            catalog,
            files,
            Evaluator::Worker(worker),
        )
    })
}

fn run_locked<F: FnMut(CellInput<'_>) -> Outcome>(
    registry: &Registry,
    study_id: i64,
    evaluator_sha256: &str,
    catalog: &DatasetCatalog,
    files: &BTreeMap<String, DatasetFiles>,
    mut evaluator: Evaluator<F>,
) -> Result<(), StudyError> {
    let run = registry
        .get(Table::Runs, study_id)?
        .ok_or(StudyError::UnknownStudy(study_id))?;
    let declaration = read_declaration(&run)?.ok_or(StudyError::UnknownStudy(study_id))?;
    if evaluator_sha256 != declaration.evaluator_sha256 {
        return Err(StudyError::EvaluatorMismatch);
    }
    if declaration.code_manifest_sha256.as_deref() != Some(BUILD_MANIFEST_SHA256) {
        return Err(StudyError::BuildManifestMismatch);
    }
    if declaration.cells.iter().any(|cell| {
        !matches!(
            (&evaluator, cell),
            (Evaluator::Inline(_), DeclaredCell::Inline(_))
                | (Evaluator::Worker(_), DeclaredCell::Worker(_))
        )
    }) {
        return Err(StudyError::EvaluatorKind);
    }
    let events = registry.records(Table::RunEvents)?;
    let mut tail = events.last().map(|row| row.id);
    let mut checkpoint = read_checkpoint(&run, &declaration, &events)?;
    preflight_datasets(&declaration.cells, catalog, files)?;
    let pending = declaration.cells.iter().skip(checkpoint.outcomes.len());
    let study_id = study_id.to_string();

    for cell in pending {
        let previous = checkpoint.attempt.take();
        let attempt = match previous {
            None => 1,
            Some((attempt, _)) => attempt
                .checked_add(1)
                .ok_or_else(|| StudyError::AttemptOverflow(cell.id().to_owned()))?,
        };
        let attempt_event = |attempt, state| AttemptEvent {
            kind: ATTEMPT_EVENT.into(),
            study_id: study_id.clone(),
            declaration_sha256: run.payload_sha256.clone(),
            cell_id: cell.id().to_owned(),
            attempt,
            state,
        };
        let mut append = |event: Value| -> Result<(), StudyError> {
            tail =
                Some(registry.append_after(Table::RunEvents, tail, run.created_at_ms, &event)?);
            Ok(())
        };
        if let Some((number, AttemptState::Started)) = previous {
            append(serde_json::to_value(attempt_event(
                number,
                AttemptState::Aborted,
            ))?)?;
        }
        append(serde_json::to_value(attempt_event(
            attempt,
            AttemptState::Started,
        ))?)?;

        let seed = seed(&run.payload_sha256, cell.id());
        let outcome = match (&mut evaluator, cell) {
            (Evaluator::Inline(evaluate), DeclaredCell::Inline(cell)) => {
                match verified_data(&cell.dataset, catalog, files) {
                    Ok(data) => evaluate(CellInput {
                        cell,
                        data: &data,
                        seed: &seed,
                    }),
                    Err(outcome) => outcome,
                }
            }
            (Evaluator::Worker(worker), DeclaredCell::Worker(cell)) => {
                match cell
                    .datasets
                    .iter()
                    .map(|record| verified_data(record, catalog, files))
                    .collect::<Result<Vec<_>, _>>()
                {
                    Ok(data) => worker.evaluate(cell, data, &seed)?,
                    Err(outcome) => outcome,
                }
            }
            _ => return Err(StudyError::EvaluatorKind),
        };
        if !outcome.valid() {
            return Err(StudyError::EmptyReason(cell.id().to_owned()));
        }
        let event = CellEvent {
            kind: CELL_EVENT.into(),
            study_id: study_id.clone(),
            declaration_sha256: run.payload_sha256.clone(),
            cell_id: cell.id().to_owned(),
            seed,
            live_execution_eligible: false,
            outcome,
        };
        append(serde_json::to_value(event)?)?;
    }
    Ok(())
}

pub(crate) fn read_declaration(
    run: &Record,
) -> Result<Option<Declaration<Vec<DeclaredCell>>>, StudyError> {
    let payload: Value = serde_json::from_str(&run.payload_json)?;
    if payload.get("kind").and_then(Value::as_str) != Some(DECLARATION) {
        return Ok(None);
    }
    let declaration: Declaration<Vec<DeclaredCell>> = serde_json::from_value(payload)?;
    validate_cells(&declaration.cells)?;
    validate_evaluator_digest(&declaration.evaluator_sha256)?;
    if let Some(hash) = &declaration.code_manifest_sha256 {
        validate_evaluator_digest(hash)?;
    }
    if declaration.declared_at_ms != run.created_at_ms {
        return Err(StudyError::InvalidDeclarationTimestamp);
    }
    Ok(Some(declaration))
}

pub(crate) fn read_outcomes(
    run: &Record,
    declaration: &Declaration<Vec<DeclaredCell>>,
    events: &[Record],
) -> Result<Vec<Outcome>, StudyError> {
    Ok(read_checkpoint(run, declaration, events)?.outcomes)
}

fn read_checkpoint(
    run: &Record,
    declaration: &Declaration<Vec<DeclaredCell>>,
    events: &[Record],
) -> Result<Checkpoint, StudyError> {
    let study_id = run.id.to_string();
    let mut checkpoint = Checkpoint::default();
    let mut tracked = false;
    for row in events {
        let payload: Value = serde_json::from_str(&row.payload_json)?;
        let kind = payload.get("kind").and_then(Value::as_str);
        if !matches!(kind, Some(CELL_EVENT | ATTEMPT_EVENT))
            || payload.get("study_id").and_then(Value::as_str) != Some(&study_id)
        {
            continue;
        }
        let invalid = || StudyError::InvalidCheckpoint(row.id);
        let cell = declaration
            .cells
            .get(checkpoint.outcomes.len())
            .ok_or_else(invalid)?;
        if row.created_at_ms != run.created_at_ms {
            return Err(invalid());
        }
        if kind == Some(ATTEMPT_EVENT) {
            let event: AttemptEvent = serde_json::from_value(payload)?;
            let expected = match checkpoint.attempt {
                None => Some((1, AttemptState::Started)),
                Some((attempt, AttemptState::Started)) => Some((attempt, AttemptState::Aborted)),
                Some((attempt, AttemptState::Aborted)) => attempt
                    .checked_add(1)
                    .map(|next| (next, AttemptState::Started)),
            };
            if event.declaration_sha256 != run.payload_sha256
                || event.cell_id != cell.id()
                || expected != Some((event.attempt, event.state))
            {
                return Err(invalid());
            }
            tracked = true;
            checkpoint.attempt = Some((event.attempt, event.state));
        } else {
            let event: CellEvent = serde_json::from_value(payload)?;
            if event.declaration_sha256 != run.payload_sha256
                || event.cell_id != cell.id()
                || event.seed != seed(&run.payload_sha256, cell.id())
                || event.live_execution_eligible
                || !event.outcome.valid()
                || (tracked && !matches!(checkpoint.attempt, Some((_, AttemptState::Started))))
            {
                return Err(invalid());
            }
            checkpoint.outcomes.push(event.outcome);
            checkpoint.attempt = None;
        }
    }
    Ok(checkpoint)
}

fn validate_cells(cells: &[DeclaredCell]) -> Result<(), StudyError> {
    let mut ids = BTreeSet::new();
    if cells.is_empty()
        || cells
            .iter()
            .any(|cell| cell.id().trim().is_empty() || !ids.insert(cell.id()))
    {
        return Err(StudyError::InvalidCells);
    }
    for cell in cells {
        let datasets = cell.datasets();
        let unique: BTreeSet<_> = datasets.iter().map(DatasetRecord::id).collect();
        if datasets.is_empty() || unique.len() != datasets.len() {
            return Err(StudyError::InvalidDatasetBindings(cell.id().to_owned()));
        }
    }
    Ok(())
}

pub(crate) fn validate_evaluator_digest(digest: &str) -> Result<(), StudyError> {
    if digest.len() == 64
        && digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(())
    } else {
        Err(StudyError::InvalidEvaluatorDigest)
    }
}

fn seed(declaration_digest: &str, cell_id: &str) -> String {
    sha256_parts([
        b"glitch-study-cell-v1\0".as_slice(),
        declaration_digest.as_bytes(),
        cell_id.as_bytes(),
    ])
}

fn preflight_datasets(
    cells: &[DeclaredCell],
    catalog: &DatasetCatalog,
    files: &BTreeMap<String, DatasetFiles>,
) -> Result<(), StudyError> {
    let mut verified = BTreeSet::new();
    for dataset in cells.iter().flat_map(DeclaredCell::datasets) {
        let id = dataset.id();
        let Some(record) = catalog.get(id) else {
            continue;
        };
        let changed = || StudyError::DatasetChanged {
            dataset_id: id.into(),
        };
        if record != dataset {
            return Err(changed());
        }
        if let Some((data, provenance)) = files.get(id)
            && verified.insert(id)
        {
            for (path, hash) in [
                (data, record.content_sha256()),
                (provenance, record.provenance_sha256()),
            ] {
                match verify_file(path, hash) {
                    Err(CatalogError::HashMismatch { .. }) => return Err(changed()),
                    Ok(())
                    | Err(
                        CatalogError::MissingFile(_)
                        | CatalogError::NotRegularFile(_)
                        | CatalogError::Read { .. },
                    ) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    Ok(())
}

fn verified_data(
    dataset: &DatasetRecord,
    catalog: &DatasetCatalog,
    files: &BTreeMap<String, DatasetFiles>,
) -> Result<Vec<u8>, Outcome> {
    let id = dataset.id();
    let unavailable = |reason: &str| Outcome::Unavailable {
        reason: reason.into(),
    };
    let untestable = |reason: &str| Outcome::Untestable {
        reason: reason.into(),
    };
    let record = catalog
        .get(id)
        .ok_or_else(|| unavailable("dataset_not_registered"))?;
    if record != dataset {
        return Err(untestable("catalog_record_mismatch"));
    }
    let (data, provenance) = files
        .get(id)
        .ok_or_else(|| unavailable("dataset_paths_missing"))?;
    let read_error = |error: io::Error| match error.kind() {
        io::ErrorKind::NotFound => unavailable("content_missing"),
        _ => untestable("content_unreadable"),
    };
    if !fs::metadata(data).map_err(read_error)?.is_file() {
        return Err(untestable("content_not_regular_file"));
    }
    let bytes = fs::read(data).map_err(read_error)?;
    if sha256_hex(&bytes) != record.content_sha256() {
        return Err(untestable("content_hash_mismatch"));
    }
    verify_file(provenance, record.provenance_sha256()).map_err(|error| match error {
        CatalogError::MissingFile(_) => unavailable("provenance_missing"),
        CatalogError::HashMismatch { .. } => untestable("provenance_hash_mismatch"),
        _ => untestable("provenance_unreadable"),
    })?;
    Ok(bytes)
}
