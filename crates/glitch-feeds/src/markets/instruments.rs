use glitch_engine::position_plan::{ExecutionPolicy, PositionPlanV2};
use glitch_feeds::instrument_catalog::{Catalog, CatalogAdapter, Instrument, Operation, Product};
use serde_json::{Value, json};

use crate::{
    Result,
    http::{Response, error},
};

use super::MarketData;

pub(super) const PUBLIC_MARKET_OPERATIONS: [Operation; 5] = [
    Operation::Discovery,
    Operation::Quotes,
    Operation::Candles,
    Operation::Depth,
    Operation::Trades,
];

#[derive(Default)]
struct Filters<'a> {
    venue: Option<&'a str>,
    network: Option<&'a str>,
    product: Option<&'a str>,
    base: Option<&'a str>,
    quote: Option<&'a str>,
}

impl Filters<'_> {
    fn matches(&self, row: &Instrument) -> bool {
        let product = match row.id.product {
            Product::Spot {} => "spot",
            Product::Perpetual {} => "perpetual",
            Product::Future { .. } => "future",
            Product::Binary { .. } => "binary",
        };
        [
            (self.venue, row.id.venue.as_str()),
            (self.network, row.id.network.as_str()),
            (self.product, product),
            (self.base, row.base.as_str()),
            (self.quote, row.quote.as_str()),
        ]
        .into_iter()
        .all(|(filter, value)| filter.is_none_or(|filter| filter == value))
    }
}

pub(crate) fn route(markets: Option<&MarketData>, query: &str) -> Result<Response> {
    page(&adapters(markets), query)
}

fn adapters(markets: Option<&MarketData>) -> Vec<&dyn CatalogAdapter> {
    let mut adapters: Vec<&dyn CatalogAdapter> = Vec::new();
    if let Some(markets) = markets {
        if let Some(spot) = &markets.spot {
            adapters.push(spot);
        }
        if let Some(replay) = &markets.replay {
            adapters.push(replay);
        }
        if let Some(recorded) = &markets.recorded {
            adapters.push(recorded);
        }
    }
    adapters
}

pub(crate) fn plan_preview(api: &crate::http::Api, plan: &PositionPlanV2) -> Result<Value> {
    let catalog = Catalog::discover(&adapters(api.markets.as_ref()))?;
    let mut result = preview(&catalog, plan);
    if let Some(sources) = &api.live_sources {
        let live = super::recordings::catalog::snapshot(sources, crate::http::now_ms()?)?;
        result
            .as_object_mut()
            .ok_or("invalid catalog preview")?
            .insert("live".into(), preview(&Catalog::discover(&[&live])?, plan));
    }
    Ok(result)
}

fn preview(catalog: &Catalog, plan: &PositionPlanV2) -> Value {
    let revision = catalog.revision();
    let subscriptions: Vec<_> = plan
        .subscriptions()
        .iter()
        .map(|subscription| {
            let operation = Operation::from(subscription.stream);
            let reason = catalog
                .revalidate_binding(revision, &subscription.instrument, operation)
                .err()
                .map(|error| error.to_string());
            json!({"key": subscription.key, "operation": operation, "reason": reason})
        })
        .collect();
    let legs: Vec<_> = plan
        .groups()
        .iter()
        .flat_map(|group| {
            let operation = match group.execution_policy {
                ExecutionPolicy::SequentialPaper => Operation::PaperModeling,
            };
            group.legs.iter().map(move |leg| {
                let reason = catalog
                    .revalidate_binding(revision, &leg.instrument, operation)
                    .err()
                    .map(|error| error.to_string());
                json!({"group_key": group.key, "key": leg.key, "operation": operation, "reason": reason})
            })
        })
        .collect();
    json!({
        "revision": revision,
        "unavailable_adapters": catalog.unavailable_adapters(),
        "subscriptions": subscriptions,
        "legs": legs,
    })
}

pub(super) fn page(adapters: &[&dyn CatalogAdapter], query: &str) -> Result<Response> {
    if query.len() > 1024 {
        return Ok(error(400, "instrument query exceeds 1024 bytes"));
    }
    let mut filters = Filters::default();
    let mut limit = None;
    let mut cursor = None;
    for parameter in query.split('&').filter(|_| !query.is_empty()) {
        let Some((key, value)) = parameter.split_once('=') else {
            return Ok(error(400, "expected instrument query key=value"));
        };
        let slot = match key {
            "venue" => &mut filters.venue,
            "network" => &mut filters.network,
            "product" => &mut filters.product,
            "base" => &mut filters.base,
            "quote" => &mut filters.quote,
            "limit" => &mut limit,
            "cursor" => &mut cursor,
            _ => {
                return Ok(error(
                    400,
                    "expected venue, network, product, base, quote, limit or cursor",
                ));
            }
        };
        if slot.replace(value).is_some()
            || value.is_empty()
            || value.len() > 128
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Ok(error(400, "invalid or repeated instrument query value"));
        }
    }
    if filters
        .product
        .is_some_and(|kind| !matches!(kind, "spot" | "perpetual" | "future" | "binary"))
    {
        return Ok(error(
            400,
            "expected product spot, perpetual, future or binary",
        ));
    }
    let Some(limit) = limit
        .map_or(Some(50), |value| value.parse::<usize>().ok())
        .filter(|limit| (1..=100).contains(limit))
    else {
        return Ok(error(400, "expected limit between 1 and 100"));
    };

    let catalog = Catalog::discover(adapters)?;
    let rows = catalog
        .instruments()
        .filter(|row| filters.matches(row))
        .collect::<Vec<_>>();
    let token = |offset: usize| {
        let index = offset.to_string();
        let digest = glitch_canon::sha256_parts([
            catalog.revision().as_bytes(),
            index.as_bytes(),
            b":",
            filters.venue.unwrap_or_default().as_bytes(),
            b":",
            filters.network.unwrap_or_default().as_bytes(),
            b":",
            filters.product.unwrap_or_default().as_bytes(),
            b":",
            filters.base.unwrap_or_default().as_bytes(),
            b":",
            filters.quote.unwrap_or_default().as_bytes(),
        ]);
        format!("{index}.{digest}")
    };
    let offset = if let Some(cursor) = cursor {
        let Some(offset) = cursor
            .split_once('.')
            .and_then(|(index, _)| index.parse::<usize>().ok())
            .filter(|offset| *offset > 0 && *offset < rows.len() && cursor == token(*offset))
        else {
            return Ok(error(400, "invalid or stale instrument cursor"));
        };
        offset
    } else {
        0
    };
    let end = (offset + limit).min(rows.len());
    let instruments = rows
        .get(offset..end)
        .ok_or("invalid instrument page bounds")?
        .iter()
        .map(|row| -> Result<Value> {
            let mut value = serde_json::to_value(row)?;
            if row.source_state.is_some() {
                value.as_object_mut().ok_or("invalid instrument")?.insert(
                    "canonical_id".into(),
                    json!(super::recordings::catalog::canonical_id(&row.id)?),
                );
            }
            Ok(value)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((
        200,
        json!({
            "revision": catalog.revision(),
            "unavailable_adapters": catalog.unavailable_adapters(),
            "instruments": instruments,
            "next_cursor": (end < rows.len()).then(|| token(end)),
        }),
    ))
}

#[cfg(test)]
mod tests {
    use glitch_feeds::instrument_catalog::{AdmissionError, InstrumentId, TradingState};

    use super::*;

    struct Synthetic {
        venue: &'static str,
        quotes: bool,
        candles: bool,
        available: bool,
    }

    impl CatalogAdapter for Synthetic {
        fn instruments(&self) -> Result<Vec<Instrument>> {
            if !self.available {
                return Err("synthetic discovery failed".into());
            }
            let listing = |native_id: &str, product, quote: &str| {
                Instrument::data_listing(
                    InstrumentId {
                        venue: self.venue.into(),
                        network: "sandbox".into(),
                        native_id: native_id.into(),
                        product,
                    },
                    "BTC".into(),
                    quote.into(),
                    if self.quotes {
                        vec![Operation::Discovery, Operation::Quotes]
                    } else {
                        vec![Operation::Discovery]
                    },
                )
            };
            let mut outcome = listing(
                "BTC",
                Product::Binary {
                    condition_id: "example-condition".into(),
                    outcome_token: "example-outcome".into(),
                },
                "USDC",
            );
            outcome.trading_state = TradingState::Disabled;
            outcome.expiry_ms = Some(1_800_000_000_000);
            outcome.operations = vec![Operation::Discovery];
            let mut spot = listing("BTC", Product::Spot {}, "USD");
            if self.candles {
                spot.operations.push(Operation::Candles);
            }
            Ok(vec![
                listing("pool-btc", Product::Spot {}, "USDC"),
                spot,
                listing("BTC", Product::Perpetual {}, "USDT"),
                outcome,
            ])
        }
    }

    const DATA: Synthetic = Synthetic {
        venue: "synthetic",
        quotes: true,
        candles: true,
        available: true,
    };
    const OTHER: Synthetic = Synthetic {
        venue: "synthetic-other",
        ..DATA
    };

    #[test]
    fn search_keeps_products_and_quote_units_distinct() -> Result<()> {
        for (product, quote) in [("spot", "USD"), ("perpetual", "USDT"), ("binary", "USDC")] {
            let (status, body) = page(
                &[&DATA],
                &format!("base=BTC&product={product}&quote={quote}"),
            )?;
            assert_eq!(status, 200);
            let rows = body
                .get("instruments")
                .and_then(Value::as_array)
                .ok_or("missing rows")?;
            assert_eq!(rows.len(), 1);
            let row = rows.first().ok_or("missing instrument")?;
            assert_eq!(row.pointer("/id/native_id"), Some(&json!("BTC")));
            assert_eq!(row.pointer("/id/product/kind"), Some(&json!(product)));
            assert_eq!(row.get("quote"), Some(&json!(quote)));
            assert_eq!(row.get("minimum_notional"), Some(&Value::Null));
        }
        let (_, pool) = page(&[&DATA], "product=spot&quote=USDC")?;
        assert_eq!(
            pool.pointer("/instruments/0/operations"),
            Some(&json!(["discovery", "quotes"]))
        );
        let (_, outcome) = page(&[&DATA], "product=binary")?;
        assert_eq!(
            outcome.pointer("/instruments/0/trading_state"),
            Some(&json!("disabled"))
        );
        assert_eq!(
            outcome.pointer("/instruments/0/expiry_ms"),
            Some(&json!(1_800_000_000_000_u64))
        );
        Ok(())
    }

    #[test]
    fn pagination_binds_revision_and_filters_and_preserves_order() -> Result<()> {
        let (_, all) = page(&[&OTHER, &DATA], "base=BTC")?;
        let (_, first) = page(&[&DATA, &OTHER], "base=BTC&limit=3")?;
        let cursor = first
            .get("next_cursor")
            .and_then(Value::as_str)
            .ok_or("missing cursor")?;
        let (status, second) = page(&[&OTHER, &DATA], &format!("base=BTC&cursor={cursor}"))?;
        assert_eq!(status, 200);
        assert_eq!(second.get("next_cursor"), Some(&Value::Null));
        assert_eq!(first.get("revision"), second.get("revision"));
        let items = |body: &serde_json::Value| {
            body.get("instruments")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        assert_eq!(items(&all), [items(&first), items(&second)].concat());
        assert_eq!(
            page(&[&DATA, &OTHER], &format!("quote=USD&cursor={cursor}"))?.0,
            400
        );
        assert_eq!(page(&[&DATA], &format!("base=BTC&cursor={cursor}"))?.0, 400);
        Ok(())
    }

    #[test]
    fn failed_discovery_removes_only_the_failed_adapter() -> Result<()> {
        let failed = Synthetic {
            available: false,
            ..DATA
        };
        let (_, previous) = page(&[&DATA, &OTHER], "")?;
        let (status, current) = page(&[&failed, &OTHER], "")?;
        assert_eq!(status, 200);
        assert_ne!(previous.get("revision"), current.get("revision"));
        let (_, expected) = page(&[&OTHER], "")?;
        assert_eq!(current.get("unavailable_adapters"), Some(&json!(1)));
        assert_eq!(current.get("revision"), expected.get("revision"));
        assert_eq!(current.get("instruments"), expected.get("instruments"));
        Ok(())
    }

    #[test]
    fn data_only_operations_and_stale_previews_are_rejected() -> Result<()> {
        let original = Catalog::discover(&[&DATA])?;
        let pool = original
            .instruments()
            .find(|row| row.id.native_id == "pool-btc")
            .ok_or("missing pool")?;
        let revision = original.revision();
        assert_eq!(
            original.revalidate(revision, &pool.id, &[Operation::Quotes]),
            Ok(())
        );
        assert_eq!(
            original.revalidate(revision, &pool.id, &[Operation::LimitOrder]),
            Err(AdmissionError::Unsupported(Operation::LimitOrder))
        );
        let changed = Synthetic {
            quotes: false,
            ..DATA
        };
        let refreshed = Catalog::discover(&[&changed])?;
        assert_eq!(
            refreshed.revalidate(revision, &pool.id, &[Operation::Quotes]),
            Err(AdmissionError::RevisionChanged)
        );
        assert_eq!(
            refreshed.revalidate(refreshed.revision(), &pool.id, &[Operation::Quotes]),
            Err(AdmissionError::Unsupported(Operation::Quotes))
        );
        Ok(())
    }

    #[test]
    fn plan_preview_accepts_data_inputs_and_reports_unsupported_legs() -> Result<()> {
        let corpus: Value = serde_json::from_str(include_str!(
            "../../../glitch-engine/fixtures/position-plan-v2/corpus.json"
        ))?;
        let mut fixture = corpus
            .pointer("/valid/one_leg/plan")
            .cloned()
            .ok_or("missing one-leg plan fixture")?;
        let binding = json!({
            "id": {
                "venue": DATA.venue, "network": "sandbox", "native_id": "BTC",
                "product": {"kind": "spot"},
            },
            "quote_unit": "USD", "settlement_unit": "USD", "multiplier": "1",
        });
        for (path, value) in [
            ("/subscriptions/0/instrument", binding.clone()),
            ("/groups/0/legs/0/instrument", binding),
            ("/groups/0/legs/0/entry", json!("cash_purchase")),
        ] {
            *fixture
                .pointer_mut(path)
                .ok_or("missing binding fixture field")? = value;
        }
        let plan = PositionPlanV2::from_json(&serde_json::to_vec(&fixture)?)?;
        let catalog = Catalog::discover(&[&DATA])?;
        let result = preview(&catalog, &plan);
        let subscription_reason = "/subscriptions/0/reason";
        assert_eq!(
            result.pointer("/subscriptions/0/operation"),
            Some(&json!("candles"))
        );
        assert_eq!(result.pointer(subscription_reason), Some(&Value::Null));
        assert_eq!(
            result.pointer("/legs/0/operation"),
            Some(&json!("paper_modeling"))
        );
        assert_eq!(
            result.pointer("/legs/0/reason"),
            Some(&json!("instrument does not support PaperModeling"))
        );

        *fixture
            .pointer_mut("/subscriptions/0/instrument/quote_unit")
            .ok_or("missing subscription quote unit")? = json!("USDC");
        let mismatched = PositionPlanV2::from_json(&serde_json::to_vec(&fixture)?)?;
        assert_eq!(
            preview(&catalog, &mismatched).pointer(subscription_reason),
            Some(&json!("instrument quote unit differs from the plan"))
        );

        let refreshed = Catalog::discover(&[&Synthetic {
            candles: false,
            ..DATA
        }])?;
        let revision = result
            .get("revision")
            .and_then(Value::as_str)
            .ok_or("missing preview revision")?;
        let subscription = plan.subscriptions().first().ok_or("missing subscription")?;
        assert_eq!(
            refreshed.revalidate_binding(revision, &subscription.instrument, Operation::Candles),
            Err(AdmissionError::RevisionChanged)
        );
        assert_eq!(
            preview(&refreshed, &plan).pointer(subscription_reason),
            Some(&json!("instrument does not support Candles"))
        );
        Ok(())
    }
}
