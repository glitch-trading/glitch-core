use glitch_num::Dec;
use glitch_stats::exposure::{regress, tails};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Replay, WalkForwardWindow, number, total};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reference {
    TradedInstrument,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Declaration {
    reference: Reference,
    expected_shortfall_level: String,
}

impl Declaration {
    pub(super) fn level(&self) -> Option<Dec> {
        let level = Dec::parse(&self.expected_shortfall_level).ok()?;
        (level.compare(&Dec::parse("0").ok()?).is_gt()
            && level.compare(&Dec::parse("1").ok()?).is_lt())
        .then_some(level)
    }
}

fn references(replay: &Replay) -> Option<Vec<Dec>> {
    replay
        .prices
        .array_windows::<2>()
        .skip(1)
        .map(|[(open, _), (close, _)]| close.checked_sub(open).ok())
        .collect()
}

fn regression(net: &[Dec], references: &[Dec]) -> Value {
    let floats = |values: &[Dec]| {
        values
            .iter()
            .copied()
            .map(number)
            .collect::<Option<Vec<_>>>()
    };
    let fit = floats(net)
        .zip(floats(references))
        .and_then(|(strategy, reference)| regress(&strategy, &reference));
    match fit {
        Some(fit) => json!(fit),
        None => json!({"unavailable_reason": "undefined_regression"}),
    }
}

fn sample(
    replay: &Result<Replay, &'static str>,
    level: &Dec,
    end_ms: impl Fn(usize) -> Option<u64>,
) -> Value {
    let replay = match replay {
        Ok(replay) => replay,
        Err(reason) => return json!({"unavailable_reason": reason}),
    };
    let Some(references) = references(replay) else {
        return json!({"unavailable_reason": "invalid_reference"});
    };
    let net: Vec<Dec> = replay.baseline.iter().map(|period| period.net).collect();
    let tails = (0..net.len())
        .map(end_ms)
        .collect::<Option<Vec<_>>>()
        .and_then(|ends| tails(&net, &ends, level).ok());
    json!({
        "periods": net.len(),
        "net": total(net.iter().copied()).map(|net| net.to_canonical_string()),
        "regression": regression(&net, &references),
        "tails": tails.map_or_else(|| json!({"unavailable_reason": "undefined_tails"}), |tails| json!(tails)),
    })
}

pub(super) fn report(
    gate: &super::Declaration,
    development: &Result<Replay, &'static str>,
    holdout: &Result<Replay, &'static str>,
    windows: Option<&[WalkForwardWindow; 6]>,
) -> Value {
    let Some((declared, level)) = gate
        .diagnostics
        .as_ref()
        .and_then(|declared| Some((declared, declared.level()?)))
    else {
        return json!({"status": "UNDECLARED", "informational_only": true});
    };
    let end_ms = |first_bar: u64| {
        move |period: usize| {
            let bar = u64::try_from(period).ok()?.checked_add(first_bar + 2)?;
            gate.time(bar).ok()
        }
    };
    let sub_periods = development.as_ref().ok().and_then(|replay| {
        let references = references(replay)?;
        let net: Vec<Dec> = replay.baseline.iter().map(|period| period.net).collect();
        windows?
            .iter()
            .map(|window| {
                let net = net.get(window.rows.clone())?;
                Some(json!({
                    "start_ms": window.start_ms,
                    "net": total(net.iter().copied())?.to_canonical_string(),
                    "regression": regression(net, references.get(window.rows.clone())?),
                }))
            })
            .collect::<Option<Vec<_>>>()
    });
    json!({
        "status": "REPORTED",
        "informational_only": true,
        "reference": declared.reference,
        "expected_shortfall_level": declared.expected_shortfall_level,
        "development": sample(development, &level, end_ms(0)),
        "holdout": sample(holdout, &level, end_ms(gate.development_bars())),
        "walk_forward_windows": sub_periods,
    })
}
