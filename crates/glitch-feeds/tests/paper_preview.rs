#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::{collections::BTreeMap, num::NonZeroUsize};

use glitch_engine::group_sizing::{Account, LegSnapshot};
use glitch_engine::position_plan::PositionPlanV2;
use glitch_feeds::instrument_catalog::{Catalog, CatalogAdapter, Instrument, Operation};
use glitch_feeds::paper_preview::{
    PreviewBlocker, PreviewContext, PreviewRegistry, PreviewRequest,
};
use glitch_num::Dec;
use serde_json::{Value, json};

struct Listings(Vec<Instrument>);

impl CatalogAdapter for Listings {
    fn instruments(&self) -> Result<Vec<Instrument>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.0.clone())
    }
}

#[test]
fn preview_binds_reviewed_inputs_and_start_rechecks_sizing() {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../glitch-engine/fixtures/position-plan-v2/corpus.json"
    ))
    .unwrap();
    let plan = PositionPlanV2::from_json(
        &serde_json::to_vec(&corpus["valid"]["one_leg"]["plan"]).unwrap(),
    )
    .unwrap();
    let group = &plan.groups()[0];
    let leg = &group.legs[0];
    let subscription = &plan.subscriptions()[0];
    let catalog = Catalog::discover(&[&Listings(vec![
        Instrument::data_listing(
            subscription.instrument.id.clone(),
            "BTC".into(),
            "USD".into(),
            vec![Operation::Candles],
        ),
        Instrument::data_listing(
            leg.instrument.id.clone(),
            "BTC".into(),
            "USD".into(),
            vec![Operation::PaperModeling],
        ),
    ])])
    .unwrap();
    let withdrawn = Catalog::discover(&[]).unwrap();
    let dec = |text| Dec::parse(text).unwrap();
    let snapshot = LegSnapshot {
        instrument_id: leg.instrument.id.clone(),
        account: "custody-a".into(),
        price: dec("100"),
        observed_ms: 100,
        quantity_step: dec("1"),
        minimum_quantity: dec("1"),
        minimum_quote_notional: dec("1"),
        confirmed_quantity: dec("0"),
        has_open_orders: false,
        margin_rate: dec("1"),
        fee_rate: dec("0"),
        funding_rate_buffer: dec("0"),
    };
    let snapshots = BTreeMap::from([(leg.key.clone(), snapshot)]);
    let accounts = BTreeMap::from([(
        "custody-a".into(),
        Account {
            settlement_unit: "USD".into(),
            available: dec("1000"),
        },
    )]);
    let empty = BTreeMap::new();
    let aliases = BTreeMap::from([("paper-a".into(), "custody-a".into())]);
    let mut context = PreviewContext {
        strategy_id: "fixture",
        strategy_version: "version-a",
        runner_revision: "runner-a",
        plan: &plan,
        catalog: &catalog,
        max_budget: dec("1000"),
        aliases: &aliases,
        snapshots: &snapshots,
        accounts: &accounts,
        fx: &empty,
        now_ms: 100,
        max_age_ms: 10,
        ttl_ms: 20,
    };
    let wire = json!({
        "schema_version": 1,
        "strategy_id": "fixture",
        "strategy_version": "version-a",
        "plan_hash": glitch_canon::sha256_hex(plan.to_canonical_json().unwrap().as_bytes()),
        "runner_revision": "runner-a",
        "group_key": group.key,
        "account_aliases": {leg.key.clone(): "paper-a"},
        "group_budget": "1000",
        "mode": "paper",
        "policy": "sequential_paper"
    });
    let mut invalid = wire.clone();
    invalid["mode"] = json!("live");
    assert!(PreviewRequest::decode(&serde_json::to_vec(&invalid).unwrap()).is_err());
    invalid = wire.clone();
    invalid["instrument"] = json!("override");
    assert!(PreviewRequest::decode(&serde_json::to_vec(&invalid).unwrap()).is_err());

    let registry = PreviewRegistry::new(NonZeroUsize::MIN);
    let issue = |context: &PreviewContext<'_>, operator, reference| {
        let request = PreviewRequest::decode(&serde_json::to_vec(&wire).unwrap()).unwrap();
        registry.issue(context, operator, request, reference)
    };
    let start =
        |context: &PreviewContext<'_>| registry.check_start(context, "operator-a", "opaque-a");
    assert!(matches!(
        issue(&context, " ", "opaque-a".into()),
        Err(PreviewBlocker::InvalidRequest)
    ));
    let response = issue(&context, "operator-a", "opaque-a".into()).unwrap();
    let response = serde_json::to_value(response).unwrap();
    assert_eq!(response["preview_ref"], "opaque-a");
    assert!(matches!(
        registry.check_start(&context, "operator-b", "opaque-a"),
        Err(PreviewBlocker::UnknownPreview)
    ));
    assert!(matches!(
        registry.check_start(&context, "operator-a", "unknown"),
        Err(PreviewBlocker::UnknownPreview)
    ));
    assert!(matches!(
        issue(&context, "operator-b", "opaque-a".into()),
        Err(PreviewBlocker::Conflict)
    ));
    assert!(matches!(
        issue(&context, "operator-a", "opaque-b".into()),
        Err(PreviewBlocker::Unavailable)
    ));
    assert_eq!(response["expires_ms"], 120);
    assert_eq!(response["legs"][0]["quantity_delta"], "-3");
    assert!(start(&context).is_ok());

    let mut repriced = snapshots.clone();
    repriced.get_mut(&leg.key).unwrap().price = dec("150");
    context.snapshots = &repriced;
    assert!(
        start(&context).unwrap()[0]
            .delta
            .compare(&dec("-2"))
            .is_eq()
    );
    context.snapshots = &snapshots;

    context.max_budget = dec("2000");
    assert_eq!(start(&context).unwrap_err(), PreviewBlocker::Conflict);
    context.max_budget = dec("1000");
    context.now_ms = 120;
    assert_eq!(start(&context).unwrap_err(), PreviewBlocker::Expired);
    context.now_ms = 111;
    assert_eq!(start(&context).unwrap_err(), PreviewBlocker::StaleData);
    context.now_ms = 100;
    context.runner_revision = "runner-b";
    assert_eq!(start(&context).unwrap_err(), PreviewBlocker::Conflict);
    context.runner_revision = "runner-a";
    context.strategy_version = "version-b";
    assert_eq!(start(&context).unwrap_err(), PreviewBlocker::Conflict);
    context.strategy_version = "version-a";
    context.catalog = &withdrawn;
    assert_eq!(start(&context).unwrap_err(), PreviewBlocker::Conflict);
    assert!(matches!(
        issue(&context, "operator-a", "withdrawn-reference".into()),
        Err(PreviewBlocker::UnsupportedCapability)
    ));
    context.catalog = &catalog;
    let revoked = BTreeMap::new();
    context.aliases = &revoked;
    assert_eq!(
        start(&context).unwrap_err(),
        PreviewBlocker::UnsupportedAccount
    );
    context.aliases = &aliases;
    let short = BTreeMap::from([(
        "custody-a".into(),
        Account {
            settlement_unit: "USD".into(),
            available: dec("299"),
        },
    )]);
    context.accounts = &short;
    assert_eq!(
        start(&context).unwrap_err(),
        PreviewBlocker::InsufficientBalance
    );

    let mut refreshed = snapshots.clone();
    refreshed.get_mut(&leg.key).unwrap().observed_ms = 120;
    context.snapshots = &refreshed;
    context.accounts = &accounts;
    context.now_ms = 120;
    assert!(issue(&context, "operator-a", "opaque-b".into()).is_ok());
    assert!(matches!(
        start(&context),
        Err(PreviewBlocker::UnknownPreview)
    ));
    assert!(
        registry
            .check_start(&context, "operator-a", "opaque-b")
            .is_ok()
    );
}
