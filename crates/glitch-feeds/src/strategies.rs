use glitch_engine::position_plan::{PlanError, PositionPlanV2};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

use crate::{
    Result, backtests,
    coverage::valid_id,
    http::{Api, Response, error},
};

mod migration;
#[cfg(test)]
mod migration_test;

pub(crate) const SOURCE_HASH_MISMATCH: &str = "source: SHA-256 does not match version";

const MAX_SOURCE_BYTES: usize = 8 * 1024;
const MAX_STRATEGIES: i64 = 128;
const MAX_VERSIONS: i64 = 64;
const INVALID_PLAN: &str = "position_plan: stored plan failed validation or digest verification";

pub fn initialize(db: &mut Connection) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS strategy_sources (
            sha256 TEXT PRIMARY KEY NOT NULL,
            source TEXT NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS strategies (
            id TEXT PRIMARY KEY NOT NULL,
            name TEXT NOT NULL,
            version TEXT NOT NULL REFERENCES strategy_sources(sha256),
            read_only INTEGER NOT NULL,
            deleted INTEGER NOT NULL DEFAULT 0
         ) STRICT;
         CREATE TABLE IF NOT EXISTS strategy_versions (
            strategy_id TEXT NOT NULL REFERENCES strategies(id),
            sha256 TEXT NOT NULL REFERENCES strategy_sources(sha256),
            PRIMARY KEY (strategy_id, sha256)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS strategy_position_plans (
            strategy_id TEXT NOT NULL,
            source_sha256 TEXT NOT NULL,
            canonical_json TEXT NOT NULL,
            plan_sha256 TEXT NOT NULL,
            PRIMARY KEY (strategy_id, source_sha256),
            FOREIGN KEY (strategy_id, source_sha256) REFERENCES strategy_versions(strategy_id, sha256)
         ) STRICT;",
    )?;
    for (id, name, source) in [
        (
            "breakout",
            "Breakout",
            include_str!("strategies/breakout.strategy"),
        ),
        (
            "funding",
            "Funding",
            include_str!("strategies/funding.strategy"),
        ),
    ] {
        let version = save_source(&tx, source)?;
        tx.execute(
            "INSERT INTO strategies (id, name, version, read_only) VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(id) DO UPDATE SET version=excluded.version WHERE read_only=1",
            params![id, name, version],
        )?;
        link_version(&tx, id, &version)?;
    }
    migration::initialize(&tx)?;
    tx.commit()?;
    Ok(())
}

pub fn sha256(bytes: &[u8]) -> String {
    glitch_canon::sha256_hex(bytes)
}

pub fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn save_source(db: &Connection, source: &str) -> Result<String> {
    let version = sha256(source.as_bytes());
    db.execute(
        "INSERT INTO strategy_sources VALUES (?1, ?2) ON CONFLICT DO NOTHING",
        params![version, source],
    )?;
    Ok(version)
}

fn link_version(db: &Connection, id: &str, version: &str) -> Result<()> {
    db.execute(
        "INSERT INTO strategy_versions VALUES (?1, ?2) ON CONFLICT DO NOTHING",
        params![id, version],
    )?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: String,
    source: String,
    position_plan: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    source: String,
    expected_version: Option<String>,
    position_plan: Option<Box<RawValue>>,
}

#[derive(PartialEq, Eq)]
struct StoredPlan {
    canonical_json: String,
    sha256: String,
}

impl StoredPlan {
    fn decode(raw: Option<&RawValue>) -> std::result::Result<Option<Self>, PlanError> {
        raw.map(|raw| {
            let canonical_json =
                PositionPlanV2::from_json(raw.get().as_bytes())?.to_canonical_json()?;
            let sha256 = sha256(canonical_json.as_bytes());
            Ok(Self {
                canonical_json,
                sha256,
            })
        })
        .transpose()
    }

    fn save(&self, db: &Connection, id: &str, version: &str) -> Result<()> {
        db.execute(
            "INSERT INTO strategy_position_plans VALUES (?1, ?2, ?3, ?4)",
            params![id, version, self.canonical_json, self.sha256],
        )?;
        Ok(())
    }

    fn verified(&self) -> std::result::Result<(PositionPlanV2, &str), &'static str> {
        if sha256(self.canonical_json.as_bytes()) != self.sha256 {
            return Err(INVALID_PLAN);
        }
        let plan =
            PositionPlanV2::from_json(self.canonical_json.as_bytes()).map_err(|_| INVALID_PLAN)?;
        Ok((plan, &self.sha256))
    }
}

fn stored_plan(db: &Connection, id: &str, version: &str) -> Result<Option<StoredPlan>> {
    Ok(db
        .query_row(
            "SELECT canonical_json, plan_sha256 FROM strategy_position_plans
         WHERE strategy_id=?1 AND source_sha256=?2",
            params![id, version],
            |row| {
                Ok(StoredPlan {
                    canonical_json: row.get(0)?,
                    sha256: row.get(1)?,
                })
            },
        )
        .optional()?)
}

fn plan_metadata(source: &str, verified: Option<&(PositionPlanV2, &str)>) -> Value {
    let Some((plan, digest)) = verified else {
        if migration::declared(source) {
            let legacy = migration::derive(source);
            return json!({"format_version":1,"readiness":"requires_binding","legs":legacy.get("legs"),
                "targets":legacy.get("targets"),"warnings":[legacy.get("warning").and_then(Value::as_str).unwrap_or("orders.binding")]});
        }
        return json!({
            "format_version": 1, "readiness": "requires_binding", "legs": [],
            "warnings": ["An explicit market binding is required for a position plan."]
        });
    };
    let legs: Vec<_> = plan
        .groups()
        .iter()
        .flat_map(|group| {
            group.legs.iter().map(|leg| {
                json!({
                    "group_key": group.key, "key": leg.key, "instrument": leg.instrument.id,
                    "entry": leg.entry, "allocation_bps": leg.allocation_bps,
                })
            })
        })
        .collect();
    json!({
        "format_version": 2, "readiness": "requires_compound_runner", "legs": legs,
        "sha256": digest,
        "warnings": ["This revision requires a compound position runner."]
    })
}

pub(crate) use migration::declared as has_legacy_directive;

pub(crate) fn has_position_plan(db: &Connection, id: &str, version: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM strategy_position_plans WHERE strategy_id=?1 AND source_sha256=?2)",
        params![id, version],
        |row| row.get(0),
    )?)
}

fn valid_source(source: &str) -> bool {
    source.len() <= MAX_SOURCE_BYTES && !source.trim().is_empty() && !source.contains('\0')
}

pub fn route(api: &Api, method: &str, path: &str, query: &str, body: &[u8]) -> Result<Response> {
    if matches!(method, "GET" | "DELETE") && !body.is_empty() {
        return Ok(error(400, "unexpected body"));
    }
    if path == "/api/backtests/archives" && method == "GET" && query.is_empty() {
        return backtests::catalog(api);
    }
    if path == "/api/backtests" || path.starts_with("/api/backtests/") {
        return backtests::route(&api.queue, method, path, query, body);
    }
    if !query.is_empty() {
        return Ok(error(400, "unexpected query"));
    }
    if path == "/api/strategies/ideas" {
        return crate::research_notes::ideas(&api.queue, method, None, body);
    }
    if let Some(tail) = path.strip_prefix("/api/strategies/ideas/")
        && let Some(id) = backtests::positive_id(tail)
    {
        return crate::research_notes::ideas(&api.queue, method, Some(id), body);
    }
    if path == "/api/strategies" {
        return match method {
            "GET" => {
                let db = api.queue.db()?;
                list(&db)
            }
            "POST" => create(api, body),
            _ => Ok(error(405, "method not allowed")),
        };
    }
    let Some(tail) = path.strip_prefix("/api/strategies/") else {
        return Ok(error(404, "unknown route"));
    };
    if let Some(id) = tail.strip_suffix("/backtests").filter(|id| valid_id(id)) {
        return if method == "POST" {
            backtests::enqueue(&api.queue, id, body, api)
        } else {
            Ok(error(405, "method not allowed"))
        };
    }
    if let Some((id, kind @ ("runs" | "evidence"))) = tail.split_once('/')
        && valid_id(id)
    {
        if method != "GET" {
            return Ok(error(405, "method not allowed"));
        }
        let db = api.queue.db()?;
        let known: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM strategies WHERE id=?1)",
            [id],
            |row| row.get(0),
        )?;
        if !known {
            return Ok(error(404, "unknown strategy"));
        }
        let evidence = api.queue.evidence()?;
        return Ok((
            200,
            glitch_lab::evidence::dashboard::strategy_evidence(&evidence, id, kind == "evidence")?,
        ));
    }
    if let Some((id, version)) = tail.split_once("/versions/").filter(|(id, _)| valid_id(id)) {
        if method != "GET" {
            return Ok(error(405, "method not allowed"));
        }
        if !valid_sha256(version) {
            return Ok(error(400, "version: expected a lowercase SHA-256 digest"));
        }
        let db = api.queue.db()?;
        return detail(&db, id, Some(version), 200, None);
    }
    if !valid_id(tail) {
        return Ok(error(404, "unknown strategy"));
    }
    let mut db = api.queue.db()?;
    match method {
        "GET" => detail(&db, tail, None, 200, Some(api)),
        "PUT" => edit(&mut db, tail, body),
        "DELETE" => remove(&mut db, tail),
        _ => Ok(error(405, "method not allowed")),
    }
}

fn list(db: &Connection) -> Result<Response> {
    let mut stmt = db.prepare(
        "SELECT id, name, version, read_only, source FROM strategies LEFT JOIN strategy_sources ON sha256=version WHERE deleted=0 ORDER BY read_only DESC, name, id",
    )?;
    let mut rows = stmt.query([])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let version: String = row.get(2)?;
        let stored = stored_plan(db, &id, &version)?;
        let source: Option<String> = row.get(4)?;
        let metadata = match (
            source,
            stored.as_ref().map(StoredPlan::verified).transpose(),
        ) {
            (Some(source), Ok(verified)) if sha256(source.as_bytes()) == version => {
                plan_metadata(&source, verified.as_ref())
            }
            (_, Ok(_)) => {
                json!({"readiness":"invalid","warnings":[SOURCE_HASH_MISMATCH],"legs":[]})
            }
            (_, Err(message)) => json!({
                "readiness": "invalid", "warnings": [message], "legs": [],
            }),
        };
        entries.push(json!({
            "id": id, "name": row.get::<_, String>(1)?, "version": version,
            "read_only": row.get::<_, bool>(3)?, "plan_metadata": metadata,
        }));
    }
    Ok((
        200,
        json!({"strategies": entries,"runner_review":migration::runner_review(db)?}),
    ))
}

fn detail(
    db: &Connection,
    id: &str,
    version: Option<&str>,
    code: u16,
    preview_api: Option<&Api>,
) -> Result<Response> {
    let entry = db
        .query_row(
            "SELECT s.name, v.sha256, s.read_only, src.source FROM strategies s
         JOIN strategy_versions v ON v.strategy_id=s.id AND v.sha256=coalesce(?2, s.version)
         JOIN strategy_sources src ON src.sha256=v.sha256 WHERE s.id=?1 AND s.deleted=0",
            params![id, version],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((name, version, read_only, source)) = entry else {
        return Ok(error(404, "unknown strategy"));
    };
    if sha256(source.as_bytes()) != version {
        return Ok(error(409, SOURCE_HASH_MISMATCH));
    }
    let stored = stored_plan(db, id, &version)?;
    let verified = match stored.as_ref().map(StoredPlan::verified).transpose() {
        Ok(verified) => verified,
        Err(message) => return Ok(error(409, message)),
    };
    let metadata = plan_metadata(&source, verified.as_ref());
    let catalog_preview = match (preview_api, verified.as_ref()) {
        (Some(api), Some((plan, _))) => Some(crate::markets::instruments::plan_preview(
            api.markets.as_ref(),
            plan,
        )?),
        _ => None,
    };
    let position_plan = stored
        .map(|stored| serde_json::from_str::<Value>(&stored.canonical_json))
        .transpose()?;
    let mut stmt = db
        .prepare("SELECT sha256 FROM strategy_versions WHERE strategy_id=?1 ORDER BY rowid DESC")?;
    let versions = stmt
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut entry = json!({
        "id": id, "name": name, "version": version, "read_only": read_only,
        "source": source, "versions": versions,
        "plan_metadata": metadata, "position_plan": position_plan,
    });
    if let Some(preview) = catalog_preview {
        drop(
            entry
                .as_object_mut()
                .ok_or("expected strategy detail object")?
                .insert("catalog_preview".into(), preview),
        );
    }
    Ok((code, entry))
}

fn create(api: &Api, body: &[u8]) -> Result<Response> {
    let Ok(input) = serde_json::from_slice::<Create>(body) else {
        return Ok(error(400, "expected name and source"));
    };
    let name = input.name.trim();
    if name.is_empty()
        || name.len() > 80
        || name.chars().any(char::is_control)
        || !valid_source(&input.source)
    {
        return Ok(error(400, "invalid strategy name or source"));
    }
    let plan = match StoredPlan::decode(input.position_plan.as_deref()) {
        Ok(plan) => plan,
        Err(reason) => return Ok(error(400, &format!("position_plan: {reason}"))),
    };
    let mut db = api.queue.db()?;
    let tx = db.transaction()?;
    let count: i64 = tx.query_row(
        "SELECT count(*) FROM strategies WHERE read_only=0",
        [],
        |row| row.get(0),
    )?;
    if count >= MAX_STRATEGIES {
        return Ok(error(409, "strategy storage capacity reached"));
    }
    let id: String = tx.query_row(
        "SELECT 'strategy-' || lower(hex(randomblob(12)))",
        [],
        |row| row.get(0),
    )?;
    let version = save_source(&tx, &input.source)?;
    tx.execute(
        "INSERT INTO strategies (id, name, version, read_only) VALUES (?1, ?2, ?3, 0)",
        params![id, name, version],
    )?;
    link_version(&tx, &id, &version)?;
    if let Some(plan) = plan.or(migration::fixed(&input.source)?) {
        plan.save(&tx, &id, &version)?;
    }
    let result = detail(&tx, &id, None, 201, None)?;
    if result.0 == 201 {
        tx.commit()?;
    }
    Ok(result)
}

fn editable(db: &Connection, id: &str) -> Result<Option<Response>> {
    let read_only: Option<bool> = db
        .query_row(
            "SELECT read_only FROM strategies WHERE id=?1 AND deleted=0",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match read_only {
        None => Some(error(404, "unknown strategy")),
        Some(true) => Some(error(409, "starter strategies are read-only")),
        Some(false) => None,
    })
}

fn edit(db: &mut Connection, id: &str, body: &[u8]) -> Result<Response> {
    let Ok(input) = serde_json::from_slice::<Edit>(body) else {
        return Ok(error(
            400,
            "expected source and optional expected_version and position_plan",
        ));
    };
    if !valid_source(&input.source) {
        return Ok(error(400, "invalid strategy source"));
    }
    if input
        .expected_version
        .as_deref()
        .is_some_and(|version| !valid_sha256(version))
    {
        return Ok(error(
            400,
            "expected_version: expected a lowercase SHA-256 digest",
        ));
    }
    let plan = match StoredPlan::decode(input.position_plan.as_deref()) {
        Ok(plan) => plan,
        Err(reason) => return Ok(error(400, &format!("position_plan: {reason}"))),
    };
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(response) = editable(&tx, id)? {
        return Ok(response);
    }
    let current: String =
        tx.query_row("SELECT version FROM strategies WHERE id=?1", [id], |row| {
            row.get(0)
        })?;
    if input
        .expected_version
        .as_ref()
        .is_some_and(|expected| expected != &current)
    {
        return Ok(error(
            409,
            "expected_version: strategy changed, reload before saving",
        ));
    }
    let original: String = tx.query_row(
        "SELECT source FROM strategy_sources WHERE sha256=?1",
        [&current],
        |row| row.get(0),
    )?;
    if sha256(original.as_bytes()) != current {
        return Ok(error(409, SOURCE_HASH_MISMATCH));
    }
    if plan.is_none() && (has_position_plan(&tx, id, &current)? || migration::paired(&original)) {
        return Ok(error(
            409,
            "position_plan: required when editing a planned revision",
        ));
    }
    if plan.is_some() && input.expected_version.is_none() {
        return Ok(error(
            409,
            "expected_version: required when saving a position plan",
        ));
    }
    let version = sha256(input.source.as_bytes());
    let plan = plan.or(migration::fixed(&input.source)?);
    let (full, already_linked): (bool, bool) = tx.query_row(
        "SELECT count(*)>=?3, count(CASE WHEN sha256=?2 THEN 1 END)>0
         FROM strategy_versions WHERE strategy_id=?1",
        params![id, version, MAX_VERSIONS],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if full && !already_linked {
        return Ok(error(409, "strategy version capacity reached"));
    }
    if already_linked && stored_plan(&tx, id, &version)? != plan {
        return Ok(error(
            409,
            "position_plan: cannot change the plan attached to an existing source revision",
        ));
    }
    let version = save_source(&tx, &input.source)?;
    link_version(&tx, id, &version)?;
    if let Some(plan) = plan.filter(|_| !already_linked) {
        plan.save(&tx, id, &version)?;
    }
    tx.execute(
        "UPDATE strategies SET version=?2 WHERE id=?1",
        params![id, version],
    )?;
    let result = detail(&tx, id, None, 200, None)?;
    if result.0 == 200 {
        tx.commit()?;
    }
    Ok(result)
}

fn remove(db: &mut Connection, id: &str) -> Result<Response> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(response) = editable(&tx, id)? {
        return Ok(response);
    }
    let (version, source): (String, String) = tx.query_row(
        "SELECT version,source FROM strategies JOIN strategy_sources ON version=sha256 WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if sha256(source.as_bytes()) != version {
        return Ok(error(409, SOURCE_HASH_MISMATCH));
    }
    let stored = stored_plan(&tx, id, &version)?;
    let plan = match stored.as_ref().map(StoredPlan::verified).transpose() {
        Ok(plan) => plan,
        Err(reason) => return Ok(error(409, reason)),
    };
    if migration::paired(&source)
        || plan.is_some_and(|(plan, _)| plan.groups().iter().flat_map(|g| &g.legs).count() > 1)
    {
        return Ok(error(409, "Archive requires a single-leg strategy."));
    }
    tx.execute("UPDATE strategies SET deleted=1 WHERE id=?1", [id])?;
    tx.commit()?;
    Ok((200, json!({"deleted": true})))
}
