#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use glitch_engine::position_plan::PositionPlanV2;
use serde_json::Value;

#[test]
fn shared_corpus() {
    let corpus = corpus();
    let valid = corpus["valid"].as_object().unwrap();
    for (name, case) in valid {
        let wire = serde_json::to_vec(&case["plan"]).unwrap();
        let plan =
            PositionPlanV2::from_json(&wire).unwrap_or_else(|error| panic!("{name}: {error}"));
        let canonical = plan.to_canonical_json().unwrap();
        assert_eq!(
            canonical,
            case["canonical_json"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            canonical.len(),
            case["canonical_bytes"].as_u64().unwrap() as usize
        );
        assert_eq!(
            plan.executable_hash().unwrap(),
            case["executable_sha256"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            PositionPlanV2::from_json(canonical.as_bytes()).unwrap(),
            plan
        );
    }
    for case in corpus["invalid"].as_array().unwrap() {
        let mut plan = valid[case["base"].as_str().unwrap()]["plan"].clone();
        *plan.pointer_mut(case["replace"].as_str().unwrap()).unwrap() = case["value"].clone();
        let error = PositionPlanV2::from_json(&serde_json::to_vec(&plan).unwrap()).unwrap_err();
        assert!(
            error.to_string().contains(case["field"].as_str().unwrap()),
            "{case}: {error}"
        );
    }
}

fn corpus() -> Value {
    serde_json::from_str(include_str!("../fixtures/position-plan-v2/corpus.json")).unwrap()
}

fn plan_fixture(name: &str) -> Value {
    corpus()["valid"][name]["plan"].clone()
}

fn decode(plan: &Value) -> PositionPlanV2 {
    PositionPlanV2::from_json(&serde_json::to_vec(plan).unwrap()).unwrap()
}

fn assert_rejected(plan: &Value, field: &str) {
    let error = PositionPlanV2::from_json(&serde_json::to_vec(plan).unwrap()).unwrap_err();
    assert!(error.to_string().contains(field), "{field}: {error}");
}

#[test]
fn instrument_identity_is_independent_of_group_and_presentation() {
    let plan = decode(&plan_fixture("identities"));
    let legs = &plan.groups()[0].legs;
    let ids: std::collections::BTreeSet<_> = legs.iter().map(|leg| &leg.instrument.id).collect();
    assert_eq!(ids.len(), 5);
    assert_eq!(
        legs[0].instrument.id,
        plan.groups()[1].legs[0].instrument.id
    );
    assert_ne!(plan.groups()[0].key, plan.groups()[1].key);

    let mut display: Vec<_> = legs.iter().collect();
    display.sort_by_key(|leg| &leg.display_name);
    assert_eq!(
        display
            .iter()
            .map(|leg| &leg.instrument.id)
            .collect::<std::collections::BTreeSet<_>>(),
        ids
    );
    assert_eq!(plan.groups()[0].legs[0].key, "btc_a");
}

#[test]
fn executable_hash_covers_order_and_contract_identity_but_excludes_labels() {
    use serde_json::json;

    let fixture = plan_fixture("identities");
    let hash = decode(&fixture).executable_hash().unwrap();
    let mut changed = fixture.clone();
    changed["groups"][0]["display_name"] = json!("Renamed group");
    changed["groups"][0]["legs"][0]["display_name"] = Value::Null;
    changed["groups"][0]["legs"][0]["instrument"]["multiplier"] = json!("0001.000");
    assert_eq!(decode(&changed).executable_hash().unwrap(), hash);
    for (path, value) in [
        ("/groups/0/legs/0/instrument/id/network", "other"),
        ("/groups/0/legs/0/instrument/id/native_id", "BTC/ALT"),
        (
            "/groups/0/legs/3/instrument/id/product/outcome_token",
            "outcome-3",
        ),
    ] {
        let mut changed = fixture.clone();
        *changed.pointer_mut(path).unwrap() = json!(value);
        assert_ne!(decode(&changed).executable_hash().unwrap(), hash, "{path}");
    }
    changed["groups"][0]["legs"]
        .as_array_mut()
        .unwrap()
        .swap(0, 1);
    assert_ne!(decode(&changed).executable_hash().unwrap(), hash);
}

#[test]
fn size_limits_accept_the_boundary_and_reject_one_more() {
    use serde_json::json;

    let limits = &corpus()["boundaries"];
    let max = |field: &str| usize::try_from(limits[field].as_u64().unwrap()).unwrap();
    let max_bytes = max("max_json_bytes");
    let max_legs = max("max_legs_per_group");
    let max_groups = max("max_groups");
    let max_subscriptions = max("max_subscriptions");
    let mut fixture = plan_fixture("one_leg");
    let mut wire = serde_json::to_vec(&fixture).unwrap();
    wire.resize(max_bytes, b' ');
    assert!(PositionPlanV2::from_json(&wire).is_ok());
    wire.push(b' ');
    assert!(
        PositionPlanV2::from_json(&wire)
            .unwrap_err()
            .to_string()
            .contains("65536 JSON bytes")
    );

    let leg = fixture["groups"][0]["legs"][0].clone();
    let legs: Vec<_> = (0..=max_legs)
        .map(|index| {
            let mut leg = leg.clone();
            leg["key"] = json!(format!("leg_{index}"));
            leg["allocation_bps"] = json!(1000);
            leg
        })
        .collect();
    fixture["groups"][0]["legs"] = json!(&legs[..max_legs]);
    assert_eq!(decode(&fixture).groups()[0].legs.len(), max_legs);
    fixture["groups"][0]["legs"] = json!(&legs);
    assert_rejected(&fixture, "groups[0].legs");
    fixture["groups"][0]["legs"] = json!(&legs[..max_legs]);

    let group = fixture["groups"][0].clone();
    let groups: Vec<_> = (0..=max_groups)
        .map(|index| {
            let mut group = group.clone();
            group["key"] = json!(format!("group_{index}"));
            group
        })
        .collect();
    fixture["groups"] = json!(&groups[..max_groups]);
    assert_eq!(decode(&fixture).groups().len(), max_groups);
    fixture["groups"] = json!(&groups);
    assert_rejected(&fixture, "groups");
    fixture["groups"] = json!(&groups[..max_groups]);

    let source = fixture["subscriptions"][0].clone();
    let mut subscriptions = vec![source.clone()];
    for index in 1..=max_subscriptions {
        let mut subscription = source.clone();
        subscription["key"] = json!(format!("source_{index}"));
        subscriptions.push(subscription);
    }
    fixture["subscriptions"] = json!(&subscriptions[..max_subscriptions]);
    assert_eq!(decode(&fixture).subscriptions().len(), max_subscriptions);
    fixture["subscriptions"] = json!(&subscriptions);
    assert_rejected(&fixture, "subscriptions");
}

#[test]
fn rejects_duplicate_json_members_before_binding_fields() {
    let error =
        PositionPlanV2::from_json(br#"{"schema_version":2,"schema_version":2}"#).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("duplicate JSON key \"schema_version\"")
    );
}

#[test]
fn names_numeric_fields_that_overflow_before_schema_validation() {
    let mut plan = plan_fixture("one_leg");
    plan["groups"][0]["legs"][0]["allocation_bps"] = Value::String("overflow".into());
    let plan = serde_json::to_string(&plan).unwrap();
    let plan = plan.replace("\"overflow\"", "18446744073709551616");
    let error = PositionPlanV2::from_json(plan.as_bytes()).unwrap_err();
    assert!(
        error.to_string().contains(
            "field \"groups\": array index 0: field \"legs\": array index 0: field \"allocation_bps\""
        ),
        "{error}"
    );

    let plan = decode(&plan_fixture("one_leg"));
    let wire = br#"{"group_key":"basket","action":{"kind":"reduce","leg_key":"btc_perp","fraction_bps":1e999}}"#;
    let error = plan.decode_action(wire).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("field \"action\": field \"fraction_bps\""),
        "{error}"
    );
}

#[test]
fn action_targets_reference_declared_legs_and_never_omit_a_rebalance_leg() {
    use serde_json::json;

    let plan = decode(&plan_fixture("basket"));
    let command =
        |action| serde_json::to_vec(&json!({"group_key": "basket", "action": action})).unwrap();
    let rebalance = json!({"kind": "rebalance", "targets": [
        {"leg_key": "btc_perp", "allocation_bps": 2500},
        {"leg_key": "eth_perp", "allocation_bps": 2000},
        {"leg_key": "sol_spot", "allocation_bps": 3000},
        {"leg_key": "eth_spot", "allocation_bps": 2500}
    ]});
    for action in [
        json!({"kind": "open"}),
        json!({"kind": "reduce", "leg_key": "btc_perp", "fraction_bps": 500}),
        json!({"kind": "close_leg", "leg_key": "sol_spot"}),
        json!({"kind": "close_group"}),
        rebalance.clone(),
    ] {
        let wire = command(action);
        let decoded = plan.decode_action(&wire).unwrap();
        assert_eq!(
            serde_json::to_value(decoded).unwrap(),
            serde_json::from_slice::<Value>(&wire).unwrap()
        );
    }

    let mut zero = rebalance.clone();
    zero["targets"][0]["allocation_bps"] = json!(0);
    assert!(plan.decode_action(&command(zero)).is_ok());

    let mut missing = rebalance.clone();
    missing["targets"].as_array_mut().unwrap().pop();
    let mut duplicate = rebalance.clone();
    duplicate["targets"][1]["leg_key"] = json!("btc_perp");
    let mut excess = rebalance.clone();
    excess["targets"][3]["allocation_bps"] = json!(2501);
    let mut oversized = rebalance;
    oversized["targets"][3]["allocation_bps"] = json!(65536);
    for (action, field) in [
        (missing, "action.targets"),
        (duplicate, "action.targets[1].leg_key"),
        (excess, "action.targets[3].allocation_bps"),
        (oversized, "allocation_bps"),
        (
            json!({"kind": "reduce", "leg_key": "btc_perp", "fraction_bps": 0}),
            "action.fraction_bps",
        ),
        (
            json!({"kind": "reduce", "leg_key": "btc_perp", "fraction_bps": 65536}),
            "fraction_bps",
        ),
        (
            json!({"kind": "close_leg", "leg_key": "missing"}),
            "action.leg_key",
        ),
        (
            json!({"kind": "open", "side": "sell"}),
            "unknown field `side`",
        ),
    ] {
        let error = plan.decode_action(&command(action)).unwrap_err();
        assert!(error.to_string().contains(field), "{field}: {error}");
    }
}
