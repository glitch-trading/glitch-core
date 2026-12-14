#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Barrier;
use std::thread;

use glitch_num::Dec;
use glitch_risk::paper_reservations::{Admission, PaperReservations, ReservationError};

fn amounts(entries: &[(&str, &str)]) -> BTreeMap<String, Dec> {
    entries
        .iter()
        .map(|(account, amount)| ((*account).into(), Dec::parse(amount).unwrap()))
        .collect()
}

#[test]
fn admits_only_one_concurrent_basket_and_replays_both_results() {
    let ledger = PaperReservations::new(amounts(&[("a", "100"), ("b", "500")])).unwrap();
    let basket = amounts(&[("a", "100"), ("b", "20")]);
    let barrier = Barrier::new(2);
    let [first, second] = thread::scope(|scope| {
        let run = |id| {
            barrier.wait();
            ledger.reserve(id, &basket)
        };
        let first = scope.spawn(move || run(1));
        let second = run(2);
        [first.join().unwrap(), second]
    });
    let (winner, loser, rejected) = if first == Ok(Admission::Reserved) {
        (1, 2, second)
    } else {
        assert_eq!(second, Ok(Admission::Reserved));
        (2, 1, first)
    };
    let insufficient = Err(ReservationError::InsufficientBalance("a".into()));
    assert_eq!(rejected, insufficient);
    assert_eq!(ledger.reserve(winner, &basket), Ok(Admission::Replay));
    assert_eq!(
        ledger.reserve(winner, &amounts(&[("a", "99")])),
        Err(ReservationError::Conflict)
    );
    ledger
        .settle(winner, &amounts(&[("a", "0"), ("b", "0")]))
        .unwrap();
    assert_eq!(ledger.reserve(loser, &basket), insufficient);
    assert_eq!(ledger.reserve(3, &basket), Ok(Admission::Reserved));
    assert_eq!(ledger.reserve(winner, &basket), Ok(Admission::Replay));
}

#[test]
fn releases_only_unused_funds_after_complete_terminal_accounting() {
    let ledger = PaperReservations::new(amounts(&[("a", "100"), ("b", "40")])).unwrap();
    let basket = amounts(&[("a", "100"), ("b", "40")]);
    assert_eq!(ledger.reserve(1, &basket), Ok(Admission::Reserved));
    for invalid in [
        amounts(&[("a", "0")]),
        amounts(&[("a", "0"), ("b", "41")]),
        amounts(&[("a", "0"), ("b", "-1")]),
    ] {
        assert_eq!(
            ledger.settle(1, &invalid),
            Err(ReservationError::InvalidAmounts)
        );
    }
    assert_eq!(
        ledger.reserve(2, &amounts(&[("a", "1")])),
        Err(ReservationError::InsufficientBalance("a".into()))
    );
    let consumed = amounts(&[("a", "25"), ("b", "40")]);
    ledger.settle(1, &consumed).unwrap();
    ledger.settle(1, &consumed).unwrap();
    assert_eq!(ledger.settle(1, &basket), Err(ReservationError::Conflict));
    assert_eq!(
        ledger.settle(99, &basket),
        Err(ReservationError::UnknownDecision)
    );
    assert_eq!(
        ledger.reserve(3, &amounts(&[("a", "75.01")])),
        Err(ReservationError::InsufficientBalance("a".into()))
    );
    assert_eq!(
        ledger.reserve(4, &amounts(&[("a", "75")])),
        Ok(Admission::Reserved)
    );
}

#[test]
fn rejects_an_entire_basket_if_any_account_cannot_fund_its_share() {
    let ledger = PaperReservations::new(amounts(&[("a", "100"), ("b", "2")])).unwrap();
    assert_eq!(
        ledger.reserve(1, &amounts(&[("a", "100"), ("b", "3")])),
        Err(ReservationError::InsufficientBalance("b".into()))
    );
    assert_eq!(
        ledger.reserve(2, &amounts(&[("a", "100"), ("c", "1")])),
        Err(ReservationError::UnknownAccount("c".into()))
    );
    assert_eq!(
        ledger.reserve(3, &amounts(&[("a", "-1")])),
        Err(ReservationError::InvalidAmounts)
    );
    assert_eq!(
        ledger.reserve(4, &amounts(&[("a", "100")])),
        Ok(Admission::Reserved)
    );
}
