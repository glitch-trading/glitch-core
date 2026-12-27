use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    time::SystemTime,
};

use glitch_canon::{Strict, sha256_hex};
use glitch_num::Dec;
use glitch_risk::leverage::{
    AcceptedLeverage, InstrumentMargin, LeverageError, LeverageLimits, LeverageSetting,
};
use glitch_store::{ArtifactStore, Registry, Table};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    evidence::trials::{Entry, Event, all_entries},
    gate::is_digest,
};

const KIND: &str = "live_promotion";
const IDENTITY_PREFIX: &str = "live_promotion:";
const REVOCATION_KIND: &str = "live_promotion_revocation";
const REVOCATION_PREFIX: &str = "revoked:";

pub const PROMOTE_USAGE: &str = "glitch-lab promote STRATEGY_FILE --study STUDY_ID --instrument NAME [--instrument NAME ...] --max-leverage DEC --max-position-notional-usd DEC --max-daily-loss-usd DEC --approved-by NAME --limits LIMITS_TOML [--home PATH]";
pub const REVOKE_USAGE: &str =
    "glitch-lab revoke STRATEGY_FILE --reason TEXT --revoked-by NAME [--home PATH]";
pub const ELIGIBILITY_USAGE: &str = "glitch-lab eligibility STRATEGY_FILE [--home PATH]";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "no live promotion record for strategy sha256 {0}; record one with `glitch-lab promote` after its study passes the gate"
    )]
    Missing(String),
    #[error("live promotion for strategy sha256 {strategy} is revoked by {revocation}")]
    Revoked {
        strategy: String,
        revocation: String,
    },
    #[error("{limit} {value} is above the {bound} bound {maximum}")]
    AboveBound {
        limit: &'static str,
        value: String,
        bound: String,
        maximum: String,
    },
    #[error("instrument {0} has no venue maximum leverage in the limits file")]
    UnknownInstrument(String),
    #[error(
        "instrument {instrument} venue maximum leverage is {venue} but the limits file says {limits}"
    )]
    VenueMaxMismatch {
        instrument: String,
        limits: u32,
        venue: u32,
    },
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
    #[error("limits file has no [leverage] table")]
    MissingLeverage,
    #[error(transparent)]
    Leverage(#[from] LeverageError),
    #[error(transparent)]
    Store(#[from] glitch_store::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Toml(#[from] toml::de::Error),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_leverage: String,
    pub max_position_notional_usd: String,
    pub max_daily_loss_usd: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Bounds {
    pub operator: Limits,
    pub venue_max_leverage: BTreeMap<String, u32>,
    pub leverage: Option<LeverageBounds>,
}

// keep: An absent max_leverage_setting allows each instrument's venue maximum.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LeverageBounds {
    pub max_leverage_setting: Option<u32>,
    pub max_margin_usage: String,
    pub min_liquidation_distance: String,
    pub liquidation_drift_tolerance: String,
}

#[derive(Clone, Debug)]
pub struct LiveLeverage {
    limits: LeverageLimits,
    venue_max_leverage: BTreeMap<String, u32>,
    pub liquidation_drift_tolerance: Dec,
}

impl LiveLeverage {
    // keep: The limits file and venue metadata must agree on the venue maximum.
    pub fn accept_target(
        &self,
        target: LeverageSetting,
        instrument: &InstrumentMargin,
    ) -> Result<AcceptedLeverage, Error> {
        let name = instrument.instrument();
        let limits = *self
            .venue_max_leverage
            .get(name)
            .ok_or_else(|| Error::UnknownInstrument(name.to_owned()))?;
        if limits != instrument.max_leverage() {
            return Err(Error::VenueMaxMismatch {
                instrument: name.to_owned(),
                limits,
                venue: instrument.max_leverage(),
            });
        }
        Ok(self.limits.accept_target(target, instrument)?)
    }
}

impl Bounds {
    pub fn parse(text: &str) -> Result<Self, Error> {
        let bounds: Self = toml::from_str(text)?;
        positive_limits(&bounds.operator)?;
        if bounds.venue_max_leverage.values().any(|max| *max == 0) {
            return Err(Error::Invalid("venue maximum leverage must be positive"));
        }
        if let Some(leverage) = &bounds.leverage {
            leverage.build(&bounds.venue_max_leverage)?;
        }
        Ok(bounds)
    }

    pub fn leverage(&self) -> Result<LiveLeverage, Error> {
        self.leverage
            .as_ref()
            .ok_or(Error::MissingLeverage)?
            .build(&self.venue_max_leverage)
    }

    fn check(&self, promotion: &Promotion) -> Result<(), Error> {
        let (limits, operator) = (&promotion.limits, &self.operator);
        for (limit, value, maximum) in [
            ("max_leverage", &limits.max_leverage, &operator.max_leverage),
            (
                "max_position_notional_usd",
                &limits.max_position_notional_usd,
                &operator.max_position_notional_usd,
            ),
            (
                "max_daily_loss_usd",
                &limits.max_daily_loss_usd,
                &operator.max_daily_loss_usd,
            ),
        ] {
            at_most(limit, value, "operator", maximum)?;
        }
        for instrument in &promotion.instruments {
            let venue_max = self
                .venue_max_leverage
                .get(instrument)
                .ok_or_else(|| Error::UnknownInstrument(instrument.clone()))?;
            at_most(
                "max_leverage",
                &limits.max_leverage,
                &format!("{instrument} venue"),
                &venue_max.to_string(),
            )?;
        }
        Ok(())
    }
}

impl LeverageBounds {
    fn build(&self, venue_max_leverage: &BTreeMap<String, u32>) -> Result<LiveLeverage, Error> {
        let parse = |text: &str| {
            Dec::parse(text).map_err(|_| Error::Invalid("leverage limits must be decimals"))
        };
        let limits = LeverageLimits::new(
            self.max_leverage_setting,
            parse(&self.max_margin_usage)?,
            parse(&self.min_liquidation_distance)?,
        )?;
        let tolerance = parse(&self.liquidation_drift_tolerance)?;
        if tolerance.compare(&parse("0")?).is_lt() || tolerance.compare(&parse("1")?).is_ge() {
            return Err(Error::Invalid(
                "liquidation drift tolerance must be at least 0 and below 1",
            ));
        }
        Ok(LiveLeverage {
            limits,
            venue_max_leverage: venue_max_leverage.clone(),
            liquidation_drift_tolerance: tolerance,
        })
    }
}

fn at_most(limit: &'static str, value: &str, bound: &str, maximum: &str) -> Result<(), Error> {
    let parse =
        |text: &str| Dec::parse(text).map_err(|_| Error::Invalid("limits must be decimals"));
    if parse(value)?.compare(&parse(maximum)?).is_gt() {
        return Err(Error::AboveBound {
            limit,
            value: value.to_owned(),
            bound: bound.to_owned(),
            maximum: maximum.to_owned(),
        });
    }
    Ok(())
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

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Revocation {
    pub identity: String,
    pub kind: String,
    pub strategy_sha256: String,
    pub reason: String,
    pub revoked_by: String,
    pub revoked_at_ms: i64,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Status {
    Unpromoted,
    Promoted(Promotion),
    Revoked(Revocation),
}

pub fn strategy_sha256(source: &[u8]) -> String {
    sha256_hex(source)
}

pub fn promote(
    registry: &mut Registry,
    at_ms: i64,
    request: Request,
    bounds: &Bounds,
) -> Result<Promotion, Error> {
    let (gate_inputs_sha256, gates_passed) = passed_gate(
        registry,
        &request.declaration_sha256,
        &request.strategy_sha256,
    )?;
    let (_, generation) = scan(registry, &request.strategy_sha256)?;
    let promotion = Promotion {
        identity: promotion_identity(&request.strategy_sha256, generation),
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
    bounds.check(&promotion)?;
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

pub fn revoke(
    registry: &mut Registry,
    at_ms: i64,
    strategy_sha256: &str,
    revoked_by: String,
    reason: String,
) -> Result<Revocation, Error> {
    let promotion = match scan(registry, strategy_sha256)?.0 {
        Status::Promoted(promotion) => promotion,
        Status::Revoked(revocation) => return Err(revoked(revocation)),
        Status::Unpromoted => return Err(Error::Missing(strategy_sha256.to_owned())),
    };
    let revocation = Revocation {
        identity: format!("{REVOCATION_PREFIX}{}", promotion.identity),
        kind: REVOCATION_KIND.into(),
        strategy_sha256: promotion.strategy_sha256,
        reason,
        revoked_by,
        revoked_at_ms: at_ms,
    };
    validate_revocation(&revocation)?;
    let row = registry.get_or_append(
        Table::Artifacts,
        at_ms,
        &revocation.identity,
        &serde_json::to_value(&revocation)?,
    )?;
    let stored: Revocation = Strict::decode(row.payload_json.as_bytes())?;
    if stored != revocation {
        return Err(revoked(stored));
    }
    Ok(revocation)
}

pub fn status(registry: &Registry, strategy_sha256: &str) -> Result<Status, Error> {
    Ok(scan(registry, strategy_sha256)?.0)
}

pub fn find(registry: &Registry, strategy_sha256: &str) -> Result<Option<Promotion>, Error> {
    Ok(match status(registry, strategy_sha256)? {
        Status::Promoted(promotion) => Some(promotion),
        Status::Unpromoted | Status::Revoked(_) => None,
    })
}

pub fn live_eligible(registry: &Registry, strategy_sha256: &str) -> Result<bool, Error> {
    Ok(find(registry, strategy_sha256)?.is_some())
}

pub fn require(registry: &Registry, strategy_source: &[u8]) -> Result<Promotion, Error> {
    let digest = strategy_sha256(strategy_source);
    match status(registry, &digest)? {
        Status::Promoted(promotion) => Ok(promotion),
        Status::Revoked(revocation) => Err(revoked(revocation)),
        Status::Unpromoted => Err(Error::Missing(digest)),
    }
}

fn revoked(revocation: Revocation) -> Error {
    Error::Revoked {
        strategy: revocation.strategy_sha256,
        revocation: revocation.identity,
    }
}

fn promotion_identity(strategy_sha256: &str, generation: u32) -> String {
    match generation {
        0 => format!("{IDENTITY_PREFIX}{strategy_sha256}"),
        n => format!("{IDENTITY_PREFIX}{strategy_sha256}:{n}"),
    }
}

fn scan(registry: &Registry, strategy_sha256: &str) -> Result<(Status, u32), Error> {
    let mut rows = BTreeMap::new();
    for row in registry.records(Table::Artifacts)? {
        let value: Value = Strict::decode(row.payload_json.as_bytes())?;
        if let Some(identity) = value.get("identity").and_then(Value::as_str) {
            rows.entry(identity.to_owned()).or_insert(value);
        }
    }
    let mut status = Status::Unpromoted;
    for generation in 0.. {
        let identity = promotion_identity(strategy_sha256, generation);
        let Some(value) = rows.remove(&identity) else {
            return Ok((status, generation));
        };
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
        let revocation_identity = format!("{REVOCATION_PREFIX}{identity}");
        let Some(value) = rows.remove(&revocation_identity) else {
            return Ok((Status::Promoted(promotion), generation));
        };
        let revocation: Revocation = serde_json::from_value(value)?;
        validate_revocation(&revocation)?;
        if revocation.strategy_sha256 != strategy_sha256 {
            return Err(Error::Invalid("revocation names a different strategy"));
        }
        status = Status::Revoked(revocation);
    }
    Err(Error::Invalid("too many promotion generations"))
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
    positive_limits(&promotion.limits)?;
    if promotion.approved_by.trim().is_empty() || promotion.approved_at_ms <= 0 {
        return Err(Error::Invalid("expected an approver and approval time"));
    }
    Ok(())
}

fn validate_revocation(revocation: &Revocation) -> Result<(), Error> {
    if revocation.kind != REVOCATION_KIND
        || !is_digest(&revocation.strategy_sha256)
        || revocation.reason.trim().is_empty()
        || revocation.revoked_by.trim().is_empty()
        || revocation.revoked_at_ms <= 0
    {
        return Err(Error::Invalid(
            "expected a revocation with a reason, revoker and time",
        ));
    }
    Ok(())
}

fn positive_limits(limits: &Limits) -> Result<(), Error> {
    let zero = Dec::parse("0").map_err(|_| Error::Invalid("decimal zero"))?;
    for limit in [
        &limits.max_leverage,
        &limits.max_position_notional_usd,
        &limits.max_daily_loss_usd,
    ] {
        if !Dec::parse(limit).is_ok_and(|value| value.compare(&zero).is_gt()) {
            return Err(Error::Invalid("limits must be positive decimals"));
        }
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
    let (mut limits, mut reason, mut revoker) = (None, None, None);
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
            "--limits" if promote => &mut limits,
            "--reason" if command == "revoke" => &mut reason,
            "--revoked-by" if command == "revoke" => &mut revoker,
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
        let (promotion, revocation) = match status(&Registry::open_ro(&registry)?, &digest)? {
            Status::Promoted(promotion) => (Some(promotion), None),
            Status::Revoked(revocation) => (None, Some(revocation)),
            Status::Unpromoted => (None, None),
        };
        return Ok(json!({
            "strategy_sha256": digest,
            "live_eligible": promotion.is_some(),
            "promotion": promotion,
            "revocation": revocation,
        }));
    }
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis(),
    )?;
    if command == "revoke" {
        let revocation = revoke(
            &mut Registry::open_rw(&registry)?,
            now,
            &digest,
            revoker.ok_or_else(usage_error)?.to_owned(),
            reason.ok_or_else(usage_error)?.to_owned(),
        )?;
        return Ok(json!({"status": "revoked", "live_eligible": false, "revocation": revocation}));
    }
    let bounds = Bounds::parse(&fs::read_to_string(limits.ok_or_else(usage_error)?)?)?;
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
    let promotion = promote(&mut Registry::open_rw(&registry)?, now, request, &bounds)?;
    Ok(json!({"status": "promoted", "live_eligible": true, "promotion": promotion}))
}
