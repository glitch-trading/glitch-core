use super::{Dec, Error, Journal, compound::identifier, validate_text};
use rusqlite::{Connection, OptionalExtension, params};

pub const DEFAULT_LOSSES: u32 = 3;
pub const DEFAULT_HOURS: u32 = 24;
const HOUR_MS: i64 = 3_600_000;

#[derive(Debug, Clone)]
pub struct Policy<'a> {
    pub losses: u32,
    pub hours: u32,
    pub probation_cap: Dec,
    pub operators: &'a [&'a str],
}

#[derive(Debug, Clone, Copy)]
pub struct Realized {
    pub gross: Dec,
    pub fees: Dec,
    pub funding: Dec,
    pub impact: Dec,
}

#[derive(Debug, Clone, Copy)]
pub struct Close<'a> {
    pub run: &'a str,
    pub version: &'a str,
    pub group: &'a str,
    pub instance: i64,
    pub closed_ms: i64,
    pub realized: Option<Realized>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Normal,
    Latched,
    Probation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceKey {
    pub run: String,
    pub group: String,
    pub instance: i64,
}

#[derive(Debug, Clone)]
pub struct CoolOff {
    pub phase: Phase,
    pub streak: u32,
    pub losses: u32,
    pub latch: Option<i64>,
    pub next_eligible_ms: Option<i64>,
    pub size_cap: Dec,
    pub unknown: Vec<InstanceKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub at_ms: i64,
    pub action: String,
    pub operator: Option<String>,
    pub detail: String,
}

struct Saved {
    losses: u32,
    hours: u32,
    cap: Dec,
    operators: String,
    reset_seq: i64,
    latch: Option<i64>,
    until_ms: Option<i64>,
}

fn operators(list: &[&str]) -> Result<String, Error> {
    let mut list = list.to_vec();
    if list.is_empty() || !list.iter().all(|o| identifier(o)) {
        return Err(Error::InvalidInput);
    }
    list.sort_unstable();
    list.dedup();
    Ok(list.join("\n"))
}

fn authorized(saved: &Saved, operator: &str) -> bool {
    saved.operators.split('\n').any(|o| o == operator)
}

fn load(db: &Connection, version: &str) -> Result<Saved, Error> {
    type Row = (u32, u32, String, String, i64, Option<i64>, Option<i64>);
    let row: Option<Row> = db
        .query_row(
            "SELECT losses,hours,probation_cap,operators,reset_seq,latch,until_ms
             FROM cooloff WHERE version=?1",
            [version],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?;
    let (losses, hours, cap, operators, reset_seq, latch, until_ms) =
        row.ok_or(Error::Undeclared)?;
    Ok(Saved {
        losses,
        hours,
        cap: Dec::parse(&cap)?,
        operators,
        reset_seq,
        latch,
        until_ms,
    })
}

fn audit(
    db: &Connection,
    version: &str,
    at_ms: i64,
    action: &str,
    operator: Option<&str>,
    detail: &str,
) -> Result<i64, Error> {
    db.execute(
        "INSERT INTO cooloff_audit VALUES(NULL,?1,?2,?3,?4,?5)",
        params![version, at_ms, action, operator, detail],
    )?;
    Ok(db.last_insert_rowid())
}

struct Outcome {
    seq: i64,
    closed_ms: i64,
    loss: Option<bool>,
}

fn history(db: &Connection, saved: &Saved, version: &str) -> Result<Vec<Outcome>, Error> {
    let zero = Dec::parse("0")?;
    let mut stmt = db.prepare(
        "SELECT seq,closed_ms,net FROM cooloff_closes c WHERE version=?1 AND seq>?2
         AND (known=1 OR NOT EXISTS(SELECT 1 FROM cooloff_closes k WHERE k.known=1 AND k.run=c.run
            AND k.version=c.version AND k.group_key=c.group_key AND k.instance=c.instance))
         ORDER BY closed_ms,seq",
    )?;
    let rows: Vec<(i64, i64, Option<String>)> = stmt
        .query_map(params![version, saved.reset_seq], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    rows.into_iter()
        .map(|(seq, closed_ms, net)| {
            // keep: breakeven after fees, funding and impact counts as a loss.
            let loss = net
                .map(|n| Dec::parse(&n).map(|n| n.compare(&zero).is_le()))
                .transpose()?;
            Ok(Outcome {
                seq,
                closed_ms,
                loss,
            })
        })
        .collect()
}

struct Sequence {
    rows: Vec<Outcome>,
    unknown: Vec<InstanceKey>,
    until: Option<i64>,
}

impl Sequence {
    fn load(db: &Connection, saved: &Saved, version: &str) -> Result<Self, Error> {
        Ok(Self {
            rows: history(db, saved, version)?,
            unknown: unknown(db, version)?,
            until: saved.until_ms,
        })
    }

    fn win(&self, row: &Outcome) -> bool {
        row.loss == Some(false) && self.unknown.is_empty()
    }

    fn streak(&self) -> u32 {
        self.rows.iter().fold(0, |n, r| match r.loss {
            Some(true) => n.saturating_add(1),
            _ if self.win(r) => 0,
            _ => n,
        })
    }

    fn released(&self) -> Option<i64> {
        let until = self.until?;
        self.rows
            .iter()
            .find(|r| self.win(r) && r.closed_ms >= until)
            .map(|r| r.closed_ms)
    }

    fn phase(&self, now_ms: i64) -> Phase {
        match self.until {
            None => Phase::Normal,
            Some(until) if now_ms < until => Phase::Latched,
            Some(_) if self.released().is_some() => Phase::Normal,
            Some(_) => Phase::Probation,
        }
    }

    fn trigger(&self, seq: i64, losses: u32) -> Option<i64> {
        let released = self.released();
        let probation = |r: &Outcome| {
            self.until.is_some_and(|u| r.closed_ms >= u) && released.is_none_or(|w| r.closed_ms < w)
        };
        let (mut streak, mut seen, mut at) = (0u32, false, None);
        for r in &self.rows {
            if self.win(r) {
                if seen {
                    break;
                }
                streak = 0;
            } else if r.loss == Some(true) {
                streak = streak.saturating_add(1);
                let current = r.seq == seq;
                seen |= current;
                if seen && (streak >= losses || current && probation(r)) {
                    at = Some(r.closed_ms);
                }
            }
        }
        at
    }
}

pub(super) fn admit(db: &Connection, version: &str, decision_ms: i64) -> Result<(), Error> {
    if load(db, version)?.until_ms.is_some_and(|u| decision_ms < u) {
        return Err(Error::CoolOff);
    }
    Ok(())
}

fn unknown(db: &Connection, version: &str) -> Result<Vec<InstanceKey>, Error> {
    let mut stmt = db.prepare(
        "SELECT run,group_key,instance FROM cooloff_closes c WHERE version=?1 AND known=0
         AND NOT EXISTS(SELECT 1 FROM cooloff_closes k WHERE k.known=1 AND k.run=c.run
            AND k.version=c.version AND k.group_key=c.group_key AND k.instance=c.instance)
         ORDER BY seq",
    )?;
    Ok(stmt
        .query_map([version], |r| {
            Ok(InstanceKey {
                run: r.get(0)?,
                group: r.get(1)?,
                instance: r.get(2)?,
            })
        })?
        .collect::<Result<_, _>>()?)
}

fn same(stored: Option<String>, value: Option<&Dec>) -> Result<bool, Error> {
    Ok(match (stored, value) {
        (Some(s), Some(v)) => Dec::parse(&s)?.compare(v).is_eq(),
        (None, None) => true,
        _ => false,
    })
}

impl Journal {
    pub fn declare_cooloff(
        &mut self,
        version: &str,
        policy: &Policy<'_>,
        operator: Option<&str>,
        at_ms: i64,
    ) -> Result<bool, Error> {
        let zero = Dec::parse("0")?;
        let one = Dec::parse("1")?;
        let list = operators(policy.operators)?;
        if !identifier(version)
            || policy.losses == 0
            || policy.hours == 0
            || !policy.probation_cap.compare(&zero).is_gt()
            || !policy.probation_cap.compare(&one).is_lt()
            || operator.is_some_and(|o| !identifier(o))
            || at_ms < 0
        {
            return Err(Error::InvalidInput);
        }
        let cap = policy.probation_cap.to_canonical_string();
        let tx = self.db.transaction()?;
        let saved = match load(&tx, version) {
            Err(Error::Undeclared) => {
                tx.execute(
                    "INSERT INTO cooloff VALUES(?1,?2,?3,?4,?5,0,NULL,NULL)",
                    params![version, policy.losses, policy.hours, cap, list],
                )?;
                let detail = format!("losses={} hours={} cap={cap}", policy.losses, policy.hours);
                audit(&tx, version, at_ms, "declare", operator, &detail)?;
                tx.commit()?;
                return Ok(true);
            }
            other => other?,
        };
        let added = list.split('\n').any(|o| !authorized(&saved, o));
        let looser = policy.losses > saved.losses
            || policy.hours < saved.hours
            || policy.probation_cap.compare(&saved.cap).is_gt()
            || added;
        let removed = saved
            .operators
            .split('\n')
            .any(|o| !list.split('\n').any(|n| n == o));
        let tighter = policy.losses < saved.losses
            || policy.hours > saved.hours
            || policy.probation_cap.compare(&saved.cap).is_lt();
        if !looser && !tighter && !removed {
            return Ok(false);
        }
        let detail = format!(
            "losses {}->{} hours {}->{} cap {}->{cap}",
            saved.losses,
            policy.losses,
            saved.hours,
            policy.hours,
            saved.cap.to_canonical_string()
        );
        let action = if looser { "loosen" } else { "tighten" };
        if (looser || removed) && !operator.is_some_and(|o| authorized(&saved, o)) {
            drop(tx);
            audit(
                &self.db,
                version,
                at_ms,
                "denied",
                operator,
                &format!("{action} {detail}"),
            )?;
            return Err(Error::Unauthorized);
        }
        tx.execute(
            "UPDATE cooloff SET losses=?2,hours=?3,probation_cap=?4,operators=?5 WHERE version=?1",
            params![version, policy.losses, policy.hours, cap, list],
        )?;
        audit(&tx, version, at_ms, action, operator, &detail)?;
        tx.commit()?;
        Ok(true)
    }

    pub fn close_instance(&mut self, close: &Close<'_>) -> Result<bool, Error> {
        let zero = Dec::parse("0")?;
        if ![close.run, close.version, close.group]
            .into_iter()
            .all(identifier)
            || close.instance <= 0
            || close.closed_ms < 0
        {
            return Err(Error::InvalidInput);
        }
        let parts = match close.realized {
            Some(Realized {
                gross,
                fees,
                funding,
                impact,
            }) => {
                if fees.compare(&zero).is_lt() || impact.compare(&zero).is_lt() {
                    return Err(Error::InvalidInput);
                }
                let net = gross
                    .checked_sub(&fees)?
                    .checked_sub(&funding)?
                    .checked_sub(&impact)?;
                [
                    Some(gross),
                    Some(fees),
                    Some(funding),
                    Some(impact),
                    Some(net),
                ]
            }
            None => [None; 5],
        };
        let net = parts[4];
        let key = params![close.run, close.version, close.group, close.instance];
        let tx = self.db.transaction()?;
        let saved = load(&tx, close.version)?;
        let clients: Vec<String> = tx
            .prepare(
                "SELECT client FROM position_attempts
                 WHERE run=?1 AND version=?2 AND group_key=?3 AND instance=?4",
            )?
            .query_map(key, |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        if clients.is_empty() {
            return Err(Error::Missing);
        }
        let mut stmt = tx.prepare(
            "SELECT known,closed_ms,gross,fees,funding,impact,net FROM cooloff_closes
             WHERE run=?1 AND version=?2 AND group_key=?3 AND instance=?4 ORDER BY known DESC",
        )?;
        type Row = (bool, i64, [Option<String>; 5]);
        let prior: Vec<Row> = stmt
            .query_map(key, |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    [r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?],
                ))
            })?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        if let Some((known, closed_ms, values)) = prior.into_iter().next() {
            let mut equal = known == net.is_some() && closed_ms == close.closed_ms;
            for (stored, value) in values.into_iter().zip(&parts) {
                equal &= same(stored, value.as_ref())?;
            }
            if equal {
                return Ok(false);
            }
            if known || net.is_none() {
                return Err(Error::Mismatch);
            }
        }
        if net.is_some() {
            let open = super::lookup_ids(&tx)?;
            if clients.iter().any(|c| open.contains(c)) {
                return Err(Error::Unresolved);
            }
        }
        let text = parts.map(|p| p.map(|d| d.to_canonical_string()));
        tx.execute(
            "INSERT INTO cooloff_closes VALUES(NULL,?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                close.run,
                close.version,
                close.group,
                close.instance,
                net.is_some(),
                close.closed_ms,
                text[0],
                text[1],
                text[2],
                text[3],
                text[4]
            ],
        )?;
        let seq = tx.last_insert_rowid();
        let at = Sequence::load(&tx, &saved, close.version)?.trigger(seq, saved.losses);
        if let Some(at) = at {
            let end = i64::from(saved.hours)
                .checked_mul(HOUR_MS)
                .and_then(|span| at.checked_add(span))
                .ok_or(Error::InvalidInput)?;
            let until = saved.until_ms.map_or(end, |u| u.max(end));
            let detail = format!("closed_ms={at} until_ms={until}");
            let latch = audit(&tx, close.version, close.closed_ms, "latch", None, &detail)?;
            tx.execute(
                "UPDATE cooloff SET latch=?2,until_ms=?3 WHERE version=?1",
                params![close.version, latch, until],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn cooloff(&self, version: &str, now_ms: i64) -> Result<CoolOff, Error> {
        let saved = load(&self.db, version)?;
        let sequence = Sequence::load(&self.db, &saved, version)?;
        let phase = sequence.phase(now_ms);
        Ok(CoolOff {
            phase,
            streak: sequence.streak(),
            losses: saved.losses,
            latch: saved.latch,
            next_eligible_ms: saved.until_ms.filter(|_| phase == Phase::Latched),
            size_cap: match phase {
                Phase::Normal => Dec::parse("1")?,
                Phase::Latched => Dec::parse("0")?,
                Phase::Probation => saved.cap,
            },
            unknown: sequence.unknown,
        })
    }

    pub fn reset_cooloff(
        &mut self,
        version: &str,
        operator: &str,
        reviewed_latch: i64,
        reason: &str,
        at_ms: i64,
    ) -> Result<(), Error> {
        validate_text(reason)?;
        if !identifier(operator) || at_ms < 0 {
            return Err(Error::InvalidInput);
        }
        let tx = self.db.transaction()?;
        let saved = load(&tx, version)?;
        let refusal = if !authorized(&saved, operator) {
            Some(Error::Unauthorized)
        } else if saved.latch != Some(reviewed_latch) {
            Some(Error::Mismatch)
        } else {
            None
        };
        if let Some(error) = refusal {
            drop(tx);
            let detail = format!("reset latch {reviewed_latch}: {reason}");
            audit(&self.db, version, at_ms, "denied", Some(operator), &detail)?;
            return Err(error);
        }
        tx.execute(
            "UPDATE cooloff SET latch=NULL,until_ms=NULL,reset_seq=(SELECT COALESCE(MAX(seq),0)
             FROM cooloff_closes WHERE version=?1) WHERE version=?1",
            [version],
        )?;
        let detail = format!("latch {reviewed_latch}: {reason}");
        audit(&tx, version, at_ms, "reset", Some(operator), &detail)?;
        tx.commit()?;
        Ok(())
    }

    pub fn cooloff_audit(&self, version: &str) -> Result<Vec<AuditEntry>, Error> {
        let mut stmt = self.db.prepare(
            "SELECT at_ms,action,operator,detail FROM cooloff_audit WHERE version=?1 ORDER BY seq",
        )?;
        Ok(stmt
            .query_map([version], |r| {
                Ok(AuditEntry {
                    at_ms: r.get(0)?,
                    action: r.get(1)?,
                    operator: r.get(2)?,
                    detail: r.get(3)?,
                })
            })?
            .collect::<Result<_, _>>()?)
    }
}
