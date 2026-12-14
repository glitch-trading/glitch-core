use std::collections::BTreeMap;

use glitch_canon::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use super::{Action, GroupAction, PositionPlanV2};

const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_ACTIONS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct IntentId {
    pub source_sha256: String,
    pub decision_id: String,
    pub group_key: String,
    pub leg_key: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Intent {
    pub id: IntentId,
    pub command: GroupAction,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response<'a> {
    version: u32,
    source_sha256: &'a str,
    snapshot_id: &'a str,
    decision_id: &'a str,
    #[serde(borrow)]
    actions: Vec<&'a RawValue>,
}

#[derive(Debug, thiserror::Error)]
pub enum DecisionError {
    #[error("sandbox decision exceeds the response byte limit")]
    Bytes,
    #[error("expected a complete version 2 compound response object")]
    Response,
    #[error("expected compound response version 2")]
    Version,
    #[error("sandbox response does not match the compiled source")]
    Source,
    #[error("sandbox response does not match the expected snapshot")]
    Snapshot,
    #[error("sandbox response does not match the expected decision")]
    Decision,
    #[error("sandbox decision exceeds the action limit")]
    Count,
    #[error("sandbox action {0} is invalid for the position plan")]
    Action(usize),
    #[error("sandbox decision contains duplicate or overlapping actions")]
    Conflict,
}

pub fn decode_decision(
    payload: &[u8],
    plan: &PositionPlanV2,
    compiled_source: &[u8],
    expected_snapshot: &str,
    expected_decision: &str,
) -> Result<Vec<Intent>, DecisionError> {
    if payload.len() > MAX_RESPONSE_BYTES {
        return Err(DecisionError::Bytes);
    }
    if !matches!(
        payload.iter().find(|byte| !byte.is_ascii_whitespace()),
        Some(b'{')
    ) {
        return Err(DecisionError::Response);
    }
    let response: Response<'_> =
        serde_json::from_slice(payload).map_err(|_| DecisionError::Response)?;
    if response.version != 2 {
        return Err(DecisionError::Version);
    }
    let source_sha256 = sha256_hex(compiled_source);
    if response.source_sha256 != source_sha256 {
        return Err(DecisionError::Source);
    }
    if response.snapshot_id != expected_snapshot || !digest(expected_snapshot) {
        return Err(DecisionError::Snapshot);
    }
    if response.decision_id != expected_decision || !digest(expected_decision) {
        return Err(DecisionError::Decision);
    }
    if response.actions.len() > MAX_ACTIONS {
        return Err(DecisionError::Count);
    }

    let mut groups = BTreeMap::<_, BTreeMap<_, _>>::new();
    for (index, raw) in response.actions.iter().enumerate() {
        if !raw.get().starts_with('{') {
            return Err(DecisionError::Action(index));
        }
        let mut command = plan
            .decode_action(raw.get().as_bytes())
            .map_err(|_| DecisionError::Action(index))?;
        let leg = match &mut command.action {
            Action::Reduce { leg_key, .. } | Action::CloseLeg { leg_key } => Some(leg_key.clone()),
            Action::Rebalance { targets } => {
                targets.sort_by(|left, right| left.leg_key.cmp(&right.leg_key));
                None
            }
            Action::Open {} | Action::CloseGroup {} => None,
        };
        let group = groups.entry(command.group_key.clone()).or_default();
        if group.contains_key(&None) || (leg.is_none() && !group.is_empty()) {
            return Err(DecisionError::Conflict);
        }
        if group.insert(leg, command).is_some() {
            return Err(DecisionError::Conflict);
        }
    }

    Ok(groups
        .into_values()
        .flatten()
        .map(|(leg_key, command)| Intent {
            id: IntentId {
                source_sha256: source_sha256.clone(),
                decision_id: expected_decision.to_owned(),
                group_key: command.group_key.clone(),
                leg_key,
            },
            command,
        })
        .collect())
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
