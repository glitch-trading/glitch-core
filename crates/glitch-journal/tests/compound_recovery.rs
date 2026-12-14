use glitch_journal::{Binding, Error, Intent, Journal, Market, Outcome, Side, State};
use glitch_num::Dec;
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
