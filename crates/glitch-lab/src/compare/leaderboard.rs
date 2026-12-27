pub mod command;

use std::{cmp::Ordering, collections::BTreeMap, path::Path};

use glitch_num::{Dec, NumError};
use glitch_store::Registry;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    evidence::{EvidenceError, TrialLedger, TrialOutcome},
    promotion::{self, Promotion},
    study::{Cell, StudyDeclaration},
    tearsheet::{html_text, markdown_text},
};

#[derive(Debug, Error)]
pub enum LeaderboardError {
    #[error(transparent)]
    Evidence(#[from] EvidenceError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Decimal(#[from] NumError),
    #[error(transparent)]
    Registry(#[from] glitch_store::Error),
    #[error(transparent)]
    Promotion(#[from] promotion::Error),
    #[error("score file must name the exact declaration and a nonempty single-line metric")]
    InvalidIdentity,
    #[error("scores must name distinct declared cells with a passed or rejected outcome")]
    InvalidScoreCell,
    #[error("interval must contain the score")]
    InvalidInterval,
    #[error("metric ranking requires a known inherited trial count")]
    UnknownTotal,
    #[error("INCOMPLETE: {0} pending cells")]
    Incomplete(u32),
    #[error("ablation requires a score for every declared cell")]
    MissingScores,
    #[error("axis has no matched swaps: {0}")]
    NoSwaps(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scores {
    declaration_sha256: String,
    metric: String,
    scores: Vec<Score>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Score {
    cell: Cell,
    value: String,
    interval: Option<Interval>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Interval {
    low: String,
    high: String,
}

#[derive(Default, Serialize)]
struct Counts {
    n_declared: u32,
    n_total: Option<u64>,
    n_completed: u32,
    n_failed: u32,
    n_unavailable: u32,
    n_untestable: u32,
    n_pending: u32,
}

#[derive(Serialize)]
struct Row<'a> {
    cell: &'a Cell,
    outcome: Option<TrialOutcome>,
    rank: Option<usize>,
    value: Option<String>,
    interval: Option<Interval>,
    #[serde(skip)]
    score: Option<Dec>,
}

/// ```compile_fail
/// use glitch_lab::compare::leaderboard::Leaderboard;
/// fn without_banner(board: &Leaderboard<'_>) {
///     board.top(1);
/// }
/// ```
#[derive(Serialize)]
pub struct Leaderboard<'a> {
    study: &'a str,
    declaration_sha256: &'a str,
    metric: String,
    counts: Counts,
    status: &'static str,
    summary: String,
    selection_adjusted: String,
    evidence: &'static str,
    live_eligible: bool,
    promotion: Option<Promotion>,
    rows: Vec<Row<'a>>,
}

#[derive(Serialize)]
pub struct RankedLeaderboard<'a> {
    #[serde(flatten)]
    board: Leaderboard<'a>,
    banner: String,
}

#[derive(Debug, Serialize)]
pub struct AblationDelta<'a> {
    pub from: &'a Cell,
    pub to: &'a Cell,
    pub difference: String,
}

impl<'a> Leaderboard<'a> {
    pub fn read(
        study: &'a StudyDeclaration,
        registry: &Path,
        scores: &[u8],
    ) -> Result<Self, LeaderboardError> {
        let input: Scores = glitch_canon::Strict::decode(scores)?;
        if input.declaration_sha256 != study.sha256() || !super::valid_label(&input.metric) {
            return Err(LeaderboardError::InvalidIdentity);
        }
        let outcomes = TrialLedger::read_only(registry, study)?.recorded_outcomes()?;
        let promotion = promotion::for_declaration(&Registry::open_ro(registry)?, study.sha256())?;
        let mut scores = BTreeMap::new();
        for entry in input.scores {
            if study.cells().binary_search(&entry.cell).is_err()
                || !matches!(
                    outcomes.get(&entry.cell),
                    Some(TrialOutcome::Passed | TrialOutcome::Rejected | TrialOutcome::Scored)
                )
                || scores.contains_key(&entry.cell)
            {
                return Err(LeaderboardError::InvalidScoreCell);
            }
            let score = Dec::parse(&entry.value)?;
            if let Some(interval) = &entry.interval
                && (Dec::parse(&interval.low)?.compare(&score).is_gt()
                    || Dec::parse(&interval.high)?.compare(&score).is_lt())
            {
                return Err(LeaderboardError::InvalidInterval);
            }
            scores.insert(entry.cell, (entry.value, entry.interval, score));
        }
        let n_declared = study.declared_trial_count();
        let mut counts = Counts {
            n_declared,
            n_total: study
                .inherited_trial_count()
                .map(|inherited| u64::from(n_declared) + u64::from(inherited)),
            ..Counts::default()
        };
        let rows = study
            .cells()
            .iter()
            .map(|cell| {
                let outcome = outcomes.get(cell).copied();
                match outcome {
                    Some(TrialOutcome::Passed | TrialOutcome::Rejected | TrialOutcome::Scored) => {
                        counts.n_completed += 1
                    }
                    Some(TrialOutcome::Failed) => counts.n_failed += 1,
                    Some(TrialOutcome::Unavailable) => counts.n_unavailable += 1,
                    Some(TrialOutcome::Untestable) => counts.n_untestable += 1,
                    None => counts.n_pending += 1,
                }
                let (value, interval, score) = match scores.remove(cell) {
                    Some((value, interval, score)) => (Some(value), interval, Some(score)),
                    None => (None, None, None),
                };
                Row {
                    cell,
                    outcome,
                    rank: None,
                    value,
                    interval,
                    score,
                }
            })
            .collect();
        let total = counts
            .n_total
            .map_or_else(|| "unknown".into(), |n| n.to_string());
        let status = if counts.n_pending == 0 {
            "COMPLETE"
        } else {
            "INCOMPLETE"
        };
        let summary = format!(
            "{status} · pending: {} · declared: {} · total: {total} · completed: {} · failed: {} · unavailable: {} · untestable: {}",
            counts.n_pending,
            counts.n_declared,
            counts.n_completed,
            counts.n_failed,
            counts.n_unavailable,
            counts.n_untestable
        );
        Ok(Self {
            study: study.id(),
            declaration_sha256: study.sha256(),
            metric: input.metric,
            counts,
            status,
            summary,
            selection_adjusted: format!("unadjusted (N={total})"),
            evidence: "EXPLORATORY (score provenance and staleness unverified)",
            live_eligible: promotion.is_some(),
            promotion,
            rows,
        })
    }

    pub fn sort_metric(mut self) -> Result<RankedLeaderboard<'a>, LeaderboardError> {
        let total = self.counts.n_total.ok_or(LeaderboardError::UnknownTotal)?;
        self.rows
            .sort_by(|left, right| match (left.score, right.score) {
                (Some(left), Some(right)) => right.compare(&left),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            });
        for (index, row) in self.rows.iter_mut().enumerate() {
            row.rank = row.score.map(|_| index + 1);
        }
        let banner = format!("best of N={total}; adjusted: {}", self.selection_adjusted);
        Ok(RankedLeaderboard {
            board: self,
            banner,
        })
    }

    pub fn ablation(&self, axis: &str) -> Result<Vec<AblationDelta<'a>>, LeaderboardError> {
        if self.counts.n_pending != 0 {
            return Err(LeaderboardError::Incomplete(self.counts.n_pending));
        }
        let mut groups = BTreeMap::<Cell, Vec<(&Cell, Dec)>>::new();
        for row in &self.rows {
            let score = row.score.ok_or(LeaderboardError::MissingScores)?;
            let mut context = row.cell.clone();
            if context.remove(axis).is_some() {
                groups.entry(context).or_default().push((row.cell, score));
            }
        }
        let mut deltas = Vec::new();
        for group in groups.values() {
            for (index, (from, base)) in group.iter().enumerate() {
                for (to, score) in group.iter().skip(index + 1) {
                    deltas.push(AblationDelta {
                        from,
                        to,
                        difference: score.checked_sub(base)?.to_canonical_string(),
                    });
                }
            }
        }
        if deltas.is_empty() {
            return Err(LeaderboardError::NoSwaps(axis.into()));
        }
        Ok(deltas)
    }

    pub fn markdown(&self) -> String {
        self.render(false, None)
    }

    pub fn html(&self) -> String {
        self.render(true, None)
    }

    fn render(&self, html: bool, banner: Option<&str>) -> String {
        let escape = if html { html_text } else { markdown_text };
        let title = escape(self.study);
        let metric = escape(&self.metric);
        let summary = escape(&self.summary);
        let evidence = escape(self.evidence);
        let adjusted = escape(&self.selection_adjusted);
        let mut output = if html {
            format!(
                "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>{title}</title></head><body><main><h1>{title}</h1><p>{summary}</p>"
            )
        } else {
            format!("# {title}\n\n{summary}\n\n")
        };
        if let Some(banner) = banner.map(escape) {
            if html {
                output.push_str(&format!("<p>{banner}</p>"));
            } else {
                output.push_str(&format!("{banner}\n\n"));
            }
        }
        let eligibility = self.promotion.as_ref().map_or_else(
            || "Live eligible: false".to_owned(),
            |record| {
                escape(&format!(
                    "Live eligible: true · strategy SHA-256 {} · instruments {} · max leverage {} · \
                     max position notional {} USD · max daily loss {} USD · approved by {} at {} (UTC Unix ms)",
                    record.strategy_sha256,
                    record.instruments.join(", "),
                    record.limits.max_leverage,
                    record.limits.max_position_notional_usd,
                    record.limits.max_daily_loss_usd,
                    record.approved_by,
                    record.approved_at_ms,
                ))
            },
        );
        let headers = ["Rank", "Cell", &metric, "Interval", "Outcome"];
        if html {
            output.push_str(&format!(
                "<p>{adjusted} · {evidence} · {eligibility}</p><table><thead><tr>"
            ));
            for header in headers {
                output.push_str(&format!("<th scope=\"col\">{header}</th>"));
            }
            output.push_str("</tr></thead><tbody>\n");
        } else {
            output.push_str(&format!(
                "{adjusted} · {evidence} · {eligibility}\n\n| {} |\n| --- | --- | --- | --- | --- |\n",
                headers.join(" | ")
            ));
        }
        for row in &self.rows {
            let cell = row
                .cell
                .iter()
                .map(|(axis, option)| format!("{axis}={option}"))
                .collect::<Vec<_>>()
                .join(", ");
            let interval = row.interval.as_ref().map_or_else(
                || "—".into(),
                |interval| format!("[{}, {}]", interval.low, interval.high),
            );
            let rank = row.rank.map_or_else(|| "—".into(), |rank| rank.to_string());
            let outcome = match row.outcome {
                None => "pending",
                Some(TrialOutcome::Passed) => "passed",
                Some(TrialOutcome::Scored) => "scored",
                Some(TrialOutcome::Rejected) => "rejected",
                Some(TrialOutcome::Failed) => "failed",
                Some(TrialOutcome::Unavailable) => "unavailable",
                Some(TrialOutcome::Untestable) => "untestable",
            };
            let fields = [
                rank,
                escape(&cell),
                escape(row.value.as_deref().unwrap_or("—")),
                escape(&interval),
                outcome.into(),
            ];
            if html {
                output.push_str(&format!("<tr><td>{}</td></tr>\n", fields.join("</td><td>")));
            } else {
                output.push_str(&format!("| {} |\n", fields.join(" | ")));
            }
        }
        if html {
            output.push_str("</tbody></table></main></body></html>\n");
        }
        output
    }
}

impl RankedLeaderboard<'_> {
    #[must_use]
    pub fn top(mut self, k: usize) -> Self {
        self.board.rows.truncate(
            k.min(
                self.board
                    .rows
                    .iter()
                    .take_while(|row| row.rank.is_some())
                    .count(),
            ),
        );
        self
    }

    pub fn markdown(&self) -> String {
        self.board.render(false, Some(&self.banner))
    }

    pub fn html(&self) -> String {
        self.board.render(true, Some(&self.banner))
    }
}
