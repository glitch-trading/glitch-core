#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::{fs, path::Path};

use glitch_canon::sha256_hex;
use glitch_lab::viewer::funnel_html;
use glitch_lab::{
    evidence::{Access, Idea, InspectionLedger, Window},
    gate, promotion,
    study::StudyDeclaration,
};
use glitch_store::{ArtifactStore, Registry, Table};
use serde_json::{Value, json};

#[derive(Clone, Copy)]
enum Strategy {
    Null,
    PersistentEdge,
    TimingEdge,
    PersistentTimingEdge,
}

fn archive(n: usize, mut seed: u32, strategy: Strategy) -> Vec<u8> {
    let mut random = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        seed >> 16
    };
    let mut open = 10_000_i32;
    let mut previous = None;
    let mut block_signal = 1;
    let mut rows = Vec::new();
    for index in 0..n {
        let signal = match strategy {
            Strategy::PersistentEdge => 1,
            Strategy::PersistentTimingEdge => {
                if index % 4 == 0 {
                    block_signal = if random() % 2 == 0 { 1 } else { -1 };
                }
                block_signal
            }
            Strategy::TimingEdge => {
                if index % 2 == 0 {
                    1
                } else {
                    -1
                }
            }
            Strategy::Null => {
                if random() % 2 == 0 {
                    1
                } else {
                    -1
                }
            }
        };
        let change = match strategy {
            Strategy::PersistentEdge | Strategy::TimingEdge | Strategy::PersistentTimingEdge => {
                let edge = 10 + (random() % 20) as i32;
                previous.unwrap_or(1) * edge
            }
            Strategy::Null => (random() % 101) as i32 - 50,
        };
        let trade = previous.filter(|_| index + 1 < n).map(
            |side: i32| json!({"side": side, "net_return": format!("{}e-5", side * change - 2)}),
        );
        rows.push(json!({"open": format!("{open}e-5"), "signal": signal,
            "fees": "0.00001", "slippage": "0.00001", "trade": trade}));
        previous = Some(signal);
        open += change;
    }
    serde_json::to_vec(&rows).unwrap()
}

type ReferenceArchive = fn(&[u8], u64) -> Vec<u8>;

fn study(
    id: &str,
    development: &[u8],
    holdout: &[u8],
    margin: &str,
    cutoff: u64,
    diagnostics: &str,
) -> StudyDeclaration {
    StudyDeclaration::from_toml(&study_toml(
        id,
        development,
        holdout,
        margin,
        cutoff,
        diagnostics,
    ))
    .unwrap()
}

fn study_toml(
    id: &str,
    development: &[u8],
    holdout: &[u8],
    margin: &str,
    cutoff: u64,
    diagnostics: &str,
) -> String {
    format!(
        r#"
id = "{id}"
declared_trials = 1
splitter = "label_intervals"
cost_cases = ["archived"]
delays = ["next_open"]
controls = ["shift_one_bar"]
[grid]
candidate = ["{id}"]
[layers]
[validation]
groups = 7
test_groups = 1
initial_train_groups = 1
embargo_ms = 3
max_label_horizon_ms = 3
[thresholds]
signal_shift_bars = "1"
round_trips = "100"
cost_multiplier = "2"
holdout_percent = "30"
holdout_sharpe = "0.5"
walk_forward_windows = "6"
profitable_windows = "5"
t_statistic = "3.0"
deflated_sharpe = "0.95"
[gate]
baseline_ladder = ["always_long", "sma_2_8", "sma_4_16", "momentum_4", "mean_reversion_8", "breakout_8", "random_direction"]
ladder_margin = "{margin}"
author = "test"
proposer_model = "synthetic-proposer"
knowledge_cutoff = {cutoff}
source = "synthetic"
first_open_ms = 1000
bar_ms = 1
bars = 400
development_sha256 = "{}"
holdout_sha256 = "{}"
{diagnostics}
"#,
        sha256_hex(development),
        sha256_hex(holdout)
    )
}

fn run(root: &Path, seed: u32, strategy: Strategy, repeat: bool, corrupt: bool) -> Value {
    run_with_options(root, seed, strategy, repeat, corrupt, ("0", 1038, "", None))
}

fn run_with_options(
    root: &Path,
    seed: u32,
    strategy: Strategy,
    repeat: bool,
    corrupt: bool,
    (margin, cutoff, diagnostics, reference): (&str, u64, &str, Option<ReferenceArchive>),
) -> Value {
    let development = archive(280, seed, strategy);
    let holdout = archive(120, seed + 1, strategy);
    let reference = reference.map(|make| (make(&development, 0), make(&holdout, 280)));
    let diagnostics = match &reference {
        Some((development, holdout)) => format!(
            "{diagnostics}[gate.diagnostics.archive]\nsource = \"synthetic-reference\"\n\
             development_sha256 = \"{}\"\nholdout_sha256 = \"{}\"\n",
            sha256_hex(development),
            sha256_hex(holdout)
        ),
        None => diagnostics.to_owned(),
    };
    let diagnostics = diagnostics.as_str();
    let registry = root.join("registry.sqlite3");
    let artifacts = ArtifactStore::new(root);
    let id = if repeat { "repeat" } else { "first" };
    let study = study(id, &development, &holdout, margin, cutoff, diagnostics);
    let mut registry_writer = Registry::open_rw(&registry).unwrap();
    let idea = Idea {
        id: id.into(),
        run: "synthetic".into(),
        hypothesis: "An edge <persists>".into(),
        rationale: "Signals may be serially correlated".into(),
        failure_mode: "The edge may vanish after costs".into(),
        proposer_model: Some("synthetic-proposer".into()),
        knowledge_cutoff: Some(cutoff),
    };
    let mismatched = Idea {
        knowledge_cutoff: Some(cutoff + 1),
        ..idea.clone()
    };
    assert!(mismatched.write(&study, &mut registry_writer, 0).is_err());
    let missing = Idea {
        proposer_model: None,
        knowledge_cutoff: None,
        ..idea.clone()
    };
    assert!(missing.write(&study, &mut registry_writer, 0).is_err());
    idea.write(&study, &mut registry_writer, 0).unwrap();
    let duplicate = Idea {
        id: "another".into(),
        ..idea
    };
    assert!(duplicate.write(&study, &mut registry_writer, 0).is_err());
    let written = registry_writer.records(Table::LedgerEntries).unwrap();
    drop(registry_writer);
    let window = gate::holdout_window(&study).unwrap();
    let mut inspection = InspectionLedger::open(&registry, "owner").unwrap();
    if !repeat {
        inspection.seal(&window, 1).unwrap();
        inspection.unseal(&window, "owner", 2).unwrap();
    }
    gate::freeze(&study, &artifacts).unwrap();
    let dev = root.join("development.json");
    let held = root.join("holdout.json");
    fs::write(
        &dev,
        if corrupt {
            b"[".as_slice()
        } else {
            development.as_slice()
        },
    )
    .unwrap();
    fs::write(&held, holdout).unwrap();
    let reference_paths = reference.map(|(development, holdout)| {
        let paths = (
            root.join("reference-development.json"),
            root.join("reference-holdout.json"),
        );
        fs::write(&paths.0, development).unwrap();
        fs::write(&paths.1, holdout).unwrap();
        paths
    });
    let reference_paths = reference_paths
        .as_ref()
        .map(|(development, holdout)| (development.as_path(), holdout.as_path()));
    let verdict = gate::run(
        &study,
        &artifacts,
        &registry,
        &dev,
        &held,
        reference_paths,
        3,
    )
    .unwrap();
    let before = inspection.events().unwrap();
    let duplicate = gate::run(
        &study,
        &artifacts,
        &registry,
        &dev,
        &held,
        reference_paths,
        4,
    )
    .unwrap_err();
    assert!(duplicate.to_string().contains("already tested"));
    assert_eq!(inspection.events().unwrap().len(), before.len());
    let records = Registry::open_ro(&registry)
        .unwrap()
        .records(Table::LedgerEntries)
        .unwrap();
    assert_eq!(records.len(), if repeat { 6 } else { 3 });
    assert_eq!(&records[..written.len()], written.as_slice());
    let saved = serde_json::from_str::<Value>(&records.last().unwrap().payload_json).unwrap();
    let expected = json!({"declaration_sha256": study.sha256(),
        "event": {"event": "gated", "verdict": verdict}});
    let canonical = |value: &Value| {
        glitch_canon::Jcs::encode(
            &glitch_canon::Strict::value(value.to_string().as_bytes()).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(canonical(&saved), canonical(&expected));
    verdict
}

#[test]
fn planted_edge_passes_deterministically_and_holdout_is_single_use() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let verdict = run(
        first.path(),
        42,
        Strategy::PersistentTimingEdge,
        false,
        false,
    );
    assert_eq!(verdict["status"], "PASS", "{verdict}");
    assert_eq!(verdict["live_eligible"], false);
    assert_eq!(verdict["n_trials_to_date"], 8);
    let ladder = &verdict["gates"]["beats-ladder"];
    assert_eq!(ladder["status"], "PASS");
    assert_eq!(ladder["value"]["rules"].as_array().unwrap().len(), 7);
    assert_eq!(
        ladder["value"]["rules"][0]["net_by_window"]
            .as_array()
            .unwrap()
            .len(),
        6
    );
    assert_eq!(
        verdict,
        run(
            second.path(),
            42,
            Strategy::PersistentTimingEdge,
            false,
            false
        )
    );
    let reused = run(
        first.path(),
        42,
        Strategy::PersistentTimingEdge,
        true,
        false,
    );
    assert_eq!(reused["status"], "FAIL");
    assert_eq!(reused["n_trials_to_date"], 16);
    assert_eq!(reused["gates"]["unseen_data"]["value"], Value::Null);
}

#[test]
fn random_signal_null_rarely_survives() {
    let passed = (0..64)
        .filter(|seed| {
            let dir = tempfile::tempdir().unwrap();
            run(dir.path(), *seed, Strategy::Null, false, false)["status"] == "PASS"
        })
        .count();
    assert!(passed <= 1, "{passed} null strategies passed");
}

#[test]
fn corrupt_development_fails_without_burning_holdout() {
    let root = tempfile::tempdir().unwrap();
    let result = run(root.path(), 42, Strategy::PersistentEdge, false, true);
    assert_eq!(result["status"], "FAIL");
    assert_eq!(result["n_trials_to_date"], 8);
    assert_eq!(result["gates"]["beats-ladder"]["value"], Value::Null);
    let registry = root.path().join("registry.sqlite3");
    let inspection = InspectionLedger::open(&registry, "owner").unwrap();
    assert_eq!(inspection.events().unwrap().len(), 3);
}

#[test]
fn profitable_next_open_replay_can_fail_the_one_bar_delay() {
    let root = tempfile::tempdir().unwrap();
    let result = run(root.path(), 42, Strategy::TimingEdge, false, false);
    assert_eq!(result["status"], "FAIL");
    assert_eq!(result["gates"]["costs"]["status"], "PASS");
    assert_eq!(result["gates"]["unseen_data"]["status"], "PASS");
    assert_eq!(result["gates"]["look_ahead"]["status"], "FAIL");
    assert_eq!(
        result["gates"]["look_ahead"]["shifted_gates"]["costs"]["status"],
        "FAIL"
    );
}

#[test]
fn hypothesis_funnel_golden() {
    let root = tempfile::tempdir().unwrap();
    run(
        root.path(),
        42,
        Strategy::PersistentTimingEdge,
        false,
        false,
    );
    run(root.path(), 42, Strategy::PersistentEdge, true, false);
    let path = root.path().join("registry.sqlite3");
    let html = funnel_html(&path).unwrap();
    let expected = include_str!("fixtures/hypothesis-funnel.html");
    let content = |page: &str| page.split_once("<p>Paper research").unwrap().1.to_owned();
    assert_eq!(content(&html), content(expected));
    assert!(!html.contains("<aside>"));
}

#[test]
fn tying_the_best_baseline_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let result = run(root.path(), 42, Strategy::PersistentEdge, false, false);
    let ladder = &result["gates"]["beats-ladder"];
    assert_eq!(ladder["status"], "FAIL");
    assert_eq!(ladder["value"]["excess_net"], "0.00000");
    assert_eq!(result["status"], "FAIL");
}

#[test]
fn margin_is_strict_and_ladder_cannot_be_cherry_picked() {
    let root = tempfile::tempdir().unwrap();
    let result = run_with_options(
        root.path(),
        42,
        Strategy::PersistentTimingEdge,
        false,
        false,
        ("0.03261", 1038, "", None),
    );
    let ladder = &result["gates"]["beats-ladder"];
    assert_eq!(ladder["value"]["excess_net"], "0.03261");
    assert_eq!(ladder["status"], "FAIL");

    let study = study("invalid", b"[]", b"[]", "0", 1038, "");
    let json = study.canonical_json().replace(",\"random_direction\"", "");
    let truncated = StudyDeclaration::from_json(json.as_bytes()).unwrap();
    assert_ne!(truncated.sha256(), study.sha256());
    assert!(matches!(
        gate::freeze(&truncated, &ArtifactStore::new(root.path())),
        Err(gate::Error::Declaration)
    ));
}

#[test]
fn holdout_before_cutoff_is_exploratory_even_when_profitable() {
    let root = tempfile::tempdir().unwrap();
    let result = run_with_options(
        root.path(),
        42,
        Strategy::PersistentEdge,
        false,
        false,
        ("0", 1281, "", None),
    );
    assert_eq!(result["status"], "CONTAMINATED");
    assert_eq!(result["gates"]["unseen_data"]["status"], "CONTAMINATED");
    assert!(result["gates"]["unseen_data"]["value"].as_f64().unwrap() >= 0.5);
    assert_eq!(
        result["gates"]["look_ahead"]["shifted_gates"]["unseen_data"]["status"],
        "CONTAMINATED"
    );
    assert_eq!(result["live_eligible"], false);
}

#[test]
fn overlapping_walk_forward_window_blocks_a_clean_holdout_from_passing_overall() {
    let root = tempfile::tempdir().unwrap();
    let result = run_with_options(
        root.path(),
        42,
        Strategy::PersistentEdge,
        false,
        false,
        ("0", 1039, "", None),
    );
    assert_eq!(result["status"], "CONTAMINATED");
    assert_eq!(result["gates"]["unseen_data"]["status"], "PASS");
    let walk = &result["gates"]["walk_forward"];
    assert_eq!(walk["status"], "CONTAMINATED");
    assert_eq!(result["gates"]["beats-ladder"]["status"], "CONTAMINATED");
    assert_eq!(walk["start_ms_by_window"][0], 1038);
    assert_eq!(
        walk["contaminated_by_window"],
        json!([true, false, false, false, false, false])
    );
    let html = funnel_html(&root.path().join("registry.sqlite3")).unwrap();
    assert!(html.contains("first · CONTAMINATED"));
    assert!(html.contains("Walk-forward · CONTAMINATED"));
}

#[test]
fn legacy_journal_records_still_render() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("registry.sqlite3");
    let registry = Registry::open_rw(&path).unwrap();
    registry
        .append(
            Table::LedgerEntries,
            0,
            &json!({
                "declaration_sha256": "a".repeat(64),
                "event": {
                    "event": "idea_written",
                    "idea": {"id": "legacy", "run": "synthetic", "hypothesis": "h",
                        "rationale": "r", "failure_mode": "f"},
                    "inputs": {},
                    "n_trials_to_date": 0
                }
            }),
        )
        .unwrap();
    assert!(
        funnel_html(&path)
            .unwrap()
            .contains("Proposer knowledge cutoff unavailable in legacy journal record.")
    );
}

const DIAGNOSTICS: &str = r#"[gate.diagnostics]
reference = "traded_instrument"
expected_shortfall_level = "0.05"
"#;

#[test]
fn declared_diagnostics_report_exposure_without_changing_gates() {
    let plain = tempfile::tempdir().unwrap();
    let declared = tempfile::tempdir().unwrap();
    let without = run(plain.path(), 42, Strategy::PersistentEdge, false, false);
    let with = run_with_options(
        declared.path(),
        42,
        Strategy::PersistentEdge,
        false,
        false,
        ("0", 1038, DIAGNOSTICS, None),
    );
    assert_eq!(without["diagnostics"]["status"], "UNDECLARED");
    assert_eq!(with["gates"], without["gates"]);
    assert_eq!(with["status"], without["status"]);
    assert_eq!(with["live_eligible"], false);
    assert_ne!(
        with["inputs"]["declaration_sha256"],
        without["inputs"]["declaration_sha256"]
    );

    let report = &with["diagnostics"];
    assert_eq!(report["status"], "REPORTED");
    assert_eq!(report["informational_only"], true);
    assert_eq!(report["reference"], "traded_instrument");
    assert_eq!(report["reference_archive"], Value::Null);
    for sample in ["development", "holdout"] {
        let fit = &report[sample]["regression"];
        assert!((fit["beta"].as_f64().unwrap() - 1.0).abs() < 1e-9, "{fit}");
        assert!(
            (fit["alpha"].as_f64().unwrap() + 0.00002).abs() < 1e-12,
            "{fit}"
        );
        assert_eq!(fit["beta_t"], Value::Null, "exact fit has no t-statistic");
        let tails = &report[sample]["tails"];
        assert_eq!(tails["expected_shortfall_level"], "0.05");
        assert!(tails["max_drawdown"]["depth"].is_string());
    }
    assert_eq!(report["development"]["periods"], 278);
    assert_eq!(report["holdout"]["periods"], 118);
    let windows = report["walk_forward_windows"].as_array().unwrap();
    assert_eq!(windows.len(), 6);
    let depth = |tails: &Value| {
        tails["max_drawdown"]["depth"]
            .as_str()
            .and_then(|depth| glitch_num::Dec::parse(depth).ok())
            .unwrap()
    };
    let development_depth = depth(&report["development"]["tails"]);
    for window in windows {
        let tails = &window["tails"];
        assert_eq!(tails["expected_shortfall_level"], "0.05", "{window}");
        assert_eq!(tails["worst_month"]["net"], window["net"], "{window}");
        assert!(tails["expected_shortfall"].is_string(), "{window}");
        assert!(
            !depth(tails).compare(&development_depth).is_gt(),
            "a window drawdown cannot exceed the full development drawdown: {window}"
        );
    }
    let html = funnel_html(&declared.path().join("registry.sqlite3")).unwrap();
    assert!(!html.contains("<td colspan=\"4\">"), "window tails render");
    assert!(html.contains("Reference traded_instrument · Expected shortfall level 0.05"));
    assert!(html.contains("<th scope=\"row\">Holdout</th>"));
    assert!(html.contains("<th scope=\"row\">Window 6</th>"));
    assert_eq!(
        windows[0]["start_ms"],
        with["gates"]["walk_forward"]["start_ms_by_window"][0]
    );
}

#[test]
fn diagnostics_declaration_is_strict_and_optional_for_archived_studies() {
    let root = tempfile::tempdir().unwrap();
    let archived = study("archived", b"[]", b"[]", "0", 1038, "");
    assert!(!archived.canonical_json().contains("diagnostics"));
    let declared = study("declared", b"[]", b"[]", "0", 1038, DIAGNOSTICS);
    assert!(declared.canonical_json().contains("\"traded_instrument\""));
    gate::freeze(&declared, &ArtifactStore::new(root.path())).unwrap();
    for level in ["0", "1", "-0.05", "1.5", "five"] {
        let invalid = DIAGNOSTICS.replace("\"0.05\"", &format!("\"{level}\""));
        assert!(
            matches!(
                gate::freeze(
                    &study("bad", b"[]", b"[]", "0", 1038, &invalid),
                    &ArtifactStore::new(root.path())
                ),
                Err(gate::Error::Declaration)
            ),
            "{level}"
        );
    }
    for invalid in [
        DIAGNOSTICS.replace("traded_instrument", "btc"),
        format!("{DIAGNOSTICS}extra = true\n"),
        DIAGNOSTICS.replace("expected_shortfall_level = \"0.05\"\n", ""),
    ] {
        let toml = study_toml("bad", b"[]", b"[]", "0", 1038, &invalid);
        assert!(StudyDeclaration::from_toml(&toml).is_err(), "{invalid}");
    }
}

#[test]
fn declared_strategy_digest_is_bound_into_the_verdict_inputs() {
    let plain = tempfile::tempdir().unwrap();
    let declared = tempfile::tempdir().unwrap();
    let strategy = sha256_hex(b"strategy source");
    let without = run(
        plain.path(),
        42,
        Strategy::PersistentTimingEdge,
        false,
        false,
    );
    let with = run_with_options(
        declared.path(),
        42,
        Strategy::PersistentTimingEdge,
        false,
        false,
        (
            "0",
            1038,
            &format!("strategy_sha256 = \"{strategy}\"\n"),
            None,
        ),
    );
    assert_eq!(without["inputs"].get("strategy_sha256"), None);
    assert_eq!(with["inputs"]["strategy_sha256"], strategy.as_str());
    assert_eq!(
        with["inputs_sha256"],
        sha256_hex(with["inputs"].to_string().as_bytes()).as_str()
    );
    assert_eq!(with["gates"], without["gates"]);

    let root = tempfile::tempdir().unwrap();
    for invalid in ["", "ABC", &strategy[1..]] {
        let declaration = format!("strategy_sha256 = \"{invalid}\"\n");
        assert!(matches!(
            gate::freeze(
                &study("bad", b"[]", b"[]", "0", 1038, &declaration),
                &ArtifactStore::new(root.path())
            ),
            Err(gate::Error::Declaration)
        ));
    }
}

#[test]
fn real_gate_verdict_promotes_only_its_declared_strategy() {
    let source = b"def decide(bar):\n    return 1\n";
    let bounds = promotion::Bounds::parse(
        "[operator]\nmax_leverage = \"2\"\nmax_position_notional_usd = \"500\"\nmax_daily_loss_usd = \"50\"\n[venue_max_leverage]\nBTC = \"40\"\n",
    )
    .unwrap();
    let promote = |root: &Path, verdict: &Value, source: &[u8]| {
        let mut registry = Registry::open_rw(&root.join("registry.sqlite3")).unwrap();
        promotion::promote(
            &mut registry,
            10,
            promotion::Request {
                strategy_sha256: promotion::strategy_sha256(source),
                declaration_sha256: verdict["inputs"]["declaration_sha256"]
                    .as_str()
                    .unwrap()
                    .into(),
                instruments: vec!["BTC".into()],
                limits: promotion::Limits {
                    max_leverage: "2".into(),
                    max_position_notional_usd: "500".into(),
                    max_daily_loss_usd: "50".into(),
                },
                approved_by: "owner".into(),
            },
            &bounds,
        )
    };
    let declared = format!(
        "strategy_sha256 = \"{}\"\n",
        promotion::strategy_sha256(source)
    );
    let run_declared = |root: &Path, strategy| {
        run_with_options(
            root,
            42,
            strategy,
            false,
            false,
            ("0", 1038, &declared, None),
        )
    };

    let passed = tempfile::tempdir().unwrap();
    let verdict = run_declared(passed.path(), Strategy::PersistentTimingEdge);
    assert_eq!(verdict["status"], "PASS", "{verdict}");
    assert!(matches!(
        promote(
            passed.path(),
            &verdict,
            b"def decide(bar):\n    return -1\n"
        ),
        Err(promotion::Error::StrategyMismatch { .. })
    ));
    let record = promote(passed.path(), &verdict, source).unwrap();
    let registry = Registry::open_ro(&passed.path().join("registry.sqlite3")).unwrap();
    assert_eq!(promotion::require(&registry, source).unwrap(), record);
    assert_eq!(record.gate_inputs_sha256, verdict["inputs_sha256"]);
    let gates: Vec<_> = verdict["gates"].as_object().unwrap().keys().collect();
    assert_eq!(record.gates_passed.iter().collect::<Vec<_>>(), gates);

    let failed = tempfile::tempdir().unwrap();
    let verdict = run_declared(failed.path(), Strategy::Null);
    assert_eq!(verdict["status"], "FAIL", "{verdict}");
    assert!(matches!(
        promote(failed.path(), &verdict, source),
        Err(promotion::Error::NotPassed(_))
    ));

    let undeclared = tempfile::tempdir().unwrap();
    let verdict = run(
        undeclared.path(),
        42,
        Strategy::PersistentTimingEdge,
        false,
        false,
    );
    assert_eq!(verdict["status"], "PASS", "{verdict}");
    assert!(matches!(
        promote(undeclared.path(), &verdict, source),
        Err(promotion::Error::StrategyMismatch { .. })
    ));
    for root in [passed.path(), failed.path(), undeclared.path()] {
        let registry = Registry::open_ro(&root.join("registry.sqlite3")).unwrap();
        let promotions = registry.records(Table::Artifacts).unwrap().len();
        assert_eq!(promotions, usize::from(root == passed.path()));
    }
}

const ARCHIVE_DIAGNOSTICS: &str = r#"[gate.diagnostics]
reference = "declared_archive"
expected_shortfall_level = "0.05"
"#;

fn scaled_reference(traded: &[u8], first_bar: u64, scale: i64, shift_ms: u64) -> Vec<u8> {
    let rows: Vec<Value> = serde_json::from_slice(traded).unwrap();
    let rows: Vec<Value> = (first_bar..)
        .zip(rows)
        .map(|(bar, row)| {
            let open: i64 = row["open"]
                .as_str()
                .unwrap()
                .strip_suffix("e-5")
                .unwrap()
                .parse()
                .unwrap();
            json!({"open_ms": 1000 + bar + shift_ms, "open": format!("{}e-5", open * scale)})
        })
        .collect();
    serde_json::to_vec(&rows).unwrap()
}

#[test]
fn declared_reference_archive_recovers_known_beta_and_logs_reads() {
    let plain = tempfile::tempdir().unwrap();
    let declared = tempfile::tempdir().unwrap();
    let without = run(plain.path(), 42, Strategy::PersistentEdge, false, false);
    let with = run_with_options(
        declared.path(),
        42,
        Strategy::PersistentEdge,
        false,
        false,
        (
            "0",
            1038,
            ARCHIVE_DIAGNOSTICS,
            Some(|traded, first_bar| scaled_reference(traded, first_bar, 2, 0)),
        ),
    );
    assert_eq!(with["gates"], without["gates"]);
    assert_eq!(with["status"], without["status"]);
    assert_eq!(with["live_eligible"], false);
    let report = &with["diagnostics"];
    assert_eq!(report["reference"], "declared_archive");
    assert_eq!(report["reference_archive"]["source"], "synthetic-reference");
    for sample in ["development", "holdout"] {
        let fit = &report[sample]["regression"];
        assert!((fit["beta"].as_f64().unwrap() - 0.5).abs() < 1e-9, "{fit}");
        assert!(
            (fit["alpha"].as_f64().unwrap() + 0.00002).abs() < 1e-12,
            "{fit}"
        );
    }
    assert!(report["development"]["tails"]["max_drawdown"]["depth"].is_string());
    let inspection =
        InspectionLedger::open(&declared.path().join("registry.sqlite3"), "owner").unwrap();
    let reads: Vec<String> = inspection
        .events()
        .unwrap()
        .iter()
        .map(|event| event.payload_json.clone())
        .filter(|event| event.contains("synthetic-reference"))
        .collect();
    assert_eq!(reads.len(), 2, "{reads:?}");
    assert!(
        reads.iter().all(|event| event.contains("exploratory")),
        "{reads:?}"
    );
    let html = funnel_html(&declared.path().join("registry.sqlite3")).unwrap();
    assert!(html.contains("Reference declared_archive (synthetic-reference)"));
}

#[test]
fn misaligned_reference_archive_is_reported_unavailable() {
    let root = tempfile::tempdir().unwrap();
    let result = run_with_options(
        root.path(),
        42,
        Strategy::PersistentEdge,
        false,
        false,
        (
            "0",
            1038,
            ARCHIVE_DIAGNOSTICS,
            Some(|traded, first_bar| scaled_reference(traded, first_bar, 2, 1)),
        ),
    );
    for sample in ["development", "holdout"] {
        assert_eq!(
            result["diagnostics"][sample]["unavailable_reason"],
            "misaligned_reference_archive"
        );
    }
    assert_eq!(result["diagnostics"]["walk_forward_windows"], Value::Null);
}

#[test]
fn unsealed_reference_holdout_is_denied_without_consuming_it() {
    let root = tempfile::tempdir().unwrap();
    let window = Window::new("synthetic-reference", 1280, 1400).unwrap();
    let mut inspection =
        InspectionLedger::open(&root.path().join("registry.sqlite3"), "owner").unwrap();
    inspection.seal(&window, 0).unwrap();
    inspection.unseal(&window, "owner", 0).unwrap();
    let result = run_with_options(
        root.path(),
        42,
        Strategy::PersistentEdge,
        false,
        false,
        (
            "0",
            1038,
            ARCHIVE_DIAGNOSTICS,
            Some(|traded, first_bar| scaled_reference(traded, first_bar, 2, 0)),
        ),
    );
    let report = &result["diagnostics"];
    assert!(report["development"]["regression"]["beta"].is_number());
    assert_eq!(
        report["holdout"]["unavailable_reason"],
        "reference_access_denied"
    );
    assert_eq!(inspection.read(&window, 5).unwrap(), Access::Holdout);
}

#[test]
fn reference_archive_declaration_and_paths_must_match() {
    let root = tempfile::tempdir().unwrap();
    let digest = "0".repeat(64);
    let table = |source: &str, digest: &str| {
        format!(
            "[gate.diagnostics.archive]\nsource = \"{source}\"\ndevelopment_sha256 = \"{digest}\"\nholdout_sha256 = \"{digest}\"\n"
        )
    };
    let declared = format!(
        "{ARCHIVE_DIAGNOSTICS}{}",
        table("synthetic-reference", &digest)
    );
    let valid = study("declared", b"[]", b"[]", "0", 1038, &declared);
    assert!(valid.canonical_json().contains("synthetic-reference"));
    gate::freeze(&valid, &ArtifactStore::new(root.path())).unwrap();
    for invalid in [
        ARCHIVE_DIAGNOSTICS.to_owned(),
        format!("{DIAGNOSTICS}{}", table("synthetic-reference", &digest)),
        format!("{ARCHIVE_DIAGNOSTICS}{}", table("synthetic", &digest)),
        format!("{ARCHIVE_DIAGNOSTICS}{}", table(" padded", &digest)),
        format!(
            "{ARCHIVE_DIAGNOSTICS}{}",
            table("synthetic-reference", "ABC")
        ),
    ] {
        assert!(
            matches!(
                gate::freeze(
                    &study("bad", b"[]", b"[]", "0", 1038, &invalid),
                    &ArtifactStore::new(root.path())
                ),
                Err(gate::Error::Declaration)
            ),
            "{invalid}"
        );
    }
    let extra = format!("{declared}extra = true\n");
    assert!(
        StudyDeclaration::from_toml(&study_toml("bad", b"[]", b"[]", "0", 1038, &extra)).is_err()
    );

    let registry = root.path().join("registry.sqlite3");
    let artifacts = ArtifactStore::new(root.path());
    let path = root.path().join("unused.json");
    let plain = study("plain", b"[]", b"[]", "0", 1038, DIAGNOSTICS);
    gate::freeze(&plain, &artifacts).unwrap();
    for (study, paths) in [
        (&valid, None),
        (&plain, Some((path.as_path(), path.as_path()))),
    ] {
        assert!(matches!(
            gate::run(study, &artifacts, &registry, &path, &path, paths, 3),
            Err(gate::Error::Declaration)
        ));
    }
    assert!(
        !registry.exists(),
        "a rejected run must not reserve a trial"
    );
}

#[test]
fn returns_units_make_reference_beta_scale_free() {
    let returns = format!("{ARCHIVE_DIAGNOSTICS}regression_units = \"returns\"\n");
    let fits = |scaled: ReferenceArchive, diagnostics: &str| {
        let root = tempfile::tempdir().unwrap();
        let result = run_with_options(
            root.path(),
            42,
            Strategy::PersistentEdge,
            false,
            false,
            ("0", 1038, diagnostics, Some(scaled)),
        );
        let html = funnel_html(&root.path().join("registry.sqlite3")).unwrap();
        (result, html)
    };
    let double: ReferenceArchive = |traded, first_bar| scaled_reference(traded, first_bar, 2, 0);
    let triple: ReferenceArchive = |traded, first_bar| scaled_reference(traded, first_bar, 3, 0);
    let (prices, _) = fits(triple, ARCHIVE_DIAGNOSTICS);
    let (doubled, html) = fits(double, &returns);
    let (tripled, _) = fits(triple, &returns);
    assert_eq!(prices["diagnostics"]["regression_units"], "price_moves");
    assert_eq!(doubled["diagnostics"]["regression_units"], "returns");
    assert_eq!(doubled["gates"], prices["gates"]);
    assert_eq!(doubled["status"], prices["status"]);
    assert_eq!(doubled["live_eligible"], false);
    assert!(html.contains("Expected shortfall level 0.05 · Regression units returns"));
    for sample in ["development", "holdout"] {
        let price_beta = prices["diagnostics"][sample]["regression"]["beta"]
            .as_f64()
            .unwrap();
        assert!((price_beta - 1.0 / 3.0).abs() < 1e-9, "{price_beta}");
        let fit = &doubled["diagnostics"][sample]["regression"];
        let other = &tripled["diagnostics"][sample]["regression"];
        for key in ["beta", "alpha", "beta_t", "alpha_t"] {
            let (left, right) = (fit[key].as_f64().unwrap(), other[key].as_f64().unwrap());
            assert!(
                (left - right).abs() <= 1e-9 * left.abs(),
                "{key}: {fit} {other}"
            );
        }
        assert!((fit["beta"].as_f64().unwrap() - 1.0).abs() < 0.05, "{fit}");
        assert!(
            fit["alpha"].as_f64().unwrap() < 0.0,
            "costs make alpha negative: {fit}"
        );
    }
    let windows = doubled["diagnostics"]["walk_forward_windows"]
        .as_array()
        .unwrap();
    assert_eq!(windows.len(), 6);
    assert!(
        windows
            .iter()
            .all(|window| window["regression"]["beta"].is_number())
    );
}

#[test]
fn regression_units_are_strict_and_absent_from_archived_declarations() {
    let root = tempfile::tempdir().unwrap();
    let plain = study("plain", b"[]", b"[]", "0", 1038, DIAGNOSTICS);
    assert!(!plain.canonical_json().contains("regression_units"));
    let returns = format!("{DIAGNOSTICS}regression_units = \"returns\"\n");
    let declared = study("returns", b"[]", b"[]", "0", 1038, &returns);
    assert!(
        declared
            .canonical_json()
            .contains("\"regression_units\":\"returns\"")
    );
    gate::freeze(&declared, &ArtifactStore::new(root.path())).unwrap();
    for units in ["percent", "Returns", ""] {
        let invalid = format!("{DIAGNOSTICS}regression_units = \"{units}\"\n");
        let toml = study_toml("bad", b"[]", b"[]", "0", 1038, &invalid);
        assert!(StudyDeclaration::from_toml(&toml).is_err(), "{units}");
    }
}
