#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use glitch_canon::sha256_hex;
use glitch_engine::position_plan::{Action, PositionPlanV2};
use glitch_feeds::sandbox_decision::decode_decision;
use serde_json::{Value, json};

const SOURCE: &[u8] = b"compound strategy";
const SNAPSHOT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DECISION: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn plan() -> PositionPlanV2 {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../glitch-engine/fixtures/position-plan-v2/corpus.json"
    ))
    .unwrap();
    let mut plan = corpus["valid"]["identities"]["plan"].clone();
    let legs = plan["groups"][0]["legs"].as_array_mut().unwrap();
    legs.retain(|leg| leg["key"] != "btc_b");
    PositionPlanV2::from_json(&serde_json::to_vec(&plan).unwrap()).unwrap()
}

fn envelope(actions: Value) -> Value {
    json!({
        "version": 2,
        "source_sha256": sha256_hex(SOURCE),
        "snapshot_id": SNAPSHOT,
        "decision_id": DECISION,
        "actions": actions,
    })
}

#[test]
fn rejects_stale_snapshot_before_returning_any_actions() {
    let plan = plan();
    let action = json!({"group_key": plan.groups()[0].key, "action": {"kind": "open"}});
    let mut response = envelope(json!([action]));
    response["snapshot_id"] = json!(DECISION);
    let error = decode_decision(
        &serde_json::to_vec(&response).unwrap(),
        &plan,
        SOURCE,
        SNAPSHOT,
        DECISION,
    )
    .unwrap_err();
    assert!(error.to_string().contains("snapshot"));
}

#[test]
fn same_decision_has_stable_sorted_keys_and_omits_untouched_groups() {
    let plan = plan();
    let group = &plan.groups()[0];
    let close = |index: usize| {
        json!({
            "group_key": group.key,
            "action": {"kind": "close_leg", "leg_key": group.legs[index].key}
        })
    };
    let decode = |actions| {
        decode_decision(
            &serde_json::to_vec(&envelope(actions)).unwrap(),
            &plan,
            SOURCE,
            SNAPSHOT,
            DECISION,
        )
        .unwrap()
    };
    let actions = decode(json!([close(1), close(0)]));
    assert_eq!(actions, decode(json!([close(0), close(1)])));
    assert_ne!(actions[0].id, actions[1].id);
    assert!(
        actions
            .iter()
            .all(|intent| intent.command.group_key == group.key)
    );
    assert!(matches!(actions[0].command.action, Action::CloseLeg { .. }));
    assert!(decode(json!([])).is_empty());
}

#[test]
fn rejects_malformed_unauthorized_and_overlapping_batches() {
    let plan = plan();
    let group = &plan.groups()[0];
    let leg = &group.legs[0];
    let open = json!({"group_key": group.key, "action": {"kind": "open"}});
    let close = json!({
        "group_key": group.key,
        "action": {"kind": "close_leg", "leg_key": leg.key},
    });
    let cases = [
        (envelope(json!([open, close])), "overlapping"),
        (envelope(json!([close, open])), "overlapping"),
        (envelope(json!([close, close])), "duplicate"),
        (envelope(json!(vec![&open; 65])), "action limit"),
        (
            envelope(json!([open, {
                "group_key": group.key,
                "action": {"kind": "close_leg", "leg_key": "unregistered"},
            }])),
            "action 1",
        ),
        (
            envelope(json!([{
                "group_key": group.key,
                "action": {"kind": "reduce", "leg_key": leg.key, "fraction_bps": 12.5},
            }])),
            "action 0",
        ),
        (
            envelope(json!([{
                "group_key": group.key,
                "action": {"kind": "open", "instrument": "unregistered"},
            }])),
            "action 0",
        ),
    ];
    let reject = |bytes: &[u8], expected| {
        let error = decode_decision(bytes, &plan, SOURCE, SNAPSHOT, DECISION).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    };
    for (response, expected) in cases {
        reject(&serde_json::to_vec(&response).unwrap(), expected);
    }
    let nested_duplicate = serde_json::to_string(&envelope(json!([open])))
        .unwrap()
        .replace(r#""kind":"open""#, r#""kind":"open","kind":"open""#);
    reject(nested_duplicate.as_bytes(), "action 0");
    reject(b"1", "response object");

    let mut response = envelope(json!([open]));
    response["version"] = json!(1);
    reject(&serde_json::to_vec(&response).unwrap(), "version 2");
    response["version"] = json!(2);
    response["source_sha256"] = json!(SNAPSHOT);
    reject(&serde_json::to_vec(&response).unwrap(), "compiled source");
    response["source_sha256"] = json!(sha256_hex(SOURCE));
    response["decision_id"] = json!(SNAPSHOT);
    reject(&serde_json::to_vec(&response).unwrap(), "expected decision");
    response["decision_id"] = json!(DECISION);
    response["target"] = json!(1);
    reject(&serde_json::to_vec(&response).unwrap(), "response object");
    reject(&vec![b' '; 64 * 1024 + 1], "byte limit");
    reject(br#"{"version":2,"actions":["#, "complete");
    reject(br#"{"version":2,"version":2}"#, "response object");
}

#[test]
fn open_and_rebalance_resolve_only_plan_legs() {
    let plan = plan();
    let group = &plan.groups()[0];
    assert_eq!(group.legs.len(), 4);
    let decode = |action| {
        let response = envelope(json!([{"group_key": group.key, "action": action}]));
        decode_decision(
            &serde_json::to_vec(&response).unwrap(),
            &plan,
            SOURCE,
            SNAPSHOT,
            DECISION,
        )
        .unwrap()
    };
    let opened = decode(json!({"kind": "open"}));
    assert_eq!(opened[0].command.action, Action::Open {});
    let mut targets: Vec<_> = group
        .legs
        .iter()
        .enumerate()
        .map(|(index, leg)| {
            let allocation_bps = match index {
                0 => 2100,
                1 => 1900,
                2 => 0,
                _ => leg.allocation_bps,
            };
            json!({"leg_key": leg.key, "allocation_bps": allocation_bps})
        })
        .collect();
    let rebalanced = decode(json!({"kind": "rebalance", "targets": targets}));
    targets.reverse();
    assert_eq!(
        rebalanced,
        decode(json!({"kind": "rebalance", "targets": targets}))
    );
    assert_eq!(rebalanced.len(), 1);
    assert_eq!(rebalanced[0].command.group_key, group.key);
}
