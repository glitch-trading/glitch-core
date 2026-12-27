#![allow(clippy::indexing_slicing, clippy::unwrap_used)]

use std::{fs, process::Command};

use glitch_canon::sha256_hex;
use glitch_lab::{
    compare::leaderboard::{Leaderboard, LeaderboardError},
    evidence::{TrialLedger, TrialOutcome},
    promotion::{self, Bounds, Limits, Request},
    study::StudyDeclaration,
};
use glitch_store::{ArtifactStore, Registry, Table};
use serde_json::{Value, json};

const STUDY: &str = r#"
id = "test"
declared_trials = 8
inherited_trials = 24
splitter = "chronological"
cost_cases = ["base"]
delays = ["next open"]
controls = ["cash"]
[thresholds]
drawdown = "0.05"
[grid]
market = ["BTC", "ETH"]
signal = ["a", "b"]
sizing = ["one", "two"]
[layers.probability]
primary = "reference"
challengers = []
guards = []
"#;

fn scores(study: &StudyDeclaration) -> Value {
    json!({
        "declaration_sha256": study.sha256(),
        "metric": "net score",
        "scores": study.cells().iter().take(2).enumerate().map(|(i, cell)| {
            json!({"cell": cell, "value": (["-0.1", "0.2"][i]), "interval": null})
        }).collect::<Vec<_>>(),
    })
}

#[test]
fn incomplete_leaderboard_keeps_trial_accounting_in_every_rendering() {
    let study = StudyDeclaration::from_toml(STUDY).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("registry.sqlite3");
    let artifacts = ArtifactStore::new(dir.path());
    let mut writer = TrialLedger::open(&path, &artifacts, &study).unwrap();
    for (cell, outcome) in study.cells().iter().zip([
        TrialOutcome::Rejected,
        TrialOutcome::Passed,
        TrialOutcome::Failed,
        TrialOutcome::Unavailable,
        TrialOutcome::Untestable,
    ]) {
        writer.record(cell, outcome, 1).unwrap();
    }
    let input = scores(&study).to_string();
    let board = Leaderboard::read(&study, &path, input.as_bytes()).unwrap();
    let declared = serde_json::to_value(&board).unwrap();
    assert_eq!(declared["rows"][0]["cell"], json!(study.cells()[0]));
    assert_eq!(declared["rows"][0]["rank"], Value::Null);
    assert_eq!(declared["rows"].as_array().unwrap().len(), 8);
    assert_eq!(
        declared["counts"],
        json!({
            "n_declared": 8, "n_total": 32, "n_completed": 2, "n_failed": 1,
            "n_unavailable": 1, "n_untestable": 1, "n_pending": 3
        })
    );

    assert!(matches!(
        board.ablation("sizing"),
        Err(LeaderboardError::Incomplete(3))
    ));
    let ranked = board.sort_metric().unwrap().top(1);
    let declaration = dir.path().join("study.toml");
    let score_file = dir.path().join("scores.json");
    fs::write(&declaration, STUDY).unwrap();
    fs::write(&score_file, input).unwrap();
    let cli = |options: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_glitch-lab"))
            .arg("leaderboard")
            .args([&declaration, &path, &score_file])
            .args(options)
            .output()
            .unwrap()
    };
    let rejected = cli(&["--top", "1"]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("--top requires --sort metric"));
    let text = cli(&["--sort", "metric", "--top", "1"]);
    assert!(text.status.success());
    assert_eq!(String::from_utf8(text.stdout).unwrap(), ranked.markdown());

    let output = serde_json::to_value(&ranked).unwrap();
    assert_eq!(output["rows"][0]["cell"], json!(study.cells()[1]));
    assert_eq!(output["rows"][0]["rank"], 1);
    assert_eq!(output["rows"].as_array().unwrap().len(), 1);
    assert_eq!(output["live_eligible"], false);
    let json_cli = cli(&["--sort", "metric", "--top", "1", "--format", "json"]);
    assert!(json_cli.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&json_cli.stdout).unwrap(),
        output
    );
    let html_cli = cli(&["--sort", "metric", "--top", "1", "--format", "html"]);
    assert!(html_cli.status.success());
    assert_eq!(String::from_utf8(html_cli.stdout).unwrap(), ranked.html());
    let banner = "best of N=32; adjusted: unadjusted (N=32)";
    let summary = "INCOMPLETE · pending: 3 · declared: 8 · total: 32 · completed: 2 · failed: 1 · unavailable: 1 · untestable: 1";
    assert_eq!(output["banner"], banner);
    assert_eq!(output["summary"], summary);
    assert_eq!(ranked.markdown().lines().nth(2), Some(summary));
    assert_eq!(ranked.markdown().lines().nth(4), Some(banner));
    assert!(
        ranked
            .html()
            .contains(&format!("<p>{summary}</p><p>{banner}</p>"))
    );

    let mut unknown = scores(&study);
    unknown["scores"][0]["unexpected"] = json!(true);
    assert!(matches!(
        Leaderboard::read(&study, &path, unknown.to_string().as_bytes()),
        Err(LeaderboardError::Json(_))
    ));
    let mut interval = scores(&study);
    interval["scores"][0]["interval"] = json!({"low":"0","high":"1"});
    assert!(matches!(
        Leaderboard::read(&study, &path, interval.to_string().as_bytes()),
        Err(LeaderboardError::InvalidInterval)
    ));

    let mut invalid = scores(&study);
    invalid["scores"][1]["cell"] = json!(study.cells()[2]);
    assert!(matches!(
        Leaderboard::read(&study, &path, invalid.to_string().as_bytes()),
        Err(LeaderboardError::InvalidScoreCell)
    ));
}

#[test]
fn unknown_inherited_count_blocks_ranking_and_top() {
    let study = StudyDeclaration::from_toml(&STUDY.replace("inherited_trials = 24", "")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("registry.sqlite3");
    let artifacts = ArtifactStore::new(dir.path());
    TrialLedger::open(&path, &artifacts, &study).unwrap();
    let input = json!({"declaration_sha256": study.sha256(), "metric":"score", "scores":[]});
    let board = Leaderboard::read(&study, &path, input.to_string().as_bytes()).unwrap();
    assert!(matches!(
        board.sort_metric(),
        Err(LeaderboardError::UnknownTotal)
    ));
}

#[test]
fn complete_grid_only_pairs_cells_that_differ_on_the_requested_axis() {
    let study = StudyDeclaration::from_toml(STUDY).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("registry.sqlite3");
    let artifacts = ArtifactStore::new(dir.path());
    let mut writer = TrialLedger::open(&path, &artifacts, &study).unwrap();
    let mut values = Vec::new();
    for (i, cell) in study.cells().iter().enumerate() {
        writer.record(cell, TrialOutcome::Rejected, 1).unwrap();
        values.push(json!({"cell":cell, "value":i.to_string(), "interval":null}));
    }
    let input = json!({"declaration_sha256": study.sha256(), "metric":"score", "scores":values});
    let board = Leaderboard::read(&study, &path, input.to_string().as_bytes()).unwrap();
    let deltas = board.ablation("sizing").unwrap();
    assert_eq!(deltas.len(), 4);
    for delta in deltas {
        assert_eq!(delta.from["market"], delta.to["market"]);
        assert_eq!(delta.from["signal"], delta.to["signal"]);
        assert_eq!(delta.from["sizing"], "one");
        assert_eq!(delta.to["sizing"], "two");
        assert_eq!(delta.difference, "1");
    }
}

const SOURCE: &[u8] = b"def decide(bar):\n    return 1\n";

fn gated(path: &std::path::Path, study: &StudyDeclaration, status: &str) {
    let inputs = json!({
        "declaration_sha256": study.sha256(),
        "strategy_sha256": promotion::strategy_sha256(SOURCE),
    });
    let verdict = json!({
        "status": status,
        "inputs_sha256": sha256_hex(inputs.to_string().as_bytes()),
        "inputs": inputs,
        "gates": {"holdout_sharpe": {"status": status}},
    });
    Registry::open_rw(path)
        .unwrap()
        .append(
            Table::LedgerEntries,
            1,
            &json!({"declaration_sha256": study.sha256(), "event": {"event": "gated", "verdict": verdict}}),
        )
        .unwrap();
}

fn request(study: &StudyDeclaration, approved_by: &str) -> Request {
    Request {
        strategy_sha256: promotion::strategy_sha256(SOURCE),
        declaration_sha256: study.sha256().into(),
        instruments: vec!["BTC".into()],
        limits: Limits {
            max_leverage: "2".into(),
            max_position_notional_usd: "500".into(),
            max_daily_loss_usd: "50".into(),
        },
        approved_by: approved_by.into(),
    }
}

fn bounds() -> Bounds {
    Bounds::parse(
        "[operator]\nmax_leverage = \"10\"\nmax_position_notional_usd = \"1000\"\nmax_daily_loss_usd = \"100\"\n\n[venue_max_leverage]\nBTC = \"40\"\n",
    )
    .unwrap()
}

#[test]
fn leaderboard_derives_live_eligibility_from_the_promotion_record() {
    let study = StudyDeclaration::from_toml(STUDY).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("registry.sqlite3");
    TrialLedger::open(&path, &ArtifactStore::new(dir.path()), &study).unwrap();
    let input = json!({"declaration_sha256": study.sha256(), "metric": "score", "scores": []});
    let read = || Leaderboard::read(&study, &path, input.to_string().as_bytes());

    gated(&path, &study, "PASS");
    let board = read().unwrap();
    let unpromoted = serde_json::to_value(&board).unwrap();
    assert_eq!(unpromoted["live_eligible"], false);
    assert_eq!(unpromoted["promotion"], Value::Null);
    assert!(board.markdown().contains(" · Live eligible: false\n"));
    assert!(board.html().contains(" · Live eligible: false</p>"));

    let mut registry = Registry::open_rw(&path).unwrap();
    let record =
        promotion::promote(&mut registry, 10, request(&study, "<owner>"), &bounds()).unwrap();
    drop(registry);
    let board = read().unwrap();
    let promoted = serde_json::to_value(&board).unwrap();
    assert_eq!(promoted["live_eligible"], true);
    assert_eq!(
        promoted["promotion"],
        serde_json::to_value(&record).unwrap()
    );
    let digest = promotion::strategy_sha256(SOURCE);
    let line = format!(
        "Live eligible: true · strategy SHA-256 {digest} · instruments BTC · max leverage 2 · \
         max position notional 500 USD · max daily loss 50 USD · approved by &lt;owner&gt; at 10 (UTC Unix ms)"
    );
    assert!(board.html().contains(&format!("{line}</p>")));
    assert!(board.markdown().contains(&format!(
        "{}\n",
        line.replace("&lt;", "&#60;").replace("&gt;", "&#62;")
    )));
    assert!(!board.html().contains("Live eligible: false"));

    let mut registry = Registry::open_rw(&path).unwrap();
    promotion::revoke(&mut registry, 11, &digest, "owner".into(), "limits".into()).unwrap();
    drop(registry);
    let revoked = serde_json::to_value(read().unwrap()).unwrap();
    assert_eq!(revoked["live_eligible"], false);
    assert_eq!(revoked["promotion"], Value::Null);
}

#[test]
fn leaderboard_fails_closed_on_a_record_without_a_passing_verdict() {
    let study = StudyDeclaration::from_toml(STUDY).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("registry.sqlite3");
    TrialLedger::open(&path, &ArtifactStore::new(dir.path()), &study).unwrap();
    gated(&path, &study, "FAIL");
    let digest = promotion::strategy_sha256(SOURCE);
    let forged = json!({
        "identity": format!("live_promotion:{digest}"), "kind": "live_promotion",
        "strategy_sha256": digest, "declaration_sha256": study.sha256(),
        "gate_inputs_sha256": "0".repeat(64), "gates_passed": ["holdout_sharpe"],
        "instruments": ["BTC"],
        "limits": {"max_leverage": "2", "max_position_notional_usd": "500", "max_daily_loss_usd": "50"},
        "approved_by": "owner", "approved_at_ms": 10,
    });
    Registry::open_rw(&path)
        .unwrap()
        .append(Table::Artifacts, 10, &forged)
        .unwrap();
    let input = json!({"declaration_sha256": study.sha256(), "metric": "score", "scores": []});
    let error = Leaderboard::read(&study, &path, input.to_string().as_bytes())
        .err()
        .unwrap();
    assert!(matches!(error, LeaderboardError::Promotion(_)));
    assert!(error.to_string().contains("no stored PASS gate verdict"));
}
