use super::*;

#[test]
fn transition_table() {
    use State::{Accepted, Pending, Reconciled, Rejected, Unknown};
    use VenueStatus::{Canceled, Filled, Open};
    let states = [
        Pending,
        Accepted,
        Rejected,
        Unknown,
        Reconciled(Open),
        Reconciled(Filled),
        Reconciled(Canceled),
        Reconciled(VenueStatus::Rejected),
    ];
    let allowed: [&[State]; 8] = [
        &[
            Accepted,
            Rejected,
            Unknown,
            Reconciled(Open),
            Reconciled(Filled),
            Reconciled(Canceled),
            Reconciled(VenueStatus::Rejected),
        ],
        &[
            Unknown,
            Reconciled(Open),
            Reconciled(Filled),
            Reconciled(Canceled),
            Reconciled(VenueStatus::Rejected),
        ],
        &[],
        &[
            Reconciled(Open),
            Reconciled(Filled),
            Reconciled(Canceled),
            Reconciled(VenueStatus::Rejected),
        ],
        &[
            Unknown,
            Reconciled(Open),
            Reconciled(Filled),
            Reconciled(Canceled),
            Reconciled(VenueStatus::Rejected),
        ],
        &[],
        &[],
        &[],
    ];
    for (from, allowed_next) in states.into_iter().zip(allowed) {
        for to in states {
            assert_eq!(
                from.permits(to),
                allowed_next.contains(&to),
                "{from:?} -> {to:?}"
            );
        }
    }
}

#[test]
fn full_sync_and_permit_follow_a_durable_commit() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("orders.db");
    let binding = Binding::new(Market::Hyperliquid, "testnet", "account")?;
    let mut journal = Journal::open(&path, &binding)?;
    let synchronous = |journal: &Journal| {
        journal
            .db
            .pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
    };
    assert_eq!(synchronous(&journal)?, 2);
    let mut reader = Connection::open(&path)?;
    let read = reader.transaction()?;
    assert_eq!(
        read.query_row("SELECT count(*) FROM intents", [], |row| row
            .get::<_, i64>(0))?,
        0
    );
    journal.db.busy_timeout(std::time::Duration::ZERO)?;
    let intent = Intent::new(
        "client-1",
        "BTC",
        Side::Buy,
        Dec::parse("10")?,
        Dec::parse("0.1")?,
        false,
    )?;
    assert!(matches!(
        journal.record_intent(&intent),
        Err(Error::Database(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == rusqlite::ErrorCode::DatabaseBusy
    ));
    read.commit()?;
    assert!(matches!(journal.state("client-1"), Err(Error::Missing)));
    let permit = journal.record_intent(&intent)?;
    let (price, state): (String, String) = reader.query_row(
        "SELECT price, state FROM intents JOIN events USING (client_id) WHERE client_id = ?1",
        [permit.intent().client_id()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!((price.as_str(), state.as_str()), ("10", "pending"));
    assert_eq!(permit.binding(), &binding);
    assert_eq!(
        permit.intent().quantity().compare(&Dec::parse("0.1")?),
        Ordering::Equal
    );
    drop(journal);
    assert_eq!(synchronous(&Journal::open(&path, &binding)?)?, 2);
    Ok(())
}

#[test]
fn halt_blocks_each_mutation_and_preserves_audit_history() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("orders.db");
    let binding = Binding::new(Market::Hyperliquid, "testnet", "account")?;
    let mut journal = Journal::open(&path, &binding)?;
    let intent = Intent::new(
        "client-1",
        "BTC",
        Side::Buy,
        Dec::parse("10")?,
        Dec::parse("0.1")?,
        false,
    )?;
    let _permit = journal.record_intent(&intent)?;
    journal.halt("investigate venue mismatch")?;
    assert!(matches!(
        journal.mark("client-1", Outcome::Accepted),
        Err(Error::Halted)
    ));
    assert!(matches!(
        journal.transition("client-1", State::Accepted),
        Err(Error::Halted)
    ));
    let wrong_binding = Binding::new(Market::Polymarket, "testnet", "account")?;
    assert!(matches!(
        journal.reconcile(
            "client-1",
            Observation::new(wrong_binding, intent.clone(), VenueStatus::Filled)
        ),
        Err(Error::Halted)
    ));
    assert!(matches!(
        journal.reconcile(
            "client-1",
            Observation::new(binding.clone(), intent.clone(), VenueStatus::Filled)
        ),
        Err(Error::Halted)
    ));
    assert_eq!(journal.history("client-1")?, [State::Pending]);
    assert_eq!(
        journal.halt_reason()?.as_deref(),
        Some("investigate venue mismatch")
    );
    assert!(matches!(
        journal.confirm_halt_release("investigate venue mismatch", " "),
        Err(Error::InvalidInput)
    ));
    journal
        .confirm_halt_release("investigate venue mismatch", "operator verified venue")?
        .release_halt()?;
    let events = journal
        .db
        .prepare("SELECT active, reason FROM halt_events ORDER BY seq")?
        .query_map([], |row| {
            Ok((row.get::<_, bool>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        events,
        [
            (true, "investigate venue mismatch".into()),
            (false, "operator verified venue".into())
        ]
    );
    assert!(matches!(
        journal.confirm_halt_release("investigate venue mismatch", "replay"),
        Err(Error::HaltConfirmation)
    ));
    journal.reconcile(
        "client-1",
        Observation::new(binding, intent, VenueStatus::Filled),
    )?;
    assert_eq!(
        journal.state("client-1")?,
        State::Reconciled(VenueStatus::Filled)
    );
    Ok(())
}

#[test]
fn legacy_synthetic_journal_preserves_unconfirmed_intents() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("orders.db");
    let db = Connection::open(&path)?;
    db.execute_batch(include_str!("schema.sql"))?;
    db.execute_batch(
        "INSERT INTO binding VALUES (1, 'polymarket', 'synthetic', 'fixture-account');
         INSERT INTO intents VALUES ('fixture-order', 'condition-1/token-123', 1, '0.51', '2', 0);
         INSERT INTO events (client_id, state) VALUES ('fixture-order', 'unknown');",
    )?;
    drop(db);

    let binding = Binding::new(Market::Polymarket, "synthetic", "fixture-account")?;
    let journal = Journal::open(&path, &binding)?;
    assert_eq!(journal.unresolved()?, ["fixture-order"]);
    assert_eq!(journal.state("fixture-order")?, State::Unknown);
    assert!(journal.cumulative_fill("fixture-order")?.is_none());
    Ok(())
}

fn order(id: &str) -> Result<Intent, Error> {
    Intent::new(
        id,
        "BTC",
        Side::Buy,
        Dec::parse("10")?,
        Dec::parse("0.1")?,
        false,
    )
}

fn journal_with_pending_order(path: &Path, binding: &Binding) -> Result<(), Error> {
    let mut journal = Journal::open(path, binding)?;
    for id in ["resolved-1", "resolved-2"] {
        let intent = order(id)?;
        let _permit = journal.record_intent(&intent)?;
        journal.mark(id, Outcome::Rejected)?;
    }
    let intent = order("pending-1")?;
    let _permit = journal.record_intent(&intent)?;
    Ok(())
}

#[test]
fn unresolved_index_is_backfilled_for_a_journal_without_it() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("orders.db");
    let binding = Binding::new(Market::Hyperliquid, "testnet", "account")?;
    journal_with_pending_order(&path, &binding)?;
    Connection::open(&path)?.execute_batch(
        "DROP TRIGGER unresolved_intent_event;
         DROP TRIGGER unresolved_position_attempt;
         DROP TRIGGER unresolved_position_event;
         DROP TABLE unresolved_orders;",
    )?;

    let mut journal = Journal::open(&path, &binding)?;
    assert_eq!(journal.unresolved()?, ["pending-1"]);
    let next = order("next-1")?;
    assert!(matches!(
        journal.record_intent(&next).map(|_| ()),
        Err(Error::Unresolved)
    ));
    journal.mark("pending-1", Outcome::Rejected)?;
    assert!(journal.unresolved()?.is_empty());
    let _permit = journal.record_intent(&next)?;
    Ok(())
}

fn unresolved_schema(path: &Path) -> Result<Option<String>, Error> {
    Ok(Connection::open(path)?.query_row(UNRESOLVED_SCHEMA, [], |r| r.get(0))?)
}

fn fresh_unresolved_schema() -> Result<Option<String>, Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("fresh.db");
    drop(Journal::open(
        &path,
        &Binding::new(Market::Hyperliquid, "testnet", "account")?,
    )?);
    unresolved_schema(&path)
}

fn assert_upgraded_index_tracks_orders(path: &Path, binding: &Binding) -> Result<(), Error> {
    let mut journal = Journal::open(path, binding)?;
    assert_eq!(unresolved_schema(path)?, fresh_unresolved_schema()?);
    assert_eq!(journal.unresolved()?, ["pending-1"]);
    journal.mark("pending-1", Outcome::Rejected)?;
    assert!(journal.unresolved()?.is_empty());
    let next = order("next-1")?;
    let _permit = journal.record_intent(&next)?;
    assert_eq!(journal.unresolved()?, ["next-1"]);
    drop(journal);
    let reopened = Journal::open(path, binding)?;
    assert_eq!(reopened.unresolved()?, ["next-1"]);
    Ok(())
}

fn replace_unresolved_index(path: &Path, schema: &str, rows: &str) -> Result<(), Error> {
    Connection::open(path)?.execute_batch(&format!(
        "DROP TRIGGER unresolved_intent_event;
         DROP TRIGGER unresolved_position_attempt;
         DROP TRIGGER unresolved_position_event;
         DROP TABLE unresolved_orders;
         {schema}
         INSERT INTO unresolved_orders (kind, client_id) VALUES {rows};"
    ))?;
    Ok(())
}

#[test]
fn changed_unresolved_trigger_is_replaced_on_open() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("orders.db");
    let binding = Binding::new(Market::Hyperliquid, "testnet", "account")?;
    journal_with_pending_order(&path, &binding)?;
    Connection::open(&path)?.execute_batch(
        "DROP TRIGGER unresolved_intent_event;
         CREATE TRIGGER unresolved_intent_event AFTER INSERT ON events BEGIN SELECT 1; END;",
    )?;
    assert_upgraded_index_tracks_orders(&path, &binding)
}

#[test]
fn changed_unresolved_table_is_replaced_on_open() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("orders.db");
    let binding = Binding::new(Market::Hyperliquid, "testnet", "account")?;
    journal_with_pending_order(&path, &binding)?;
    let older_table = "CREATE TABLE unresolved_orders (
        kind TEXT NOT NULL, client_id TEXT NOT NULL, note TEXT,
        PRIMARY KEY (kind, client_id)) STRICT;";
    replace_unresolved_index(&path, older_table, "('intent', 'pending-1')")?;
    assert_ne!(unresolved_schema(&path)?, fresh_unresolved_schema()?);
    assert_upgraded_index_tracks_orders(&path, &binding)
}

const BEFORE_TRIGGER_REPLACEMENT: &str =
    include_str!("testdata/unresolved_before_trigger_replacement.sql");

#[test]
fn journal_from_before_trigger_replacement_upgrades_on_open() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("orders.db");
    let binding = Binding::new(Market::Hyperliquid, "testnet", "account")?;
    journal_with_pending_order(&path, &binding)?;
    replace_unresolved_index(&path, BEFORE_TRIGGER_REPLACEMENT, "('intent', 'pending-1')")?;
    assert_upgraded_index_tracks_orders(&path, &binding)
}

#[test]
fn wrong_index_found_during_upgrade_is_refused() -> Result<(), Error> {
    let changed_trigger = "CREATE TABLE unresolved_orders (
            kind TEXT NOT NULL CHECK (kind IN ('intent', 'position')),
            client_id TEXT NOT NULL,
            PRIMARY KEY (kind, client_id)
        ) STRICT;
        CREATE TRIGGER unresolved_intent_event AFTER INSERT ON events BEGIN SELECT 1; END;";
    let changed_table = "CREATE TABLE unresolved_orders (
        kind TEXT NOT NULL, client_id TEXT NOT NULL, note TEXT,
        PRIMARY KEY (kind, client_id)) STRICT;";
    for schema in [BEFORE_TRIGGER_REPLACEMENT, changed_trigger, changed_table] {
        for rows in ["('intent', 'resolved-1')", "('position', 'pending-1')"] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("orders.db");
            let binding = Binding::new(Market::Hyperliquid, "testnet", "account")?;
            journal_with_pending_order(&path, &binding)?;
            replace_unresolved_index(&path, schema, rows)?;
            let before = unresolved_schema(&path)?;
            assert!(
                matches!(Journal::open(&path, &binding), Err(Error::UnresolvedIndex)),
                "{rows} under {schema} was accepted"
            );
            assert_eq!(
                unresolved_schema(&path)?,
                before,
                "refused open changed the schema"
            );
        }
    }
    Ok(())
}

#[test]
fn unresolved_index_that_disagrees_with_history_is_refused() -> Result<(), Error> {
    for edit in [
        "DELETE FROM unresolved_orders WHERE client_id = 'pending-1'",
        "INSERT INTO unresolved_orders VALUES ('intent', 'resolved-1')",
        "INSERT INTO unresolved_orders VALUES ('position', 'pending-1')",
        "DELETE FROM events WHERE seq = (SELECT max(seq) FROM events WHERE client_id = 'resolved-1')",
    ] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("orders.db");
        let binding = Binding::new(Market::Hyperliquid, "testnet", "account")?;
        journal_with_pending_order(&path, &binding)?;
        Connection::open(&path)?.execute_batch(edit)?;
        assert!(
            matches!(Journal::open(&path, &binding), Err(Error::UnresolvedIndex)),
            "{edit} was accepted"
        );
    }
    Ok(())
}

fn rules_without_pending_intents() -> Result<[UnresolvedRules; 2], Error> {
    let pending = "IN ('pending', 'accepted', 'unknown', 'open')";
    let changed = "IN ('accepted', 'unknown', 'open')";
    let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
    let v1 = UNRESOLVED_RULES.first().ok_or(Error::Format)?;
    assert!(v1.scan.contains(pending) && v1.schema.contains(pending));
    Ok([
        UnresolvedRules {
            scan: v1.scan,
            schema: v1.schema,
        },
        UnresolvedRules {
            scan: leak(v1.scan.replace(pending, changed)),
            schema: leak(v1.schema.replace(pending, changed)),
        },
    ])
}

fn open_with_rules(path: &Path, rules: &[UnresolvedRules]) -> Result<(), Error> {
    let mut db = Connection::open(path)?;
    let tx = db.transaction()?;
    open_unresolved_index(&tx, rules)?;
    tx.commit()?;
    Ok(())
}

fn index_rows(path: &Path) -> Result<(Option<i64>, Vec<String>), Error> {
    let db = Connection::open(path)?;
    let version = db
        .query_row("SELECT version FROM unresolved_rules", [], |r| r.get(0))
        .optional()?;
    let mut query = db.prepare("SELECT client_id FROM unresolved_orders ORDER BY client_id")?;
    let rows = query
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok((version, rows))
}

#[test]
fn changed_unresolved_rules_open_an_index_valid_under_the_previous_rules() -> Result<(), Error> {
    let rules = rules_without_pending_intents()?;
    for legacy in [false, true] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("orders.db");
        let binding = Binding::new(Market::Hyperliquid, "testnet", "account")?;
        journal_with_pending_order(&path, &binding)?;
        assert_eq!(index_rows(&path)?, (Some(1), vec!["pending-1".into()]));
        if legacy {
            Connection::open(&path)?.execute_batch("DROP TABLE unresolved_rules")?;
        }
        open_with_rules(&path, &rules)?;
        assert_eq!(index_rows(&path)?, (Some(2), vec![]));
        open_with_rules(&path, &rules)?;
        assert_eq!(index_rows(&path)?, (Some(2), vec![]));
    }
    Ok(())
}

#[test]
fn index_that_disagrees_with_its_saved_rules_is_refused_after_a_rules_change() -> Result<(), Error>
{
    let rules = rules_without_pending_intents()?;
    for edit in [
        "DELETE FROM unresolved_orders WHERE client_id = 'pending-1'",
        "INSERT INTO unresolved_orders VALUES ('intent', 'resolved-1')",
    ] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("orders.db");
        let binding = Binding::new(Market::Hyperliquid, "testnet", "account")?;
        journal_with_pending_order(&path, &binding)?;
        Connection::open(&path)?.execute_batch(edit)?;
        let before = (unresolved_schema(&path)?, index_rows(&path)?);
        assert!(
            matches!(open_with_rules(&path, &rules), Err(Error::UnresolvedIndex)),
            "{edit} was accepted"
        );
        assert_eq!((unresolved_schema(&path)?, index_rows(&path)?), before);
    }
    Ok(())
}

#[test]
fn index_saved_by_newer_rules_is_refused() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("orders.db");
    let binding = Binding::new(Market::Hyperliquid, "testnet", "account")?;
    journal_with_pending_order(&path, &binding)?;
    open_with_rules(&path, &rules_without_pending_intents()?)?;
    assert!(matches!(Journal::open(&path, &binding), Err(Error::Format)));
    assert_eq!(index_rows(&path)?, (Some(2), vec![]));
    Ok(())
}

#[test]
fn unresolved_index_refusal_is_distinct_and_names_the_next_step() {
    let message = Error::UnresolvedIndex.to_string();
    assert_ne!(message, Error::Format.to_string());
    assert!(message.contains("reconcile open orders with the venue"));
}
