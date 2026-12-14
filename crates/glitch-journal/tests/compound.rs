use glitch_journal::{Binding, Error, Intent, Journal, Market, Side, compound::*};
use glitch_num::Dec;
use tempfile::tempdir;

fn intent(id: &str, qty: &str) -> Result<Intent, Error> {
    Intent::new(
        id,
        "BTC",
        Side::Buy,
        Dec::parse("10")?,
        Dec::parse(qty)?,
        false,
    )
}
fn attempt(instance: i64) -> Attempt<'static> {
    Attempt {
        run: "r",
        version: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        plan_hash: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        group: "basket",
        instance,
        decision: 1,
        leg: "btc",
        attempt: 1,
        decision_ms: 100,
        quantity_unit: "BTC",
        cash_unit: "USD",
        cause: None,
    }
}
fn event(sequence: i64, state: Status) -> Event<'static> {
    Event {
        sequence,
        state,
        source_ms: 101,
        received_ms: 102,
        effective_ms: 101,
        fill: None,
    }
}
fn filled(sequence: i64) -> Result<Event<'static>, Error> {
    Ok(Event {
        fill: Some(Fill {
            execution: "trade-1",
            revision: 1,
            quantity: Dec::parse("2")?,
            cash: Dec::parse("20")?,
            fee: Dec::parse("0.1")?,
            fee_unit: "USD",
            side: Side::Buy,
        }),
        ..event(sequence, Status::Filled)
    })
}
#[test]
fn interrupted_and_reopened() -> Result<(), Error> {
    let dir = tempdir()?;
    let path = dir.path().join("orders");
    let binding = Binding::new(Market::Hyperliquid, "testnet", "alpha")?;
    let mut j = Journal::open(&path, &binding)?;
    assert!(j.attempt(&binding, &attempt(1), &intent("a", "2")?)?);
    assert!(!j.attempt(&binding, &attempt(1), &intent("a", "2")?)?);
    assert!(matches!(
        j.attempt(&binding, &attempt(1), &intent("a", "3")?),
        Err(Error::Mismatch)
    ));
    assert!(
        j.attempt(&binding, &attempt(1), &intent("different", "2")?)
            .is_err()
    );
    assert!(j.observe(&binding, "a", &event(1, Status::Unknown))?);
    drop(j);
    let mut j = Journal::open(&path, &binding)?;
    assert!(j.observe(&binding, "a", &event(2, Status::Accepted))?);
    assert!(j.observe(&binding, "a", &event(3, Status::Canceled))?);
    assert!(j.attempt(&binding, &attempt(2), &intent("b", "2")?)?);
    let fill = filled(4)?;
    assert!(j.observe(&binding, "a", &fill)?);
    assert!(!j.observe(&binding, "a", &fill)?);
    assert!(!j.observe(&binding, "a", &filled(5)?)?);
    let old = j.confirmed("a")?;
    assert_eq!(old.instance, 1);
    assert_eq!(old.plan_hash, attempt(1).plan_hash);
    let mut changed = attempt(1);
    changed.plan_hash = changed.version;
    changed.decision = 2;
    assert!(matches!(
        j.attempt(&binding, &changed, &intent("changed", "2")?),
        Err(Error::Mismatch)
    ));
    assert_eq!(old.quantity.to_canonical_string(), "2");
    assert_eq!(old.cash.to_canonical_string(), "20");
    assert_eq!(
        old.fees
            .get("USD")
            .ok_or(Error::Missing)?
            .to_canonical_string(),
        "0.1"
    );
    let mut correction = filled(5)?;
    if let Some(f) = &mut correction.fill {
        f.fee = Dec::parse("0.2")?;
    }
    assert!(j.observe(&binding, "a", &correction).is_err());
    if let Some(f) = &mut correction.fill {
        f.revision = 2;
    }
    assert!(j.observe(&binding, "a", &correction)?);
    assert_eq!(
        j.confirmed("a")?
            .fees
            .get("USD")
            .ok_or(Error::Missing)?
            .to_canonical_string(),
        "0.2"
    );
    assert!(j.observe(&binding, "b", &event(2, Status::Accepted))?);
    assert_eq!(j.confirmed("b")?.state, Status::Unknown);
    assert_eq!(j.confirmed("b")?.quantity.to_canonical_string(), "0");
    Ok(())
}
#[test]
fn scoped_execution_ids() -> Result<(), Error> {
    let dir = tempdir()?;
    for (market, account) in [
        (Market::Hyperliquid, "a"),
        (Market::Hyperliquid, "b"),
        (Market::Polymarket, "a"),
    ] {
        let b = Binding::new(market, "testnet", account)?;
        let path = dir.path().join(format!("{market:?}-{account}"));
        let mut j = Journal::open(&path, &b)?;
        assert!(j.attempt(&b, &attempt(1), &intent("order", "2")?)?);
        let wrong = Binding::new(market, "mainnet", account)?;
        assert!(matches!(
            j.observe(&wrong, "order", &filled(1)?),
            Err(Error::Binding)
        ));
        assert!(j.observe(&b, "order", &filled(1)?)?);
        drop(j);
        assert!(matches!(Journal::open(&path, &wrong), Err(Error::Binding)));
    }
    Ok(())
}

#[test]
fn legacy_binding_partial_and_overfill_rollback() -> Result<(), Error> {
    let dir = tempdir()?;
    let path = dir.path().join("old");
    let db = rusqlite::Connection::open(&path)?;
    db.execute_batch(include_str!("../src/schema.sql"))?;
    db.execute_batch(
        "INSERT INTO binding VALUES(1,'hyperliquid','testnet','alpha');
 INSERT INTO intents VALUES('legacy','BTC',1,'10','1',0);
 INSERT INTO events VALUES(1,'legacy','accepted');",
    )?;
    drop(db);
    let b = Binding::new(Market::Hyperliquid, "testnet", "alpha")?;
    let mut j = Journal::open(&path, &b)?;
    assert_eq!(j.state("legacy")?, glitch_journal::State::Accepted);
    assert!(j.attempt(&b, &attempt(1), &intent("one", "3")?)?);
    let mut first = filled(1)?;
    first.state = Status::Partial;
    assert!(j.observe(&b, "one", &first)?);
    let mut second = filled(2)?;
    let f = second.fill.as_mut().ok_or(Error::Missing)?;
    f.execution = "trade-2";
    assert!(matches!(
        j.observe(&b, "one", &second),
        Err(Error::Mismatch)
    ));
    assert_eq!(j.confirmed("one")?.state, Status::Partial);
    let f = second.fill.as_mut().ok_or(Error::Missing)?;
    f.quantity = Dec::parse("1")?;
    f.cash = Dec::parse("10")?;
    assert!(j.observe(&b, "one", &second)?);
    assert_eq!(j.confirmed("one")?.quantity.to_canonical_string(), "3");
    let mut bad = attempt(2);
    bad.cause = Some(Cause::Replace("one"));
    assert!(matches!(
        j.attempt(&b, &bad, &intent("two", "1")?),
        Err(Error::Mismatch)
    ));
    Ok(())
}
