use glitch_journal::{Binding, Journal, Market};
use proptest::prelude::*;
use rusqlite::{Connection, params};
use std::error::Error;
use tempfile::tempdir;

const FULL_SCAN: &str = "SELECT client_id FROM intents AS intent WHERE (
        SELECT state FROM events WHERE client_id = intent.client_id ORDER BY seq DESC LIMIT 1
    ) IN ('pending', 'accepted', 'unknown', 'open')
    UNION SELECT client FROM position_attempts AS a
    WHERE coalesce((SELECT state FROM position_events WHERE client=a.client
                    ORDER BY sequence DESC LIMIT 1),'pending')
                IN ('pending','accepted','partial','unknown')
       OR EXISTS(SELECT 1 FROM position_events WHERE client=a.client
                 GROUP BY client HAVING count(*)<>max(sequence))
    ORDER BY client_id";
const INTENT_STATES: [&str; 8] = [
    "pending",
    "accepted",
    "rejected",
    "unknown",
    "open",
    "filled",
    "canceled",
    "venue_rejected",
];
const ATTEMPT_STATES: [&str; 6] = [
    "accepted", "partial", "filled", "canceled", "rejected", "unknown",
];

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Clone, Debug)]
enum Op {
    IntentEvent(i64, &'static str),
    Attempt(i64),
    AttemptEvent(i64, i64, &'static str),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0..4i64, prop::sample::select(&INTENT_STATES[..]))
            .prop_map(|(c, s)| Op::IntentEvent(c, s)),
        (0..4i64).prop_map(Op::Attempt),
        (0..4i64, 1..5i64, prop::sample::select(&ATTEMPT_STATES[..]))
            .prop_map(|(c, n, s)| Op::AttemptEvent(c, n, s)),
    ]
}

fn ids(db: &Connection, sql: &str) -> Result<Vec<String>> {
    let mut query = db.prepare(sql)?;
    Ok(query
        .query_map([], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?)
}

fn apply(db: &Connection, op: &Op) -> Result<()> {
    let attempt = |c: i64| {
        db.execute(
            "INSERT OR IGNORE INTO position_attempts VALUES
             (?1,1,'r','v','g',1,?2,'leg',1,0,'BTC',1,'1','1',0,'BTC','USD',NULL,NULL)",
            params![format!("c{c}"), c + 1],
        )
    };
    match *op {
        Op::IntentEvent(c, state) => {
            let client = format!("c{c}");
            db.execute(
                "INSERT OR IGNORE INTO intents VALUES (?1,'BTC',1,'1','1',0)",
                [&client],
            )?;
            db.execute(
                "INSERT INTO events (client_id, state) VALUES (?1, ?2)",
                params![client, state],
            )?;
        }
        Op::Attempt(c) => {
            attempt(c)?;
        }
        Op::AttemptEvent(c, sequence, state) => {
            attempt(c)?;
            db.execute(
                "INSERT OR IGNORE INTO position_events VALUES
                 (NULL,?1,?2,?3,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL)",
                params![format!("c{c}"), sequence, state],
            )?;
        }
    }
    Ok(())
}

fn diverges(ops: &[Op]) -> Result<Option<String>> {
    let dir = tempdir()?;
    let path = dir.path().join("journal");
    let binding = Binding::new(Market::Hyperliquid, "testnet", "alpha")?;
    drop(Journal::open(&path, &binding)?);
    let db = Connection::open(&path)?;
    db.pragma_update(None, "synchronous", "OFF")?;
    db.execute(
        "INSERT INTO position_instances VALUES ('r','v','g',1,'h')",
        [],
    )?;
    let maintained = "SELECT DISTINCT client_id FROM unresolved_orders ORDER BY client_id";
    for op in ops {
        apply(&db, op)?;
        let (got, want) = (ids(&db, maintained)?, ids(&db, FULL_SCAN)?);
        if got != want {
            return Ok(Some(format!("after {op:?}: {got:?} != {want:?}")));
        }
    }
    let expected = ids(&db, FULL_SCAN)?;
    db.execute_batch(
        "DROP TRIGGER unresolved_intent;
         DROP TRIGGER unresolved_attempt;
         DROP TRIGGER unresolved_attempt_event;
         DROP TABLE unresolved_orders;",
    )?;
    drop(db);
    let backfilled = Journal::open(&path, &binding)?.unresolved()?;
    Ok((backfilled != expected).then(|| format!("backfill: {backfilled:?} != {expected:?}")))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]
    #[test]
    fn maintained_set_matches_full_scan_and_backfill(ops in prop::collection::vec(op(), 0..40)) {
        let outcome = diverges(&ops).map_err(|error| error.to_string());
        prop_assert_eq!(outcome, Ok(None));
    }
}
