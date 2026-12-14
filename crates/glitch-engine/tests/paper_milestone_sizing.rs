#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;

use glitch_engine::group_sizing::{Account, Fx, LegSnapshot, SizedLeg, SizingError, size_group};
use glitch_engine::position_plan::{PositionPlanV2, Product};
use glitch_num::Dec;
use serde_json::{Value, json};

const OPEN: &[u8] = br#"{"group_key":"basket","action":{"kind":"open"}}"#;
const REBALANCE: &[u8] = br#"{"group_key":"basket","action":{"kind":"rebalance","targets":[{"leg_key":"btc_perp","allocation_bps":2500},{"leg_key":"eth_perp","allocation_bps":1980},{"leg_key":"sol_spot","allocation_bps":2540},{"leg_key":"eth_spot","allocation_bps":2490}]}}"#;

struct Fixture {
    plan: PositionPlanV2,
    legs: BTreeMap<String, LegSnapshot>,
    accounts: BTreeMap<String, Account>,
    fx: BTreeMap<String, Fx>,
}

fn dec(text: &str) -> Dec {
    Dec::parse(text).unwrap()
}

fn basket() -> Value {
    let corpus: Value =
        serde_json::from_str(include_str!("../fixtures/position-plan-v2/corpus.json")).unwrap();
    let mut plan = corpus["valid"]["basket"]["plan"].clone();
    let legs = plan["groups"][0]["legs"].as_array_mut().unwrap();
    for (leg, currency) in legs.iter_mut().zip(["USDC", "USDC", "USDT", "USD"]) {
        leg["instrument"]["quote_unit"] = json!(currency);
        leg["instrument"]["settlement_unit"] = json!(currency);
    }
    legs[2]["instrument"]["id"]["native_id"] = json!("SOL/USDT");
    plan
}

impl Fixture {
    fn new(wire: Value) -> Self {
        let plan = PositionPlanV2::from_json(&serde_json::to_vec(&wire).unwrap()).unwrap();
        let legs = plan.groups()[0]
            .legs
            .iter()
            .map(|leg| {
                let (price, step, margin, fee, funding) = match leg.key.as_str() {
                    "btc_perp" => ("60000", "0.001", "0.5", "0.001", "0.0005"),
                    "eth_perp" => ("3000", "0.01", "0.5", "0.001", "0.0005"),
                    "sol_spot" => ("100", "0.1", "1", "0.001", "0"),
                    "eth_spot" => ("3000", "0.01", "1", "0.001", "0"),
                    "btc_yes" => ("0.625", "1", "1", "0.002", "0"),
                    key => unreachable!("unexpected fixture leg {key}"),
                };
                (
                    leg.key.clone(),
                    LegSnapshot {
                        instrument_id: leg.instrument.id.clone(),
                        account: leg.instrument.id.venue.clone(),
                        price: dec(price),
                        observed_ms: 100,
                        quantity_step: dec(step),
                        minimum_quantity: dec(step),
                        minimum_quote_notional: dec("1"),
                        confirmed_quantity: dec("0"),
                        has_open_orders: false,
                        margin_rate: dec(margin),
                        fee_rate: dec(fee),
                        funding_rate_buffer: dec(funding),
                    },
                )
            })
            .collect();
        let accounts = [
            ("venue_a", "USDC", "4952"),
            ("venue_b", "USDT", "2600"),
            ("venue_c", "USD", "2500"),
            ("venue_d", "USD", "2500"),
        ]
        .into_iter()
        .filter(|(venue, _, _)| {
            plan.groups()[0]
                .legs
                .iter()
                .any(|leg| leg.instrument.id.venue == *venue)
        })
        .map(|(venue, unit, available)| {
            (
                venue.into(),
                Account {
                    settlement_unit: unit.into(),
                    available: dec(available),
                },
            )
        })
        .collect();
        let fx = [("USDC", "1"), ("USDT", "0.98")]
            .into_iter()
            .map(|(unit, rate)| {
                (
                    unit.into(),
                    Fx {
                        valuation_unit: "USD".into(),
                        rate: dec(rate),
                        observed_ms: 100,
                    },
                )
            })
            .collect();
        Self {
            plan,
            legs,
            accounts,
            fx,
        }
    }

    fn size(&self, action: &[u8]) -> Result<Vec<SizedLeg>, SizingError> {
        size_group(
            &self.plan,
            action,
            dec("10000"),
            &self.legs,
            &self.accounts,
            &self.fx,
            100..=110,
        )
    }
}

fn assert_sizing(actual: &[SizedLeg], expected: &[(&str, [&str; 7])]) {
    assert_eq!(actual.len(), expected.len());
    for (leg, (key, values)) in actual.iter().zip(expected) {
        assert_eq!(&leg.leg_key, key);
        for ((field, amount), expected) in [
            ("allocation", leg.allocation),
            ("delta", leg.delta),
            ("cash", leg.cash),
            ("margin", leg.margin),
            ("fee", leg.fee_buffer),
            ("funding", leg.funding_buffer),
            ("idle", leg.idle),
        ]
        .into_iter()
        .zip(values)
        {
            assert!(
                amount.compare(&dec(expected)).is_eq(),
                "{key}: {field} expected {expected}, got {amount:?}"
            );
        }
    }
}

#[test]
fn four_leg_open_and_rebalance_reserves_match_the_valuation_ledger() {
    let mut fixture = Fixture::new(basket());
    let initial = fixture.size(OPEN).unwrap();
    assert_sizing(
        &initial,
        &[
            (
                "btc_perp",
                ["3000", "-0.049", "0", "1470", "2.94", "1.47", "55.59"],
            ),
            (
                "eth_perp",
                ["2000", "0.66", "0", "990", "1.98", "0.99", "17.03"],
            ),
            (
                "sol_spot",
                ["2500", "25.4", "2489.2", "0", "2.4892", "0", "8.3108"],
            ),
            (
                "eth_spot",
                ["2500", "0.83", "2490", "0", "2.49", "0", "7.51"],
            ),
        ],
    );
    for leg in initial {
        fixture
            .legs
            .get_mut(&leg.leg_key)
            .unwrap()
            .confirmed_quantity = leg.delta;
    }
    fixture.accounts.get_mut("venue_a").unwrap().available = dec("2484.62");
    fixture.accounts.get_mut("venue_b").unwrap().available = dec("57.46");
    fixture.accounts.get_mut("venue_c").unwrap().available = dec("7.51");

    assert_sizing(
        &fixture.size(REBALANCE).unwrap(),
        &[
            ("btc_perp", ["2500", "0.008", "0", "0", "0.48", "0", "0"]),
            ("eth_perp", ["1980", "0", "0", "0", "0", "0", "0"]),
            (
                "sol_spot",
                ["2540", "0.5", "49", "0", "0.049", "0", "1.751"],
            ),
            ("eth_spot", ["2490", "0", "0", "0", "0", "0", "0"]),
        ],
    );
}

#[test]
fn stale_quote_conversion_rejects_the_four_leg_preflight() {
    let mut fixture = Fixture::new(basket());
    assert!(fixture.size(OPEN).is_ok());
    fixture.fx.get_mut("USDT").unwrap().observed_ms = 99;
    assert!(matches!(
        fixture.size(OPEN),
        Err(SizingError::StaleData { leg }) if leg == "sol_spot"
    ));
}

#[test]
fn two_spot_venues_size_with_a_third_venue_declared_as_signal() {
    let mut plan = basket();
    plan["subscriptions"][0]["instrument"]["id"]["venue"] = json!("venue_e");
    plan["groups"][0]["legs"].as_array_mut().unwrap().drain(..2);
    let mut fixture = Fixture::new(plan);
    fixture.fx.remove("USDC");
    assert_sizing(
        &fixture.size(OPEN).unwrap(),
        &[
            (
                "sol_spot",
                ["2500", "25.4", "2489.2", "0", "2.4892", "0", "8.3108"],
            ),
            (
                "eth_spot",
                ["2500", "0.83", "2490", "0", "2.49", "0", "7.51"],
            ),
        ],
    );
}

#[test]
fn exact_yes_token_sizes_with_a_btc_short_and_rejects_the_other_outcome() {
    let mut plan = basket();
    let legs = plan["groups"][0]["legs"].as_array_mut().unwrap();
    legs.truncate(2);
    legs[1] = json!({
        "key": "btc_yes", "entry": "cash_purchase", "allocation_bps": 2000,
        "instrument": {
            "id": {"venue":"venue_d","network":"paper","native_id":"BTC-hourly",
                   "product":{"kind":"binary","condition_id":"condition-1","outcome_token":"yes-1"}},
            "quote_unit":"USD","settlement_unit":"USD","multiplier":"1"
        }
    });
    let mut fixture = Fixture::new(plan);
    assert_sizing(
        &fixture.size(OPEN).unwrap(),
        &[
            (
                "btc_perp",
                ["3000", "-0.049", "0", "1470", "2.94", "1.47", "55.59"],
            ),
            (
                "btc_yes",
                ["2000", "3193", "1995.625", "0", "3.99125", "0", "0.38375"],
            ),
        ],
    );
    fixture
        .legs
        .get_mut("btc_yes")
        .unwrap()
        .instrument_id
        .product = Product::Binary {
        condition_id: "condition-1".into(),
        outcome_token: "no-1".into(),
    };
    assert!(matches!(
        fixture.size(OPEN),
        Err(SizingError::InvalidLeg { leg }) if leg == "btc_yes"
    ));
}
