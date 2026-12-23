use std::{collections::BTreeMap, path::Path};

use glitch_data::tick::bars::{self, Bar, Event, Status, Threshold, Trade};
use serde::{Deserialize, Serialize};

use crate::{
    Cell, CellInput, DatasetFiles, DatasetRecord, Outcome, StudyError, run_new_study,
    study::StudyDeclaration,
};

const REPORT_KEY: &str = "activity_bars_v1";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CellConfig {
    study_sha256: String,
    threshold: Threshold,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Row {
    Trade {
        source_ms: u64,
        received_ms: u64,
        price: String,
        size: String,
    },
    Gap {
        received_ms: u64,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub threshold: Threshold,
    pub bars: Vec<BarReport>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BarReport {
    pub status: Status,
    pub min_source_ms: u64,
    pub max_source_ms: u64,
    pub end_received_ms: u64,
    pub open: String,
    pub high: String,
    pub low: String,
    pub close: String,
    pub volume: String,
    pub notional: String,
    pub trades: u64,
}

impl From<Bar> for BarReport {
    fn from(bar: Bar) -> Self {
        Self {
            status: bar.status,
            min_source_ms: bar.min_source_ms,
            max_source_ms: bar.max_source_ms,
            end_received_ms: bar.end_received_ms,
            open: bar.open.to_plain_string(),
            high: bar.high.to_plain_string(),
            low: bar.low.to_plain_string(),
            close: bar.close.to_plain_string(),
            volume: bar.volume.to_plain_string(),
            notional: bar.notional.to_plain_string(),
            trades: bar.trades,
        }
    }
}

pub fn run(
    registry_path: &Path,
    declared_at_ms: i64,
    evaluator_sha256: &str,
    study: &StudyDeclaration,
    dataset: &DatasetRecord,
    files: &DatasetFiles,
) -> Result<Vec<String>, StudyError> {
    let threshold = study
        .activity_bars()
        .ok_or(StudyError::MissingActivityBars)?;
    let cell = Cell {
        id: format!("{REPORT_KEY}/{}", study.id()),
        dataset: dataset.clone(),
        config: serde_json::to_value(CellConfig {
            study_sha256: study.sha256().to_owned(),
            threshold: threshold.clone(),
        })?,
    };
    run_new_study(
        registry_path,
        declared_at_ms,
        evaluator_sha256,
        &[cell],
        &BTreeMap::from([(dataset.id().to_owned(), files.clone())]),
        |input| match evaluate(input)
            .and_then(|report| serde_json::to_value(report).map_err(|error| error.to_string()))
        {
            Ok(report) => Outcome::Completed {
                metrics: BTreeMap::from([(REPORT_KEY.to_owned(), report)]),
            },
            Err(reason) => Outcome::Untestable { reason },
        },
    )
}

fn evaluate(input: CellInput<'_>) -> Result<Report, String> {
    let config: CellConfig =
        serde_json::from_value(input.cell.config.clone()).map_err(|error| error.to_string())?;
    let rows: Vec<Row> = serde_json::from_slice(input.data).map_err(|error| error.to_string())?;
    let coverage = input.cell.dataset.coverage_ms();
    let events = rows
        .into_iter()
        .map(|row| {
            let event = match row {
                Row::Trade {
                    source_ms,
                    received_ms,
                    price,
                    size,
                } => Event::Trade(Trade {
                    source_ms,
                    received_ms,
                    price: bars::positive(&price).map_err(|error| error.to_string())?,
                    size: bars::positive(&size).map_err(|error| error.to_string())?,
                }),
                Row::Gap { received_ms } => Event::Gap { received_ms },
            };
            if !coverage.contains(&event.received_ms()) {
                return Err(format!(
                    "event received at {} is outside coverage",
                    event.received_ms()
                ));
            }
            Ok(event)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let bars =
        bars::build(&config.threshold, &events, u64::MAX).map_err(|error| error.to_string())?;
    Ok(Report {
        threshold: config.threshold,
        bars: bars.into_iter().map(BarReport::from).collect(),
    })
}
