use std::collections::{BTreeMap, BTreeSet};

use glitch_num::{Dec, py_context::PyContext};
use glitch_risk::account::{CrossMargin, OpenOrder, OrderIdentity, Side, Venue, check_bounded};
use glitch_risk::leverage::{LeverageSetting, MarginMode, PositionMargin};
use serde_json::{Map, Value};

use super::{ReadError, error};

struct Fields<'a>(&'a Map<String, Value>);

impl<'a> Fields<'a> {
    fn new(value: &'a Value, required: &str, optional: &str) -> Result<Self, ReadError> {
        let malformed = || {
            ReadError(format!(
                "Malformed account fields; required: {required}; optional: {optional}"
            ))
        };
        let row = value.as_object().ok_or_else(malformed)?;
        if !required.split_whitespace().all(|key| row.contains_key(key))
            || row.keys().any(|key| {
                !required
                    .split_whitespace()
                    .chain(optional.split_whitespace())
                    .any(|allowed| allowed == key)
            })
        {
            return Err(malformed());
        }
        Ok(Self(row))
    }

    fn get(&self, key: &str) -> &'a Value {
        self.0.get(key).unwrap_or(&Value::Null)
    }
}

fn array(value: &Value) -> Result<&Vec<Value>, ReadError> {
    value
        .as_array()
        .ok_or_else(|| error("Expected account array"))
}

pub(super) fn decimal(value: &Value, name: &str, positive: bool) -> Result<Dec, ReadError> {
    let text = value
        .as_str()
        .ok_or_else(|| ReadError(format!("{name} must be a decimal string or Decimal")))?;
    let parsed =
        Dec::parse(text.trim()).map_err(|_| ReadError(format!("{name} must be finite")))?;
    check_bounded(parsed, name, positive)
}

fn nonnegative(row: &Fields<'_>, name: &str) -> Result<Dec, ReadError> {
    let amount = decimal(row.get(name), name, false)?;
    if amount.compare(&Dec::parse("0")?).is_lt() {
        return Err(ReadError(format!("{name} must be nonnegative")));
    }
    Ok(amount)
}

fn timestamp(value: &Value) -> Result<i64, ReadError> {
    value
        .as_i64()
        .filter(|stamp| (0..=253_402_300_799_999).contains(stamp))
        .ok_or_else(|| error("Exchange timestamp must be a nonnegative epoch millisecond integer"))
}

pub(super) fn symbol(value: &Value, venue: Venue) -> Result<&str, ReadError> {
    let valid = value.as_str().filter(|full| {
        let bare = match venue {
            Venue::Default => Some(*full),
            Venue::Xyz => full.strip_prefix("xyz:"),
        };
        bare.is_some_and(|bare| {
            bare.len() <= 32
                && bare
                    .bytes()
                    .next()
                    .is_some_and(|first| first.is_ascii_alphanumeric())
                && bare
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
    });
    let label = match venue {
        Venue::Default => "default",
        Venue::Xyz => "xyz",
    };
    valid.ok_or_else(|| ReadError(format!("Expected a {label} perpetual symbol")))
}

pub(super) struct NativeState {
    pub equity: Dec,
    pub positions: BTreeMap<String, Dec>,
    pub marks: BTreeMap<String, Dec>,
    pub margins: BTreeMap<String, PositionMargin>,
    pub cross: CrossMargin,
    pub at: i64,
    pub withdrawable: Dec,
}

fn summary<'a>(root: &Fields<'a>, name: &str) -> Result<(Dec, Dec), ReadError> {
    let row = Fields::new(
        root.get(name),
        "accountValue totalMarginUsed totalNtlPos totalRawUsd",
        "",
    )?;
    let account_value = decimal(row.get("accountValue"), "accountValue", false)?;
    nonnegative(&row, "totalMarginUsed")?;
    let notional = nonnegative(&row, "totalNtlPos")?;
    decimal(row.get("totalRawUsd"), "totalRawUsd", false)?;
    Ok((account_value, notional))
}

pub(super) fn state(value: &Value, venue: Venue) -> Result<NativeState, ReadError> {
    let root = Fields::new(
        value,
        "assetPositions crossMaintenanceMarginUsed crossMarginSummary marginSummary time withdrawable",
        "",
    )?;
    let maintenance_used = nonnegative(&root, "crossMaintenanceMarginUsed")?;
    let withdrawable = nonnegative(&root, "withdrawable")?;
    let (account_value, _) = summary(&root, "crossMarginSummary")?;
    let (equity, total_notional) = summary(&root, "marginSummary")?;
    let equity = check_bounded(equity, "equity", true)?;
    let zero = Dec::parse("0")?;
    let context = PyContext::default28();
    let mut total = zero;
    let mut positions = BTreeMap::new();
    let mut marks = BTreeMap::new();
    let mut margins = BTreeMap::new();
    for raw in array(root.get("assetPositions"))? {
        let envelope = Fields::new(raw, "position type", "")?;
        if envelope.get("type") != "oneWay" {
            return Err(error("Unsupported position mode"));
        }
        let row = Fields::new(
            envelope.get("position"),
            "coin cumFunding entryPx leverage liquidationPx marginUsed maxLeverage positionValue returnOnEquity szi unrealizedPnl",
            "",
        )?;
        let symbol = symbol(row.get("coin"), venue)?;
        if positions.contains_key(symbol) {
            return Err(error("Duplicate position symbol"));
        }
        let size = decimal(row.get("szi"), "position size", false)?;
        let value = decimal(row.get("positionValue"), "position value", false)?;
        if size.compare(&zero).is_eq() || !value.compare(&zero).is_gt() {
            return Err(error("Position must have nonzero size and positive value"));
        }
        margins.insert(symbol.to_owned(), position_margin(&row, value)?);
        let magnitude = if size.compare(&zero).is_lt() {
            zero.checked_sub(&size)?
        } else {
            size
        };
        marks.insert(symbol.to_owned(), context.div(&value, &magnitude)?);
        positions.insert(symbol.to_owned(), size);
        total = context.add(&total, &value)?;
    }
    if !total.compare(&total_notional).is_eq() {
        return Err(error(
            "Account position total does not match the complete position list",
        ));
    }
    Ok(NativeState {
        equity,
        positions,
        marks,
        margins,
        cross: CrossMargin {
            account_value,
            maintenance_used,
        },
        at: timestamp(root.get("time"))?,
        withdrawable,
    })
}

fn position_margin(row: &Fields<'_>, position_value: Dec) -> Result<PositionMargin, ReadError> {
    if !row.get("entryPx").is_null() {
        decimal(row.get("entryPx"), "entryPx", true)?;
    }
    let liquidation_price = match row.get("liquidationPx") {
        Value::Null => None,
        price => Some(decimal(price, "liquidationPx", true)?),
    };
    for name in ["marginUsed", "returnOnEquity", "unrealizedPnl"] {
        decimal(row.get(name), name, false)?;
    }
    let funding = Fields::new(row.get("cumFunding"), "allTime sinceChange sinceOpen", "")?;
    for value in funding.0.values() {
        decimal(value, "cumulative funding", false)?;
    }
    let max_leverage = positive_integer(row.get("maxLeverage"))
        .ok_or_else(|| error("Malformed maximum leverage"))?;
    Ok(PositionMargin {
        setting: leverage_setting(row.get("leverage"))?,
        max_leverage,
        position_value,
        liquidation_price,
    })
}

fn leverage_setting(value: &Value) -> Result<LeverageSetting, ReadError> {
    let leverage = Fields::new(value, "type value", "rawUsd")?;
    let mode = match leverage.get("type").as_str() {
        Some("cross") => MarginMode::Cross,
        Some("isolated") => MarginMode::Isolated,
        _ => return Err(error("Malformed leverage")),
    };
    let value =
        positive_integer(leverage.get("value")).ok_or_else(|| error("Malformed leverage"))?;
    if let Some(raw) = leverage.0.get("rawUsd") {
        decimal(raw, "isolated raw USD", false)?;
    }
    Ok(LeverageSetting {
        mode,
        leverage: value,
    })
}

pub(super) fn active_leverage(
    value: &Value,
    user: &str,
    coin: &str,
) -> Result<LeverageSetting, ReadError> {
    let row = Fields::new(
        value,
        "availableToTrade coin leverage markPx maxTradeSzs user",
        "",
    )?;
    let same_user = row
        .get("user")
        .as_str()
        .is_some_and(|reported| reported.eq_ignore_ascii_case(user));
    if !same_user || row.get("coin").as_str() != Some(coin) {
        return Err(error(
            "User leverage response names another account or coin",
        ));
    }
    decimal(row.get("markPx"), "markPx", true)?;
    for name in ["availableToTrade", "maxTradeSzs"] {
        let pair = array(row.get(name))?;
        if pair.len() != 2 {
            return Err(ReadError(format!(
                "{name} must hold a buy and a sell amount"
            )));
        }
        for amount in pair {
            if decimal(amount, name, false)?
                .compare(&Dec::parse("0")?)
                .is_lt()
            {
                return Err(ReadError(format!("{name} must be nonnegative")));
            }
        }
    }
    leverage_setting(row.get("leverage"))
}

fn positive_integer(value: &Value) -> Option<u32> {
    value
        .as_u64()
        .and_then(|number| u32::try_from(number).ok())
        .filter(|number| *number > 0)
}

pub(super) fn orders(value: &Value, at: i64, venue: Venue) -> Result<Vec<OpenOrder>, ReadError> {
    let mut seen_oids = BTreeSet::new();
    let mut by_exposure_id = BTreeMap::new();
    for raw in array(value)? {
        let row = Fields::new(
            raw,
            "coin isPositionTpsl isTrigger limitPx oid orderType origSz reduceOnly side sz timestamp triggerCondition triggerPx",
            "cloid children tif",
        )?;
        let symbol = symbol(row.get("coin"), venue)?.to_owned();
        let oid = row
            .get("oid")
            .as_u64()
            .filter(|oid| seen_oids.insert(*oid))
            .ok_or_else(|| error("Invalid or duplicate exchange order ID"))?;
        let side = match row.get("side").as_str() {
            Some("B") => Side::Buy,
            Some("A") => Side::Sell,
            _ => return Err(error("Malformed order side or reduceOnly")),
        };
        let reduce_only = row
            .get("reduceOnly")
            .as_bool()
            .ok_or_else(|| error("Malformed order side or reduceOnly"))?;
        if row.get("isTrigger").as_bool() != Some(false)
            || row.get("isPositionTpsl").as_bool() != Some(false)
            || row.get("orderType") != "Limit"
            || row.get("triggerCondition") != "N/A"
            || !decimal(row.get("triggerPx"), "trigger price", false)?
                .compare(&Dec::parse("0")?)
                .is_eq()
            || row
                .0
                .get("children")
                .is_some_and(|children| !children.as_array().is_some_and(Vec::is_empty))
            || !(row.get("tif").is_null() || matches!(row.get("tif").as_str(), Some("Gtc" | "Alo")))
        {
            return Err(error("Unsupported conditional or non-limit open order"));
        }
        if timestamp(row.get("timestamp"))? > at {
            return Err(error("Open order timestamp is in the future"));
        }
        let size = decimal(row.get("sz"), "remaining size", true)?;
        if size
            .compare(&decimal(row.get("origSz"), "original size", true)?)
            .is_gt()
        {
            return Err(error("Remaining order size exceeds original size"));
        }
        let cloid = match row.get("cloid") {
            Value::Null => None,
            Value::String(cloid) => Some(cloid.as_str()),
            _ => return Err(error("Malformed client order ID")),
        };
        let identity = OrderIdentity::new(oid, cloid)?;
        let exposure_id = identity.exposure_id();
        if by_exposure_id.contains_key(&exposure_id) {
            return Err(error("Duplicate open-order client ID"));
        }
        by_exposure_id.insert(
            exposure_id,
            OpenOrder {
                identity,
                symbol,
                side,
                size,
                limit_price: decimal(row.get("limitPx"), "limit price", true)?,
                reduce_only,
            },
        );
    }
    Ok(by_exposure_id.into_values().collect())
}
