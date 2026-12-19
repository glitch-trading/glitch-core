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
    streak: u32,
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
    type Row = (u32, u32, String, String, u32, Option<i64>, Option<i64>);
    let row: Option<Row> = db
        .query_row(
            "SELECT losses,hours,probation_cap,operators,streak,latch,until_ms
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
    let (losses, hours, cap, operators, streak, latch, until_ms) = row.ok_or(Error::Undeclared)?;
    Ok(Saved {
        losses,
        hours,
        cap: Dec::parse(&cap)?,
        operators,
        streak,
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

fn phase(saved: &Saved, now_ms: i64) -> Phase {
    match saved.until_ms {
        None => Phase::Normal,
        Some(until) if now_ms < until => Phase::Latched,
        Some(_) => Phase::Probation,
    }
}

pub(super) fn admit(db: &Connection, version: &str, decision_ms: i64) -> Result<(), Error> {
    if phase(&load(db, version)?, decision_ms) == Phase::Latched {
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
            || policy.probation_cap.compare(&saved.cap).is_lt()
            || removed;
        if !looser && !tighter {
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
        if looser && !operator.is_some_and(|o| authorized(&saved, o)) {
            drop(tx);
            audit(
                &self.db,
                version,
                at_ms,
                "denied",
                operator,
                &format!("loosen {detail}"),
            )?;
            return Err(Error::Unauthorized);
        }
        tx.execute(
            "UPDATE cooloff SET losses=?2,hours=?3,probation_cap=?4,operators=?5 WHERE version=?1",
            params![version, policy.losses, policy.hours, cap, list],
        )?;
        let action = if looser { "loosen" } else { "tighten" };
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
        let mut resolves = false;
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
            resolves = true;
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
        if let Some(net) = net {
            // keep: breakeven after fees, funding and impact counts as a loss.
            if net.compare(&zero).is_le() {
                let streak = saved.streak.checked_add(1).ok_or(Error::InvalidInput)?;
                let (mut latch, mut until) = (saved.latch, saved.until_ms);
                if streak >= saved.losses {
                    let end = i64::from(saved.hours)
                        .checked_mul(HOUR_MS)
                        .and_then(|span| close.closed_ms.checked_add(span))
                        .ok_or(Error::InvalidInput)?;
                    let detail = format!("streak={streak} until_ms={end}");
                    latch = Some(audit(
                        &tx,
                        close.version,
                        close.closed_ms,
                        "latch",
                        None,
                        &detail,
                    )?);
                    until = Some(until.map_or(end, |u| u.max(end)));
                }
                tx.execute(
                    "UPDATE cooloff SET streak=?2,latch=?3,until_ms=?4 WHERE version=?1",
                    params![close.version, streak, latch, until],
                )?;
            } else if !resolves && unknown(&tx, close.version)?.is_empty() {
                tx.execute(
                    "UPDATE cooloff SET streak=0 WHERE version=?1",
                    [close.version],
                )?;
            }
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn cooloff(&self, version: &str, now_ms: i64) -> Result<CoolOff, Error> {
        let saved = load(&self.db, version)?;
        let phase = phase(&saved, now_ms);
        Ok(CoolOff {
            phase,
            streak: saved.streak,
            losses: saved.losses,
            latch: saved.latch,
            next_eligible_ms: saved.until_ms.filter(|_| phase == Phase::Latched),
            size_cap: match phase {
                Phase::Normal => Dec::parse("1")?,
                Phase::Latched => Dec::parse("0")?,
                Phase::Probation => saved.cap,
            },
            unknown: unknown(&self.db, version)?,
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
            "UPDATE cooloff SET streak=0,latch=NULL,until_ms=NULL WHERE version=?1",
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
