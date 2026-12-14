use super::{Result, StoredPlan, sha256};
use glitch_engine::position_plan::{Entry, Instrument, InstrumentId, Product};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

fn blocked(path: &str) -> Value {
    json!({"warning":path,"legs":[]})
}

fn directives(source: &str) -> impl Iterator<Item = (usize, &str)> {
    source.lines().enumerate().filter(|(_, line)| {
        line.trim_start().strip_prefix('#').is_some_and(|s| {
            s.trim_start()
                .split([':', ' ', '\t'])
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("orders"))
        })
    })
}
pub(super) fn paired(source: &str) -> bool {
    directives(source).any(|(_, line)| line.contains('|') || line.contains("polymarket"))
}
pub(crate) fn declared(source: &str) -> bool {
    directives(source).next().is_some()
}
pub(super) fn derive(source: &str) -> Value {
    let mut lines = directives(source);
    let Some((index, line)) = lines.next() else {
        return blocked("orders.binding");
    };
    if index != 1 || lines.next().is_some() {
        return blocked("orders.directive");
    }
    let Some(raw) = line.strip_prefix("# orders: ") else {
        return blocked("orders.directive");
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
        return blocked("orders.perpetual");
    };
    let signals = match *side {
        "follow" => [-1, 0, 1],
        "long" => [0, 0, 1],
        "short" => [0, 0, -1],
        _ => return blocked("orders.direction"),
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
            return blocked("orders.prediction");
        };
        if *network != "mainnet" || *side == "follow" {
            return blocked("orders.prediction");
        }
        let Some(share) = percent
            .parse::<u16>()
            .ok()
            .filter(|n| (1..=99).contains(n) && n.to_string() == *percent)
        else {
            return blocked("orders.prediction.percent");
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
            return blocked("orders.prediction.slug");
        }
        return json!({
            "warning":"orders.prediction.token",
            "legs":[leg(10000-share*100),{"key":"prediction","venue":"polymarket","slug":slug,
                "outcome":outcome,"direction":"buy","allocation_bps":share*100}],
            "targets":signals.map(|s|[s,i32::from(s!=0)])
        });
    }
    let targets = signals.map(|s| [s]);
    if *side == "follow" {
        return json!({"legs":[leg(10000)],"targets":targets,"warning":"orders.direction.binding"});
    }
    let entry = if *side == "short" {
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
    json!({"plan":wire,"targets":targets})
}

pub(super) fn fixed(source: &str) -> Result<Option<StoredPlan>> {
    let derived = derive(source);
    let Some(wire) = derived.get("plan") else {
        return Ok(None);
    };
    let raw = serde_json::value::to_raw_value(wire)?;
    Ok(StoredPlan::decode(Some(&raw))?)
}

pub(super) fn initialize(db: &Connection) -> Result<()> {
    let mut stmt = db.prepare(
        "SELECT v.strategy_id,v.sha256,s.source FROM strategy_versions v
         JOIN strategy_sources s ON s.sha256=v.sha256
         WHERE NOT EXISTS (SELECT 1 FROM strategy_position_plans p
            WHERE p.strategy_id=v.strategy_id AND p.source_sha256=v.sha256)
         AND instr(lower(s.source),'orders')>0",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let version: String = row.get(1)?;
        let source: String = row.get(2)?;
        if sha256(source.as_bytes()) == version
            && let Some(plan) = fixed(&source)?
        {
            plan.save(db, &row.get::<_, String>(0)?, &version)?;
        }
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
    let malformed = Some("Review malformed runner settings before starting.");
    let profile = db
        .query_row("SELECT profile FROM runner_settings WHERE id=1", [], |r| {
            r.get::<_, Option<String>>(0)
        })
        .optional();
    let raw = match profile {
        Ok(Some(Some(raw))) => raw,
        Ok(_) => return Ok(None),
        Err(_) => return Ok(malformed),
    };
    let Ok(Value::Object(value)) = serde_json::from_str(&raw) else {
        return Ok(malformed);
    };
    Ok(
        (value.get("exchange").is_some() || value.get("coin").is_some())
            .then_some("Review runner exchange and coin against saved order legs before starting."),
    )
}
