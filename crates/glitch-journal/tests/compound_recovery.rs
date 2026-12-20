use glitch_journal::compound::{Attempt, Cause, Event, Fill, Status};
use glitch_journal::{Binding, Error, Intent, Journal, Market, Outcome, Side, State};
use glitch_num::Dec;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::fs;
use tempfile::tempdir;

#[test]
fn separate_journals_preserve_partial_acknowledgement_and_dual_rejection()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempdir()?;
    let perpetual = Binding::new(Market::Hyperliquid, "testnet", "fixture-perpetual")?;
    let outcome = Binding::new(Market::Polymarket, "fixture", "fixture-outcome")?;
    let client_id = "fixture-order-1";
    let perpetual_intent = Intent::new(
        client_id,
        "BTC",
        Side::Sell,
        Dec::parse("40000")?,
        Dec::parse("0.02")?,
        true,
    )?;
    let outcome_intent = Intent::new(
        client_id,
        "fixture-up",
        Side::Buy,
        Dec::parse("0.51")?,
        Dec::parse("2")?,
        false,
    )?;
    let next = Intent::new(
        "fixture-order-2",
        "BTC",
        Side::Buy,
        Dec::parse("40000")?,
        Dec::parse("0.02")?,
        false,
    )?;

    for (scenario, reply, state, unresolved) in [
        (
            "partial",
            Outcome::Accepted,
            State::Accepted,
            vec![client_id.to_owned()],
        ),
        ("dual-reject", Outcome::Rejected, State::Rejected, vec![]),
    ] {
        let perpetual_path = root.path().join(format!("{scenario}-perpetual.db"));
        let outcome_path = root.path().join(format!("{scenario}-outcome.db"));
        let mut left = Journal::open(&perpetual_path, &perpetual)?;
        let mut right = Journal::open(&outcome_path, &outcome)?;

        let _left_permit = left.record_intent(&perpetual_intent)?;
        let _right_permit = right.record_intent(&outcome_intent)?;
        left.mark(client_id, reply)?;
        right.mark(client_id, Outcome::Rejected)?;

        for (mut journal, path, binding, expected, held) in [
            (
                left,
                perpetual_path,
                &perpetual,
                state,
                unresolved.as_slice(),
            ),
            (right, outcome_path, &outcome, State::Rejected, &[]),
        ] {
            journal.halt("fixture operator stop")?;
            drop(journal);

            let mut reopened = Journal::open(&path, binding)?;
            assert_eq!(
                reopened.halt_reason()?.as_deref(),
                Some("fixture operator stop")
            );
            assert_eq!(reopened.history(client_id)?, [State::Pending, expected]);
            assert_eq!(reopened.unresolved()?, held);
            assert!(matches!(reopened.record_intent(&next), Err(Error::Halted)));
            assert!(matches!(
                reopened.state(next.client_id()),
                Err(Error::Missing)
            ));
        }
    }
    Ok(())
}

#[test]
fn stopped_journal_can_be_inventoried_from_a_read_only_copy()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempdir()?;
    let original = root.path().join("journal.db");
    let backup = root.path().join("recovery.db");
    let binding = Binding::new(Market::Hyperliquid, "testnet", "fixture-perpetual")?;
    let order = |id| {
        Intent::new(
            id,
            "BTC",
            Side::Sell,
            Dec::parse("40000")?,
            Dec::parse("0.02")?,
            true,
        )
    };
    let rejected = order("fixture-rejected")?;
    let unresolved = order("fixture-unresolved")?;
    let opening = Dec::parse("10000")?;
    let mut journal = Journal::open(&original, &binding)?;
    journal.pin_daily_opening("", 20000, opening)?;
    let _permit = journal.record_intent(&rejected)?;
    journal.mark(rejected.client_id(), Outcome::Rejected)?;
    let _permit = journal.record_intent(&unresolved)?;
    journal.mark(unresolved.client_id(), Outcome::Unknown)?;
    journal.halt("fixture recovery hold")?;
    assert_eq!(journal.unresolved()?, [unresolved.client_id()]);
    drop(journal);

    let original_bytes = fs::read(&original)?;
    fs::copy(&original, &backup)?;
    let copy = Connection::open_with_flags(&backup, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let application: i64 = copy.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let version: i64 = copy.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let mode: String = copy.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    assert_eq!((application, version), (0x474C4A52, 1));
    assert_eq!(mode, "delete");
    let identity: (String, String, String) = copy.query_row(
        "SELECT market, network, account FROM binding WHERE id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(
        identity,
        (
            "hyperliquid".into(),
            binding.network().into(),
            binding.account().into()
        )
    );
    let mut history = copy.prepare("SELECT client_id || ':' || state FROM events ORDER BY seq")?;
    let events = history
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        events,
        [
            "fixture-rejected:pending",
            "fixture-rejected:rejected",
            "fixture-unresolved:pending",
            "fixture-unresolved:unknown",
        ]
    );
    let baseline: String = copy.query_row(
        "SELECT equity FROM daily_openings WHERE venue = '' AND utc_day = 20000",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(baseline, opening.to_canonical_string());
    let halt: (bool, String) = copy.query_row(
        "SELECT active, reason FROM halt_events ORDER BY seq DESC LIMIT 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(halt, (true, "fixture recovery hold".into()));
    let write = copy.execute("DELETE FROM halt_events", []);
    assert!(matches!(write, Err(error) if error.sqlite_error_code() == Some(ErrorCode::ReadOnly)));
    assert_eq!(fs::read(&backup)?, original_bytes);
    assert_eq!(fs::read(&original)?, original_bytes);

    let mut restarted = Journal::open(&original, &binding)?;
    assert_eq!(restarted.unresolved()?, [unresolved.client_id()]);
    assert!(matches!(
        restarted.record_intent(&order("fixture-next")?),
        Err(Error::Halted)
    ));
    Ok(())
}

#[test]
fn compound_legs_hold_partial_success_and_never_double_a_timed_out_leg()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempdir()?;
    let perpetual = Binding::new(Market::Hyperliquid, "testnet", "fixture-perpetual")?;
    let outcome = Binding::new(Market::Polymarket, "fixture", "fixture-outcome")?;
    let (perpetual_path, outcome_path) = (root.path().join("perp.db"), root.path().join("up.db"));
    let leg = |leg, attempt, cause| Attempt {
        run: "fixture-run",
        version: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        plan_hash: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        group: "fixture-basket",
        instance: 1,
        decision: 1,
        leg,
        attempt,
        decision_ms: 100,
        quantity_unit: if leg == "perp" { "BTC" } else { "shares" },
        cash_unit: "USD",
        cause,
    };
    let event = |sequence, state, fill| Event {
        sequence,
        state,
        source_ms: 101,
        received_ms: 102,
        effective_ms: 101,
        fill,
    };
    let order = |id, instrument, side, price, quantity, reduce_only| {
        Intent::new(
            id,
            instrument,
            side,
            Dec::parse(price)?,
            Dec::parse(quantity)?,
            reduce_only,
        )
    };
    let hedge = order("fixture-perp-1", "BTC", Side::Sell, "40000", "0.02", false)?;
    let unwind = order("fixture-perp-2", "BTC", Side::Buy, "40000", "0.02", true)?;
    let up = order("fixture-up-1", "fixture-up", Side::Buy, "0.51", "2", false)?;
    let up_retry = order("fixture-up-2", "fixture-up", Side::Buy, "0.51", "2", false)?;

    let mut left = Journal::open(&perpetual_path, &perpetual)?;
    let mut right = Journal::open(&outcome_path, &outcome)?;
    let policy = glitch_journal::cooloff::Policy {
        losses: 3,
        hours: 24,
        probation_cap: Dec::parse("0.5")?,
        operators: &["fixture-operator"],
    };
    for journal in [&mut left, &mut right] {
        journal.declare_cooloff(leg("perp", 1, None).version, &policy, None, 0)?;
    }
    assert!(left.attempt(&perpetual, &leg("perp", 1, None), &hedge)?);
    assert!(right.attempt(&outcome, &leg("up", 1, None), &up)?);
    let fill = Fill {
        execution: "fixture-trade-1",
        revision: 1,
        side: Side::Sell,
        quantity: Dec::parse("0.02")?,
        cash: Dec::parse("800")?,
        fee: Dec::parse("0.36")?,
        fee_unit: "USD",
    };
    assert!(left.observe(
        &perpetual,
        "fixture-perp-1",
        &event(1, Status::Filled, Some(fill))
    )?);
    assert!(right.observe(&outcome, "fixture-up-1", &event(1, Status::Unknown, None))?);

    assert!(!right.attempt(&outcome, &leg("up", 1, None), &up)?);
    assert!(matches!(
        right.attempt(&outcome, &leg("up", 1, None), &up_retry),
        Err(Error::Mismatch)
    ));
    assert!(matches!(
        right.attempt(
            &outcome,
            &leg("up", 2, Some(Cause::Replace("fixture-up-1"))),
            &up_retry
        ),
        Err(Error::Unresolved)
    ));
    assert_eq!(right.unresolved()?, ["fixture-up-1"]);
    assert!(left.unresolved()?.is_empty());

    left.halt("fixture global disable")?;
    right.halt("fixture global disable")?;
    drop((left, right));
    let mut left = Journal::open(&perpetual_path, &perpetual)?;
    let mut right = Journal::open(&outcome_path, &outcome)?;
    let compensate = leg("perp", 2, Some(Cause::Compensate("fixture-perp-1")));
    assert!(matches!(
        left.attempt(&perpetual, &compensate, &unwind),
        Err(Error::Halted)
    ));
    assert!(matches!(
        right.attempt(&outcome, &leg("up", 1, None), &up),
        Err(Error::Halted)
    ));

    let exposure = left.confirmed("fixture-perp-1")?;
    assert_eq!(
        (exposure.state, exposure.side),
        (Status::Filled, Side::Sell)
    );
    assert_eq!(exposure.quantity.to_canonical_string(), "0.02");
    assert_eq!(exposure.cash.to_canonical_string(), "800");
    assert_eq!(right.confirmed("fixture-up-1")?.state, Status::Unknown);
    assert_eq!(right.unresolved()?, ["fixture-up-1"]);

    assert!(right.observe(&outcome, "fixture-up-1", &event(2, Status::Canceled, None))?);
    assert!(right.unresolved()?.is_empty());
    assert_eq!(
        right
            .confirmed("fixture-up-1")?
            .quantity
            .to_canonical_string(),
        "0"
    );
    for journal in [&left, &right] {
        assert_eq!(
            journal.halt_reason()?.as_deref(),
            Some("fixture global disable")
        );
    }
    assert!(matches!(
        left.attempt(&perpetual, &compensate, &unwind),
        Err(Error::Halted)
    ));
    Ok(())
}
