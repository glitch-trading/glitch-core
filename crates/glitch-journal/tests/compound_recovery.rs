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
