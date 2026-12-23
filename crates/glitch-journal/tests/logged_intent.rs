#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test failures should identify their assertion"
)]

use glitch_journal::intent_log::IntentLog;
use glitch_journal::{Binding, Error, Intent, Journal, Market, Outcome, Side, State};
use glitch_num::Dec;
use std::path::Path;
use tempfile::tempdir;

fn binding() -> Binding {
    Binding::new(Market::Hyperliquid, "testnet", "dedicated account").expect("test binding")
}

fn order(id: &str, price: &str) -> Intent {
    Intent::new(
        id,
        "BTC",
        Side::Buy,
        Dec::parse(price).expect("price"),
        Dec::parse("0.001").expect("quantity"),
        false,
    )
    .expect("test intent")
}

fn open(dir: &Path) -> Result<(Journal, IntentLog), Error> {
    let log_path = dir.join("intent.log");
    let log = if log_path.exists() {
        IntentLog::open(&log_path, &binding())?
    } else {
        IntentLog::create(&log_path, &binding(), 8)?
    };
    Ok((Journal::open(&dir.join("orders.db"), &binding())?, log))
}

#[test]
fn logged_intent_is_projected_after_send_and_then_marked() -> Result<(), Error> {
    let dir = tempdir()?;
    let (mut journal, mut log) = open(dir.path())?;
    let intent = order("client-1", "100.01");
    let permit = journal.record_logged_intent(&mut log, &intent)?;
    assert_eq!(permit.intent().client_id(), "client-1");
    assert!(matches!(journal.state("client-1"), Err(Error::Missing)));
    journal.project(&mut log)?;
    assert_eq!(journal.state("client-1")?, State::Pending);
    journal.mark("client-1", Outcome::Rejected)?;
    journal.project(&mut log)?;
    assert_eq!(
        journal.history("client-1")?,
        [State::Pending, State::Rejected]
    );
    let _permit = journal.record_logged_intent(&mut log, &order("client-2", "100.01"))?;
    let ids: Vec<_> = log.intents().iter().map(Intent::client_id).collect();
    assert_eq!(ids, ["client-1", "client-2"]);
    Ok(())
}

#[test]
fn logged_intent_refuses_what_record_intent_refuses() -> Result<(), Error> {
    let dir = tempdir()?;
    let (mut journal, mut log) = open(dir.path())?;
    let _permit = journal.record_logged_intent(&mut log, &order("client-1", "100.01"))?;
    let unprojected = journal
        .record_logged_intent(&mut log, &order("client-2", "100.01"))
        .map(drop);
    assert!(matches!(unprojected, Err(Error::Unresolved)));
    let duplicate = journal
        .record_logged_intent(&mut log, &order("client-1", "100.01"))
        .map(drop);
    assert!(matches!(duplicate, Err(Error::Duplicate)));

    journal.project(&mut log)?;
    let pending = journal
        .record_logged_intent(&mut log, &order("client-2", "100.01"))
        .map(drop);
    assert!(matches!(pending, Err(Error::Unresolved)));
    journal.mark("client-1", Outcome::Rejected)?;
    let duplicate = journal
        .record_logged_intent(&mut log, &order("client-1", "100.01"))
        .map(drop);
    assert!(matches!(duplicate, Err(Error::Duplicate)));

    let _permit = journal.record_intent(&order("sqlite-only", "100.01"))?;
    journal.mark("sqlite-only", Outcome::Rejected)?;
    let duplicate = journal
        .record_logged_intent(&mut log, &order("sqlite-only", "100.01"))
        .map(drop);
    assert!(matches!(duplicate, Err(Error::Duplicate)));

    journal.halt("operator review")?;
    let halted = journal
        .record_logged_intent(&mut log, &order("client-2", "100.01"))
        .map(drop);
    assert!(matches!(halted, Err(Error::Halted)));
    let ids: Vec<_> = log.intents().iter().map(Intent::client_id).collect();
    assert_eq!(ids, ["client-1"], "a refused intent must not reach the log");
    Ok(())
}

#[test]
fn log_with_another_binding_is_refused() -> Result<(), Error> {
    let dir = tempdir()?;
    let other = Binding::new(Market::Hyperliquid, "testnet", "other account")?;
    let mut log = IntentLog::create(&dir.path().join("intent.log"), &other, 4)?;
    let mut journal = Journal::open(&dir.path().join("orders.db"), &binding())?;
    let refused = journal
        .record_logged_intent(&mut log, &order("client-1", "100.01"))
        .map(drop);
    assert!(matches!(refused, Err(Error::Binding)));
    assert!(matches!(journal.project(&mut log), Err(Error::Binding)));
    assert!(log.intents().is_empty());
    Ok(())
}

#[test]
fn reopened_log_must_be_projected_before_new_intents() -> Result<(), Error> {
    let dir = tempdir()?;
    let (mut journal, mut log) = open(dir.path())?;
    let _permit = journal.record_logged_intent(&mut log, &order("client-1", "100.01"))?;
    journal.project(&mut log)?;
    journal.mark("client-1", Outcome::Rejected)?;
    drop((journal, log));

    let (mut journal, mut log) = open(dir.path())?;
    let refused = journal
        .record_logged_intent(&mut log, &order("client-2", "100.01"))
        .map(drop);
    assert!(matches!(refused, Err(Error::Unresolved)));
    journal.project(&mut log)?;
    assert_eq!(
        journal.history("client-1")?,
        [State::Pending, State::Rejected],
        "projection must not repeat an intent SQLite already holds"
    );
    let _permit = journal.record_logged_intent(&mut log, &order("client-2", "100.01"))?;
    Ok(())
}

#[test]
fn projection_that_disagrees_with_sqlite_halts() -> Result<(), Error> {
    let dir = tempdir()?;
    let (mut journal, log) = open(dir.path())?;
    let _permit = journal.record_intent(&order("client-1", "100.01"))?;
    journal.mark("client-1", Outcome::Rejected)?;
    drop((journal, log));
    let other = tempdir()?;
    let (mut writer, mut log) = open(other.path())?;
    let _permit = writer.record_logged_intent(&mut log, &order("client-1", "99"))?;
    drop(writer);

    let mut journal = Journal::open(&dir.path().join("orders.db"), &binding())?;
    assert!(matches!(journal.project(&mut log), Err(Error::Mismatch)));
    assert!(journal.halt_reason()?.is_some());
    assert!(!log.is_projected());
    assert_eq!(
        journal.intent("client-1")?.price().to_canonical_string(),
        "100.01"
    );
    Ok(())
}
