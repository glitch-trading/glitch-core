pub(super) mod prediction;
use super::{Sources, ethereum, pairs, recording_level, recording_price, stream::Health};
use crate::{
    Result,
    http::{Response, error},
    markets::{offset_bps, quote, text},
};
use glitch_canon::sha256_hex;
use glitch_feeds::instrument_catalog::{
    Catalog, CatalogAdapter, Instrument as Listing, InstrumentId, Operation, PoolMetadata as Pool,
    Product, TradingState,
};
use glitch_num::Dec;
use serde_json::{Value, json};
use std::collections::BTreeMap;

type Observations = BTreeMap<&'static str, Value>;

fn discover(
    sources: &Sources,
    venue: &str,
    symbol: &str,
    enabled: bool,
    health: Option<&Health>,
    now: i64,
) -> Result<(Listing, Observations)> {
    let pool = sources
        .ethereum
        .as_ref()
        .filter(|_| venue == ethereum::VENUE)
        .and_then(|chain| chain.pool(symbol));
    let (base, quote, perpetual) = match pool {
        Some(p) => (p.base.symbol.into(), p.quote.symbol, false),
        None => pairs::identity(venue, symbol)?,
    };
    let mut latest = Observations::new();
    let required = if pool.is_some() { "pool" } else { "book" };
    let state = match health {
        _ if !enabled => "disabled",
        None => "connecting",
        Some(stream) if stream.state != "live" => stream.blocked_reason.unwrap_or(stream.state),
        Some(stream) => {
            for (&kind, view) in &stream.latest {
                let clock = if kind == "candle" {
                    "end_ms"
                } else {
                    "source_time_ms"
                };
                if ["received_ms", clock].iter().all(|key| {
                    view.get(*key)
                        .and_then(Value::as_i64)
                        .and_then(|t| now.checked_sub(t))
                        .is_some_and(|age| (0..=45000).contains(&age))
                }) {
                    latest.insert(kind, Value::Object((**view).clone()));
                }
            }
            if latest.contains_key(required) {
                "live"
            } else {
                latest.clear();
                if stream.latest.contains_key(required) {
                    "stale"
                } else {
                    "awaiting_snapshot"
                }
            }
        }
    };
    let settlement = if venue == "hyperliquid" {
        "USDC"
    } else {
        quote
    };
    let mut row = Listing::data_listing(
        InstrumentId {
            venue: venue.into(),
            network: "mainnet".into(),
            native_id: match pool {
                Some(p) => p.address.clone(),
                None if venue == "binance" => super::binance::native(symbol).into(),
                None => symbol.into(),
            },
            product: if perpetual {
                Product::Perpetual {}
            } else {
                Product::Spot {}
            },
        },
        base,
        quote.into(),
        vec![Operation::Discovery],
    );
    row.source_state = Some(state);
    if pool.is_some() {
        row.trading_state = TradingState::Disabled;
    }
    if perpetual {
        row.collateral = Some(settlement.into());
    }
    row.pool = pool.map(|p| Pool {
        chain_id: crate::evm_quotes::pools::CHAIN_ID,
        pool_id: p.id.clone(),
        base_token: p.base.address.into(),
        base_decimals: p.base.decimals,
        quote_token: p.quote.address.into(),
        quote_decimals: p.quote.decimals,
    });
    let quotes = latest.contains_key("book")
        || latest
            .get("pool")
            .and_then(|p| p["ladder"].as_array())
            .is_some_and(|rows| {
                rows.iter().any(|r| {
                    ["/bid/status", "/ask/status"]
                        .iter()
                        .any(|key| r.pointer(key).and_then(Value::as_str) == Some("ok"))
                })
            });
    let funding = perpetual
        && latest
            .get("context")
            .is_some_and(|v| v["funding"].is_string());
    for (op, available) in [
        (Operation::Quotes, quotes),
        (Operation::Depth, latest.contains_key("book")),
        (Operation::Trades, latest.contains_key("trade")),
        (Operation::Candles, latest.contains_key("candle")),
        (Operation::Funding, funding),
    ] {
        if available {
            row.operations.push(op);
        }
    }
    Ok((row, latest))
}

fn at_size(latest: &Observations, size: Dec, now: i64) -> Result<Value> {
    let mut result = serde_json::Map::new();
    let source = latest
        .get("book")
        .or_else(|| latest.get("pool"))
        .ok_or("no quote source")?;
    let time = source["source_time_ms"]
        .as_i64()
        .ok_or("missing quote clock")?;
    result.insert("source_time_ms".into(), json!(time));
    result.insert("age_ms".into(), json!(now - time));
    result.insert("sequence".into(), source["sequence"].clone());
    result.insert("size".into(), json!(text(size)));
    for (direction, levels, side) in [("buy", "asks", "ask"), ("sell", "bids", "bid")] {
        let quote_at_size = if let Some(book) = latest.get("book") {
            let rows = book[levels]
                .as_array()
                .ok_or("invalid levels")?
                .iter()
                .map(|v| {
                    recording_level(
                        v["price"].as_str().ok_or("missing price")?,
                        v["size"].as_str().ok_or("missing size")?,
                    )
                })
                .collect::<Result<Vec<_>>>()?;
            quote(&rows, size, Dec::parse("1")?)?.view()
        } else if let Some(pool) = latest.get("pool") {
            let mut value = json!({"status":"size_unavailable"});
            for rung in pool["ladder"].as_array().ok_or("missing ladder")? {
                if recording_price(rung["size"].as_str().ok_or("missing size")?)?
                    .compare(&size)
                    .is_eq()
                {
                    value = rung[side].clone();
                    if let Some(price) = value.get("price").and_then(Value::as_str) {
                        let reference =
                            recording_price(pool["price"].as_str().ok_or("missing reference")?)?;
                        let impact = json!(text(offset_bps(
                            recording_price(price)?.checked_sub(&reference)?,
                            reference
                        )?));
                        value
                            .as_object_mut()
                            .ok_or("invalid quote")?
                            .insert("impact_bps".into(), impact);
                    }
                    break;
                }
            }
            value
        } else {
            return Err("no book".into());
        };
        result.insert(direction.into(), quote_at_size);
    }
    Ok(Value::Object(result))
}

pub(crate) fn canonical_id(id: &InstrumentId) -> Result<String> {
    Ok(sha256_hex(&serde_json::to_vec(id)?))
}

pub(crate) struct Live(Vec<(Listing, Observations)>);

impl CatalogAdapter for Live {
    fn instruments(&self) -> Result<Vec<Listing>> {
        Ok(self.0.iter().map(|(row, _)| row.clone()).collect())
    }
}

pub(crate) fn snapshot(sources: &Sources, now: i64) -> Result<Live> {
    let mut live = Live(Vec::new());
    for (venue, source) in &sources.venues {
        let streams = sources.streams.snapshot(venue);
        for symbol in &source.instruments {
            let health = streams.iter().find(|s| s.is(symbol)).map(|s| &s.health);
            live.0
                .push(discover(sources, venue, symbol, source.real, health, now)?);
        }
    }
    for pin in &sources.outcomes {
        live.0.extend(pin.listings(now));
    }
    Ok(live)
}

pub(crate) fn route(sources: &Sources, query: &str, now: i64) -> Result<Response> {
    if query.len() > 1024 {
        return Ok(error(400, "instrument query exceeds 1024 bytes"));
    }
    let mut id = None;
    let mut size = None;
    let mut has_filters = false;
    let mut preview = None;
    for field in query.split('&').filter(|_| !query.is_empty()) {
        match field.split_once('=') {
            Some(("id", v))
                if id.is_none() && v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                id = Some(v)
            }
            Some(("size", v)) if size.is_none() => {
                let Some(value) = crate::markets::positive(v) else {
                    return Ok(error(400, "expected positive quote size"));
                };
                size = Some(value);
            }
            Some(("revision", v))
                if preview.is_none()
                    && v.len() == 64
                    && v.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                preview = Some(v)
            }
            Some(("id" | "size" | "revision", _)) => {
                return Ok(error(400, "invalid or repeated detail parameter"));
            }
            _ => has_filters = true,
        }
    }
    if (id.is_some() && has_filters) || ((size.is_some() || preview.is_some()) && id.is_none()) {
        return Ok(error(400, "use id with optional size and revision"));
    }
    let live = snapshot(sources, now)?;
    let Some(id) = id else {
        return crate::markets::instruments::page(&[&live], query);
    };
    let catalog = Catalog::discover(&[&live])?;
    for (row, data) in &live.0 {
        if canonical_id(&row.id)? != id {
            continue;
        }
        let revision = catalog.revision();
        let operation = if size.is_some() {
            Operation::Quotes
        } else {
            Operation::Discovery
        };
        if let Err(reason) = catalog.revalidate(preview.unwrap_or(revision), &row.id, &[operation])
        {
            return Ok(error(409, &reason.to_string()));
        }
        let quote = size.map(|size| at_size(data, size, now)).transpose()?;
        return Ok((
            200,
            json!({"revision":revision,"instrument":row,"observations":data,"quote_at_size":quote}),
        ));
    }
    Ok(error(404, "instrument unavailable"))
}

#[cfg(test)]
mod tests;
