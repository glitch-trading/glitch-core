use std::{collections::BTreeSet, fs, path::Path, time::SystemTime};

use glitch_canon::{Strict, sha256_hex};
use glitch_num::Dec;
use glitch_store::{ArtifactStore, Registry, Table};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    evidence::trials::{Entry, Event, all_entries},
    gate::is_digest,
};

const KIND: &str = "live_promotion";
const IDENTITY_PREFIX: &str = "live_promotion:";

pub const PROMOTE_USAGE: &str = "glitch-lab promote STRATEGY_FILE --study STUDY_ID --instrument NAME [--instrument NAME ...] --max-leverage DEC --max-position-notional-usd DEC --max-daily-loss-usd DEC --approved-by NAME [--home PATH]";
pub const ELIGIBILITY_USAGE: &str = "glitch-lab eligibility STRATEGY_FILE [--home PATH]";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "no live promotion record for strategy sha256 {0}; record one with `glitch-lab promote` after its study passes the gate"
    )]
    Missing(String),
    #[error("study {0} has no stored PASS gate verdict")]
    NotPassed(String),
    #[error("study {declaration} passed the gate for a different strategy than sha256 {strategy}")]
    StrategyMismatch {
        declaration: String,
        strategy: String,
    },
    #[error("strategy sha256 {0} already has a different promotion record")]
    AlreadyPromoted(String),
    #[error("invalid promotion: {0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Store(#[from] glitch_store::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_leverage: String,
    pub max_position_notional_usd: String,
    pub max_daily_loss_usd: String,
}

pub struct Request {
    pub strategy_sha256: String,
    pub declaration_sha256: String,
    pub instruments: Vec<String>,
    pub limits: Limits,
    pub approved_by: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Promotion {
    pub identity: String,
    pub kind: String,
    pub strategy_sha256: String,
    pub declaration_sha256: String,
    pub gate_inputs_sha256: String,
    pub gates_passed: Vec<String>,
    pub instruments: Vec<String>,
    pub limits: Limits,
    pub approved_by: String,
    pub approved_at_ms: i64,
}

pub fn strategy_sha256(source: &[u8]) -> String {
    sha256_hex(source)
}

pub fn promote(registry: &mut Registry, at_ms: i64, request: Request) -> Result<Promotion, Error> {
    let (gate_inputs_sha256, gates_passed) = passed_gate(
        registry,
        &request.declaration_sha256,
        &request.strategy_sha256,
    )?;
    let promotion = Promotion {
        identity: format!("{IDENTITY_PREFIX}{}", request.strategy_sha256),
        kind: KIND.into(),
        strategy_sha256: request.strategy_sha256,
        declaration_sha256: request.declaration_sha256,
        gate_inputs_sha256,
        gates_passed,
        instruments: request.instruments,
        limits: request.limits,
        approved_by: request.approved_by,
        approved_at_ms: at_ms,
    };
    validate(&promotion)?;
    let row = registry.get_or_append(
        Table::Artifacts,
        at_ms,
        &promotion.identity,
        &serde_json::to_value(&promotion)?,
    )?;
    let stored: Promotion = Strict::decode(row.payload_json.as_bytes())?;
    if stored != promotion {
        return Err(Error::AlreadyPromoted(promotion.strategy_sha256));
    }
    Ok(promotion)
}

pub fn find(registry: &Registry, strategy_sha256: &str) -> Result<Option<Promotion>, Error> {
    let identity = format!("{IDENTITY_PREFIX}{strategy_sha256}");
    for row in registry.records(Table::Artifacts)? {
        let value: Value = Strict::decode(row.payload_json.as_bytes())?;
        if value.get("identity").and_then(Value::as_str) != Some(identity.as_str()) {
            continue;
        }
        let promotion: Promotion = serde_json::from_value(value)?;
        validate(&promotion)?;
        let (inputs, gates) = passed_gate(
            registry,
            &promotion.declaration_sha256,
            &promotion.strategy_sha256,
        )?;
        if promotion.strategy_sha256 != strategy_sha256
            || promotion.gate_inputs_sha256 != inputs
            || promotion.gates_passed != gates
        {
            return Err(Error::Invalid(
                "record does not match its stored gate verdict",
            ));
        }
        return Ok(Some(promotion));
    }
    Ok(None)
}

pub fn for_declaration(
    registry: &Registry,
    declaration_sha256: &str,
) -> Result<Option<Promotion>, Error> {
    for row in registry.records(Table::Artifacts)? {
        let value: Value = Strict::decode(row.payload_json.as_bytes())?;
        if value.get("kind").and_then(Value::as_str) == Some(KIND)
            && value.get("declaration_sha256").and_then(Value::as_str) == Some(declaration_sha256)
        {
            let strategy = value
                .get("strategy_sha256")
                .and_then(Value::as_str)
                .ok_or(Error::Invalid("promotion record has no strategy digest"))?;
            return Ok(find(registry, strategy)?
                .filter(|promotion| promotion.declaration_sha256 == declaration_sha256));
        }
    }
    Ok(None)
}

pub fn live_eligible(registry: &Registry, strategy_sha256: &str) -> Result<bool, Error> {
    Ok(find(registry, strategy_sha256)?.is_some())
}

pub fn require(registry: &Registry, strategy_source: &[u8]) -> Result<Promotion, Error> {
    let digest = strategy_sha256(strategy_source);
    find(registry, &digest)?.ok_or(Error::Missing(digest))
}

fn passed_gate(
    registry: &Registry,
    declaration_sha256: &str,
    strategy_sha256: &str,
) -> Result<(String, Vec<String>), Error> {
    let entries: Vec<Entry> = all_entries(&registry.records(Table::LedgerEntries)?)?;
    let mut verdicts = entries.iter().filter_map(|entry| match &entry.event {
        Event::Gated { verdict } if entry.declaration_sha256 == declaration_sha256 => Some(verdict),
        _ => None,
    });
    let not_passed = || Error::NotPassed(declaration_sha256.to_owned());
    let verdict = verdicts.next().ok_or_else(not_passed)?;
    if verdicts.next().is_some() {
        return Err(Error::Invalid("study has more than one gate verdict"));
    }
    if verdict.get("status").and_then(Value::as_str) != Some("PASS") {
        return Err(not_passed());
    }
    let inputs = verdict
        .get("inputs_sha256")
        .and_then(Value::as_str)
        .filter(|digest| {
            verdict
                .get("inputs")
                .is_some_and(|inputs| sha256_hex(inputs.to_string().as_bytes()) == *digest)
        })
        .ok_or(Error::Invalid(
            "gate verdict inputs do not match their digest",
        ))?;
    if verdict
        .pointer("/inputs/strategy_sha256")
        .and_then(Value::as_str)
        != Some(strategy_sha256)
    {
        return Err(Error::StrategyMismatch {
            declaration: declaration_sha256.to_owned(),
            strategy: strategy_sha256.to_owned(),
        });
    }
    let gates = verdict
        .get("gates")
        .and_then(Value::as_object)
        .filter(|gates| !gates.is_empty())
        .ok_or(Error::Invalid("gate verdict has no gates"))?;
    if gates
        .values()
        .any(|gate| gate.get("status").and_then(Value::as_str) != Some("PASS"))
    {
        return Err(not_passed());
    }
    Ok((inputs.to_owned(), gates.keys().cloned().collect()))
}

fn validate(promotion: &Promotion) -> Result<(), Error> {
    if promotion.kind != KIND
        || promotion.identity != format!("{IDENTITY_PREFIX}{}", promotion.strategy_sha256)
        || !is_digest(&promotion.strategy_sha256)
        || !is_digest(&promotion.declaration_sha256)
        || !is_digest(&promotion.gate_inputs_sha256)
    {
        return Err(Error::Invalid(
            "expected SHA-256 strategy, study and gate digests",
        ));
    }
    let unique: BTreeSet<_> = promotion.instruments.iter().collect();
    if promotion.instruments.is_empty()
        || unique.len() != promotion.instruments.len()
        || promotion.instruments.iter().any(|name| {
            name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'/'))
        })
    {
        return Err(Error::Invalid("expected distinct instrument names"));
    }
    let Limits {
        max_leverage,
        max_position_notional_usd,
        max_daily_loss_usd,
    } = &promotion.limits;
    let zero = Dec::parse("0").map_err(|_| Error::Invalid("decimal zero"))?;
    for limit in [max_leverage, max_position_notional_usd, max_daily_loss_usd] {
        if !Dec::parse(limit).is_ok_and(|value| value.compare(&zero).is_gt()) {
            return Err(Error::Invalid("limits must be positive decimals"));
        }
    }
    if promotion.approved_by.trim().is_empty() || promotion.approved_at_ms <= 0 {
        return Err(Error::Invalid("expected an approver and approval time"));
    }
    Ok(())
}

pub(crate) fn command(
    command: &str,
    args: &[String],
    usage: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let usage_error = || format!("Usage: {usage}");
    let mut home = None;
    let mut source = None;
    let mut study = None;
    let mut instruments = Vec::new();
    let (mut leverage, mut notional, mut daily_loss, mut approver) = (None, None, None, None);
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let promote = command == "promote";
        let slot = match arg {
            "--home" => &mut home,
            "--study" if promote => &mut study,
            "--max-leverage" if promote => &mut leverage,
            "--max-position-notional-usd" if promote => &mut notional,
            "--max-daily-loss-usd" if promote => &mut daily_loss,
            "--approved-by" if promote => &mut approver,
            "--instrument" if promote => {
                instruments.push(args.next().ok_or_else(usage_error)?.to_owned());
                continue;
            }
            value if !value.starts_with('-') && source.is_none() => {
                source = Some(value);
                continue;
            }
            _ => return Err(usage_error().into()),
        };
        if slot.is_some() {
            return Err(usage_error().into());
        }
        *slot = Some(
            args.next()
                .filter(|v| !v.starts_with('-'))
                .ok_or_else(usage_error)?,
        );
    }
    let home = Path::new(home.unwrap_or("reports/lab"));
    let registry = home.join("registry.sqlite3");
    let digest = strategy_sha256(&fs::read(source.ok_or_else(usage_error)?)?);
    if command == "eligibility" {
        let promotion = find(&Registry::open_ro(&registry)?, &digest)?;
        return Ok(json!({
            "strategy_sha256": digest,
            "live_eligible": promotion.is_some(),
            "promotion": promotion,
        }));
    }
    let study = study.ok_or_else(usage_error)?;
    let studies = crate::declaration::load_published(
        &Registry::open_ro(&registry)?,
        &ArtifactStore::new(home.join("artifacts")),
        Some(study),
    )?;
    let [declaration] = studies.as_slice() else {
        return Err("expected one published declaration".into());
    };
    let request = Request {
        strategy_sha256: digest,
        declaration_sha256: declaration.sha256().to_owned(),
        instruments,
        limits: Limits {
            max_leverage: leverage.ok_or_else(usage_error)?.to_owned(),
            max_position_notional_usd: notional.ok_or_else(usage_error)?.to_owned(),
            max_daily_loss_usd: daily_loss.ok_or_else(usage_error)?.to_owned(),
        },
        approved_by: approver.ok_or_else(usage_error)?.to_owned(),
    };
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis(),
    )?;
    let promotion = promote(&mut Registry::open_rw(&registry)?, now, request)?;
    Ok(json!({"status": "promoted", "live_eligible": true, "promotion": promotion}))
}
