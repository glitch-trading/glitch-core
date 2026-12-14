#![allow(clippy::indexing_slicing)]
use super::migration::derive;
use super::*;

fn seed(db: &Connection, id: &str, source: &str) -> Result<String> {
    let version = save_source(db, source)?;
    db.execute(
        "INSERT INTO strategies VALUES(?1,?1,?2,0,0)",
        params![id, version],
    )?;
    link_version(db, id, &version)?;
    Ok(version)
}

#[test]
fn pre_v2_history_and_stale_edits() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    initialize(&mut db)?;
    let source =
        "trigger()\r\n# orders: hyperliquid mainnet BTC short | polymarket YES 35 eth-up\r\n";
    let hash = seed(&db, "pair", source)?;
    seed(
        &db,
        "placeholder",
        &source.replace("eth-up", "replace-market-slug"),
    )?;
    db.execute_batch("CREATE TABLE pinned(version TEXT REFERENCES strategy_sources(sha256));
 INSERT INTO pinned SELECT version FROM strategies WHERE id='pair';
 CREATE TABLE runner_settings(id INTEGER PRIMARY KEY,profile TEXT);
 INSERT INTO runner_settings VALUES(1,'{\"coin\":\"ETH\",\"exchange\":\"elsewhere\",\"capital\":\"500.25\",\"loss_bps\":150}');")?;
    for _ in 0..2 {
        initialize(&mut db)?;
        let entry = detail(&db, "pair", None, 200, None)?.1;
        assert_eq!(entry["source"], source);
        assert_eq!(entry["versions"], json!([hash]));
        assert_eq!(
            entry["plan_metadata"]["legs"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(entry["plan_metadata"]["readiness"], "requires_binding");
        assert_eq!(
            db.query_row("SELECT version FROM pinned", [], |r| r.get::<_, String>(0))?,
            hash
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM strategy_sources", [], |r| r
                .get::<_, i64>(0))?,
            4
        );
        assert!(list(&db)?.1["runner_review"].is_string());
    }
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../glitch-engine/fixtures/position-plan-v2/corpus.json"
    ))?;
    let plan = &corpus["valid"]["basket"]["plan"];
    for id in ["pair", "placeholder"] {
        assert_eq!(remove(&mut db, id)?.0, 409);
        assert_eq!(edit(&mut db, id, br#"{"source":"x"}"#)?.0, 409);
        assert_eq!(
            edit(
                &mut db,
                id,
                json!({"source":"x","position_plan":plan})
                    .to_string()
                    .as_bytes()
            )?
            .0,
            409
        );
    }
    assert_eq!(
        edit(
            &mut db,
            "pair",
            json!({"source":"x","expected_version":hash})
                .to_string()
                .as_bytes()
        )?
        .0,
        409
    );
    let save = |source: &str| {
        json!({"source":source,"expected_version":hash,"position_plan":plan}).to_string()
    };
    db.execute_batch("CREATE TRIGGER interrupt BEFORE UPDATE ON strategies BEGIN SELECT RAISE(ABORT,'test'); END;")?;
    assert!(edit(&mut db, "pair", save("interrupted").as_bytes()).is_err());
    db.execute_batch("DROP TRIGGER interrupt;")?;
    assert_eq!(edit(&mut db, "pair", save("new").as_bytes())?.0, 200);
    assert_eq!(edit(&mut db, "pair", save("stale").as_bytes())?.0, 409);
    assert_eq!(remove(&mut db, "pair")?.0, 409);
    assert_eq!(
        db.query_row("SELECT count(*) FROM strategy_sources", [], |r| r
            .get::<_, i64>(0))?,
        5
    );
    db.execute("UPDATE runner_settings SET profile='{'", [])?;
    assert!(list(&db)?.1["runner_review"].is_string());
    Ok(())
}

#[test]
fn interrupted_backfill_and_corrupt_rows_are_isolated() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    initialize(&mut db)?;
    let source = "trigger()\n# orders: hyperliquid testnet ETH long";
    seed(&db, "one", source)?;
    seed(&db, "two", source)?;
    seed(&db, "bad", "original")?;
    db.execute_batch(
        "UPDATE strategy_sources SET source='tampered
# orders: hyperliquid mainnet SOL short' WHERE source='original';
 CREATE TRIGGER interrupt BEFORE INSERT ON strategy_position_plans
 WHEN (SELECT count(*) FROM strategy_position_plans)=1 BEGIN SELECT RAISE(ABORT,'test'); END;",
    )?;
    assert!(initialize(&mut db).is_err());
    let count = |db: &Connection| {
        db.query_row("SELECT count(*) FROM strategy_position_plans", [], |r| {
            r.get::<_, i64>(0)
        })
    };
    assert_eq!(count(&db)?, 0);
    db.execute_batch("DROP TRIGGER interrupt;")?;
    for _ in 0..2 {
        initialize(&mut db)?;
        assert_eq!(count(&db)?, 2);
    }
    let entry = detail(&db, "one", None, 200, None)?.1;
    assert_eq!(entry["version"], sha256(source.as_bytes()));
    assert_eq!(
        entry["plan_metadata"]["readiness"],
        "requires_compound_runner"
    );
    assert_eq!(
        entry["position_plan"]["groups"][0]["legs"][0]["entry"],
        "open_long"
    );
    assert_eq!(detail(&db, "bad", None, 200, None)?.0, 409);
    assert_eq!(edit(&mut db, "bad", br#"{"source":"replacement"}"#)?.0, 409);
    assert_eq!(remove(&mut db, "bad")?.0, 409);
    db.execute(
        "UPDATE strategy_position_plans SET plan_sha256='broken' WHERE strategy_id='two'",
        [],
    )?;
    let entries = list(&db)?.1;
    for id in ["bad", "two", "one"] {
        let row = entries["strategies"]
            .as_array()
            .ok_or("strategies")?
            .iter()
            .find(|r| r["id"] == id)
            .ok_or("row")?;
        assert_eq!(
            row["plan_metadata"]["readiness"],
            if id == "one" {
                "requires_compound_runner"
            } else {
                "invalid"
            }
        );
    }
    Ok(())
}

#[test]
fn migration_cases() -> Result<()> {
    let cases: Value = serde_json::from_str(include_str!("legacy.json"))?;
    for case in cases.as_array().ok_or("legacy cases")? {
        let source = case["source"].as_str().ok_or("source")?;
        let derived = derive(source);
        assert_eq!(derived["targets"], case["targets"], "{source}");
        assert_eq!(derived["warning"], case["warning"], "{source}");
        assert_eq!(
            derived["plan"].is_object(),
            case["fixed"] == true,
            "{source}"
        );
    }
    Ok(())
}

#[test]
fn incompatible_optional_settings_do_not_hide_strategies() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    initialize(&mut db)?;
    seed(&db, "visible", "target = 1")?;
    db.execute_batch("CREATE TABLE runner_settings(id INTEGER PRIMARY KEY); INSERT INTO runner_settings VALUES(1);")?;
    for sql in [
        "SELECT 1;",
        "ALTER TABLE runner_settings ADD COLUMN profile BLOB; UPDATE runner_settings SET profile=x'ff';",
    ] {
        db.execute_batch(sql)?;
        let result = list(&db)?.1;
        assert!(result["runner_review"].is_string());
        assert!(
            result["strategies"]
                .as_array()
                .ok_or("list")?
                .iter()
                .any(|row| row["id"] == "visible")
        );
    }
    Ok(())
}

#[test]
fn missing_source_is_listed_as_invalid() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    initialize(&mut db)?;
    let version = seed(&db, "missing", "orphaned")?;
    db.execute_batch("PRAGMA foreign_keys=OFF")?;
    db.execute("DELETE FROM strategy_sources WHERE sha256=?1", [version])?;
    let entries = list(&db)?.1;
    let row = entries["strategies"]
        .as_array()
        .ok_or("list")?
        .iter()
        .find(|row| row["id"] == "missing")
        .ok_or("missing row")?;
    assert_eq!(row["plan_metadata"]["readiness"], "invalid");
    Ok(())
}
