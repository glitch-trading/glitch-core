#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::float_arithmetic,
    clippy::disallowed_types
)]

use glitch_num::Dec;
use glitch_stats::track_record::{
    Applied, Config, Correction, DEFAULT_MIN_RESOLVED, Decision, Error, Event, Journal, Outcome,
    ReferenceKind, Resolution, TrackRecord,
};

const VERSION: &str = "strategy-v1";

fn dec(text: &str) -> Dec {
    Dec::parse(text).unwrap()
}

fn text(value: &Dec) -> String {
    value.to_canonical_string()
}

fn config() -> Config {
    Config::new(DEFAULT_MIN_RESOLVED, 20, dec("0.02"), 10).unwrap()
}

fn decision(id: usize, probability: &str) -> Event {
    Event::Decision(Decision {
        decision_id: format!("decision-{id}"),
        strategy_version: VERSION.to_owned(),
        forecast_at_ms: id as i64,
        probability: dec(probability),
        reference_kind: ReferenceKind::MarketPrice,
        reference: dec("0.5"),
    })
}

fn resolution(id: usize, outcome: Outcome) -> Event {
    Event::Resolution(Resolution {
        decision_id: format!("decision-{id}"),
        outcome,
        resolved_at_ms: 1_000 + id as i64,
    })
}

fn fixture(resolved: usize) -> Vec<Event> {
    let mut events = Vec::new();
    for id in 0..resolved {
        let (p, won) = if id < 10 {
            ("0.8", id < 8)
        } else {
            ("0.3", id < 13)
        };
        events.push(decision(id, p));
        let outcome = if won { Outcome::Yes } else { Outcome::No };
        events.push(resolution(id, outcome));
    }
    events.push(decision(100, "0.9"));
    events.push(resolution(100, Outcome::Void));
    events.push(decision(101, "0.9"));
    events
}

fn record(events: &[Event]) -> TrackRecord {
    let mut record = TrackRecord::default();
    for event in events {
        assert_eq!(record.apply(event).unwrap(), Applied::Recorded);
    }
    record
}

fn forecast(id: usize, probability: &str, reference: &str) -> Event {
    Event::Decision(Decision {
        decision_id: format!("decision-{id}"),
        strategy_version: VERSION.to_owned(),
        forecast_at_ms: 10_000 + id as i64,
        probability: dec(probability),
        reference_kind: ReferenceKind::MarketPrice,
        reference: dec(reference),
    })
}

fn correct(
    record: &mut TrackRecord,
    id: usize,
    probability: &str,
    reference: &str,
    cost: &str,
) -> Correction {
    record.apply(&forecast(id, probability, reference)).unwrap();
    record
        .correct(&format!("decision-{id}"), &config(), &dec(cost))
        .unwrap()
}

#[test]
fn known_frequencies_reproduce_scores_and_shrinkage() {
    let record = record(&fixture(20));
    let report = record.report(VERSION, &config(), 10_000).unwrap();
    assert_eq!(
        (
            report.decisions,
            report.resolved,
            report.voided,
            report.unresolved
        ),
        (22, 20, 1, 1)
    );
    assert!(report.proven);
    assert_eq!(text(&report.brier.unwrap()), "0.185000000000000000");
    assert_eq!(
        text(&report.reference_brier.unwrap()),
        "0.250000000000000000"
    );
    let expected_log_loss =
        -(8.0 * 0.8_f64.ln() + 2.0 * 0.2_f64.ln() + 3.0 * 0.3_f64.ln() + 7.0 * 0.7_f64.ln()) / 20.0;
    assert!((report.log_loss.unwrap() - expected_log_loss).abs() < 1e-12);
    let bins: Vec<_> = report
        .reliability
        .iter()
        .map(|bin| {
            (
                bin.bin_index,
                bin.count,
                text(&bin.mean_probability),
                text(&bin.observed_rate),
            )
        })
        .collect();
    assert_eq!(
        bins,
        [
            (
                2,
                10,
                "0.300000000000000000".to_owned(),
                "0.300000000000000000".to_owned()
            ),
            (
                7,
                10,
                "0.800000000000000000".to_owned(),
                "0.800000000000000000".to_owned()
            ),
        ]
    );
    assert_eq!(text(&report.shrinkage_weight), "0.130000000000000000");

    let mut record = record;
    let correction = correct(&mut record, 200, "0.7", "0.5", "0.5");
    assert_eq!(text(&correction.probability), "0.506000000000000000");
    assert_eq!(text(&correction.raw_edge), "0.2");
    assert_eq!(text(&correction.edge), "0.006000000000000000");
    assert_eq!(text(&correction.cap_size(&dec("100"), 0).unwrap()), "3");
    assert_eq!(text(&correction.cap_size(&dec("3"), -2).unwrap()), "0.09");
}

#[test]
fn weight_grows_with_resolved_count() {
    let mut events = fixture(20);
    for id in 20..60 {
        events.push(decision(id, "0.6"));
        events.push(resolution(id, Outcome::Yes));
    }
    let report = record(&events).report(VERSION, &config(), 10_000).unwrap();
    assert_eq!(report.resolved, 60);
    assert_eq!(text(&report.shrinkage_weight), "0.245000000000000000");
}

#[test]
fn a_version_worse_than_its_references_has_no_edge() {
    let mut events = Vec::new();
    for id in 0..60 {
        events.push(decision(id, "0.9"));
        events.push(resolution(id, Outcome::No));
    }
    let mut record = record(&events);
    let report = record.report(VERSION, &config(), 10_000).unwrap();
    assert!(report.proven);
    assert_eq!(text(&report.brier.unwrap()), "0.810000000000000000");
    assert_eq!(text(&report.shrinkage_weight), "0");
    for (id, reference) in (200..).zip(["0.5", "0.6", "0.89", "0.91"]) {
        let correction = correct(&mut record, id, "0.9", reference, "0.5");
        assert_eq!(text(&correction.raw_edge), "0.4");
        assert_eq!(text(&correction.edge), "0", "reference {reference}");
        assert_eq!(text(&correction.cap_size(&dec("100"), 0).unwrap()), "0");
    }
}

#[test]
fn correction_reads_the_journaled_reference_at_forecast_time() {
    let mut record = record(&fixture(20));
    assert!(matches!(
        record.correct("decision-404", &config(), &dec("0.5")),
        Err(Error::UnknownDecision(_))
    ));
    record.apply(&forecast(200, "0.9", "0.90")).unwrap();
    assert!(matches!(
        record.correct("decision-200", &config(), &dec("0.5")),
        Err(Error::Reference(_))
    ));
    let market = correct(&mut record, 201, "0.9", "0.5", "0.5");
    assert_eq!(text(&market.probability), "0.532000000000000000");
    let mut early = forecast(202, "0.9", "0.5");
    if let Event::Decision(decision) = &mut early {
        decision.forecast_at_ms = 1_018;
    }
    record.apply(&early).unwrap();
    let unproven = record
        .correct("decision-202", &config(), &dec("0.5"))
        .unwrap();
    assert_eq!(text(&unproven.shrinkage_weight), "0");
    assert_eq!(text(&unproven.edge), "0");
}

#[test]
fn below_minimum_and_voided_markets_leave_edge_at_zero() {
    let mut events = fixture(19);
    events.push(decision(102, "0.8"));
    events.push(resolution(102, Outcome::Void));
    let mut record = record(&events);
    let report = record.report(VERSION, &config(), 10_000).unwrap();
    assert_eq!((report.resolved, report.voided), (19, 2));
    assert!(!report.proven);
    assert_eq!(text(&report.shrinkage_weight), "0");
    let correction = correct(&mut record, 200, "0.9", "0.7", "0.5");
    assert_eq!(text(&correction.raw_edge), "0.4");
    assert_eq!(text(&correction.edge), "0");
    assert_eq!(text(&correction.cap_size(&dec("100"), 0).unwrap()), "0");
}

#[test]
fn resolutions_after_the_decision_time_do_not_count() {
    let record = record(&fixture(20));
    let before_last = record.report(VERSION, &config(), 1_019).unwrap();
    assert_eq!((before_last.resolved, before_last.unresolved), (19, 3));
    assert!(!before_last.proven);
    let same_millisecond = record.report(VERSION, &config(), 1_018).unwrap();
    assert_eq!(
        (same_millisecond.resolved, same_millisecond.unresolved),
        (18, 4)
    );
    let other = record.report("strategy-v2", &config(), 10_000).unwrap();
    assert_eq!((other.decisions, other.resolved), (0, 0));
    assert!(other.brier.is_none());
}

#[test]
fn a_decision_never_counts_toward_its_own_correction() {
    let mut record = record(&fixture(19));
    let mut own = forecast(200, "0.9", "0.5");
    if let Event::Decision(decision) = &mut own {
        decision.forecast_at_ms = 5_000;
    }
    record.apply(&own).unwrap();
    record
        .apply(&Event::Resolution(Resolution {
            decision_id: "decision-200".to_owned(),
            outcome: Outcome::Yes,
            resolved_at_ms: 5_000,
        }))
        .unwrap();
    let report = record.report(VERSION, &config(), 5_000).unwrap();
    assert_eq!((report.resolved, report.unresolved), (19, 2));
    assert!(!report.proven);
    let correction = record
        .correct("decision-200", &config(), &dec("0.5"))
        .unwrap();
    assert_eq!(text(&correction.shrinkage_weight), "0");
    assert_eq!(text(&correction.edge), "0");
}

#[test]
fn correction_never_increases_edge_or_size() {
    let mut record = record(&fixture(20));
    let correction = correct(&mut record, 200, "0.4", "0.6", "0.3");
    assert_eq!(text(&correction.probability), "0.38");
    assert_eq!(text(&correction.raw_edge), "0.1");
    assert_eq!(text(&correction.edge), "0.08");
    assert_eq!(text(&correction.cap_size(&dec("7"), 0).unwrap()), "5");
    for (id, (p, reference, cost)) in (201..).zip([
        ("0.4", "0.5", "0.6"),
        ("1", "0", "0"),
        ("0", "1", "0"),
        ("0.55", "0.5", "0.5"),
    ]) {
        let correction = correct(&mut record, id, p, reference, cost);
        assert!(correction.edge.compare(&correction.raw_edge).is_le());
        assert!(correction.edge.compare(&dec("0")).is_ge());
        let size = correction.cap_size(&dec("12.345"), -2).unwrap();
        assert!(size.compare(&dec("12.34")).is_le());
    }
}

#[test]
fn restart_and_duplicate_resolution_leave_the_record_unchanged() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("track-record.jsonl");
    let events = fixture(20);
    let mut journal = Journal::open(&path).unwrap();
    for event in &events {
        assert_eq!(journal.append(event).unwrap(), Applied::Recorded);
    }
    let bytes = std::fs::read(&path).unwrap();
    let before = journal.record().clone();

    assert_eq!(
        journal.append(&resolution(3, Outcome::Yes)).unwrap(),
        Applied::Duplicate
    );
    assert_eq!(
        journal.append(&decision(3, "0.80")).unwrap(),
        Applied::Duplicate
    );
    assert!(matches!(
        journal.append(&resolution(3, Outcome::Void)),
        Err(Error::ResolutionConflict(_))
    ));
    assert!(matches!(
        journal.append(&decision(3, "0.81")),
        Err(Error::DecisionConflict(_))
    ));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(journal.record(), &before);
    drop(journal);

    let mut reopened = Journal::open(&path).unwrap();
    assert_eq!(reopened.record(), &before);
    assert_eq!(
        reopened.append(&resolution(3, Outcome::Yes)).unwrap(),
        Applied::Duplicate
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let report = reopened
        .record()
        .report(VERSION, &config(), 10_000)
        .unwrap();
    assert_eq!(text(&report.brier.unwrap()), "0.185000000000000000");
    assert_eq!(text(&report.shrinkage_weight), "0.130000000000000000");

    let doubled = directory.path().join("doubled.jsonl");
    std::fs::write(&doubled, [bytes.clone(), bytes].concat()).unwrap();
    assert_eq!(Journal::open(&doubled).unwrap().record(), &before);
}

#[test]
fn rejects_invalid_events_and_configs() {
    let mut record = TrackRecord::default();
    assert!(matches!(
        record.apply(&decision(1, "1.01")),
        Err(Error::Probability)
    ));
    assert!(matches!(
        record.apply(&resolution(1, Outcome::Yes)),
        Err(Error::UnknownDecision(_))
    ));
    record.apply(&decision(1, "0.6")).unwrap();
    let early = Event::Resolution(Resolution {
        decision_id: "decision-1".to_owned(),
        outcome: Outcome::Yes,
        resolved_at_ms: 0,
    });
    assert!(matches!(record.apply(&early), Err(Error::Chronology(_))));
    assert!(matches!(
        record.correct("decision-1", &config(), &dec("-0.1")),
        Err(Error::Probability)
    ));
    for (decision_id, strategy_version) in [("", VERSION), ("decision-2", "")] {
        let unnamed = Event::Decision(Decision {
            decision_id: decision_id.to_owned(),
            strategy_version: strategy_version.to_owned(),
            forecast_at_ms: 2,
            probability: dec("0.6"),
            reference_kind: ReferenceKind::BaseRate,
            reference: dec("0.5"),
        });
        assert!(matches!(record.apply(&unnamed), Err(Error::Identity)));
    }
    assert!(matches!(
        Config::new(0, 20, dec("0"), 10),
        Err(Error::Config)
    ));
    assert!(matches!(
        Config::new(20, 0, dec("0"), 10),
        Err(Error::Config)
    ));
    assert!(matches!(
        Config::new(20, 20, dec("0"), 0),
        Err(Error::Config)
    ));
    assert!(matches!(
        Config::new(20, 20, dec("1.5"), 10),
        Err(Error::Probability)
    ));

    let valid = r#"{"event":"decision","decision_id":"d","strategy_version":"v","forecast_at_ms":1,"probability":"0.6","reference_kind":"market_price","reference":"0.5"}"#;
    assert!(serde_json::from_str::<Event>(valid).is_ok());
    for invalid in [
        valid.replace(r#""0.6""#, r#""1.2""#),
        valid.replace(r#""0.6""#, "0.6"),
        valid.replace(r#""forecast_at_ms""#, r#""extra":1,"forecast_at_ms""#),
    ] {
        assert!(
            serde_json::from_str::<Event>(&invalid).is_err(),
            "{invalid}"
        );
    }

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("torn.jsonl");
    std::fs::write(&path, format!("{valid}\n{{\"event\":\"resol")).unwrap();
    assert!(matches!(Journal::open(&path), Err(Error::Torn)));
    std::fs::write(&path, format!("{valid}\n{{\"event\":\"resol\n")).unwrap();
    assert!(matches!(
        Journal::open(&path),
        Err(Error::Malformed { line: 2, .. })
    ));
}

#[test]
fn journal_has_one_writer_and_drops_a_torn_tail() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("track-record.jsonl");
    let mut journal = Journal::open(&path).unwrap();
    assert!(matches!(Journal::open(&path), Err(Error::Locked)));
    journal.append(&decision(1, "0.6")).unwrap();
    let mut torn = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    std::io::Write::write_all(&mut torn, b"{\"event\":\"resol").unwrap();
    drop(torn);
    journal.append(&resolution(1, Outcome::Yes)).unwrap();
    let expected = journal.record().clone();
    drop(journal);
    assert_eq!(Journal::open(&path).unwrap().record(), &expected);
}
