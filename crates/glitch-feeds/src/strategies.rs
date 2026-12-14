use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::json;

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
         ) STRICT;",
    )?;
    migration::initialize(&tx)?;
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
    migration::store(db, &version, source)?;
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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    source: String,
    expected_version: Option<String>,
    format_version: Option<u16>,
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
    if !valid_id(tail) {
        return Ok(error(404, "unknown strategy"));
    }
    let mut db = api.queue.db()?;
    match method {
        "GET" => detail(&db, tail, 200),
        "PUT" => edit(&mut db, tail, body),
        "DELETE" => remove(&db, tail),
        _ => Ok(error(405, "method not allowed")),
    }
}

fn list(db: &Connection) -> Result<Response> {
    let mut stmt = db.prepare(
        "SELECT id, name, version, read_only FROM strategies WHERE deleted=0 ORDER BY read_only DESC, name, id",
    )?;
    let mut entries = stmt
        .query_map([], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?,
                "version": row.get::<_, String>(2)?, "read_only": row.get::<_, bool>(3)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for entry in &mut entries {
        let version = entry
            .get("version")
            .and_then(serde_json::Value::as_str)
            .ok_or("missing version")?;
        let mut position = migration::load(db, version)?;
        if let Some(fields) = position.as_object_mut() {
            drop(fields.remove("plans"));
        }
        let fields = entry.as_object_mut().ok_or("invalid strategy metadata")?;
        drop(fields.insert("position".into(), position));
    }
    Ok((
        200,
        json!({"strategies": entries,"runner_review":migration::runner_review(db)?}),
    ))
}

fn detail(db: &Connection, id: &str, code: u16) -> Result<Response> {
    let entry = db
        .query_row(
            "SELECT name, version, read_only, source FROM strategies
         JOIN strategy_sources ON sha256=version WHERE id=?1 AND deleted=0",
            [id],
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
    let mut stmt = db
        .prepare("SELECT sha256 FROM strategy_versions WHERE strategy_id=?1 ORDER BY rowid DESC")?;
    let versions = stmt
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((
        code,
        json!({
            "id": id, "name": name, "version": version, "read_only": read_only,
            "source": source, "versions": versions, "position":migration::load(db,&version)?,
        }),
    ))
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
    let result = detail(&tx, &id, 201)?;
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
        return Ok(error(400, "expected source and optional expected_version"));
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
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(response) = editable(&tx, id)? {
        return Ok(response);
    }
    let current: String =
        tx.query_row("SELECT version FROM strategies WHERE id=?1", [id], |r| {
            r.get(0)
        })?;
    if input
        .expected_version
        .as_ref()
        .is_some_and(|expected| *expected != current)
    {
        return Ok(error(
            409,
            "expected_version: strategy changed, reload before saving",
        ));
    }
    let old = migration::load(&tx, &current)?;
    let paired = old
        .get("legs")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|legs| legs.len() > 1);
    if input.format_version.is_some_and(|v| v != 2)
        || (paired && (input.format_version != Some(2) || input.expected_version.is_none()))
    {
        return Ok(error(
            409,
            "Use an editor that supports position format 2 and sends expected_version.",
        ));
    }
    let version = sha256(input.source.as_bytes());
    let full: bool = tx.query_row(
        "SELECT count(*)>=?3 AND count(CASE WHEN sha256=?2 THEN 1 END)=0
         FROM strategy_versions WHERE strategy_id=?1",
        params![id, version, MAX_VERSIONS],
        |row| row.get(0),
    )?;
    if full {
        return Ok(error(409, "strategy version capacity reached"));
    }
    let version = save_source(&tx, &input.source)?;
    link_version(&tx, id, &version)?;
    tx.execute(
        "UPDATE strategies SET version=?2 WHERE id=?1",
        params![id, version],
    )?;
    let result = detail(&tx, id, 200)?;
    if result.0 == 200 {
        tx.commit()?;
    }
    Ok(result)
}

fn remove(db: &Connection, id: &str) -> Result<Response> {
    if let Some(response) = editable(db, id)? {
        return Ok(response);
    }
    db.execute("UPDATE strategies SET deleted=1 WHERE id=?1", [id])?;
    Ok((200, json!({"deleted": true})))
}
