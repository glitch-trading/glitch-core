use std::collections::BTreeMap;
use std::sync::Mutex;

use glitch_num::Dec;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Reserved,
    Replay,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReservationError {
    InvalidAmounts,
    UnknownAccount(String),
    InsufficientBalance(String),
    UnknownDecision,
    Conflict,
    Arithmetic,
    Unavailable,
}

type Amounts = BTreeMap<String, Dec>;

struct Decision {
    requested: Amounts,
    outcome: Result<(), ReservationError>,
    consumed: Option<Amounts>,
}

struct Ledger {
    available: Amounts,
    decisions: BTreeMap<u64, Decision>,
}

// keep: Use one ledger per custody pool so two runners cannot reserve the same balance.
// keep: Resolve aliases and convert to native settlement units before admission to prevent double counting.
pub struct PaperReservations(Mutex<Ledger>);

impl PaperReservations {
    pub fn new(available: Amounts) -> Result<Self, ReservationError> {
        validate_amounts(&available, true)?;
        Ok(Self(Mutex::new(Ledger {
            available,
            decisions: BTreeMap::new(),
        })))
    }

    // keep: Only a fresh admission can start work because a replay may already have submitted.
    pub fn reserve(&self, id: u64, requested: &Amounts) -> Result<Admission, ReservationError> {
        let mut ledger = self.0.lock().map_err(|_| ReservationError::Unavailable)?;
        if let Some(decision) = ledger.decisions.get(&id) {
            if !same_amounts(&decision.requested, requested) {
                return Err(ReservationError::Conflict);
            }
            return decision.outcome.clone().map(|()| Admission::Replay);
        }
        validate_amounts(requested, false)?;

        let updates: Result<Amounts, ReservationError> = requested
            .iter()
            .map(|(account, amount)| {
                let available = ledger
                    .available
                    .get(account)
                    .ok_or_else(|| ReservationError::UnknownAccount(account.clone()))?;
                if available.compare(amount).is_lt() {
                    return Err(ReservationError::InsufficientBalance(account.clone()));
                }
                let remaining = available
                    .checked_sub(amount)
                    .map_err(|_| ReservationError::Arithmetic)?;
                Ok((account.clone(), remaining))
            })
            .collect();
        let outcome = updates.map(|updates| ledger.available.extend(updates));
        ledger.decisions.insert(
            id,
            Decision {
                requested: requested.clone(),
                outcome: outcome.clone(),
                consumed: None,
            },
        );
        outcome.map(|()| Admission::Reserved)
    }

    // keep: Require confirmed terminal accounting before settlement so an unknown submission retains its hold.
    pub fn settle(&self, id: u64, consumed: &Amounts) -> Result<(), ReservationError> {
        let mut ledger = self.0.lock().map_err(|_| ReservationError::Unavailable)?;
        let Ledger {
            available,
            decisions,
        } = &mut *ledger;
        let decision = decisions
            .get_mut(&id)
            .filter(|decision| decision.outcome.is_ok())
            .ok_or(ReservationError::UnknownDecision)?;
        if let Some(previous) = &decision.consumed {
            return if same_amounts(previous, consumed) {
                Ok(())
            } else {
                Err(ReservationError::Conflict)
            };
        }
        validate_amounts(consumed, true)?;
        if !decision.requested.keys().eq(consumed.keys()) {
            return Err(ReservationError::InvalidAmounts);
        }

        let updates: Result<Amounts, ReservationError> = decision
            .requested
            .iter()
            .zip(consumed.values())
            .map(|((account, reserved), spent)| {
                if spent.compare(reserved).is_gt() {
                    return Err(ReservationError::InvalidAmounts);
                }
                let unused = reserved
                    .checked_sub(spent)
                    .map_err(|_| ReservationError::Arithmetic)?;
                let balance = available
                    .get(account)
                    .ok_or(ReservationError::Unavailable)?
                    .checked_add(&unused)
                    .map_err(|_| ReservationError::Arithmetic)?;
                Ok((account.clone(), balance))
            })
            .collect();
        available.extend(updates?);
        decision.consumed = Some(consumed.clone());
        Ok(())
    }
}

fn validate_amounts(amounts: &Amounts, allow_zero: bool) -> Result<(), ReservationError> {
    let zero = Dec::parse("0").map_err(|_| ReservationError::Arithmetic)?;
    if amounts.is_empty()
        || amounts.iter().any(|(account, amount)| {
            account.trim().is_empty()
                || amount.compare(&zero).is_lt()
                || (!allow_zero && amount.compare(&zero).is_eq())
        })
    {
        return Err(ReservationError::InvalidAmounts);
    }
    Ok(())
}

fn same_amounts(first: &Amounts, second: &Amounts) -> bool {
    first.len() == second.len()
        && first
            .iter()
            .zip(second)
            .all(|((first_id, first_amount), (second_id, second_amount))| {
                first_id == second_id && first_amount.compare(second_amount).is_eq()
            })
}
