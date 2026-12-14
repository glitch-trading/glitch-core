use glitch_journal::{
    Binding, Error, Intent, Journal, Market, Observation, Side, State, VenueStatus,
};
use glitch_num::Dec;

fn outcome_binding() -> Result<Binding, Error> {
    Binding::new(Market::Polymarket, "synthetic", "fixture-account")
}

fn order() -> Result<Intent, Error> {
    Intent::new(
        "fixture-order",
        "condition-1/token-123",
        Side::Buy,
        Dec::parse("0.51")?,
        Dec::parse("2")?,
        false,
    )
}

fn observation(
    binding: &Binding,
    intent: &Intent,
    status: VenueStatus,
    shares: &str,
) -> Result<Observation, Error> {
    Ok(Observation::new(binding.clone(), intent.clone(), status)
        .with_cumulative_fill(Dec::parse(shares)?))
}

#[test]
fn partial_fill_replay_and_late_cancel_preserve_cumulative_shares() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("orders.db");
    let binding = outcome_binding()?;
    let intent = order()?;
    let id = intent.client_id();
    let mut journal = Journal::open(&path, &binding)?;
    let _permit = journal.record_intent(&intent)?;
    journal.reconcile(
        id,
        observation(&binding, &intent, VenueStatus::Open, "0.75")?,
    )?;
    drop(journal);

    let mut journal = Journal::open(&path, &binding)?;
    assert_eq!(journal.unresolved()?, [id]);
    assert!(matches!(
        journal.reconcile(
            id,
            Observation::new(binding.clone(), intent.clone(), VenueStatus::Canceled)
        ),
        Err(Error::InvalidInput)
    ));
    for shares in ["0.750", "1.25"] {
        journal.reconcile(
            id,
            observation(&binding, &intent, VenueStatus::Open, shares)?,
        )?;
    }
    for _ in 0..2 {
        journal.reconcile(
            id,
            observation(&binding, &intent, VenueStatus::Canceled, "1.25")?,
        )?;
    }
    assert!(journal.unresolved()?.is_empty());
    assert_eq!(
        journal
            .cumulative_fill(id)?
            .map(|shares| shares.to_canonical_string()),
        Some("1.25".into())
    );
    assert_eq!(
        journal.history(id)?,
        [
            State::Pending,
            State::Reconciled(VenueStatus::Open),
            State::Reconciled(VenueStatus::Open),
            State::Reconciled(VenueStatus::Canceled),
        ],
    );
    Ok(())
}

#[test]
fn contradictory_fill_evidence_halts_and_preserves_partial_fill() -> Result<(), Error> {
    for (status, shares) in [
        (VenueStatus::Open, "0.50"),
        (VenueStatus::Open, "2"),
        (VenueStatus::Filled, "1.99"),
        (VenueStatus::Filled, "2.01"),
        (VenueStatus::Canceled, "2"),
        (VenueStatus::Canceled, "-1"),
        (VenueStatus::Rejected, "0.75"),
    ] {
        let dir = tempfile::tempdir()?;
        let binding = outcome_binding()?;
        let intent = order()?;
        let id = intent.client_id();
        let mut journal = Journal::open(&dir.path().join("orders.db"), &binding)?;
        let _permit = journal.record_intent(&intent)?;
        journal.reconcile(
            id,
            observation(&binding, &intent, VenueStatus::Open, "0.75")?,
        )?;
        assert!(matches!(
            journal.reconcile(id, observation(&binding, &intent, status, shares)?),
            Err(Error::Mismatch)
        ));
        assert!(journal.halt_reason()?.is_some());
        assert_eq!(journal.unresolved()?, [id]);
        assert_eq!(
            journal
                .cumulative_fill(id)?
                .map(|shares| shares.to_canonical_string()),
            Some("0.75".into())
        );
    }
    Ok(())
}

#[test]
fn scoped_recovery_requires_confirmed_fill_and_keeps_filled_order_terminal() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let binding = outcome_binding()?;
    let intent = order()?;
    let id = intent.client_id();
    let mut journal = Journal::open(&dir.path().join("orders.db"), &binding)?;
    let _permit = journal.record_intent(&intent)?;
    assert!(matches!(
        journal.recover(|_, _| None, &(), |_| None),
        Err(Error::Unresolved)
    ));
    let mut filled = Some(observation(&binding, &intent, VenueStatus::Filled, "2")?);
    journal.recover(
        |_, client_id| {
            assert_eq!(client_id, id);
            filled.take()
        },
        &(),
        |scope| Some((scope.clone(), ())),
    )?;
    assert!(matches!(
        journal.reconcile(
            id,
            observation(&binding, &intent, VenueStatus::Canceled, "1.25")?
        ),
        Err(Error::Transition)
    ));
    assert_eq!(journal.state(id)?, State::Reconciled(VenueStatus::Filled));
    assert_eq!(
        journal
            .cumulative_fill(id)?
            .map(|shares| shares.to_canonical_string()),
        Some("2".into())
    );
    Ok(())
}

#[test]
fn another_account_cannot_report_a_fill() -> Result<(), Error> {
    let dir = tempfile::tempdir()?;
    let binding = outcome_binding()?;
    let other = Binding::new(Market::Polymarket, "synthetic", "other-account")?;
    let intent = order()?;
    let id = intent.client_id();
    let mut journal = Journal::open(&dir.path().join("orders.db"), &binding)?;
    let _permit = journal.record_intent(&intent)?;
    assert!(matches!(
        journal.reconcile(id, observation(&other, &intent, VenueStatus::Filled, "2")?),
        Err(Error::Mismatch)
    ));
    assert_eq!(journal.state(id)?, State::Pending);
    assert!(journal.cumulative_fill(id)?.is_none());
    Ok(())
}
