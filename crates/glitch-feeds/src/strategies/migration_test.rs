#![allow(clippy::indexing_slicing)]
use super::migration::derive;
use super::*;
use serde_json::Value;

#[test]
fn pre_v2_history_and_stale_edits() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    initialize(&mut db)?;
    db.execute_batch("DROP TABLE strategy_plans; CREATE TABLE pinned(version TEXT REFERENCES strategy_sources(sha256));")?;
    let source =
        "trigger()\r\n# orders: hyperliquid mainnet BTC short | polymarket YES 35 eth-up\r\n";
    let hash = sha256(source.as_bytes());
    db.execute(
        "INSERT INTO strategy_sources VALUES(?1,?2)",
        params![hash, source],
    )?;
    db.execute(
        "INSERT INTO strategies VALUES('pair','Pair',?1,0,0)",
        [&hash],
    )?;
    db.execute("INSERT INTO pinned VALUES(?1)", [&hash])?;
    link_version(&db, "pair", &hash)?;
    db.execute_batch("CREATE TABLE runner_settings(id INTEGER PRIMARY KEY,profile TEXT);
 INSERT INTO runner_settings VALUES(1,'{\"coin\":\"ETH\",\"exchange\":\"elsewhere\",\"capital\":\"500.25\",\"loss_bps\":150}');")?;
    for _ in 0..2 {
        initialize(&mut db)?;
        let entry = detail(&db, "pair", 200)?.1;
        assert_eq!(entry["source"], source);
        assert_eq!(entry["versions"], json!([hash]));
        assert_eq!(entry["position"]["legs"].as_array().map(Vec::len), Some(2));
        assert_eq!(entry["position"]["ready"], false);
        assert_eq!(
            db.query_row("SELECT version FROM pinned", [], |r| r.get::<_, String>(0))?,
            hash
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM strategy_sources", [], |r| r
                .get::<_, i64>(0))?,
            3
        );
        assert!(list(&db)?.1["runner_review"].is_string());
    }
    assert_eq!(edit(&mut db, "pair", br#"{"source":"x"}"#)?.0, 409);
    for edit_body in [
        json!({"source":"x","expected_version":hash}),
        json!({"source":"x","expected_version":hash,"format_version":3}),
    ] {
        assert_eq!(
            edit(&mut db, "pair", edit_body.to_string().as_bytes())?.0,
            409
        );
    }
    let save = |source: &str| {
        json!({"source":source,"expected_version":hash,"format_version":2}).to_string()
    };
    db.execute_batch("CREATE TRIGGER interrupt BEFORE UPDATE ON strategies BEGIN SELECT RAISE(ABORT,'test'); END;")?;
    assert!(edit(&mut db, "pair", save("interrupted").as_bytes()).is_err());
    db.execute_batch("DROP TRIGGER interrupt;")?;
    assert_eq!(edit(&mut db, "pair", save("new").as_bytes())?.0, 200);
    assert_eq!(edit(&mut db, "pair", save("stale").as_bytes())?.0, 409);
    assert_eq!(
        db.query_row("SELECT count(*) FROM strategy_sources", [], |r| r
            .get::<_, i64>(0))?,
        4
    );
    db.execute(
        "UPDATE strategy_sources SET source='tampered' WHERE sha256=?1",
        [sha256(b"new")],
    )?;
    assert_eq!(detail(&db, "pair", 200)?.0, 409);
    db.execute(
        "UPDATE strategy_sources SET source='new' WHERE sha256=?1",
        [sha256(b"new")],
    )?;
    db.execute(
        "UPDATE strategy_plans SET digest='broken' WHERE source_hash=?1",
        [sha256(b"new")],
    )?;
    assert!(detail(&db, "pair", 200).is_err());
    Ok(())
}
#[test]
fn migration_cases() -> Result<()> {
    let cases: Value = serde_json::from_str(include_str!("legacy.json"))?;
    for case in cases.as_array().ok_or("legacy cases")? {
        let source = case["source"].as_str().ok_or("source")?;
        let derived = derive(source)?;
        assert_eq!(derived["ready"], case["ready"], "{source}");
        assert_eq!(derived["targets"], case["targets"], "{source}");
        assert_eq!(derived["warning"], case["warning"], "{source}");
    }
    Ok(())
}

#[test]
fn follow_pins_a_distinct_plan_for_each_nonzero_target() -> Result<()> {
    use glitch_engine::position_plan::PositionPlanV2;
    let result = derive("trigger()\n# orders: hyperliquid mainnet BTC follow")?;
    for (target, entry) in [("-1", "open_short"), ("1", "open_long")] {
        let wire = &result["plans"][target];
        let plan = PositionPlanV2::from_json(&serde_json::to_vec(wire)?)?;
        assert_eq!(wire["groups"][0]["legs"][0]["entry"], entry);
        assert_eq!(result["plan_hashes"][target], plan.executable_hash()?);
    }
    assert!(result["plans"].get("0").is_none());
    Ok(())
}
