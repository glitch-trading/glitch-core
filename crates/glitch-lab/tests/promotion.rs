#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use glitch_canon::sha256_hex;
use glitch_lab::{
    promotion::{self, Bounds, Error, Limits, Request, Status},
    registry_command,
};
use glitch_store::{Registry, Table};
use serde_json::{Value, json};

const STUDY: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const SOURCE: &[u8] = b"def decide(bar):\n    return 1 if bar.close > bar.open else 0\n";
const OTHER: &[u8] = b"def decide(bar):\n    return -1\n";

fn inputs(strategy: &[u8]) -> Value {
    json!({
        "declaration_sha256": STUDY,
        "development_sha256": "2".repeat(64),
        "holdout_sha256": "3".repeat(64),
        "strategy_sha256": promotion::strategy_sha256(strategy),
    })
}

fn inputs_sha256(inputs: &Value) -> String {
    sha256_hex(inputs.to_string().as_bytes())
}

fn gated(registry: &Registry, study: &str, status: &str) {
    gated_with(registry, study, status, inputs(SOURCE));
}

fn gated_with(registry: &Registry, study: &str, status: &str, inputs: Value) {
    let verdict = json!({
        "status": status,
        "inputs_sha256": inputs_sha256(&inputs),
        "inputs": inputs,
        "gates": {
            "holdout_sharpe": {"status": status},
            "look_ahead": {"status": status},
        },
    });
    registry
        .append(
            Table::LedgerEntries,
            1,
            &json!({"declaration_sha256": study, "event": {"event": "gated", "verdict": verdict}}),
        )
        .unwrap();
}

const LIMITS: &str = r#"
[operator]
max_leverage = "10"
max_position_notional_usd = "1000"
max_daily_loss_usd = "100"

[venue_max_leverage]
BTC = "40"
ETH = "25"
SOL = "2"
"#;

fn bounds() -> Bounds {
    Bounds::parse(LIMITS).unwrap()
}

fn request(source: &[u8]) -> Request {
    Request {
        strategy_sha256: promotion::strategy_sha256(source),
        declaration_sha256: STUDY.into(),
        instruments: vec!["BTC".into(), "ETH".into()],
        limits: Limits {
            max_leverage: "2".into(),
            max_position_notional_usd: "500".into(),
            max_daily_loss_usd: "50".into(),
        },
        approved_by: "owner".into(),
    }
}

#[test]
fn unpromoted_strategy_cannot_start_and_the_error_names_the_missing_record() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "PASS");

    let error = promotion::require(&registry, SOURCE).unwrap_err();
    let digest = promotion::strategy_sha256(SOURCE);
    assert!(matches!(&error, Error::Missing(missing) if *missing == digest));
    let message = error.to_string();
    assert!(message.contains("no live promotion record") && message.contains(&digest));
    assert!(!promotion::live_eligible(&registry, &digest).unwrap());
}

#[test]
fn promotion_binds_the_exact_source_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "PASS");
    let record = promotion::promote(&mut registry, 10, request(SOURCE), &bounds()).unwrap();

    assert_eq!(promotion::require(&registry, SOURCE).unwrap(), record);
    assert_eq!(record.gates_passed, ["holdout_sharpe", "look_ahead"]);
    assert_eq!(record.gate_inputs_sha256, inputs_sha256(&inputs(SOURCE)));
    assert_eq!(
        (record.approved_by.as_str(), record.approved_at_ms),
        ("owner", 10)
    );

    let mut edited = SOURCE.to_vec();
    edited[SOURCE.len() - 2] = b'1';
    assert!(matches!(
        promotion::require(&registry, &edited),
        Err(Error::Missing(digest)) if digest == promotion::strategy_sha256(&edited)
    ));
}

#[test]
fn promotion_requires_a_stored_passing_gate_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    assert!(matches!(
        promotion::promote(&mut registry, 10, request(SOURCE), &bounds()),
        Err(Error::NotPassed(_))
    ));
    gated(&registry, STUDY, "FAIL");
    assert!(matches!(
        promotion::promote(&mut registry, 10, request(SOURCE), &bounds()),
        Err(Error::NotPassed(_))
    ));
    assert!(registry.records(Table::Artifacts).unwrap().is_empty());
}

#[test]
fn promotion_rejects_missing_limits_and_conflicting_records() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "PASS");
    for change in [
        |r: &mut Request| r.instruments.clear(),
        |r: &mut Request| r.instruments.push("BTC".into()),
        |r: &mut Request| r.limits.max_leverage = "0".into(),
        |r: &mut Request| r.limits.max_leverage = "x".into(),
        |r: &mut Request| r.limits.max_daily_loss_usd = "-5".into(),
        |r: &mut Request| r.limits.max_position_notional_usd = "NaN".into(),
        |r: &mut Request| r.approved_by = " ".into(),
    ] {
        let mut invalid = request(SOURCE);
        change(&mut invalid);
        assert!(matches!(
            promotion::promote(&mut registry, 10, invalid, &bounds()),
            Err(Error::Invalid(_))
        ));
    }
    assert!(registry.records(Table::Artifacts).unwrap().is_empty());

    promotion::promote(&mut registry, 10, request(SOURCE), &bounds()).unwrap();
    let mut wider = request(SOURCE);
    wider.limits.max_leverage = "5".into();
    assert!(matches!(
        promotion::promote(&mut registry, 11, wider, &bounds()),
        Err(Error::AlreadyPromoted(_))
    ));
    assert_eq!(registry.records(Table::Artifacts).unwrap().len(), 1);
}

#[test]
fn eligibility_command_reports_the_promotion() {
    let dir = tempfile::tempdir().unwrap();
    let registry_path = dir.path().join("registry.sqlite3");
    let strategy = dir.path().join("strategy.py");
    std::fs::write(&strategy, SOURCE).unwrap();
    let args = [
        strategy.to_str().unwrap().to_owned(),
        "--home".into(),
        dir.path().to_str().unwrap().to_owned(),
    ];
    let eligibility = || -> Value {
        let output = registry_command::dispatch("eligibility", &args)
            .unwrap()
            .unwrap();
        serde_json::from_str(&output).unwrap()
    };

    let mut registry = Registry::open_rw(&registry_path).unwrap();
    gated(&registry, STUDY, "PASS");
    drop(registry);
    assert_eq!(eligibility()["live_eligible"], false);
    assert_eq!(eligibility()["promotion"], Value::Null);

    registry = Registry::open_rw(&registry_path).unwrap();
    promotion::promote(&mut registry, 10, request(SOURCE), &bounds()).unwrap();
    drop(registry);
    let report = eligibility();
    assert_eq!(report["live_eligible"], true);
    assert_eq!(
        report["strategy_sha256"],
        promotion::strategy_sha256(SOURCE)
    );
    assert_eq!(report["promotion"]["instruments"], json!(["BTC", "ETH"]));
    assert_eq!(report["promotion"]["limits"]["max_leverage"], "2");
}

#[test]
fn record_without_a_passing_verdict_is_not_eligible() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "FAIL");
    let digest = promotion::strategy_sha256(SOURCE);
    let forged = json!({
        "identity": format!("live_promotion:{digest}"), "kind": "live_promotion",
        "strategy_sha256": digest, "declaration_sha256": STUDY, "gate_inputs_sha256": inputs_sha256(&inputs(SOURCE)),
        "gates_passed": ["holdout_sharpe", "look_ahead"], "instruments": ["BTC"],
        "limits": {"max_leverage": "2", "max_position_notional_usd": "500", "max_daily_loss_usd": "50"},
        "approved_by": "owner", "approved_at_ms": 10,
    });
    registry.append(Table::Artifacts, 10, &forged).unwrap();
    assert!(matches!(
        promotion::require(&registry, SOURCE),
        Err(Error::NotPassed(_))
    ));
}

#[test]
fn passing_study_cannot_promote_a_different_strategy() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "PASS");

    let error = promotion::promote(&mut registry, 10, request(OTHER), &bounds()).unwrap_err();
    assert!(matches!(
        &error,
        Error::StrategyMismatch { declaration, strategy }
            if declaration == STUDY && *strategy == promotion::strategy_sha256(OTHER)
    ));
    assert!(registry.records(Table::Artifacts).unwrap().is_empty());
    assert!(matches!(
        promotion::require(&registry, OTHER),
        Err(Error::Missing(_))
    ));
}

#[test]
fn verdict_without_a_strategy_digest_cannot_promote() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    let mut legacy = inputs(SOURCE);
    legacy.as_object_mut().unwrap().remove("strategy_sha256");
    gated_with(&registry, STUDY, "PASS", legacy);
    assert!(matches!(
        promotion::promote(&mut registry, 10, request(SOURCE), &bounds()),
        Err(Error::StrategyMismatch { .. })
    ));
    assert!(registry.records(Table::Artifacts).unwrap().is_empty());
}

#[test]
fn verdict_inputs_must_match_their_digest() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    let verdict = json!({
        "status": "PASS",
        "inputs_sha256": inputs_sha256(&inputs(SOURCE)),
        "inputs": inputs(OTHER),
        "gates": {"holdout_sharpe": {"status": "PASS"}},
    });
    registry
        .append(
            Table::LedgerEntries,
            1,
            &json!({"declaration_sha256": STUDY, "event": {"event": "gated", "verdict": verdict}}),
        )
        .unwrap();
    for source in [SOURCE, OTHER] {
        assert!(matches!(
            promotion::promote(&mut registry, 10, request(source), &bounds()),
            Err(Error::Invalid(_))
        ));
    }
}

fn store(registry: &Registry, digest: &str, kind: &str) {
    let record = json!({
        "identity": format!("live_promotion:{digest}"), "kind": kind,
        "strategy_sha256": digest, "declaration_sha256": STUDY,
        "gate_inputs_sha256": inputs_sha256(&inputs(SOURCE)),
        "gates_passed": ["holdout_sharpe", "look_ahead"], "instruments": ["BTC"],
        "limits": {"max_leverage": "2", "max_position_notional_usd": "500", "max_daily_loss_usd": "50"},
        "approved_by": "owner", "approved_at_ms": 10,
    });
    registry.append(Table::Artifacts, 10, &record).unwrap();
}

#[test]
fn stored_record_for_a_different_strategy_is_refused_on_read() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "PASS");
    let digest = promotion::strategy_sha256(OTHER);
    store(&registry, &digest, "live_promotion");
    assert!(matches!(
        promotion::require(&registry, OTHER),
        Err(Error::StrategyMismatch { .. })
    ));
    assert!(promotion::live_eligible(&registry, &digest).is_err());
}

#[test]
fn stored_record_of_another_kind_is_refused_on_read() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "PASS");
    let digest = promotion::strategy_sha256(SOURCE);
    store(&registry, &digest, "live_promotion_draft");
    assert!(matches!(
        promotion::require(&registry, SOURCE),
        Err(Error::Invalid(_))
    ));
    assert!(promotion::live_eligible(&registry, &digest).is_err());
}

const STUDY_TOML: &str = r#"
id = "promoted-study"
declared_trials = 1
splitter = "label_intervals"
cost_cases = ["archived"]
delays = ["next_open"]
controls = ["shift_one_bar"]
[grid]
candidate = ["promoted-study"]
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
"#;

fn lab(home: &std::path::Path, command: &str, target: &str) -> Result<Value, String> {
    let args = [
        target.into(),
        "--home".into(),
        home.to_str().unwrap().into(),
        "--json".into(),
    ];
    let output = registry_command::dispatch(command, &args)
        .unwrap()
        .map_err(|e| e.to_string())?;
    Ok(serde_json::from_str(&output).unwrap())
}

fn declared_study(status: &str) -> (tempfile::TempDir, Registry, String) {
    let dir = tempfile::tempdir().unwrap();
    let declaration = dir.path().join("study.toml");
    std::fs::write(&declaration, STUDY_TOML).unwrap();
    let home = dir.path().to_str().unwrap().to_owned();
    registry_command::dispatch("init", &["--home".into(), home])
        .unwrap()
        .unwrap();
    let registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    let declared = lab(dir.path(), "declare", declaration.to_str().unwrap()).unwrap();
    assert_eq!(declared["live_eligible"], false);
    assert_eq!(declared["promotion"], Value::Null);
    let study = declared["declaration_sha256"].as_str().unwrap().to_owned();
    let mut verdict_inputs = inputs(SOURCE);
    verdict_inputs["declaration_sha256"] = study.as_str().into();
    gated_with(&registry, &study, status, verdict_inputs);
    (dir, registry, study)
}

#[test]
fn study_reports_derive_live_eligibility_from_the_promotion_record() {
    let (dir, mut registry, _) = declared_study("PASS");
    let declaration = dir.path().join("study.toml");
    let reports = || {
        [
            lab(dir.path(), "declare", declaration.to_str().unwrap()),
            lab(dir.path(), "plan", "promoted-study"),
            lab(dir.path(), "ledger", "promoted-study"),
        ]
        .map(Result::unwrap)
    };
    for report in reports() {
        assert_eq!(report["live_eligible"], false);
    }

    gated(&registry, STUDY, "PASS");
    promotion::promote(&mut registry, 10, request(SOURCE), &bounds()).unwrap();
    for report in reports() {
        assert_eq!(report["live_eligible"], false);
        assert_eq!(report["promotion"], Value::Null);
    }

    let (dir, mut registry, study) = declared_study("PASS");
    let record = promotion::promote(
        &mut registry,
        10,
        Request {
            declaration_sha256: study,
            ..request(SOURCE)
        },
        &bounds(),
    )
    .unwrap();
    let reports =
        ["plan", "ledger"].map(|command| lab(dir.path(), command, "promoted-study").unwrap());
    for report in reports {
        assert_eq!(report["live_eligible"], true);
        assert_eq!(report["promotion"], serde_json::to_value(&record).unwrap());
    }
}

#[test]
fn revoked_record_fails_require_with_the_revocation_id_until_superseded() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "PASS");
    let digest = promotion::strategy_sha256(SOURCE);
    assert!(matches!(
        promotion::revoke(&mut registry, 11, &digest, "owner".into(), "typo".into()),
        Err(Error::Missing(missing)) if missing == digest
    ));
    let mut typo = request(SOURCE);
    typo.limits.max_leverage = "10".into();
    promotion::promote(&mut registry, 10, typo, &bounds()).unwrap();

    let revocation = promotion::revoke(
        &mut registry,
        11,
        &digest,
        "owner".into(),
        "leverage typo".into(),
    )
    .unwrap();
    assert_eq!(
        revocation.identity,
        format!("revoked:live_promotion:{digest}")
    );
    let error = promotion::require(&registry, SOURCE).unwrap_err();
    assert!(matches!(
        &error,
        Error::Revoked { strategy, revocation: id } if *strategy == digest && *id == revocation.identity
    ));
    assert!(error.to_string().contains(&revocation.identity));
    assert!(!promotion::live_eligible(&registry, &digest).unwrap());
    assert!(matches!(
        promotion::revoke(&mut registry, 12, &digest, "owner".into(), "again".into()),
        Err(Error::Revoked { .. })
    ));
    for (by, reason) in [(" ", "reason"), ("owner", "")] {
        let path = dir.path().join(format!("other-{}.sqlite3", by.len()));
        let mut fresh = Registry::open_rw(&path).unwrap();
        gated(&fresh, STUDY, "PASS");
        promotion::promote(&mut fresh, 10, request(SOURCE), &bounds()).unwrap();
        assert!(matches!(
            promotion::revoke(&mut fresh, 11, &digest, by.into(), reason.into()),
            Err(Error::Invalid(_))
        ));
    }

    let corrected = promotion::promote(&mut registry, 12, request(SOURCE), &bounds()).unwrap();
    assert_eq!(corrected.identity, format!("live_promotion:{digest}:1"));
    assert_eq!(promotion::require(&registry, SOURCE).unwrap(), corrected);
    assert_eq!(corrected.limits.max_leverage, "2");
    assert_eq!(registry.records(Table::Artifacts).unwrap().len(), 3);
}

#[test]
fn malformed_revocation_row_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "PASS");
    promotion::promote(&mut registry, 10, request(SOURCE), &bounds()).unwrap();
    let digest = promotion::strategy_sha256(SOURCE);
    registry
        .append(
            Table::Artifacts,
            11,
            &json!({"identity": format!("revoked:live_promotion:{digest}"), "kind": "other"}),
        )
        .unwrap();
    assert!(promotion::require(&registry, SOURCE).is_err());
    assert!(promotion::live_eligible(&registry, &digest).is_err());
}

fn require_with_revocation(change: impl FnOnce(&mut Value)) -> Error {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "PASS");
    promotion::promote(&mut registry, 10, request(SOURCE), &bounds()).unwrap();
    let digest = promotion::strategy_sha256(SOURCE);
    let mut revocation = json!({
        "identity": format!("revoked:live_promotion:{digest}"), "kind": "live_promotion_revocation",
        "strategy_sha256": digest, "reason": "typo", "revoked_by": "owner", "revoked_at_ms": 11,
    });
    change(&mut revocation);
    registry.append(Table::Artifacts, 11, &revocation).unwrap();
    assert!(promotion::live_eligible(&registry, &digest).is_err());
    promotion::require(&registry, SOURCE).unwrap_err()
}

#[test]
fn revocation_naming_a_different_strategy_fails_closed() {
    let error = require_with_revocation(|revocation| {
        revocation["strategy_sha256"] = promotion::strategy_sha256(OTHER).into();
    });
    assert!(matches!(
        error,
        Error::Invalid("revocation names a different strategy")
    ));
}

#[test]
fn revocation_with_a_different_kind_fails_closed() {
    let error = require_with_revocation(|revocation| revocation["kind"] = "live_promotion".into());
    assert!(matches!(
        error,
        Error::Invalid("expected a revocation with a reason, revoker and time")
    ));
}

#[test]
fn promotion_above_venue_or_operator_bounds_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "PASS");

    let mut above_venue = request(SOURCE);
    above_venue.instruments.push("SOL".into());
    above_venue.limits.max_leverage = "2.5".into();
    let error = promotion::promote(&mut registry, 10, above_venue, &bounds()).unwrap_err();
    assert!(matches!(
        &error,
        Error::AboveBound { limit: "max_leverage", value, bound, maximum }
            if value == "2.5" && bound == "SOL venue" && maximum == "2"
    ));

    let mut twenty = request(SOURCE);
    twenty.limits.max_leverage = "20".into();
    assert!(matches!(
        promotion::promote(&mut registry, 10, twenty, &bounds()),
        Err(Error::AboveBound { limit: "max_leverage", bound, .. }) if bound == "operator"
    ));
    let mut notional = request(SOURCE);
    notional.limits.max_position_notional_usd = "1000.01".into();
    assert!(matches!(
        promotion::promote(&mut registry, 10, notional, &bounds()),
        Err(Error::AboveBound {
            limit: "max_position_notional_usd",
            ..
        })
    ));
    let mut loss = request(SOURCE);
    loss.limits.max_daily_loss_usd = "101".into();
    assert!(matches!(
        promotion::promote(&mut registry, 10, loss, &bounds()),
        Err(Error::AboveBound {
            limit: "max_daily_loss_usd",
            ..
        })
    ));
    let mut unknown = request(SOURCE);
    unknown.instruments.push("DOGE".into());
    assert!(matches!(
        promotion::promote(&mut registry, 10, unknown, &bounds()),
        Err(Error::UnknownInstrument(name)) if name == "DOGE"
    ));
    assert!(registry.records(Table::Artifacts).unwrap().is_empty());

    let mut at_bound = request(SOURCE);
    at_bound.instruments = vec!["SOL".into()];
    at_bound.limits = Limits {
        max_leverage: "2".into(),
        max_position_notional_usd: "1000".into(),
        max_daily_loss_usd: "100".into(),
    };
    promotion::promote(&mut registry, 10, at_bound, &bounds()).unwrap();
}

#[test]
fn limits_file_rejects_unknown_fields_and_invalid_bounds() {
    for text in [
        LIMITS.replace("SOL = \"2\"", "SOL = 2"),
        LIMITS.replace("SOL = \"2\"", "SOL = 2.5"),
        LIMITS.replace("SOL = \"2\"", "SOL = \"two\""),
        LIMITS.replace("max_leverage = \"10\"", "max_leverage = \"-1\""),
        LIMITS.replace("[venue_max_leverage]", "extra = 1\n[venue_max_leverage]"),
        LIMITS.replace("max_daily_loss_usd = \"100\"\n", ""),
    ] {
        assert!(Bounds::parse(&text).is_err(), "{text}");
    }
}

#[test]
fn limits_file_rejects_a_zero_venue_maximum() {
    let text = LIMITS.replace("SOL = \"2\"", "SOL = \"0\"");
    assert!(matches!(
        Bounds::parse(&text),
        Err(Error::Invalid(
            "venue maximum leverage must be a positive decimal"
        ))
    ));
}

#[test]
fn limits_file_rejects_a_negative_venue_maximum() {
    let text = LIMITS.replace("SOL = \"2\"", "SOL = \"-12.5\"");
    assert!(matches!(
        Bounds::parse(&text),
        Err(Error::Invalid(
            "venue maximum leverage must be a positive decimal"
        ))
    ));
}

#[test]
fn fractional_venue_maximum_round_trips_and_bounds_a_promotion() {
    let text = LIMITS
        .replace("ETH = \"25\"", "ETH = \"12.5\"")
        .replace("max_leverage = \"10\"", "max_leverage = \"20\"");
    let bounds = Bounds::parse(&text).unwrap();
    assert_eq!(bounds.venue_max_leverage["ETH"], "12.5");
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "PASS");

    let mut above = request(SOURCE);
    above.limits.max_leverage = "12.51".into();
    let error = promotion::promote(&mut registry, 10, above, &bounds).unwrap_err();
    assert!(matches!(
        &error,
        Error::AboveBound { limit: "max_leverage", value, bound, maximum }
            if value == "12.51" && bound == "ETH venue" && maximum == "12.5"
    ));
    assert!(registry.records(Table::Artifacts).unwrap().is_empty());

    let mut at_bound = request(SOURCE);
    at_bound.limits.max_leverage = "12.5".into();
    let promotion = promotion::promote(&mut registry, 10, at_bound, &bounds).unwrap();
    assert_eq!(promotion.limits.max_leverage, "12.5");
}

#[test]
fn study_report_fails_closed_on_a_record_without_a_passing_verdict() {
    let (dir, registry, study) = declared_study("FAIL");
    let digest = promotion::strategy_sha256(SOURCE);
    let forged = json!({
        "identity": format!("live_promotion:{digest}"), "kind": "live_promotion",
        "strategy_sha256": digest, "declaration_sha256": study, "gate_inputs_sha256": "4".repeat(64),
        "gates_passed": ["holdout_sharpe", "look_ahead"], "instruments": ["BTC"],
        "limits": {"max_leverage": "2", "max_position_notional_usd": "500", "max_daily_loss_usd": "50"},
        "approved_by": "owner", "approved_at_ms": 10,
    });
    registry.append(Table::Artifacts, 10, &forged).unwrap();
    for command in ["plan", "ledger"] {
        let error = lab(dir.path(), command, "promoted-study").unwrap_err();
        assert!(error.contains("no stored PASS gate verdict"), "{error}");
    }
}

#[test]
fn revoke_and_promote_commands_use_the_limits_file() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_str().unwrap().to_owned();
    let strategy = dir.path().join("strategy.py");
    std::fs::write(&strategy, SOURCE).unwrap();
    let strategy = strategy.to_str().unwrap().to_owned();
    let run = |command: &str, extra: &[&str]| {
        let mut args = vec![strategy.clone(), "--home".into(), home.clone()];
        args.extend(extra.iter().map(|arg| (*arg).to_owned()));
        registry_command::dispatch(command, &args).unwrap()
    };
    let registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    gated(&registry, STUDY, "PASS");
    drop(registry);

    assert!(run("revoke", &["--reason", "typo"]).is_err());
    let mut registry = Registry::open_rw(&dir.path().join("registry.sqlite3")).unwrap();
    promotion::promote(&mut registry, 10, request(SOURCE), &bounds()).unwrap();
    drop(registry);
    let report: Value = serde_json::from_str(
        &run(
            "revoke",
            &["--reason", "leverage typo", "--revoked-by", "owner"],
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(report["status"], "revoked");

    let eligibility: Value = serde_json::from_str(&run("eligibility", &[]).unwrap()).unwrap();
    assert_eq!(eligibility["live_eligible"], false);
    assert_eq!(eligibility["promotion"], Value::Null);
    assert_eq!(eligibility["revocation"]["reason"], "leverage typo");
    let registry = Registry::open_ro(&dir.path().join("registry.sqlite3")).unwrap();
    assert!(matches!(
        promotion::status(&registry, &promotion::strategy_sha256(SOURCE)).unwrap(),
        Status::Revoked(_)
    ));

    let error = run(
        "promote",
        &[
            "--study",
            "x",
            "--instrument",
            "BTC",
            "--max-leverage",
            "2",
            "--max-position-notional-usd",
            "500",
            "--max-daily-loss-usd",
            "50",
            "--approved-by",
            "owner",
        ],
    )
    .unwrap_err();
    assert!(error.to_string().starts_with("Usage:"), "{error}");
}

#[test]
fn revoked_promotion_makes_the_study_report_not_eligible() {
    let (dir, mut registry, study) = declared_study("PASS");
    let record = promotion::promote(
        &mut registry,
        10,
        Request {
            declaration_sha256: study.clone(),
            ..request(SOURCE)
        },
        &bounds(),
    )
    .unwrap();
    assert_eq!(
        promotion::for_declaration(&registry, &study).unwrap(),
        Some(record)
    );
    promotion::revoke(
        &mut registry,
        11,
        &promotion::strategy_sha256(SOURCE),
        "owner".into(),
        "leverage typo".into(),
    )
    .unwrap();

    assert_eq!(promotion::for_declaration(&registry, &study).unwrap(), None);
    for command in ["plan", "ledger"] {
        let report = lab(dir.path(), command, "promoted-study").unwrap();
        assert_eq!(report["live_eligible"], false);
        assert_eq!(report["promotion"], Value::Null);
    }
}
