use super::{Result, sha256};
use glitch_engine::position_plan::{Entry, Instrument, InstrumentId, PositionPlanV2, Product};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

fn blocked(path: &str) -> Value {
    json!({"format_version":2,"ready":false,"warning":path,"legs":[]})
}

pub(super) fn derive(source: &str) -> Result<Value> {
    let mut lines = source.lines().enumerate().filter(|(_, line)| {
        line.trim_start().strip_prefix('#').is_some_and(|s| {
            s.trim_start()
                .split([':', ' ', '\t'])
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("orders"))
        })
    });
    let Some((index, line)) = lines.next() else {
        return Ok(blocked("orders.binding"));
    };
    if index != 1 || lines.next().is_some() {
        return Ok(blocked("orders.directive"));
    }
    let Some(raw) = line.strip_prefix("# orders: ") else {
        return Ok(blocked("orders.directive"));
    };
    let fields: Vec<_> = raw.split(' ').collect();
    let [
        "hyperliquid",
        network @ ("mainnet" | "testnet"),
        coin @ ("BTC" | "ETH" | "SOL"),
        side,
        tail @ ..,
    ] = fields.as_slice()
    else {
        return Ok(blocked("orders.perpetual"));
    };
    let signals = match *side {
        "follow" => [-1, 0, 1],
        "long" => [0, 0, 1],
        "short" => [0, 0, -1],
        _ => return Ok(blocked("orders.direction")),
    };
    let instrument = Instrument {
        id: InstrumentId {
            venue: "hyperliquid".into(),
            network: network.to_string(),
            native_id: coin.to_string(),
            product: Product::Perpetual {},
        },
        quote_unit: "USD".into(),
        settlement_unit: "USDC".into(),
        multiplier: "1".into(),
    };
    let leg = |bps: u16| json!({"key":"perp","instrument":instrument,"direction":side,"allocation_bps":bps});
    if !tail.is_empty() {
        let ["|", "polymarket", outcome @ ("YES" | "NO"), percent, slug] = tail else {
            return Ok(blocked("orders.prediction"));
        };
        if *network != "mainnet" || *side == "follow" {
            return Ok(blocked("orders.prediction"));
        }
        let Some(share) = percent
            .parse::<u16>()
            .ok()
            .filter(|n| (1..=99).contains(n) && n.to_string() == *percent)
        else {
            return Ok(blocked("orders.prediction.percent"));
        };
        if *slug == "replace-market-slug"
            || slug.len() > 180
            || slug.split('-').any(|part| {
                part.is_empty()
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
        {
            return Ok(blocked("orders.prediction.slug"));
        }
        return Ok(json!({
            "format_version":2,"ready":false,"warning":"orders.prediction.token",
            "legs":[leg(10000-share*100),{"key":"prediction","venue":"polymarket","slug":slug,
                "outcome":outcome,"direction":"buy","allocation_bps":share*100}],
            "targets":signals.map(|s|[s,i32::from(s!=0)])
        }));
    }
    let mut plans = serde_json::Map::new();
    let mut hashes = serde_json::Map::new();
    for target in signals {
        if target == 0 {
            continue;
        }
        let entry = if target < 0 {
            Entry::OpenShort
        } else {
            Entry::OpenLong
        };
        let wire = json!({
            "schema_version":2,
            "subscriptions":[{"key":"hourly","instrument":instrument,"stream":"candle_close"}],
            "groups":[{"key":"legacy","trigger":{"subscription_key":"hourly"},
                "execution_policy":"sequential_paper",
                "sizing_policy":{"basis":"group_capital_absolute_notional","valuation_currency":"USD","idle_cash":"retain"},
                "legs":[{"key":"perp","instrument":instrument,"entry":entry,"allocation_bps":10000}]}]
        });
        let plan = PositionPlanV2::from_json(&serde_json::to_vec(&wire)?)?;
        drop(hashes.insert(target.to_string(), json!(plan.executable_hash()?)));
        drop(plans.insert(target.to_string(), wire));
    }
    Ok(
        json!({"format_version":2,"ready":true,"legs":[leg(10000)],"targets":signals.map(|s|[s]),
        "plans":plans,"plan_hashes":hashes}),
    )
}

pub(super) fn store(db: &Connection, version: &str, source: &str) -> Result<()> {
    if sha256(source.as_bytes()) != version {
        return Err("strategy source hash mismatch".into());
    }
    let body = derive(source)?.to_string();
    db.execute(
        "INSERT INTO strategy_plans(source_hash,format_version,body,digest)
         VALUES(?1,2,?2,?3) ON CONFLICT DO NOTHING",
        params![version, body, sha256(body.as_bytes())],
    )?;
    Ok(())
}
pub(super) fn load(db: &Connection, version: &str) -> Result<Value> {
    let (source, format, body, digest): (String, i64, String, String) = db.query_row(
        "SELECT source,format_version,body,digest FROM strategy_sources
         JOIN strategy_plans ON source_hash=sha256 WHERE sha256=?1",
        [version],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    if format != 2 || sha256(source.as_bytes()) != version || sha256(body.as_bytes()) != digest {
        return Err("strategy version or digest mismatch".into());
    }
    let mut result = derive(&source)?;
    if serde_json::to_vec(&result)? != body.as_bytes() {
        return Err("derived strategy mismatch".into());
    }
    let fields = result.as_object_mut().ok_or("invalid position metadata")?;
    drop(fields.insert("digest".into(), json!(digest)));
    Ok(result)
}

pub(super) fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS strategy_plans(
 source_hash TEXT PRIMARY KEY REFERENCES strategy_sources(sha256),
 format_version INTEGER NOT NULL,body TEXT NOT NULL,digest TEXT NOT NULL) STRICT;",
    )?;
    let mut stmt = db.prepare(
        "SELECT sha256,source FROM strategy_sources
         WHERE NOT EXISTS (SELECT 1 FROM strategy_plans WHERE source_hash=sha256)",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        store(db, &row.get::<_, String>(0)?, &row.get::<_, String>(1)?)?;
    }
    Ok(())
}

pub(super) fn runner_review(db: &Connection) -> Result<Option<&'static str>> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='runner_settings')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let profile: Option<String> = db
        .query_row("SELECT profile FROM runner_settings WHERE id=1", [], |r| {
            r.get(0)
        })
        .optional()?
        .flatten();
    let Some(raw) = profile else { return Ok(None) };
    let value: Value = serde_json::from_str(&raw)?;
    Ok(
        (value.get("exchange").is_some() || value.get("coin").is_some())
            .then_some("Review runner exchange and coin against saved order legs before starting."),
    )
}
