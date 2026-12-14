pub mod sandbox_decision;

use std::collections::BTreeSet;

use glitch_canon::{Jcs, Strict, sha256_hex};
use serde::{Deserialize, Serialize};

const MAX_PLAN_BYTES: usize = 64 * 1024;
const MAX_GROUPS: usize = 8;
const MAX_LEGS: usize = 8;
const MAX_SUBSCRIPTIONS: usize = 32;
const FULL_ALLOCATION_BPS: u16 = 10_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    #[serde(deserialize_with = "decode_schema_version")]
    schema_version: u32,
    subscriptions: Vec<Subscription>,
    groups: Vec<PositionGroup>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PositionPlanV2(Plan);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subscription {
    pub key: String,
    pub instrument: Instrument,
    pub stream: EventStream,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventStream {
    CandleClose,
    BookUpdate,
    Trade,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PositionGroup {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub trigger: Trigger,
    pub legs: Vec<Leg>,
    pub execution_policy: ExecutionPolicy,
    pub sizing_policy: SizingPolicy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    pub subscription_key: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionPolicy {
    SequentialPaper,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SizingPolicy {
    pub valuation_currency: String,
    pub basis: SizingBasis,
    pub idle_cash: IdleCash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizingBasis {
    GroupCapitalAbsoluteNotional,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdleCash {
    Retain,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Leg {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub instrument: Instrument,
    pub entry: Entry,
    #[serde(deserialize_with = "decode_allocation_bps")]
    pub allocation_bps: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Entry {
    CashPurchase,
    OpenLong,
    OpenShort,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstrumentId {
    pub venue: String,
    pub network: String,
    pub native_id: String,
    pub product: Product,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instrument {
    pub id: InstrumentId,
    pub quote_unit: String,
    pub settlement_unit: String,
    #[serde(deserialize_with = "decode_multiplier")]
    pub multiplier: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Product {
    Spot {},
    Perpetual {},
    Future {
        #[serde(deserialize_with = "decode_expiry_ms")]
        expiry_ms: u64,
    },
    Binary {
        condition_id: String,
        outcome_token: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupAction {
    pub group_key: String,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Open {},
    Reduce {
        leg_key: String,
        #[serde(deserialize_with = "decode_fraction_bps")]
        fraction_bps: u16,
    },
    CloseLeg {
        leg_key: String,
    },
    CloseGroup {},
    Rebalance {
        targets: Vec<LegTarget>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegTarget {
    pub leg_key: String,
    #[serde(deserialize_with = "decode_allocation_bps")]
    pub allocation_bps: u16,
}

#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("{field}: {expected}")]
    Field {
        field: String,
        expected: &'static str,
    },
    #[error("invalid position plan JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid canonical position plan JSON: {0}")]
    Canonical(#[from] glitch_canon::EncodeError),
}

impl PositionPlanV2 {
    pub fn from_json(json: &[u8]) -> Result<Self, PlanError> {
        require(
            json.len() <= MAX_PLAN_BYTES,
            "$",
            "expected at most 65536 JSON bytes",
        )?;
        let mut plan: Plan = Strict::decode(json)?;
        require(
            plan.schema_version == 2,
            "schema_version",
            "expected version 2",
        )?;
        require(
            plan.groups.len() <= MAX_GROUPS && !plan.groups.is_empty(),
            "groups",
            "expected 1–8 groups",
        )?;
        require(
            plan.subscriptions.len() <= MAX_SUBSCRIPTIONS && !plan.subscriptions.is_empty(),
            "subscriptions",
            "expected 1–32 subscriptions",
        )?;

        let mut subscriptions = BTreeSet::new();
        for (index, subscription) in plan.subscriptions.iter_mut().enumerate() {
            let path = format!("subscriptions[{index}]");
            unique_key(
                &mut subscriptions,
                &subscription.key,
                &format!("{path}.key"),
            )?;
            subscription
                .instrument
                .normalize(&format!("{path}.instrument"))?;
        }
        let mut groups = BTreeSet::new();
        for (index, group) in plan.groups.iter_mut().enumerate() {
            let path = format!("groups[{index}]");
            group.normalize(&path, &subscriptions)?;
            unique_key(&mut groups, &group.key, &format!("{path}.key"))?;
        }
        Ok(Self(plan))
    }

    pub fn groups(&self) -> &[PositionGroup] {
        &self.0.groups
    }

    pub fn subscriptions(&self) -> &[Subscription] {
        &self.0.subscriptions
    }

    pub fn to_canonical_json(&self) -> Result<String, PlanError> {
        canonical(&self.0)
    }

    pub fn executable_hash(&self) -> Result<String, PlanError> {
        let mut plan = self.0.clone();
        for group in &mut plan.groups {
            group.display_name = None;
            for leg in &mut group.legs {
                leg.display_name = None;
            }
        }
        Ok(sha256_hex(canonical(&plan)?.as_bytes()))
    }

    pub fn decode_action(&self, json: &[u8]) -> Result<GroupAction, PlanError> {
        require(
            json.len() <= MAX_PLAN_BYTES,
            "$",
            "expected at most 65536 JSON bytes",
        )?;
        let command: GroupAction = Strict::decode(json)?;
        let group = self
            .groups()
            .iter()
            .find(|group| group.key == command.group_key)
            .ok_or_else(|| field("group_key", "expected a declared group key"))?;
        let legs: BTreeSet<_> = group.legs.iter().map(|leg| leg.key.as_str()).collect();
        match &command.action {
            Action::Open {} | Action::CloseGroup {} => {}
            Action::Reduce {
                leg_key,
                fraction_bps,
            } => {
                require(
                    legs.contains(leg_key.as_str()),
                    "action.leg_key",
                    "expected a declared leg key",
                )?;
                require(
                    (1..=FULL_ALLOCATION_BPS).contains(fraction_bps),
                    "action.fraction_bps",
                    "expected 1–10000 basis points",
                )?;
            }
            Action::CloseLeg { leg_key } => {
                require(
                    legs.contains(leg_key.as_str()),
                    "action.leg_key",
                    "expected a declared leg key",
                )?;
            }
            Action::Rebalance { targets } => {
                require(
                    targets.len() == legs.len(),
                    "action.targets",
                    "expected one target per leg, including explicit zeroes",
                )?;
                let mut seen = BTreeSet::new();
                let mut allocation = 0;
                for (index, target) in targets.iter().enumerate() {
                    let path = format!("action.targets[{index}]");
                    let key_path = format!("{path}.leg_key");
                    require(
                        legs.contains(target.leg_key.as_str()),
                        &key_path,
                        "expected a declared leg key",
                    )?;
                    unique_key(&mut seen, &target.leg_key, &key_path)?;
                    add_allocation(
                        &mut allocation,
                        target.allocation_bps,
                        &format!("{path}.allocation_bps"),
                    )?;
                }
            }
        }
        Ok(command)
    }
}

impl PositionGroup {
    fn normalize(&mut self, path: &str, subscriptions: &BTreeSet<&str>) -> Result<(), PlanError> {
        name(
            self.display_name.as_deref(),
            &format!("{path}.display_name"),
        )?;
        require(
            subscriptions.contains(self.trigger.subscription_key.as_str()),
            &format!("{path}.trigger.subscription_key"),
            "expected a declared subscription key",
        )?;
        identifier(
            &self.sizing_policy.valuation_currency,
            &format!("{path}.sizing_policy.valuation_currency"),
        )?;
        require(
            (1..=MAX_LEGS).contains(&self.legs.len()),
            &format!("{path}.legs"),
            "expected 1–8 legs",
        )?;
        let mut keys = BTreeSet::new();
        let mut allocation = 0;
        for (index, leg) in self.legs.iter_mut().enumerate() {
            let path = format!("{path}.legs[{index}]");
            unique_key(&mut keys, &leg.key, &format!("{path}.key"))?;
            name(leg.display_name.as_deref(), &format!("{path}.display_name"))?;
            leg.instrument.normalize(&format!("{path}.instrument"))?;
            let valid_entry = match &leg.instrument.id.product {
                Product::Spot {} | Product::Binary { .. } => leg.entry == Entry::CashPurchase,
                Product::Perpetual {} | Product::Future { .. } => {
                    matches!(leg.entry, Entry::OpenLong | Entry::OpenShort)
                }
            };
            require(
                valid_entry,
                &format!("{path}.entry"),
                "expected cash_purchase for spot or binary, open_long or open_short for derivatives",
            )?;
            let bps_path = format!("{path}.allocation_bps");
            require(
                leg.allocation_bps > 0,
                &bps_path,
                "expected a positive entry allocation",
            )?;
            add_allocation(&mut allocation, leg.allocation_bps, &bps_path)?;
        }
        Ok(())
    }
}

impl Instrument {
    fn normalize(&mut self, path: &str) -> Result<(), PlanError> {
        for (key, value) in [
            ("id.venue", &self.id.venue),
            ("id.network", &self.id.network),
            ("id.native_id", &self.id.native_id),
            ("quote_unit", &self.quote_unit),
            ("settlement_unit", &self.settlement_unit),
        ] {
            identifier(value, &format!("{path}.{key}"))?;
        }
        match &self.id.product {
            Product::Future { expiry_ms } => require(
                (1..=(1 << 53) - 1).contains(expiry_ms),
                &format!("{path}.id.product.expiry_ms"),
                "expected a positive JSON-safe Unix timestamp in milliseconds",
            )?,
            Product::Binary {
                condition_id,
                outcome_token,
            } => {
                identifier(condition_id, &format!("{path}.id.product.condition_id"))?;
                identifier(outcome_token, &format!("{path}.id.product.outcome_token"))?;
            }
            Product::Spot {} | Product::Perpetual {} => {}
        }
        self.multiplier = normalize_multiplier(&self.multiplier)
            .ok_or_else(|| field(&format!("{path}.multiplier"), "expected a positive decimal string with at most 38 integral and 18 fractional digits"))?;
        Ok(())
    }
}

fn decode_schema_version<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<u32, D::Error> {
    decode_field(decoder, "schema_version")
}

fn decode_expiry_ms<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<u64, D::Error> {
    decode_field(decoder, "expiry_ms")
}

fn decode_multiplier<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<String, D::Error> {
    decode_field(decoder, "multiplier")
}

fn decode_allocation_bps<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<u16, D::Error> {
    decode_field(decoder, "allocation_bps")
}

fn decode_fraction_bps<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<u16, D::Error> {
    decode_field(decoder, "fraction_bps")
}

fn decode_field<'de, T, D>(decoder: D, field: &str) -> Result<T, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    T::deserialize(decoder)
        .map_err(|error| serde::de::Error::custom(format_args!("{field}: {error}")))
}

fn normalize_multiplier(text: &str) -> Option<String> {
    let (whole, fraction) = match text.split_once('.') {
        Some((_, "")) => return None,
        Some(parts) => parts,
        None => (text, ""),
    };
    if !(1..=38).contains(&whole.len())
        || fraction.len() > 18
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let whole = whole.trim_start_matches('0');
    let fraction = fraction.trim_end_matches('0');
    match (whole, fraction) {
        ("", "") => None,
        (whole, "") => Some(whole.to_owned()),
        ("", fraction) => Some(format!("0.{fraction}")),
        (whole, fraction) => Some(format!("{whole}.{fraction}")),
    }
}

fn add_allocation(total: &mut u32, bps: u16, path: &str) -> Result<(), PlanError> {
    *total += u32::from(bps);
    require(
        *total <= u32::from(FULL_ALLOCATION_BPS),
        path,
        "expected total allocation at most 10000 basis points",
    )
}

fn unique_key<'a>(keys: &mut BTreeSet<&'a str>, key: &'a str, path: &str) -> Result<(), PlanError> {
    identifier(key, path)?;
    require(keys.insert(key), path, "expected a unique key")
}

fn identifier(value: &str, path: &str) -> Result<(), PlanError> {
    require(
        (1..=128).contains(&value.len())
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:/".contains(&byte)),
        path,
        "expected 1–128 ASCII letters, digits or _-.:/",
    )
}

fn name(value: Option<&str>, path: &str) -> Result<(), PlanError> {
    require(
        value.is_none_or(|name| !name.trim().is_empty() && name.len() <= 128),
        path,
        "expected 1–128 UTF-8 bytes and a non-blank name",
    )
}

fn require(condition: bool, path: &str, expected: &'static str) -> Result<(), PlanError> {
    if condition {
        Ok(())
    } else {
        Err(field(path, expected))
    }
}

fn field(path: &str, expected: &'static str) -> PlanError {
    PlanError::Field {
        field: path.to_owned(),
        expected,
    }
}

fn canonical(plan: &Plan) -> Result<String, PlanError> {
    Ok(Jcs::encode(&Strict::value(&serde_json::to_vec(plan)?)?)?)
}
