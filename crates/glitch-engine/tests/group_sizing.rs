#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;

use glitch_engine::group_sizing::{Account, Fx, LegSnapshot, SizingError, size_group};
use glitch_engine::position_plan::PositionPlanV2;
use glitch_num::Dec;
use serde_json::json;

fn dec(text: &str) -> Dec {
    Dec::parse(text).unwrap()
}

fn plan() -> PositionPlanV2 {
    let instruments: Vec<_> = (1..=4).map(|id| json!({
        "id": {"venue": "fixture", "network": "paper", "native_id": format!("asset_{id}"), "product": {"kind":"perpetual"}},
        "quote_unit": "USDC", "settlement_unit": "USDC", "multiplier": "2"
    })).collect();
    let legs: Vec<_> = instruments
        .iter()
        .zip([3000, 2000, 2500, 2500])
        .enumerate()
        .map(|(index, (instrument, bps))| {
            json!({
                "key": format!("leg_{}", index + 1), "instrument": instrument,
                "entry": if index == 2 {"open_short"} else {"open_long"}, "allocation_bps": bps
            })
        })
        .collect();
    PositionPlanV2::from_json(&serde_json::to_vec(&json!({
        "schema_version": 2,
        "subscriptions": [{"key":"clock","instrument":instruments[0],"stream":"candle_close"}],
        "groups": [{"key":"basket","trigger":{"subscription_key":"clock"},"legs":legs,
          "execution_policy":"sequential_paper","sizing_policy":{"valuation_currency":"USD","basis":"group_capital_absolute_notional","idle_cash":"retain"}}]
    })).unwrap()).unwrap()
}

fn snapshots(plan: &PositionPlanV2) -> BTreeMap<String, LegSnapshot> {
    plan.groups()[0]
        .legs
        .iter()
        .map(|leg| {
            let key = leg.key.clone();
            (
                key.clone(),
                LegSnapshot {
                    instrument_id: leg.instrument.id.clone(),
                    account: key,
                    price: dec("50"),
                    observed_ms: 100,
                    quantity_step: dec("1"),
                    minimum_quantity: dec("1"),
                    minimum_quote_notional: dec("100"),
                    confirmed_quantity: dec("0"),
                    has_open_orders: false,
                    margin_rate: dec("0.5"),
                    fee_rate: dec("0"),
                    funding_rate_buffer: dec("0"),
                },
            )
        })
        .collect()
}

fn accounts() -> BTreeMap<String, Account> {
    (1..=4)
        .map(|index| {
            (
                format!("leg_{index}"),
                Account {
                    settlement_unit: "USDC".into(),
                    available: dec("5000"),
                },
            )
        })
        .collect()
}

fn fx() -> BTreeMap<String, Fx> {
    BTreeMap::from([(
        "USDC".into(),
        Fx {
            valuation_unit: "USD".into(),
            rate: dec("1"),
            observed_ms: 100,
        },
    )])
}

#[test]
fn sizes_saved_weights_and_changes_only_the_rebalanced_legs() {
    let plan = plan();
    let mut snapshots = snapshots(&plan);
    let open = br#"{"group_key":"basket","action":{"kind":"open"}}"#;
    let initial = size_group(
        &plan,
        open,
        dec("10000"),
        &snapshots,
        &accounts(),
        &fx(),
        100..=110,
    )
    .unwrap();
    for (leg, expected) in initial.iter().zip(["3000", "2000", "2500", "2500"]) {
        assert!(leg.allocation.compare(&dec(expected)).is_eq());
    }
    for leg in initial {
        snapshots.get_mut(&leg.leg_key).unwrap().confirmed_quantity = leg.delta;
    }
    let rebalance = br#"{"group_key":"basket","action":{"kind":"rebalance","targets":[{"leg_key":"leg_1","allocation_bps":2500},{"leg_key":"leg_2","allocation_bps":2000},{"leg_key":"leg_3","allocation_bps":3000},{"leg_key":"leg_4","allocation_bps":2500}]}}"#;
    let result = size_group(
        &plan,
        rebalance,
        dec("10000"),
        &snapshots,
        &accounts(),
        &fx(),
        100..=110,
    )
    .unwrap();
    for (leg, expected) in result.iter().zip(["-5", "0", "-5", "0"]) {
        assert!(leg.delta.compare(&dec(expected)).is_eq());
    }
}

#[test]
fn rejects_below_minimum_zero_price_missing_fx_and_insufficient_custody() {
    let plan = plan();
    let mut snapshots = snapshots(&plan);
    let mut accounts = accounts();
    let open = br#"{"group_key":"basket","action":{"kind":"open"}}"#;
    let check = |budget: &str,
                 snapshots: &BTreeMap<String, LegSnapshot>,
                 accounts: &BTreeMap<String, Account>,
                 fx: &BTreeMap<String, Fx>| {
        size_group(&plan, open, dec(budget), snapshots, accounts, fx, 100..=110).unwrap_err()
    };
    assert!(matches!(
        check("100", &snapshots, &accounts, &fx()),
        SizingError::BelowMinimum { .. }
    ));
    assert!(matches!(
        check("10000", &snapshots, &accounts, &BTreeMap::new()),
        SizingError::MissingFx { .. }
    ));
    snapshots.get_mut("leg_1").unwrap().price = dec("0");
    assert!(matches!(
        check("10000", &snapshots, &accounts, &fx()),
        SizingError::InvalidLeg { .. }
    ));
    snapshots.get_mut("leg_1").unwrap().price = dec("50");
    accounts.get_mut("leg_1").unwrap().available = dec("1499.99");
    assert!(matches!(
        check("10000", &snapshots, &accounts, &fx()),
        SizingError::InsufficientBalance { .. }
    ));
}

#[test]
fn fees_and_funding_are_inside_the_exact_lot_boundary() {
    let plan = plan();
    let mut snapshots = snapshots(&plan);
    let mut accounts = accounts();
    let leg = snapshots.get_mut("leg_1").unwrap();
    leg.fee_rate = dec("0.015");
    leg.funding_rate_buffer = dec("0.005");
    accounts.get_mut("leg_1").unwrap().available = dec("1560");
    let open = br#"{"group_key":"basket","action":{"kind":"open"}}"#;
    let run = |budget| {
        size_group(
            &plan,
            open,
            dec(budget),
            &snapshots,
            &accounts,
            &fx(),
            100..=110,
        )
        .unwrap()
    };
    let boundary = run("10200");
    for (actual, expected) in [
        (boundary[0].delta, "30"),
        (boundary[0].unit_notional, "100"),
        (boundary[0].fee_buffer, "45"),
        (boundary[0].funding_buffer, "15"),
        (boundary[0].margin, "1500"),
        (boundary[0].idle, "0"),
    ] {
        assert!(actual.compare(&dec(expected)).is_eq());
    }
    let below = run("10199.9999999999999999999999");
    assert!(below[0].delta.compare(&dec("29")).is_eq());
    assert!(below[0].idle.compare(&dec("102")).is_lt());
}

#[test]
fn balances_are_aggregated_by_custody_and_open_orders_block_the_group() {
    let plan = plan();
    let mut snapshots = snapshots(&plan);
    let mut accounts = accounts();
    snapshots.get_mut("leg_2").unwrap().account = "leg_1".into();
    accounts.get_mut("leg_1").unwrap().available = dec("2499");
    let open = br#"{"group_key":"basket","action":{"kind":"open"}}"#;
    let run = |snapshots: &BTreeMap<String, LegSnapshot>,
               accounts: &BTreeMap<String, Account>,
               window| {
        size_group(
            &plan,
            open,
            dec("10000"),
            snapshots,
            accounts,
            &fx(),
            window,
        )
    };
    assert!(matches!(run(&snapshots, &accounts, 100..=110),
        Err(SizingError::InsufficientBalance { account }) if account == "leg_1"));
    accounts.get_mut("leg_1").unwrap().available = dec("2500");
    assert!(run(&snapshots, &accounts, 100..=110).is_ok());
    assert!(matches!(
        run(&snapshots, &accounts, 101..=110),
        Err(SizingError::StaleData { .. })
    ));
    snapshots.get_mut("leg_4").unwrap().has_open_orders = true;
    assert!(matches!(
        run(&snapshots, &accounts, 100..=110),
        Err(SizingError::OpenOrders { .. })
    ));
    snapshots.get_mut("leg_4").unwrap().has_open_orders = false;
    assert!(matches!(
        run(&snapshots, &BTreeMap::new(), 100..=110),
        Err(SizingError::UnsupportedAccount { .. })
    ));
}

#[test]
fn rounds_reductions_up_to_the_lot_without_reversing_exposure() {
    let plan = plan();
    let mut snapshots = snapshots(&plan);
    snapshots.get_mut("leg_1").unwrap().confirmed_quantity = dec("30");
    snapshots.get_mut("leg_3").unwrap().confirmed_quantity = dec("-25");
    let rebalance = br#"{"group_key":"basket","action":{"kind":"rebalance","targets":[{"leg_key":"leg_1","allocation_bps":2999},{"leg_key":"leg_2","allocation_bps":0},{"leg_key":"leg_3","allocation_bps":0},{"leg_key":"leg_4","allocation_bps":0}]}}"#;
    let run = |snapshots: &BTreeMap<String, LegSnapshot>| {
        size_group(
            &plan,
            rebalance,
            dec("10000"),
            snapshots,
            &accounts(),
            &fx(),
            100..=110,
        )
    };
    let result = run(&snapshots).unwrap();
    assert!(result[0].delta.compare(&dec("-1")).is_eq());
    assert!(result[2].delta.compare(&dec("25")).is_eq());
    snapshots.get_mut("leg_3").unwrap().confirmed_quantity = dec("1");
    assert!(matches!(run(&snapshots), Err(SizingError::InvalidLeg { leg }) if leg == "leg_3"));
}
