#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::fs;

use glitch_canon::sha256_hex;
use glitch_data::tick::bars::{Status, Threshold};
use glitch_lab::{
    StudyError,
    activity_bar_study::{Report, run},
    study::{StudyDeclaration, StudyError as DeclarationError},
};
use glitch_store::{Registry, Table};
use serde_json::{Value, json};

const STUDY: &str = r#"
id = "activity-bars-btc"
declared_trials = 1
splitter = "chronological"
cost_cases = ["base"]
delays = []
controls = []
thresholds = { min_bars = "2" }
activity_bars = { kind = "volume", size = "3" }
grid = { side = ["long"] }
layers = {}
"#;

fn trades() -> Value {
    json!([
        {"kind": "trade", "source_ms": 1000, "received_ms": 1005, "price": "100", "size": "1"},
        {"kind": "trade", "source_ms": 1100, "received_ms": 1105, "price": "102", "size": "2"},
        {"kind": "trade", "source_ms": 1300, "received_ms": 1205, "price": "101", "size": "1"},
        {"kind": "trade", "source_ms": 1200, "received_ms": 1305, "price": "99", "size": "10"},
        {"kind": "gap", "received_ms": 1350},
        {"kind": "trade", "source_ms": 1400, "received_ms": 1405, "price": "100", "size": "1"}
    ])
}

fn execute(study: &StudyDeclaration, rows: &Value) -> Result<(Value, Vec<Value>), StudyError> {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let provenance = dir.path().join("provenance");
    let path = dir.path().join("registry");
    let bytes = serde_json::to_vec(rows).unwrap();
    fs::write(&data, &bytes).unwrap();
    fs::write(&provenance, b"synthetic trade archive").unwrap();
    let digest = sha256_hex(b"synthetic trade archive");
    let dataset = serde_json::from_value(json!({
        "id": "synthetic", "content_sha256": sha256_hex(&bytes),
        "provenance_sha256": digest, "coverage_start_ms": 0,
        "coverage_end_ms": 2000
    }))
    .unwrap();
    run(&path, 2000, &digest, study, &dataset, &(data, provenance))?;
    let registry = Registry::open_rw(&path).unwrap();
    let declaration =
        serde_json::from_str(&registry.records(Table::Runs).unwrap()[0].payload_json).unwrap();
    let cells = registry
        .records(Table::RunEvents)
        .unwrap()
        .iter()
        .map(|row| serde_json::from_str::<Value>(&row.payload_json).unwrap())
        .filter(|payload| payload["kind"] == "study_cell_v1")
        .collect();
    Ok((declaration, cells))
}

#[test]
fn a_frozen_volume_threshold_runs_on_volume_bars_and_is_in_both_digests() {
    let study = StudyDeclaration::from_toml(STUDY).unwrap();
    assert_eq!(
        study.activity_bars(),
        Some(&Threshold::Volume { size: "3".into() })
    );
    assert!(
        study
            .canonical_json()
            .contains(r#""activity_bars":{"kind":"volume","size":"3"}"#)
    );
    let restored = StudyDeclaration::from_json(study.canonical_json().as_bytes()).unwrap();
    assert_eq!(restored.sha256(), study.sha256());
    let changed =
        StudyDeclaration::from_toml(&STUDY.replace(r#"size = "3""#, r#"size = "4""#)).unwrap();
    assert_ne!(changed.sha256(), study.sha256());

    let (declaration, cells) = execute(&study, &trades()).unwrap();
    let config = &declaration["cells"][0]["config"];
    assert_eq!(config["study_sha256"], study.sha256());
    assert_eq!(config["threshold"], json!({"kind": "volume", "size": "3"}));
    assert_eq!(cells.len(), 1);
    let cell = &cells[0];
    assert_eq!(cell["outcome"]["status"], "completed");
    assert_eq!(cell["live_execution_eligible"], false);
    let report: Report =
        serde_json::from_value(cell["outcome"]["metrics"]["activity_bars_v1"].clone()).unwrap();
    let shapes: Vec<_> = report
        .bars
        .iter()
        .map(|bar| {
            (
                bar.status,
                bar.min_source_ms,
                bar.max_source_ms,
                bar.trades,
                bar.volume.as_str(),
            )
        })
        .collect();
    assert_eq!(
        shapes,
        [
            (Status::Complete, 1000, 1100, 2, "3"),
            (Status::Complete, 1200, 1300, 2, "11"),
            (Status::Open, 1400, 1400, 1, "1"),
        ]
    );
    assert_eq!(report.bars[1].notional, "1091");

    let (other, _) = execute(&changed, &trades()).unwrap();
    assert_ne!(
        sha256_hex(other.to_string().as_bytes()),
        sha256_hex(declaration.to_string().as_bytes())
    );
}

#[test]
fn rejects_missing_or_invalid_thresholds_and_bad_archives() {
    let plain = StudyDeclaration::from_toml(
        &STUDY.replace("activity_bars = { kind = \"volume\", size = \"3\" }\n", ""),
    )
    .unwrap();
    assert!(plain.activity_bars().is_none());
    assert!(!plain.canonical_json().contains("activity_bars"));
    assert!(matches!(
        execute(&plain, &trades()),
        Err(StudyError::MissingActivityBars)
    ));
    for bad in [r#"size = "0""#, r#"size = "1e3""#, r#"size = "-1""#] {
        assert!(matches!(
            StudyDeclaration::from_toml(&STUDY.replace(r#"size = "3""#, bad)),
            Err(DeclarationError::ActivityBars(_))
        ));
    }
    assert!(
        StudyDeclaration::from_toml(&STUDY.replace(r#"size = "3""#, r#"size = "3", extra = 1"#))
            .is_err()
    );

    let study = StudyDeclaration::from_toml(STUDY).unwrap();
    let mut reversed = trades();
    reversed[1]["received_ms"] = 1000.into();
    let mut outside = trades();
    outside[5]["received_ms"] = 2000.into();
    let mut exponent = trades();
    exponent[0]["price"] = "1e2".into();
    for rows in [reversed, outside, exponent] {
        let (_, cells) = execute(&study, &rows).unwrap();
        assert_eq!(cells[0]["outcome"]["status"], "untestable", "{rows}");
    }
}
