use std::fmt;

use glitch_journal::{Binding, Intent, Journal, Market, Observation, Outcome, SendPermit};
use glitch_num::{Dec, Instrument, Lots, Price, Qty, RoundingMode, Ticks};
use glitch_risk::{
    account::{AccountSnapshot, ClockSample, Network, Side, Venue},
    reduce_only,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{OrderOutcome, OrderResponseError, TimeInForce, parse_order_response};

pub struct ReduceIoc<'a> {
    pub client_id: &'a str,
    pub side: Side,
    pub quantity: Qty,
    pub limit: Price,
}

const BTC_SIZE_DECIMALS: u8 = 5;
const METADATA_MAX_AGE_SECONDS: u32 = 60;

pub struct BtcPerpMeta {
    network: Network,
    asset: u32,
    received: ClockSample,
}

impl BtcPerpMeta {
    pub fn from_meta(
        body: &[u8],
        network: Network,
        received: ClockSample,
    ) -> Result<Self, ReduceIocError> {
        #[derive(Deserialize)]
        struct Meta {
            universe: Vec<Asset>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Asset {
            name: String,
            sz_decimals: u8,
            #[serde(default)]
            is_delisted: bool,
        }
        let meta: Meta = serde_json::from_slice(body).map_err(|_| ReduceIocError::Metadata)?;
        let mut matches = meta
            .universe
            .iter()
            .enumerate()
            .filter(|(_, asset)| asset.name == "BTC");
        let (Some((index, asset)), None) = (matches.next(), matches.next()) else {
            return Err(ReduceIocError::Metadata);
        };
        if asset.is_delisted || asset.sz_decimals != BTC_SIZE_DECIMALS {
            return Err(ReduceIocError::Metadata);
        }
        Ok(Self {
            network,
            asset: u32::try_from(index).map_err(|_| ReduceIocError::Metadata)?,
            received,
        })
    }
}

#[derive(Debug)]
pub enum ReduceIocError {
    Preflight,
    Metadata,
    JournalPrecision,
    Journal(glitch_journal::Error),
    Rejected,
    Unknown,
}

impl From<glitch_journal::Error> for ReduceIocError {
    fn from(error: glitch_journal::Error) -> Self {
        Self::Journal(error)
    }
}

impl fmt::Display for ReduceIocError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Preflight => "BTC reduce-only IOC preflight failed",
            Self::Metadata => {
                "BTC perpetual metadata is missing, stale, unsupported or for another network"
            }
            Self::JournalPrecision => "journaled BTC price or size exceeds the allowed precision",
            Self::Journal(_) => "exit journal refused the operation; inspect journal state",
            Self::Rejected => "exchange rejected the exit",
            Self::Unknown => "exit outcome unknown; reconcile by client order ID",
        })
    }
}

impl std::error::Error for ReduceIocError {}

pub fn submit_reduce_ioc(
    journal: &mut Journal,
    snapshot: &AccountSnapshot,
    meta: &BtcPerpMeta,
    now: ClockSample,
    order: ReduceIoc<'_>,
    mock_send: impl FnOnce(&Value) -> Option<Vec<u8>>,
) -> Result<OrderOutcome, ReduceIocError> {
    let binding = journal.binding();
    if !valid_client_id(order.client_id)
        || !testnet_binding(binding)
        || snapshot.binding.network() != Network::Testnet
        || binding.account() != snapshot.binding.address()
        || snapshot.venue != Venue::Default
        || !snapshot.started.check_elapsed(snapshot.clock.received, 5)
    {
        return Err(ReduceIocError::Preflight);
    }
    snapshot
        .check(&snapshot.binding, now, 5)
        .and_then(|()| reduce_only::check(snapshot, "BTC", order.side, order.quantity))
        .map_err(|_| ReduceIocError::Preflight)?;
    if meta.network != Network::Testnet
        || !meta.received.check_elapsed(now, METADATA_MAX_AGE_SECONDS)
    {
        return Err(ReduceIocError::Metadata);
    }

    let price = *order.limit.as_dec();
    let quantity = *order.quantity.as_dec();
    let (price_text, quantity_text) = btc_wire_values(order.limit, order.quantity)?;

    let side = match order.side {
        Side::Buy => glitch_journal::Side::Buy,
        Side::Sell => glitch_journal::Side::Sell,
    };
    let intent = Intent::new(order.client_id, "BTC", side, price, quantity, true)?;
    let permit = journal.record_intent(&intent)?;
    let reply = dispatch(permit, meta.asset, &price_text, &quantity_text, mock_send);
    let response = reply.ok_or(OrderResponseError::Unknown).and_then(|body| {
        parse_order_response(
            &body,
            order.client_id,
            order.side,
            TimeInForce::Ioc,
            order.quantity,
            order.limit,
        )
    });
    let outcome = match response {
        Ok(_) => Outcome::Accepted,
        Err(OrderResponseError::Rejected) => Outcome::Rejected,
        Err(OrderResponseError::Unknown) => Outcome::Unknown,
    };
    journal.mark(order.client_id, outcome)?;
    response.map_err(|error| match error {
        OrderResponseError::Rejected => ReduceIocError::Rejected,
        OrderResponseError::Unknown => ReduceIocError::Unknown,
    })
}

fn dispatch(
    permit: SendPermit<'_>,
    asset: u32,
    price: &str,
    quantity: &str,
    mock_send: impl FnOnce(&Value) -> Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    let intent = permit.intent();
    mock_send(&json!({
        "a": asset, "b": intent.side() == glitch_journal::Side::Buy,
        "p": price, "s": quantity, "r": intent.reduce_only(),
        "t": {"limit": {"tif": "Ioc"}}, "c": intent.client_id(),
    }))
}

pub fn reconcile_reduce_ioc(
    journal: &mut Journal,
    client_id: &str,
    mock_lookup: impl FnOnce(&Binding, &str) -> Option<Observation>,
) -> Result<(), ReduceIocError> {
    if !testnet_binding(journal.binding())
        || !valid_client_id(client_id)
        || journal.halt_reason()?.is_some()
        || !journal.unresolved()?.iter().any(|id| id == client_id)
    {
        return Err(ReduceIocError::Preflight);
    }
    let intent = journal.intent(client_id)?;
    if intent.instrument() != "BTC" || !intent.reduce_only() {
        return Err(ReduceIocError::Preflight);
    }
    let limit = Price::new(intent.price()).map_err(|_| ReduceIocError::Preflight)?;
    let quantity = Qty::new(intent.quantity()).map_err(|_| ReduceIocError::Preflight)?;
    btc_wire_values(limit, quantity).map_err(|_| ReduceIocError::JournalPrecision)?;

    let observation = mock_lookup(journal.binding(), client_id).ok_or(ReduceIocError::Unknown)?;
    journal.reconcile(client_id, observation)?;
    Ok(())
}

fn testnet_binding(binding: &Binding) -> bool {
    binding.market() == Market::Hyperliquid && binding.network() == "testnet"
}

fn valid_client_id(id: &str) -> bool {
    id.strip_prefix("0x").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn btc_wire_values(limit: Price, quantity: Qty) -> Result<(String, String), ReduceIocError> {
    const PERP_DECIMALS: i32 = 6;
    const PRICE_SIGNIFICANT_DIGITS: i64 = 5;
    let btc = Instrument::new("BTC", BTC_SIZE_DECIMALS).map_err(|_| ReduceIocError::Preflight)?;
    let price_exponent = i32::from(btc.sz_decimals()) - PERP_DECIMALS;
    let price = *limit.as_dec();
    let significant_exponent = i32::try_from(price.digit_bounds().1 + 1 - PRICE_SIGNIFICANT_DIGITS)
        .map_err(|_| ReduceIocError::Preflight)?;
    let tick_exponent = significant_exponent.clamp(price_exponent, 0);
    Ticks::from_dec_exact(&limit, tick_exponent).map_err(|_| ReduceIocError::Preflight)?;
    Lots::from_dec_exact(&quantity, btc.lot_exponent()).map_err(|_| ReduceIocError::Preflight)?;
    Ok((
        exact_wire_decimal(price, price_exponent)?,
        exact_wire_decimal(*quantity.as_dec(), btc.lot_exponent())?,
    ))
}

fn exact_wire_decimal(value: Dec, exponent: i32) -> Result<String, ReduceIocError> {
    let fixed = value
        .quantize(exponent, RoundingMode::Down)
        .map_err(|_| ReduceIocError::Preflight)?
        .to_canonical_string();
    let text = if fixed.contains('.') {
        fixed.trim_end_matches('0').trim_end_matches('.')
    } else {
        &fixed
    };
    // keep: A valid tick or lot can still be changed by wire formatting. Check the final text before dispatch.
    if !text
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'.')
        || !Dec::parse(text).is_ok_and(|parsed| parsed.compare(&value).is_eq())
    {
        return Err(ReduceIocError::Preflight);
    }
    Ok(text.into())
}
