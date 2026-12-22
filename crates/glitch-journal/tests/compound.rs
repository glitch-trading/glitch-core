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
const VERSION: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
fn open(path: &std::path::Path, binding: &Binding) -> Result<Journal, Error> {
    let mut j = Journal::open(path, binding)?;
    let policy = glitch_journal::cooloff::Policy {
        losses: 3,
        hours: 24,
        probation_cap: Dec::parse("0.5")?,
        operators: &["fixture-operator"],
    };
    j.declare_cooloff(VERSION, &policy, None, 0)?;
    Ok(j)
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
    let mut j = open(&path, &binding)?;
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
    let mut j = open(&path, &binding)?;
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
        let mut j = open(&path, &b)?;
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
    let mut j = open(&path, &b)?;
    assert_eq!(j.state("legacy")?, glitch_journal::State::Accepted);
    assert!(matches!(
        j.attempt(&b, &attempt(1), &intent("one", "3")?),
        Err(Error::Unresolved)
    ));
    j.reconcile(
        "legacy",
        glitch_journal::Observation::new(
            b.clone(),
            intent("legacy", "1")?,
            glitch_journal::VenueStatus::Canceled,
        ),
    )?;
    assert!(j.attempt(&b, &attempt(1), &intent("one", "3")?)?);
    let mut first = filled(1)?;
    first.state = Status::Partial;
    assert!(j.observe(&b, "one", &first)?);
    let other = intent("other", "2")?;
    assert!(matches!(
        j.attempt(&b, &attempt(2), &other),
        Err(Error::Unresolved)
    ));
    assert!(matches!(j.record_intent(&other), Err(Error::Unresolved)));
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

fn binding() -> Result<Binding, Error> {
    Binding::new(Market::Hyperliquid, "testnet", "test")
}

#[test]
fn client_id_and_unresolved_barrier_are_shared() -> Result<(), Error> {
    let dir = tempdir()?;
    let b = binding()?;
    let mut j = open(&dir.path().join("orders"), &b)?;
    let first = intent("legacy", "1")?;
    let _permit = j.record_intent(&first)?;
    assert!(matches!(
        j.attempt(&b, &attempt(1), &intent("legacy", "2")?),
        Err(Error::Duplicate)
    ));
    assert!(matches!(
        j.attempt(&b, &attempt(1), &intent("other", "2")?),
        Err(Error::Unresolved)
    ));
    j.mark("legacy", glitch_journal::Outcome::Rejected)?;
    assert!(matches!(
        j.attempt(&b, &attempt(1), &first),
        Err(Error::Duplicate)
    ));
    j.attempt(&b, &attempt(1), &intent("one", "2")?)?;
    assert!(matches!(
        j.record_intent(&intent("one", "3")?),
        Err(Error::Duplicate)
    ));
    assert!(matches!(
        j.record_intent(&intent("two", "1")?),
        Err(Error::Unresolved)
    ));
    assert_eq!(j.unresolved()?, ["one"]);
    assert!(matches!(
        j.recover(
            |binding, id| Some(glitch_journal::Observation::new(
                binding.clone(),
                intent(id, "2").ok()?,
                glitch_journal::VenueStatus::Canceled
            )),
            &(),
            |_| Some((b.clone(), ()))
        ),
        Err(Error::Unresolved)
    ));
    for seq in 1..=2 {
        for cause in [
            Cause::Cancel("one"),
            Cause::Compensate("one"),
            Cause::Replace("one"),
        ] {
            let next = Attempt {
                attempt: 2,
                cause: Some(cause),
                ..attempt(1)
            };
            assert!(matches!(
                j.attempt(&b, &next, &intent("two", "2")?),
                Err(Error::Unresolved)
            ));
        }
        assert!(matches!(
            j.attempt(&b, &attempt(2), &intent("two", "2")?),
            Err(Error::Unresolved)
        ));
        j.observe(
            &b,
            "one",
            &event(
                seq,
                if seq == 1 {
                    Status::Unknown
                } else {
                    Status::Canceled
                },
            ),
        )?;
    }
    assert!(matches!(
        j.record_intent(&intent("one", "3")?),
        Err(Error::Duplicate)
    ));
    let next = Attempt {
        attempt: 2,
        cause: Some(Cause::Replace("one")),
        ..attempt(1)
    };
    assert!(j.attempt(&b, &next, &intent("two", "2")?)?);
    Ok(())
}

#[test]
fn retry_checks_all_intent_fields() -> Result<(), Error> {
    let dir = tempdir()?;
    let b = binding()?;
    let mut j = open(&dir.path().join("orders"), &b)?;
    let first = intent("one", "2")?;
    j.attempt(&b, &attempt(1), &first)?;
    for (asset, side, price, reduce) in [
        ("ETH", Side::Buy, "10", false),
        ("BTC", Side::Sell, "10", false),
        ("BTC", Side::Buy, "11", false),
        ("BTC", Side::Buy, "10", true),
    ] {
        let other = Intent::new(
            "one",
            asset,
            side,
            Dec::parse(price)?,
            Dec::parse("2")?,
            reduce,
        )?;
        assert!(matches!(
            j.attempt(&b, &attempt(1), &other),
            Err(Error::Mismatch)
        ));
    }
    for other in [
        Attempt {
            quantity_unit: "ETH",
            ..attempt(1)
        },
        Attempt {
            cash_unit: "EUR",
            ..attempt(1)
        },
        Attempt {
            decision_ms: 101,
            ..attempt(1)
        },
        Attempt {
            leg: "other",
            ..attempt(1)
        },
        Attempt {
            decision: 2,
            ..attempt(1)
        },
        attempt(2),
    ] {
        assert!(matches!(
            j.attempt(&b, &other, &first),
            Err(Error::Mismatch)
        ));
    }
    Ok(())
}

#[test]
fn rejects_invalid_attempts_and_fills_before_writing() -> Result<(), Error> {
    let dir = tempdir()?;
    let b = binding()?;
    let mut j = open(&dir.path().join("orders"), &b)?;
    let order = intent("one", "1")?;
    assert!(matches!(
        j.attempt(
            &b,
            &Attempt {
                attempt: 2,
                ..attempt(1)
            },
            &order
        ),
        Err(Error::InvalidInput)
    ));
    j.attempt(&b, &attempt(1), &order)?;
    let mut bad = filled(1)?;
    bad.state = Status::Partial;
    assert!(matches!(j.observe(&b, "one", &bad), Err(Error::Mismatch)));
    let f = bad.fill.as_mut().ok_or(Error::Missing)?;
    f.quantity = Dec::parse("0.5")?;
    f.side = Side::Sell;
    assert!(matches!(
        j.observe(&b, "one", &bad),
        Err(Error::InvalidInput)
    ));
    let f = bad.fill.as_mut().ok_or(Error::Missing)?;
    f.side = Side::Buy;
    f.revision = 2;
    assert!(matches!(j.observe(&b, "one", &bad), Err(Error::Mismatch)));
    assert_eq!(j.confirmed("one")?.state, Status::Pending);
    j.observe(&b, "one", &event(1, Status::Rejected))?;
    j.halt("fixture")?;
    assert!(matches!(
        j.attempt(&b, &attempt(2), &intent("two", "1")?),
        Err(Error::Halted)
    ));
    Ok(())
}

#[test]
fn missing_event_replays_against_later_fill() -> Result<(), Error> {
    let dir = tempdir()?;
    let b = binding()?;
    let path = dir.path().join("orders");
    let mut j = open(&path, &b)?;
    j.attempt(&b, &attempt(1), &intent("one", "2")?)?;
    j.observe(&b, "one", &filled(2)?)?;
    assert_eq!(j.confirmed("one")?.state, Status::Unknown);
    assert_eq!(j.unresolved()?, ["one"]);
    drop(j);
    let mut j = open(&path, &b)?;
    assert!(matches!(
        j.observe(&b, "one", &event(1, Status::Rejected)),
        Err(Error::Transition)
    ));
    assert_eq!(j.confirmed("one")?.state, Status::Unknown);
    assert!(j.observe(&b, "one", &event(1, Status::Accepted))?);
    assert_eq!(j.confirmed("one")?.state, Status::Filled);
    assert_eq!(j.confirmed("one")?.quantity.to_canonical_string(), "2");
    assert!(j.unresolved()?.is_empty());
    Ok(())
}

#[test]
fn partial_arrives_after_terminal_fill() -> Result<(), Error> {
    let dir = tempdir()?;
    let binding = Binding::new(Market::Hyperliquid, "testnet", "alpha")?;
    let mut j = open(&dir.path().join("orders"), &binding)?;
    j.attempt(&binding, &attempt(1), &intent("one", "4")?)?;
    let mut last = filled(2)?;
    last.fill.as_mut().ok_or(Error::Missing)?.execution = "trade-2";
    j.observe(&binding, "one", &last)?;
    assert_eq!(j.confirmed("one")?.state, Status::Unknown);
    let mut first = filled(1)?;
    first.state = Status::Partial;
    assert!(j.observe(&binding, "one", &first)?);
    let totals = j.confirmed("one")?;
    assert_eq!(totals.state, Status::Filled);
    assert_eq!(totals.quantity.to_canonical_string(), "4");
    assert_eq!(totals.cash.to_canonical_string(), "40");
    Ok(())
}

#[test]
fn cause_requires_the_next_attempt_on_the_same_leg() -> Result<(), Error> {
    let dir = tempdir()?;
    let b = binding()?;
    let mut j = open(&dir.path().join("orders"), &b)?;
    let parent = Attempt {
        decision: 2,
        ..attempt(1)
    };
    j.attempt(&b, &parent, &intent("one", "2")?)?;
    j.observe(&b, "one", &event(1, Status::Canceled))?;
    let child = Attempt {
        decision: 2,
        attempt: 2,
        cause: Some(Cause::Replace("one")),
        ..attempt(1)
    };
    let order = intent("two", "2")?;
    for invalid in [
        Attempt {
            decision: 1,
            ..child.clone()
        },
        Attempt {
            leg: "eth",
            ..child.clone()
        },
        Attempt {
            decision_ms: 99,
            ..child.clone()
        },
        Attempt {
            attempt: 7,
            ..child.clone()
        },
    ] {
        assert!(matches!(
            j.attempt(&b, &invalid, &order),
            Err(Error::Mismatch)
        ));
    }
    assert!(j.attempt(&b, &child, &order)?);
    assert!(!j.attempt(&b, &child, &order)?);
    for cause in [Cause::Replace("other"), Cause::Cancel("one")] {
        assert!(matches!(
            j.attempt(
                &b,
                &Attempt {
                    cause: Some(cause),
                    ..child.clone()
                },
                &order
            ),
            Err(Error::Mismatch)
        ));
    }
    Ok(())
}

#[test]
fn rejects_invalid_state_transitions() -> Result<(), Error> {
    use Status::*;
    for (start, invalid) in [
        (Accepted, vec![Accepted, Rejected]),
        (Canceled, vec![Accepted, Rejected, Unknown]),
        (Filled, vec![Accepted, Rejected, Canceled, Unknown]),
        (
            Rejected,
            vec![Accepted, Rejected, Canceled, Unknown, Partial, Filled],
        ),
    ] {
        let dir = tempdir()?;
        let b = binding()?;
        let mut j = open(&dir.path().join("orders"), &b)?;
        j.attempt(&b, &attempt(1), &intent("one", "2")?)?;
        let first = if start == Filled {
            filled(1)?
        } else {
            event(1, start)
        };
        j.observe(&b, "one", &first)?;
        for state in invalid {
            let mut next = event(2, state);
            if matches!(state, Partial | Filled) {
                next.fill = filled(2)?.fill;
                if state == Partial {
                    next.fill.as_mut().ok_or(Error::Missing)?.quantity = Dec::parse("1")?;
                }
            }
            assert!(
                matches!(j.observe(&b, "one", &next), Err(Error::Transition)),
                "{start:?} to {state:?}"
            );
            assert_eq!(j.confirmed("one")?.state, start);
        }
    }
    Ok(())
}

#[test]
fn duplicate_evidence_requires_identical_economics_and_owner() -> Result<(), Error> {
    let dir = tempdir()?;
    let b = binding()?;
    let mut j = open(&dir.path().join("orders"), &b)?;
    j.attempt(&b, &attempt(1), &intent("one", "2")?)?;
    let original = filled(1)?;
    j.observe(&b, "one", &original)?;
    let fill = original.fill.clone().ok_or(Error::Missing)?;
    for changed in [
        Fill {
            quantity: Dec::parse("1")?,
            ..fill.clone()
        },
        Fill {
            cash: Dec::parse("21")?,
            ..fill.clone()
        },
        Fill {
            fee_unit: "BTC",
            ..fill.clone()
        },
        Fill {
            fee: Dec::parse("0.2")?,
            ..fill.clone()
        },
    ] {
        let replay = Event {
            fill: Some(changed),
            ..original.clone()
        };
        assert!(matches!(
            j.observe(&b, "one", &replay),
            Err(Error::Mismatch)
        ));
    }
    let replay = Event {
        state: Status::Partial,
        ..original
    };
    assert!(matches!(
        j.observe(&b, "one", &replay),
        Err(Error::Mismatch)
    ));
    j.attempt(&b, &attempt(2), &intent("two", "2")?)?;
    let mut correction = filled(1)?;
    correction.fill.as_mut().ok_or(Error::Missing)?.revision = 2;
    assert!(matches!(
        j.observe(&b, "two", &correction),
        Err(Error::Mismatch)
    ));
    assert_eq!(j.confirmed("two")?.state, Status::Pending);
    Ok(())
}

#[test]
fn fill_state_matches_the_limit_on_arrival_and_replay() -> Result<(), Error> {
    for (state, limit) in [(Status::Partial, "2"), (Status::Filled, "3")] {
        for sequence in [1, 2] {
            let dir = tempdir()?;
            let b = binding()?;
            let mut j = open(&dir.path().join("orders"), &b)?;
            j.attempt(&b, &attempt(1), &intent("one", limit)?)?;
            let mut invalid = filled(sequence)?;
            invalid.state = state;
            if sequence == 2 {
                j.observe(&b, "one", &invalid)?;
                invalid = event(1, Status::Accepted);
            }
            assert!(matches!(
                j.observe(&b, "one", &invalid),
                Err(Error::Mismatch)
            ));
            assert_eq!(
                j.confirmed("one")?.state,
                if sequence == 1 {
                    Status::Pending
                } else {
                    Status::Unknown
                }
            );
        }
    }
    Ok(())
}

#[test]
fn validates_identifiers_and_positive_fill_amounts() -> Result<(), Error> {
    let dir = tempdir()?;
    let b = binding()?;
    let mut j = open(&dir.path().join("orders"), &b)?;
    let order = intent("one", "2")?;
    let bad = Attempt {
        leg: "bad leg",
        ..attempt(1)
    };
    assert!(matches!(
        j.attempt(&b, &bad, &order),
        Err(Error::InvalidInput)
    ));
    j.attempt(&b, &attempt(1), &order)?;
    assert!(matches!(
        j.observe(&b, "bad id", &filled(1)?),
        Err(Error::InvalidInput)
    ));
    for (quantity, cash) in [("0", "20"), ("-1", "20"), ("2", "0"), ("2", "-1")] {
        let mut invalid = filled(1)?;
        let fill = invalid.fill.as_mut().ok_or(Error::Missing)?;
        fill.quantity = Dec::parse(quantity)?;
        fill.cash = Dec::parse(cash)?;
        assert!(matches!(
            j.observe(&b, "one", &invalid),
            Err(Error::InvalidInput)
        ));
    }
    Ok(())
}
