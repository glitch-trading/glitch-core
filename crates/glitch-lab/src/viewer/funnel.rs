use std::{collections::BTreeMap, fmt::Write};

use glitch_store::{Record, Registry, Table};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    evidence::{
        Idea,
        trials::{Entry, Event, all_entries},
    },
    promotion::{self, Promotion},
    tearsheet::html_text,
};

const STAGES: [&str; 6] = [
    "Hypotheses written",
    "Coded and backtested",
    "Profitable after 2× costs",
    "Unseen data gate (Sharpe ≥ 0.5)",
    "Profitable in 5 of 6 windows",
    "t > 3 and DSR ≥ 0.95",
];

const GATES: [(&str, &str); 8] = [
    ("sample_size", "Sample size"),
    ("costs", "2× costs"),
    ("unseen_data", "Unseen data"),
    ("walk_forward", "Walk-forward"),
    ("significance", "t-statistic"),
    ("selection_bias", "Deflated Sharpe"),
    ("look_ahead", "One-bar delay"),
    ("beats-ladder", "Beats baseline ladder"),
];

#[derive(Serialize)]
struct JournalIdea<'a> {
    idea: &'a Idea,
    declaration_sha256: &'a str,
    inputs_json: String,
    written_n: u32,
    started_n: Option<u32>,
    status: &'static str,
    verdict: Option<&'a Value>,
    live_eligible: bool,
    promotion: Option<Promotion>,
}

struct Group<'a> {
    run: &'a str,
    counts: [usize; STAGES.len()],
    ideas: Vec<JournalIdea<'a>>,
}

fn groups<'a>(
    registry: &Registry,
    entries: &'a [Entry],
) -> Result<Vec<Group<'a>>, super::ViewerError> {
    let mut runs = BTreeMap::<_, Vec<_>>::new();
    let mut started = BTreeMap::new();
    let mut verdicts = BTreeMap::new();
    for entry in entries {
        let digest = &entry.declaration_sha256;
        match &entry.event {
            Event::IdeaWritten {
                idea,
                inputs,
                n_trials_to_date,
            } => {
                runs.entry(&idea.run)
                    .or_default()
                    .push((idea, digest, inputs, n_trials_to_date));
            }
            Event::GateStarted {
                n_trials_to_date, ..
            } => {
                started.insert(digest, n_trials_to_date);
            }
            Event::Gated { verdict } => {
                verdicts.insert(digest, verdict);
            }
            _ => {}
        }
    }
    let mut groups = Vec::new();
    for (run, ideas) in runs {
        let mut counts = [0_usize; STAGES.len()];
        let mut journal = Vec::new();
        for (idea, digest, inputs, written_n) in ideas {
            let verdict = verdicts.get(digest).copied();
            let gates = verdict.map(|verdict| &verdict["gates"]);
            let passed = |key: &str| {
                gates
                    .and_then(|gates| gates.get(key))
                    .is_some_and(|gate| gate["status"] == "PASS")
            };
            let backtested = gates
                .and_then(|gates| gates.get("sample_size"))
                .is_some_and(|gate| gate["value"].is_u64());
            let costs = backtested && passed("costs");
            let unseen = costs && passed("unseen_data");
            let windows = unseen && passed("walk_forward");
            let survivor = windows && verdict.is_some_and(|verdict| verdict["status"] == "PASS");
            for (count, reached) in counts
                .iter_mut()
                .zip([true, backtested, costs, unseen, windows, survivor])
            {
                *count += usize::from(reached);
            }
            let n = started.get(digest).map(|n| **n);
            let status = match (verdict, n, survivor) {
                (Some(verdict), _, _) if verdict["status"] == "CONTAMINATED" => {
                    "CONTAMINATED · exploratory only"
                }
                (_, _, true) => "Passed",
                (Some(_), _, false) => "Rejected",
                (None, Some(_), false) => "Started · verdict missing",
                (None, None, false) => "Written · pending",
            };
            let promotion = promotion::for_declaration(registry, digest)?;
            journal.push(JournalIdea {
                idea,
                live_eligible: promotion.is_some(),
                promotion,
                declaration_sha256: digest,
                inputs_json: serde_json::to_string_pretty(inputs)?,
                written_n: *written_n,
                started_n: n,
                status,
                verdict,
            });
        }
        groups.push(Group {
            run,
            counts,
            ideas: journal,
        });
    }
    Ok(groups)
}

pub(super) fn report(registry: &Registry, records: &[Record]) -> Result<Value, super::ViewerError> {
    let entries = all_entries(records)?;
    let groups = groups(registry, &entries)?;
    let live_eligible = any_promoted(&groups);
    let runs = groups.into_iter().map(|group| {
        let total = group.counts.first().copied().unwrap_or_default();
        let stages = STAGES.into_iter().zip(group.counts).map(|(label, count)| {
            json!({"label": label, "count": count, "percent": format!("{:.2}", log_width(count, total))})
        }).collect::<Vec<_>>();
        json!({"run": group.run, "stages": stages, "ideas": group.ideas})
    }).collect::<Vec<_>>();
    Ok(json!({"runs": runs, "gate_labels": GATES, "live_eligible": live_eligible}))
}

fn any_promoted(groups: &[Group<'_>]) -> bool {
    groups
        .iter()
        .flat_map(|group| &group.ideas)
        .any(|idea| idea.live_eligible)
}

pub fn funnel_html(path: &std::path::Path) -> Result<String, super::ViewerError> {
    let registry = Registry::open_ro(path)?;
    let records = registry.records(Table::LedgerEntries)?;
    let entries = all_entries(&records)?;
    let runs = groups(&registry, &entries)?;
    let mut html = String::from(if any_promoted(&runs) {
        "<p>Live eligible: true for promoted studies below.</p>"
    } else {
        "<p>Paper research · Live eligible: false.</p>"
    });
    if runs.is_empty() {
        html.push_str("<p>No hypotheses journaled in this snapshot.</p>");
    }
    for Group { run, counts, ideas } in runs {
        let mut rows = String::new();
        for row in ideas {
            let JournalIdea {
                idea,
                declaration_sha256: digest,
                inputs_json,
                written_n,
                started_n: n,
                status,
                verdict,
                live_eligible: _,
                promotion,
            } = row;
            let gates = verdict.map(|verdict| &verdict["gates"]);
            write!(
                rows,
                "<details><summary>{} · {status}</summary><p>{}</p><p><strong>Rationale</strong> {}</p>\
                 <p><strong>Failure mode</strong> {}</p><p>Declaration SHA-256 <code>{digest}</code></p>\
                 <p>Trials to date at writing: {written_n}{}</p>",
                html_text(&idea.id),
                html_text(&idea.hypothesis),
                html_text(&idea.rationale),
                html_text(&idea.failure_mode),
                n.map_or_else(String::new, |n| format!(" · at trial start: {n}"))
            )?;
            if let Some(record) = promotion {
                write!(
                    rows,
                    "<p><strong>Live eligible: true</strong> · strategy SHA-256 <code>{}</code> · \
                     instruments {} · max leverage {} · max position notional {} USD · \
                     max daily loss {} USD · approved by {} at <code>{}</code> (UTC Unix ms)</p>",
                    html_text(&record.strategy_sha256),
                    html_text(&record.instruments.join(", ")),
                    html_text(&record.limits.max_leverage),
                    html_text(&record.limits.max_position_notional_usd),
                    html_text(&record.limits.max_daily_loss_usd),
                    html_text(&record.approved_by),
                    record.approved_at_ms,
                )?;
            }
            if let (Some(model), Some(cutoff)) = (&idea.proposer_model, idea.knowledge_cutoff) {
                write!(
                    rows,
                    "<p>Proposer <strong>{}</strong> · Knowledge cutoff <code>{cutoff}</code> (UTC Unix ms)</p>",
                    html_text(model)
                )?;
            } else {
                rows.push_str(
                    "<p>Proposer knowledge cutoff unavailable in legacy journal record.</p>",
                );
            }
            if let Some(gates) = gates {
                rows.push_str("<ul>");
                for (key, label) in GATES {
                    if let Some(gate) = gates.get(key).filter(|gate| gate["status"] != "PASS") {
                        let reason = gate["reason"].as_str().unwrap_or("Threshold missed");
                        let flag = contamination_flag(gate);
                        write!(rows, "<li>{label} · {flag}{}</li>", html_text(reason))?;
                        if key == "look_ahead" {
                            rows.push_str("<li>Failed delayed replay checks<ul>");
                            for (shifted_key, shifted_label) in GATES {
                                let Some(shifted) = gate["shifted_gates"].get(shifted_key) else {
                                    continue;
                                };
                                if shifted["status"] != "PASS" {
                                    let reason =
                                        shifted["reason"].as_str().unwrap_or("Threshold missed");
                                    let flag = contamination_flag(shifted);
                                    write!(
                                        rows,
                                        "<li>{shifted_label} · {flag}{}</li>",
                                        html_text(reason)
                                    )?;
                                }
                            }
                            rows.push_str("</ul></li>");
                        }
                    }
                }
                rows.push_str("</ul>");
                if let Some(ladder) = gates.get("beats-ladder") {
                    render_ladder(&mut rows, ladder)?;
                }
            }
            if let Some(diagnostics) = verdict.and_then(|verdict| verdict.get("diagnostics")) {
                render_diagnostics(&mut rows, diagnostics)?;
            }
            write!(
                rows,
                "<p><strong>Frozen inputs</strong></p><pre>{}</pre></details>",
                html_text(&inputs_json)
            )?;
        }
        write!(
            html,
            "<section><h2>{}</h2><p>Bar lengths use log₁₀(count + 1). The final stage requires all declared gates.</p><ol class=\"funnel\">",
            html_text(run)
        )?;
        for (stage, count) in STAGES.into_iter().zip(counts) {
            let width = log_width(count, counts.first().copied().unwrap_or_default());
            write!(
                html,
                "<li><span>{stage}</span> <strong>{count}</strong><div aria-hidden=\"true\"><i style=\"width:{width:.2}%\"></i></div></li>"
            )?;
        }
        write!(
            html,
            "</ol><h3>Journal and rejection reasons</h3>{rows}</section>"
        )?;
    }
    Ok(super::standalone_report(
        "Hypothesis funnel",
        &format!(
            "<style>.funnel i{{display:block;height:.5em;background:currentColor}}</style>{html}"
        ),
    ))
}

fn contamination_flag(gate: &serde_json::Value) -> &'static str {
    if gate["status"] == "CONTAMINATED" {
        "CONTAMINATED · "
    } else {
        ""
    }
}

#[allow(
    clippy::disallowed_types,
    clippy::float_arithmetic,
    clippy::cast_precision_loss
)]
fn log_width(count: usize, total: usize) -> f64 {
    100.0 * (count as f64).ln_1p() / (total as f64).ln_1p()
}

fn render_ladder(rows: &mut String, gate: &serde_json::Value) -> std::fmt::Result {
    let value = &gate["value"];
    let text = |value: &serde_json::Value| html_text(value.as_str().unwrap_or("—"));
    write!(rows, "<h4>Baseline ladder · {}</h4>", text(&gate["status"]))?;
    let Some(rules) = value["rules"].as_array() else {
        return Ok(());
    };
    write!(
        rows,
        "<p>Excess over {}: {} · Required: &gt; {}</p><table><thead><tr><th>Rule</th><th>Net total</th><th>Net by window (1–6)</th></tr></thead><tbody>",
        text(&value["best_rule"]),
        text(&value["excess_net"]),
        text(
            gate["threshold"]
                .get("excess_net_gt")
                .unwrap_or(&serde_json::Value::Null)
        )
    )?;
    let mut row = |name, net: &serde_json::Value, windows: &serde_json::Value| {
        let windows = windows
            .as_array()
            .into_iter()
            .flatten()
            .map(text)
            .collect::<Vec<_>>()
            .join(" · ");
        write!(
            rows,
            "<tr><th scope=\"row\">{name}</th><td>{}</td><td>{windows}</td></tr>",
            text(net)
        )
    };
    row(
        "Candidate".to_owned(),
        &value["candidate_net"],
        &value["candidate_net_by_window"],
    )?;
    for rule in rules {
        row(text(&rule["rule"]), &rule["net"], &rule["net_by_window"])?;
    }
    rows.push_str("</tbody></table>");
    Ok(())
}

fn cell(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => html_text(text),
        serde_json::Value::Null => "—".to_owned(),
        other => html_text(&other.to_string()),
    }
}

fn tail_cells(tails: &serde_json::Value) -> String {
    if tails.is_null() {
        return "<td colspan=\"4\">—</td>".to_owned();
    }
    if let Some(reason) = tails["unavailable_reason"].as_str() {
        return format!("<td colspan=\"4\">{}</td>", html_text(reason));
    }
    let drawdown = &tails["max_drawdown"];
    let recovered = if drawdown["recovered"] == true {
        ""
    } else {
        " · not recovered"
    };
    let pointer = |path| cell(tails.pointer(path).unwrap_or(&serde_json::Value::Null));
    format!(
        "<td>{}</td><td>{}{recovered}</td><td>{} {}</td><td>{}</td>",
        cell(&drawdown["depth"]),
        cell(&drawdown["underwater_bars"]),
        pointer("/worst_month/month"),
        pointer("/worst_month/net"),
        cell(&tails["expected_shortfall"])
    )
}

fn render_diagnostics(rows: &mut String, report: &serde_json::Value) -> std::fmt::Result {
    rows.push_str("<h4>Exposure and tails · information only, not a gate</h4>");
    if report["status"] != "REPORTED" {
        rows.push_str("<p>No reference asset or expected shortfall level was declared.</p>");
        return Ok(());
    }
    let fit = |sample: &serde_json::Value, key: &str| {
        let regression = &sample["regression"];
        format!(
            "{} (t {})",
            cell(&regression[key]),
            cell(&regression[&format!("{key}_t")])
        )
    };
    write!(
        rows,
        "<p>Reference {}{} · Expected shortfall level {}{}</p><table><thead><tr><th>Sample</th>\
         <th>Net</th><th>Beta</th><th>Alpha per bar</th><th>Max drawdown</th>\
         <th>Underwater bars</th><th>Worst month</th><th>Expected shortfall</th></tr></thead><tbody>",
        cell(&report["reference"]),
        report
            .pointer("/reference_archive/source")
            .and_then(serde_json::Value::as_str)
            .map_or_else(String::new, |source| format!(" ({})", html_text(source))),
        cell(&report["expected_shortfall_level"]),
        report["regression_units"]
            .as_str()
            .map_or_else(String::new, |units| format!(
                " · Regression units {}",
                html_text(units)
            ))
    )?;
    for (label, key) in [("Development", "development"), ("Holdout", "holdout")] {
        let sample = &report[key];
        if let Some(reason) = sample["unavailable_reason"].as_str() {
            write!(
                rows,
                "<tr><th scope=\"row\">{label}</th><td colspan=\"7\">{}</td></tr>",
                html_text(reason)
            )?;
            continue;
        }
        write!(
            rows,
            "<tr><th scope=\"row\">{label}</th><td>{}</td><td>{}</td><td>{}</td>{}</tr>",
            cell(&sample["net"]),
            fit(sample, "beta"),
            fit(sample, "alpha"),
            tail_cells(&sample["tails"])
        )?;
    }
    for (index, window) in report["walk_forward_windows"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        write!(
            rows,
            "<tr><th scope=\"row\">Window {}</th><td>{}</td><td>{}</td><td>{}</td>{}</tr>",
            index + 1,
            cell(&window["net"]),
            fit(window, "beta"),
            fit(window, "alpha"),
            tail_cells(&window["tails"])
        )?;
    }
    rows.push_str("</tbody></table>");
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::tail_cells;

    #[test]
    fn window_tail_cells_cover_legacy_unavailable_and_unrecovered_rows() {
        assert_eq!(tail_cells(&json!(null)), "<td colspan=\"4\">—</td>");
        assert_eq!(
            tail_cells(&json!({"unavailable_reason": "undefined_tails"})),
            "<td colspan=\"4\">undefined_tails</td>"
        );
        let tails = json!({
            "max_drawdown": {"depth": "3", "underwater_bars": 2, "recovered": false},
            "worst_month": {"month": "1970-01", "net": "-3"},
            "expected_shortfall": "-2",
        });
        assert_eq!(
            tail_cells(&tails),
            "<td>3</td><td>2 · not recovered</td><td>1970-01 -3</td><td>-2</td>"
        );
    }
}
