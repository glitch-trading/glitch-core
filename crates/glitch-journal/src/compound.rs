use super::{Binding, Dec, Error, Intent, Journal, Side, require_running};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy)]
pub enum Cause<'a> {
    Replace(&'a str),
    Cancel(&'a str),
    Compensate(&'a str),
}
#[derive(Debug, Clone)]
pub struct Attempt<'a> {
    pub run: &'a str,
    pub version: &'a str,
    pub plan_hash: &'a str,
    pub group: &'a str,
    pub instance: i64,
    pub decision: i64,
    pub leg: &'a str,
    pub attempt: i64,
    pub decision_ms: i64,
    pub quantity_unit: &'a str,
    pub cash_unit: &'a str,
    pub cause: Option<Cause<'a>>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    Accepted,
    Partial,
    Filled,
    Canceled,
    Rejected,
    Unknown,
}
impl Status {
    fn key(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Partial => "partial",
            Self::Filled => "filled",
            Self::Canceled => "canceled",
            Self::Rejected => "rejected",
            Self::Unknown => "unknown",
        }
    }
    fn allows(self, next: Self, correction: bool) -> bool {
        use Status::*;
        match self {
            Pending | Unknown => next != Pending,
            Accepted | Partial => matches!(next, Partial | Filled | Canceled | Unknown),
            Canceled => matches!(next, Filled | Partial),
            Filled => correction && matches!(next, Filled | Partial),
            Rejected => false,
        }
    }
}
#[derive(Debug, Clone)]
pub struct Fill<'a> {
    pub execution: &'a str,
    pub revision: i64,
    pub side: Side,
    pub quantity: Dec,
    pub cash: Dec,
    pub fee: Dec,
    pub fee_unit: &'a str,
}
#[derive(Debug, Clone)]
pub struct Event<'a> {
    pub sequence: i64,
    pub state: Status,
    pub source_ms: i64,
    pub received_ms: i64,
    pub effective_ms: i64,
    pub fill: Option<Fill<'a>>,
}
#[derive(Debug, Clone)]
pub struct Confirmed {
    pub run: String,
    pub version: String,
    pub plan_hash: String,
    pub group: String,
    pub leg: String,
    pub decision: i64,
    pub attempt: i64,
    pub instance: i64,
    pub quantity_unit: String,
    pub cash_unit: String,
    pub side: Side,
    pub state: Status,
    pub quantity: Dec,
    pub cash: Dec,
    pub fees: BTreeMap<String, Dec>,
}
pub(crate) fn identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-/".contains(&b))
}

pub(super) fn exists(db: &Connection, client: &str) -> Result<bool, Error> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM position_attempts WHERE client=?1)",
        [client],
        |r| r.get(0),
    )?)
}

impl Journal {
    pub fn attempt(
        &mut self,
        binding: &Binding,
        a: &Attempt<'_>,
        order: &Intent,
    ) -> Result<bool, Error> {
        if &self.binding != binding {
            return Err(Error::Binding);
        }
        let (cause, relation) = match a.cause {
            None => (None, None),
            Some(Cause::Replace(id)) => (Some(id), Some("replace")),
            Some(Cause::Cancel(id)) => (Some(id), Some("cancel")),
            Some(Cause::Compensate(id)) => (Some(id), Some("compensate")),
        };
        if ![
            a.run,
            a.group,
            a.leg,
            a.quantity_unit,
            a.cash_unit,
            order.client_id(),
            order.instrument(),
        ]
        .into_iter()
        .all(identifier)
            || ![a.version, a.plan_hash].into_iter().all(|v| {
                v.len() == 64
                    && v.bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
            || a.instance <= 0
            || a.decision <= 0
            || a.attempt <= 0
            || a.decision_ms < 0
            || cause.is_some_and(|id| !identifier(id) || id == order.client_id())
        {
            return Err(Error::InvalidInput);
        }
        let tx = self.db.transaction()?;
        require_running(&tx)?;
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM intents WHERE client_id=?1)",
            [order.client_id()],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(Error::Duplicate);
        }
        let instance = params![a.run, a.version, a.group, a.instance, a.plan_hash];
        tx.execute(
            "INSERT INTO position_instances VALUES(?1,?2,?3,?4,?5) ON CONFLICT DO NOTHING",
            instance,
        )?;
        let matches: bool = tx.query_row(
            "SELECT plan_hash=?5 FROM position_instances
             WHERE run=?1 AND version=?2 AND group_key=?3 AND instance=?4",
            instance,
            |row| row.get(0),
        )?;
        if !matches {
            return Err(Error::Mismatch);
        }
        let price = order.price().to_canonical_string();
        let quantity = order.quantity().to_canonical_string();
        let fields = params![
            order.client_id(),
            a.run,
            a.version,
            a.group,
            a.instance,
            a.decision,
            a.leg,
            a.attempt,
            a.decision_ms,
            order.instrument(),
            order.side() == Side::Buy,
            price,
            quantity,
            order.reduce_only(),
            a.quantity_unit,
            a.cash_unit,
            cause,
            relation
        ];
        let same: Option<bool> = tx
            .query_row(
                "SELECT client=?1 AND run=?2 AND version=?3 AND group_key=?4 AND instance=?5
                 AND decision=?6 AND leg=?7 AND attempt=?8 AND decision_ms=?9
                 AND instrument=?10 AND buy=?11 AND price=?12 AND quantity=?13
                 AND reduce_only=?14 AND quantity_unit=?15 AND cash_unit=?16
                 AND cause IS ?17 AND relation IS ?18
             FROM position_attempts WHERE client=?1 OR
                 (run=?2 AND version=?3 AND group_key=?4 AND instance=?5
                  AND decision=?6 AND leg=?7 AND attempt=?8)",
                fields,
                |r| r.get(0),
            )
            .optional()?;
        match same {
            Some(true) => return Ok(false),
            Some(false) => return Err(Error::Mismatch),
            None => {}
        }
        if !super::lookup_ids(&tx)?.is_empty() {
            return Err(Error::Unresolved);
        }
        if !order.reduce_only() {
            super::cooloff::admit(&tx, a.version, a.decision_ms)?;
        }
        if let Some(parent) = cause {
            let linked: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM position_attempts
                WHERE client=?1 AND run=?2 AND version=?3 AND group_key=?4
                AND instance=?5 AND leg=?6 AND decision<=?7 AND decision_ms<=?8 AND attempt=?9-1)",
                params![
                    parent,
                    a.run,
                    a.version,
                    a.group,
                    a.instance,
                    a.leg,
                    a.decision,
                    a.decision_ms,
                    a.attempt
                ],
                |r| r.get(0),
            )?;
            if !linked {
                return Err(Error::Mismatch);
            }
        } else if a.attempt != 1 {
            return Err(Error::InvalidInput);
        }
        tx.execute("INSERT INTO position_attempts VALUES(?1,1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",fields)?;
        tx.commit()?;
        Ok(true)
    }

    pub fn observe(
        &mut self,
        binding: &Binding,
        client: &str,
        event: &Event<'_>,
    ) -> Result<bool, Error> {
        if &self.binding != binding {
            return Err(Error::Binding);
        }
        let fill = event.fill.as_ref();
        if !identifier(client)
            || event.sequence <= 0
            || event.state == Status::Pending
            || event.source_ms < 0
            || event.received_ms < 0
            || event.effective_ms < 0
            || matches!(event.state, Status::Partial | Status::Filled) != fill.is_some()
        {
            return Err(Error::InvalidInput);
        }
        let tx = self.db.transaction()?;
        let zero = Dec::parse("0")?;
        let (buy, limit): (bool, String) = tx
            .query_row(
                "SELECT buy,quantity FROM position_attempts WHERE client=?1",
                [client],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(Error::Missing)?;
        if let Some(f) = fill
            && (!identifier(f.execution)
                || !identifier(f.fee_unit)
                || f.revision < 1
                || !f.quantity.compare(&zero).is_gt()
                || !f.cash.compare(&zero).is_gt()
                || buy != (f.side == Side::Buy))
        {
            return Err(Error::InvalidInput);
        }
        let fields = params![
            client,
            event.sequence,
            event.state.key(),
            event.source_ms,
            event.received_ms,
            event.effective_ms,
            fill.map(|f| f.execution),
            fill.map(|f| f.revision),
            fill.map(|f| f.side == Side::Buy),
            fill.map(|f| f.quantity.to_canonical_string()),
            fill.map(|f| f.cash.to_canonical_string()),
            fill.map(|f| f.fee.to_canonical_string()),
            fill.map(|f| f.fee_unit)
        ];
        let same: Option<bool> = tx.query_row(
            "SELECT min(client=?1 AND state=?3 AND source_ms=?4 AND effective_ms=?6
                AND execution IS ?7 AND revision IS ?8 AND buy IS ?9 AND quantity IS ?10
                AND cash IS ?11 AND fee IS ?12 AND fee_unit IS ?13)
             FROM position_events WHERE (client=?1 AND sequence=?2) OR (execution=?7 AND revision=?8)",
            fields, |r|r.get(0))?;
        match same {
            Some(true) => return Ok(false),
            Some(false) => return Err(Error::Mismatch),
            None => {}
        }
        if let Some(f) = fill {
            let last: Option<(String, i64)> = tx
                .query_row(
                    "SELECT client,revision FROM position_events
                 WHERE execution=?1 ORDER BY revision DESC LIMIT 1",
                    [f.execution],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if last.as_ref().is_some_and(|(owner, _)| owner != client)
                || last.map_or(0, |(_, rev)| rev) != f.revision - 1
            {
                return Err(Error::Mismatch);
            }
        }
        let (state, seq) = status(&tx, client)?;
        if event.sequence > seq && !state.allows(event.state, fill.is_some_and(|f| f.revision > 1))
        {
            return Err(Error::Transition);
        }
        tx.execute(
            "INSERT INTO position_events VALUES(NULL,?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            fields,
        )?;
        if event.sequence <= seq {
            check_replay(&tx, client, Dec::parse(&limit)?)?;
        }
        if fill.is_some() {
            let totals = confirmed(&tx, client)?;
            let cmp = totals.quantity.compare(&Dec::parse(&limit)?);
            if cmp.is_gt()
                || (event.sequence > seq
                    && totals.state != Status::Unknown
                    && cmp.is_eq() != (event.state == Status::Filled))
            {
                return Err(Error::Mismatch);
            }
        }
        tx.commit()?;
        Ok(true)
    }
    pub fn confirmed(&self, client: &str) -> Result<Confirmed, Error> {
        confirmed(&self.db, client)
    }
}

fn status(db: &Connection, client: &str) -> Result<(Status, i64), Error> {
    let (n, last): (i64, i64) = db.query_row(
        "SELECT count(*),coalesce(max(sequence),0) FROM position_events WHERE client=?1",
        [client],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if n == 0 {
        return Ok((Status::Pending, 0));
    }
    if n != last {
        return Ok((Status::Unknown, last));
    }
    let raw: String = db.query_row(
        "SELECT state FROM position_events WHERE client=?1 AND sequence=?2",
        params![client, last],
        |r| r.get(0),
    )?;
    Ok((parse_status(&raw)?, last))
}

fn parse_status(raw: &str) -> Result<Status, Error> {
    [
        Status::Accepted,
        Status::Partial,
        Status::Filled,
        Status::Canceled,
        Status::Rejected,
        Status::Unknown,
    ]
    .into_iter()
    .find(|s| s.key() == raw)
    .ok_or(Error::Format)
}

fn check_replay(db: &Connection, client: &str, limit: Dec) -> Result<(), Error> {
    let mut stmt=db.prepare("SELECT sequence,state,execution,revision,quantity FROM position_events WHERE client=?1 ORDER BY sequence")?;
    let mut rows = stmt.query([client])?;
    let mut previous = Status::Pending;
    let mut expected = 1;
    let mut total = Dec::parse("0")?;
    let mut fills = BTreeMap::new();
    while let Some(row) = rows.next()? {
        if row.get::<_, i64>(0)? != expected {
            break;
        }
        expected += 1;
        let state = parse_status(&row.get::<_, String>(1)?)?;
        let revision = row.get::<_, Option<i64>>(3)?;
        if !previous.allows(state, revision.is_some_and(|n| n > 1)) {
            return Err(Error::Transition);
        }
        if let Some(n) = revision {
            let qty = Dec::parse(&row.get::<_, String>(4)?)?;
            let prior = fills.insert(row.get::<_, String>(2)?, (n, qty));
            if prior.map_or(0, |(rev, _)| rev) != n - 1 {
                return Err(Error::Mismatch);
            }
            if let Some((_, old)) = prior {
                total = total.checked_sub(&old)?;
            }
            total = total.checked_add(&qty)?;
            let cmp = total.compare(&limit);
            if cmp.is_gt() || cmp.is_eq() != (state == Status::Filled) {
                return Err(Error::Mismatch);
            }
        }
        previous = state;
    }
    Ok(())
}

fn confirmed(db: &Connection, client: &str) -> Result<Confirmed, Error> {
    let zero = Dec::parse("0")?;
    let state = status(db, client)?.0;
    let mut result = db
        .query_row(
            "SELECT run,version,group_key,leg,decision,attempt,instance,quantity_unit,cash_unit,buy,plan_hash
             FROM position_attempts JOIN position_instances USING(run,version,group_key,instance)
             WHERE client=?1",
            [client],
            |r| {
                Ok(Confirmed {
                    run: r.get(0)?,
                    version: r.get(1)?,
                    plan_hash: r.get(10)?,
                    group: r.get(2)?,
                    leg: r.get(3)?,
                    decision: r.get(4)?,
                    attempt: r.get(5)?,
                    instance: r.get(6)?,
                    quantity_unit: r.get(7)?,
                    cash_unit: r.get(8)?,
                    side: if r.get(9)? { Side::Buy } else { Side::Sell },
                    state,
                    quantity: zero,
                    cash: zero,
                    fees: BTreeMap::new(),
                })
            },
        )
        .optional()?
        .ok_or(Error::Missing)?;
    let mut stmt = db.prepare(
        "SELECT quantity,cash,fee,fee_unit FROM position_events e
         WHERE client=?1 AND execution IS NOT NULL AND NOT EXISTS(
            SELECT 1 FROM position_events newer
            WHERE newer.execution=e.execution AND newer.revision>e.revision
         ) ORDER BY seq",
    )?;
    let mut rows = stmt.query([client])?;
    while let Some(row) = rows.next()? {
        let number =
            |i: usize| -> Result<Dec, Error> { Ok(Dec::parse(&row.get::<_, String>(i)?)?) };
        result.quantity = result.quantity.checked_add(&number(0)?)?;
        result.cash = result.cash.checked_add(&number(1)?)?;
        let fee = result.fees.entry(row.get(3)?).or_insert(zero);
        *fee = fee.checked_add(&number(2)?)?;
    }
    Ok(result)
}
