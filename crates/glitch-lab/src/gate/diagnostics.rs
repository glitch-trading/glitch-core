use std::{fs, path::Path};

use glitch_canon::{Strict, sha256_hex};
use glitch_num::Dec;
use glitch_stats::exposure::{Tails, regress, tails};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Replay, WalkForwardWindow, is_digest, number, total};
use crate::evidence::{InspectionLedger, Window};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reference {
    TradedInstrument,
    DeclaredArchive,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Units {
    PriceMoves,
    Returns,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Archive {
    source: String,
    development_sha256: String,
    holdout_sha256: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Declaration {
    reference: Reference,
    expected_shortfall_level: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    archive: Option<Archive>,
    #[serde(skip_serializing_if = "Option::is_none")]
    regression_units: Option<Units>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReferenceBar {
    open_ms: u64,
    open: String,
}

type Opens = Result<Vec<Dec>, &'static str>;

impl Declaration {
    fn level(&self) -> Option<Dec> {
        let level = Dec::parse(&self.expected_shortfall_level).ok()?;
        (level.compare(&Dec::parse("0").ok()?).is_gt()
            && level.compare(&Dec::parse("1").ok()?).is_lt())
        .then_some(level)
    }

    pub(super) fn is_valid(&self, traded_source: &str) -> bool {
        self.level().is_some()
            && match (self.reference, &self.archive) {
                (Reference::TradedInstrument, None) => true,
                (Reference::DeclaredArchive, Some(archive)) => {
                    !archive.source.trim().is_empty()
                        && archive.source.trim() == archive.source
                        && archive.source != traded_source
                        && is_digest(&archive.development_sha256)
                        && is_digest(&archive.holdout_sha256)
                }
                _ => false,
            }
    }

    pub(super) fn archive(&self) -> Option<&Archive> {
        self.archive.as_ref()
    }
}

fn load(path: &Path, digest: &str, open_ms: &[u64]) -> Opens {
    let bytes = fs::read(path).map_err(|_| "reference_archive_unavailable")?;
    if sha256_hex(&bytes) != digest {
        return Err("reference_archive_hash_mismatch");
    }
    let rows: Vec<ReferenceBar> =
        Strict::decode(&bytes).map_err(|_| "invalid_reference_archive_json")?;
    if rows.len() != open_ms.len() {
        return Err("invalid_reference_archive_length");
    }
    let zero = Dec::parse("0").map_err(|_| "invalid_reference_archive_price")?;
    rows.iter()
        .zip(open_ms)
        .map(|(row, expected)| {
            if row.open_ms != *expected {
                return Err("misaligned_reference_archive");
            }
            Dec::parse(&row.open)
                .ok()
                .filter(|open| open.compare(&zero).is_gt())
                .ok_or("invalid_reference_archive_price")
        })
        .collect()
}

pub(super) fn reference_opens(
    gate: &super::Declaration,
    paths: Option<(&Path, &Path)>,
    inspection: &mut InspectionLedger,
    development: &Result<Replay, &'static str>,
    holdout: &Result<Replay, &'static str>,
    at_ms: i64,
) -> (Opens, Opens) {
    let traded = |replay: &Result<Replay, &'static str>| -> Opens {
        replay.as_ref().map(traded_opens).map_err(|reason| *reason)
    };
    let (Some(archive), Some((development_path, holdout_path))) = (
        gate.diagnostics.as_ref().and_then(Declaration::archive),
        paths,
    ) else {
        return (traded(development), traded(holdout));
    };
    let cut = gate.development_bars();
    let mut read = |replay: &Result<Replay, &'static str>,
                    path: &Path,
                    digest: &str,
                    bars: std::ops::Range<u64>|
     -> Opens {
        replay.as_ref().map_err(|reason| *reason)?;
        let window = gate
            .time(bars.start)
            .ok()
            .zip(gate.time(bars.end).ok())
            .and_then(|(start, end)| Window::new(&archive.source, start, end).ok())
            .ok_or("invalid_reference_window")?;
        inspection
            .read_development(&window, at_ms)
            .map_err(|_| "reference_access_denied")?;
        let open_ms = bars
            .map(|bar| gate.time(bar).ok())
            .collect::<Option<Vec<_>>>()
            .ok_or("invalid_reference_window")?;
        load(path, digest, &open_ms)
    };
    (
        read(
            development,
            development_path,
            &archive.development_sha256,
            0..cut,
        ),
        read(
            holdout,
            holdout_path,
            &archive.holdout_sha256,
            cut..u64::from(gate.bars),
        ),
    )
}

fn moves(opens: &[Dec]) -> Option<Vec<Dec>> {
    opens
        .array_windows::<2>()
        .skip(1)
        .map(|[open, close]| close.checked_sub(open).ok())
        .collect()
}

fn series(units: Units, values: &[Dec], opens: &[Dec]) -> Option<Vec<f64>> {
    if opens.len() != values.len().checked_add(2)? {
        return None;
    }
    values
        .iter()
        .zip(opens.get(1..)?)
        .map(|(value, open)| {
            let value = number(*value)?;
            match units {
                Units::PriceMoves => Some(value),
                Units::Returns => Some(value / number(*open)?).filter(|ratio| ratio.is_finite()),
            }
        })
        .collect()
}

fn regression(strategy: Option<&[f64]>, reference: Option<&[f64]>) -> Value {
    let fit = strategy
        .zip(reference)
        .and_then(|(strategy, reference)| regress(strategy, reference));
    match fit {
        Some(fit) => json!(fit),
        None => json!({"unavailable_reason": "undefined_regression"}),
    }
}

fn tails_value(tails: Option<Tails>) -> Value {
    tails.map_or_else(
        || json!({"unavailable_reason": "undefined_tails"}),
        |tails| json!(tails),
    )
}

fn traded_opens(replay: &Replay) -> Vec<Dec> {
    replay.prices.iter().map(|(open, _)| *open).collect()
}

fn sample(
    units: Units,
    replay: &Result<Replay, &'static str>,
    opens: &Opens,
    level: &Dec,
    end_ms: impl Fn(usize) -> Option<u64>,
) -> Value {
    let (replay, opens) = match (replay, opens) {
        (Ok(replay), Ok(opens)) => (replay, opens),
        (Err(reason), _) | (_, Err(reason)) => return json!({"unavailable_reason": reason}),
    };
    let Some(references) = moves(opens) else {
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
        "regression": regression(
            series(units, &net, &traded_opens(replay)).as_deref(),
            series(units, &references, opens).as_deref(),
        ),
        "tails": tails_value(tails),
    })
}

pub(super) fn report(
    gate: &super::Declaration,
    development: &Result<Replay, &'static str>,
    holdout: &Result<Replay, &'static str>,
    (development_opens, holdout_opens): &(Opens, Opens),
    windows: Option<&[WalkForwardWindow; 6]>,
) -> Value {
    let Some((declared, level)) = gate
        .diagnostics
        .as_ref()
        .and_then(|declared| Some((declared, declared.level()?)))
    else {
        return json!({"status": "UNDECLARED", "informational_only": true});
    };
    let units = declared.regression_units.unwrap_or(Units::PriceMoves);
    let end_ms = |first_bar: u64| {
        move |period: usize| {
            let bar = u64::try_from(period).ok()?.checked_add(first_bar + 2)?;
            gate.time(bar).ok()
        }
    };
    let sub_periods = development.as_ref().ok().and_then(|replay| {
        let opens = development_opens.as_ref().ok()?;
        let net: Vec<Dec> = replay.baseline.iter().map(|period| period.net).collect();
        let strategy = series(units, &net, &traded_opens(replay));
        let reference = series(units, &moves(opens)?, opens);
        let ends = (0..net.len()).map(end_ms(0)).collect::<Option<Vec<_>>>();
        windows?
            .iter()
            .map(|window| {
                let net = net.get(window.rows.clone())?;
                let tails = ends
                    .as_deref()
                    .and_then(|ends| ends.get(window.rows.clone()))
                    .and_then(|ends| tails(net, ends, &level).ok());
                Some(json!({
                    "start_ms": window.start_ms,
                    "net": total(net.iter().copied())?.to_canonical_string(),
                    "regression": regression(
                        strategy.as_deref().and_then(|values| values.get(window.rows.clone())),
                        reference.as_deref().and_then(|values| values.get(window.rows.clone())),
                    ),
                    "tails": tails_value(tails),
                }))
            })
            .collect::<Option<Vec<_>>>()
    });
    json!({
        "status": "REPORTED",
        "informational_only": true,
        "reference": declared.reference,
        "reference_archive": declared.archive,
        "expected_shortfall_level": declared.expected_shortfall_level,
        "regression_units": units,
        "development": sample(units, development, development_opens, &level, end_ms(0)),
        "holdout": sample(units, holdout, holdout_opens, &level, end_ms(gate.development_bars())),
        "walk_forward_windows": sub_periods,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn returns_divide_each_period_by_its_fill_open() {
        let dec = |values: &[&str]| -> Vec<Dec> {
            values
                .iter()
                .map(|value| Dec::parse(value).unwrap())
                .collect()
        };
        let values = dec(&["1", "-2"]);
        let opens = dec(&["10", "4", "5", "3"]);
        assert_eq!(
            series(Units::PriceMoves, &values, &opens).unwrap(),
            [1.0, -2.0]
        );
        assert_eq!(
            series(Units::Returns, &values, &opens).unwrap(),
            [0.25, -0.4]
        );
        assert_eq!(series(Units::Returns, &values, &[]), None);
        for opens in [dec(&["10", "4", "5"]), dec(&["10", "4", "5", "3", "6"])] {
            assert_eq!(series(Units::PriceMoves, &values, &opens), None);
            assert_eq!(series(Units::Returns, &values, &opens), None);
        }
    }

    #[test]
    fn archive_load_rejects_tampered_short_and_nonpositive_rows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reference.json");
        let reason = |bytes: &[u8], digest: Option<&str>| {
            fs::write(&path, bytes).unwrap();
            load(&path, digest.unwrap_or(&sha256_hex(bytes)), &[1, 2]).unwrap_err()
        };
        let valid = br#"[{"open_ms":1,"open":"1"},{"open_ms":2,"open":"2"}]"#;
        assert_eq!(
            reason(valid, Some(&"0".repeat(64))),
            "reference_archive_hash_mismatch"
        );
        assert_eq!(
            reason(br#"[{"open_ms":1,"open":"1"}]"#, None),
            "invalid_reference_archive_length"
        );
        for open in ["0", "-1", "x"] {
            let bytes = format!(r#"[{{"open_ms":1,"open":"1"}},{{"open_ms":2,"open":"{open}"}}]"#);
            assert_eq!(
                reason(bytes.as_bytes(), None),
                "invalid_reference_archive_price"
            );
        }
        fs::write(&path, valid).unwrap();
        assert_eq!(load(&path, &sha256_hex(valid), &[1, 2]).unwrap().len(), 2);
    }
}
