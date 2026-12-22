use glitch_journal::compound::{Attempt, Event, Fill, Status};
use glitch_journal::cooloff::{
    Close, DEFAULT_HOURS, DEFAULT_LOSSES, InstanceKey, Phase, Policy, Realized,
};
use glitch_journal::{Binding, Error, Intent, Journal, Market, Side};
use glitch_num::Dec;
use std::path::Path;
use tempfile::tempdir;

const VERSION: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const HOUR: i64 = 3_600_000;

fn d(text: &str) -> Dec {
    Dec::parse(text).unwrap_or_else(|_| unreachable!("fixture decimal"))
}

fn binding() -> Result<Binding, Error> {
    Binding::new(Market::Hyperliquid, "testnet", "fixture-account")
}

fn policy() -> Policy<'static> {
    Policy {
        losses: DEFAULT_LOSSES,
        hours: DEFAULT_HOURS,
        probation_cap: d("0.25"),
        operators: &["alice"],
    }
}

fn open(path: &Path) -> Result<Journal, Error> {
    let mut j = Journal::open(path, &binding()?)?;
    j.declare_cooloff(VERSION, &policy(), None, 0)?;
    Ok(j)
}

fn attempt(instance: i64, decision_ms: i64) -> Attempt<'static> {
    Attempt {
        run: "run",
        version: VERSION,
        plan_hash: "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
        group: "btc",
        instance,
        decision: 1,
        leg: "btc",
        attempt: 1,
        decision_ms,
        quantity_unit: "BTC",
        cash_unit: "USD",
        cause: None,
    }
}

fn order(client: &str, reduce_only: bool) -> Result<Intent, Error> {
    let side = if reduce_only { Side::Sell } else { Side::Buy };
    Intent::new(client, "BTC", side, d("10"), d("1"), reduce_only)
}

fn fill(execution: &'static str, revision: i64, cash: &str) -> Event<'static> {
    Event {
        sequence: revision,
        state: Status::Filled,
        source_ms: 1,
        received_ms: 1,
        effective_ms: 1,
        fill: Some(Fill {
            execution,
            revision,
            side: Side::Buy,
            quantity: d("1"),
            cash: d(cash),
            fee: d("0.01"),
            fee_unit: "USD",
        }),
    }
}

fn trade(j: &mut Journal, instance: i64, at: i64) -> Result<String, Error> {
    let client = format!("entry-{instance}");
    let execution: &'static str = Box::leak(format!("trade-{instance}").into_boxed_str());
    j.attempt(&binding()?, &attempt(instance, at), &order(&client, false)?)?;
    j.observe(&binding()?, &client, &fill(execution, 1, "10"))?;
    Ok(client)
}

fn close(instance: i64, closed_ms: i64, gross: &str) -> Close<'static> {
    Close {
        run: "run",
        version: VERSION,
        group: "btc",
        instance,
        closed_ms,
        realized: Some(Realized {
            gross: d(gross),
            fees: d("0.5"),
            funding: d("0.25"),
            impact: d("0.25"),
        }),
    }
}

#[test]
fn losses_latch_and_a_win_resets_the_streak() -> Result<(), Error> {
    let dir = tempdir()?;
    let mut j = open(&dir.path().join("journal"))?;
    for (instance, gross) in [(1, "-3"), (2, "1")] {
        trade(&mut j, instance, instance)?;
        j.close_instance(&close(instance, instance, gross))?;
    }
    assert_eq!(
        j.cooloff(VERSION, 3)?.streak,
        2,
        "breakeven after costs is a loss"
    );
    trade(&mut j, 3, 3)?;
    j.close_instance(&close(3, 3, "1.01"))?;
    let status = j.cooloff(VERSION, 4)?;
    assert_eq!((status.phase, status.streak), (Phase::Normal, 0));

    for instance in 4..=6 {
        trade(&mut j, instance, instance)?;
        j.close_instance(&close(instance, instance * 10, "-1"))?;
    }
    let status = j.cooloff(VERSION, 61)?;
    assert_eq!((status.phase, status.streak), (Phase::Latched, 3));
    assert_eq!(status.next_eligible_ms, Some(60 + 24 * HOUR));
    assert_eq!(status.size_cap.to_canonical_string(), "0");
    assert!(matches!(
        j.attempt(&binding()?, &attempt(7, 61), &order("entry-7", false)?),
        Err(Error::CoolOff)
    ));
    let exit = Attempt {
        decision: 2,
        ..attempt(6, 62)
    };
    assert!(j.attempt(&binding()?, &exit, &order("exit-6", true)?)?);
    Ok(())
}

#[test]
fn restart_late_and_duplicate_fills_keep_the_latch() -> Result<(), Error> {
    let dir = tempdir()?;
    let path = dir.path().join("journal");
    let mut j = open(&path)?;
    for instance in 1..=3 {
        trade(&mut j, instance, instance)?;
        j.close_instance(&close(instance, 100, "-1"))?;
    }
    let latch = j.cooloff(VERSION, 101)?.latch;
    assert!(latch.is_some());

    assert!(!j.observe(&binding()?, "entry-3", &fill("trade-3", 1, "10"))?);
    assert!(j.observe(&binding()?, "entry-3", &fill("trade-3", 2, "9"))?);
    assert!(!j.close_instance(&close(3, 100, "-1"))?);
    assert!(matches!(
        j.close_instance(&close(3, 100, "50")),
        Err(Error::Mismatch)
    ));
    assert!(matches!(
        j.close_instance(&close(2, 1, "-1")),
        Err(Error::Mismatch)
    ));
    drop(j);

    let mut j = open(&path)?;
    let status = j.cooloff(VERSION, 101)?;
    assert_eq!(
        (status.phase, status.streak, status.latch),
        (Phase::Latched, 3, latch)
    );
    assert_eq!(status.next_eligible_ms, Some(100 + 24 * HOUR));

    let expiry = 100 + 24 * HOUR;
    let status = j.cooloff(VERSION, expiry)?;
    assert_eq!(status.phase, Phase::Probation);
    assert_eq!(status.size_cap.to_canonical_string(), "0.25");
    trade(&mut j, 4, expiry)?;
    trade(&mut j, 5, expiry)?;
    j.close_instance(&close(4, expiry + 10, "-1"))?;
    let relatched = expiry + 10 + 24 * HOUR;
    j.close_instance(&close(5, 50, "-1"))?;
    let status = j.cooloff(VERSION, expiry + 11)?;
    assert_eq!(
        status.phase,
        Phase::Latched,
        "a probation loss latches again"
    );
    assert_eq!(
        status.next_eligible_ms,
        Some(relatched),
        "a late close cannot shorten the latch"
    );
    assert_ne!(status.latch, latch);
    Ok(())
}

#[test]
fn unauthorized_reset_and_loosening_are_audited() -> Result<(), Error> {
    let dir = tempdir()?;
    let path = dir.path().join("journal");
    let mut j = open(&path)?;
    for instance in 1..=3 {
        trade(&mut j, instance, instance)?;
        j.close_instance(&close(instance, 100, "-1"))?;
    }
    let latch = j.cooloff(VERSION, 101)?.latch.ok_or(Error::Missing)?;
    assert!(matches!(
        j.reset_cooloff(VERSION, "mallory", latch, "looks fine", 200),
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        j.reset_cooloff(VERSION, "alice", latch + 1, "stale review", 201),
        Err(Error::Mismatch)
    ));
    let looser = Policy {
        losses: 5,
        ..policy()
    };
    assert!(matches!(
        j.declare_cooloff(VERSION, &looser, Some("mallory"), 202),
        Err(Error::Unauthorized)
    ));
    let added = Policy {
        operators: &["alice", "mallory"],
        ..policy()
    };
    assert!(matches!(
        j.declare_cooloff(VERSION, &added, None, 203),
        Err(Error::Unauthorized)
    ));
    drop(j);

    let mut j = open(&path)?;
    let status = j.cooloff(VERSION, 204)?;
    assert_eq!(
        (status.phase, status.streak, status.losses),
        (Phase::Latched, 3, 3)
    );
    let audit = j.cooloff_audit(VERSION)?;
    let denied: Vec<_> = audit
        .iter()
        .filter(|e| e.action == "denied")
        .map(|e| (e.at_ms, e.operator.as_deref()))
        .collect();
    assert_eq!(
        denied,
        [
            (200, Some("mallory")),
            (201, Some("alice")),
            (202, Some("mallory")),
            (203, None)
        ]
    );

    let tighter = Policy {
        losses: 2,
        ..policy()
    };
    assert!(j.declare_cooloff(VERSION, &tighter, None, 205)?);
    j.reset_cooloff(VERSION, "alice", latch, "edge reviewed", 206)?;
    let status = j.cooloff(VERSION, 207)?;
    assert_eq!(
        (status.phase, status.streak, status.losses),
        (Phase::Normal, 0, 2)
    );
    let actions: Vec<_> = j
        .cooloff_audit(VERSION)?
        .into_iter()
        .map(|e| e.action)
        .collect();
    assert_eq!(
        actions,
        [
            "declare", "latch", "denied", "denied", "denied", "denied", "tighten", "reset"
        ]
    );
    Ok(())
}

#[test]
fn unknown_instance_blocks_the_win_reset_and_is_reported() -> Result<(), Error> {
    let dir = tempdir()?;
    let mut j = open(&dir.path().join("journal"))?;
    trade(&mut j, 1, 1)?;
    j.close_instance(&close(1, 1, "-1"))?;
    trade(&mut j, 2, 2)?;
    j.close_instance(&Close {
        realized: None,
        ..close(2, 2, "0")
    })?;
    trade(&mut j, 3, 3)?;
    j.close_instance(&close(3, 3, "5"))?;
    let status = j.cooloff(VERSION, 4)?;
    assert_eq!(status.streak, 1);
    assert_eq!(
        status.unknown,
        [InstanceKey {
            run: "run".into(),
            group: "btc".into(),
            instance: 2
        }]
    );

    j.attempt(&binding()?, &attempt(4, 4), &order("entry-4", false)?)?;
    assert!(matches!(
        j.close_instance(&close(4, 4, "1")),
        Err(Error::Unresolved)
    ));

    j.close_instance(&close(2, 2, "-2"))?;
    let status = j.cooloff(VERSION, 5)?;
    assert_eq!(
        status.streak, 0,
        "the resolved win closed after both losses"
    );
    assert!(status.unknown.is_empty());
    Ok(())
}

#[test]
fn late_win_cannot_break_a_streak_in_close_order() -> Result<(), Error> {
    let dir = tempdir()?;
    let mut j = open(&dir.path().join("journal"))?;
    for instance in 1..=4 {
        trade(&mut j, instance, instance)?;
    }
    for (instance, closed_ms, gross) in [(1, 10, "-1"), (2, 20, "-1"), (3, 5, "5"), (4, 30, "-1")] {
        j.close_instance(&close(instance, closed_ms, gross))?;
    }
    let status = j.cooloff(VERSION, 31)?;
    assert_eq!((status.phase, status.streak), (Phase::Latched, 3));
    assert_eq!(status.next_eligible_ms, Some(30 + 24 * HOUR));
    Ok(())
}

#[test]
fn late_win_after_a_latch_keeps_the_counter_and_probation() -> Result<(), Error> {
    let dir = tempdir()?;
    let mut j = open(&dir.path().join("journal"))?;
    for instance in 1..=4 {
        trade(&mut j, instance, instance)?;
    }
    for instance in 1..=3 {
        j.close_instance(&close(instance, instance * 10, "-1"))?;
    }
    let latch = j.cooloff(VERSION, 31)?.latch;
    j.close_instance(&close(4, 5, "5"))?;
    let status = j.cooloff(VERSION, 31)?;
    assert_eq!(
        (status.phase, status.streak, status.latch),
        (Phase::Latched, 3, latch)
    );

    let expiry = 30 + 24 * HOUR;
    trade(&mut j, 5, expiry)?;
    j.close_instance(&close(5, expiry + 1, "-1"))?;
    let status = j.cooloff(VERSION, expiry + 2)?;
    assert_eq!((status.phase, status.streak), (Phase::Latched, 4));
    assert_eq!(status.next_eligible_ms, Some(expiry + 1 + 24 * HOUR));
    Ok(())
}

#[test]
fn a_probation_win_ends_probation_and_a_probation_loss_latches() -> Result<(), Error> {
    let dir = tempdir()?;
    let mut j = open(&dir.path().join("journal"))?;
    for instance in 1..=3 {
        trade(&mut j, instance, instance)?;
        j.close_instance(&close(instance, instance * 10, "-1"))?;
    }
    let expiry = 30 + 24 * HOUR;
    for instance in 4..=6 {
        trade(&mut j, instance, expiry)?;
    }
    assert_eq!(j.cooloff(VERSION, expiry)?.phase, Phase::Probation);
    j.close_instance(&close(4, expiry + 10, "5"))?;
    j.close_instance(&close(5, expiry + 20, "-1"))?;
    let status = j.cooloff(VERSION, expiry + 21)?;
    assert_eq!((status.phase, status.streak), (Phase::Normal, 1));
    assert_eq!(status.size_cap.to_canonical_string(), "1");

    j.close_instance(&close(6, expiry + 5, "-1"))?;
    let status = j.cooloff(VERSION, expiry + 21)?;
    assert_eq!(
        status.phase,
        Phase::Latched,
        "a loss closed during probation latches when reported late"
    );
    assert_eq!(status.next_eligible_ms, Some(expiry + 5 + 24 * HOUR));
    Ok(())
}

#[test]
fn removing_an_operator_requires_an_authorized_operator() -> Result<(), Error> {
    let dir = tempdir()?;
    let mut j = Journal::open(&dir.path().join("journal"), &binding()?)?;
    let both = Policy {
        operators: &["alice", "bob"],
        ..policy()
    };
    j.declare_cooloff(VERSION, &both, None, 0)?;
    for operator in [None, Some("mallory")] {
        assert!(matches!(
            j.declare_cooloff(VERSION, &policy(), operator, 1),
            Err(Error::Unauthorized)
        ));
    }
    assert!(j.declare_cooloff(VERSION, &policy(), Some("bob"), 2)?);
    assert!(matches!(
        j.declare_cooloff(VERSION, &policy(), Some("bob"), 3),
        Ok(false)
    ));
    let actions: Vec<_> = j
        .cooloff_audit(VERSION)?
        .into_iter()
        .map(|e| (e.action, e.operator))
        .collect();
    assert_eq!(
        actions,
        [
            ("declare".into(), None),
            ("denied".into(), None),
            ("denied".into(), Some("mallory".into())),
            ("tighten".into(), Some("bob".into())),
        ]
    );
    Ok(())
}

#[test]
fn undeclared_strategy_cannot_add_risk() -> Result<(), Error> {
    let dir = tempdir()?;
    let mut j = Journal::open(&dir.path().join("journal"), &binding()?)?;
    assert!(matches!(
        j.attempt(&binding()?, &attempt(1, 1), &order("entry-1", false)?),
        Err(Error::Undeclared)
    ));
    assert!(j.attempt(&binding()?, &attempt(1, 1), &order("exit-1", true)?)?);
    Ok(())
}
