#![forbid(unsafe_code)]

use glitch_num::Dec;
use intent_log::IntentLog;
use rusqlite::{Connection, OptionalExtension, params};
use std::cmp::Ordering;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
pub mod synthetic;

pub mod compound;
pub mod intent_log;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Market {
    Hyperliquid,
    Polymarket,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Binding {
    market: Market,
    network: String,
    account: String,
}

impl Binding {
    pub fn new(market: Market, network: &str, account: &str) -> Result<Self, Error> {
        validate_text(network)?;
        validate_text(account)?;
        Ok(Self {
            market,
            network: network.into(),
            account: account.into(),
        })
    }

    pub fn market(&self) -> Market {
        self.market
    }
    pub fn network(&self) -> &str {
        &self.network
    }
    pub fn account(&self) -> &str {
        &self.account
    }

    fn market_key(&self) -> &'static str {
        match self.market {
            Market::Hyperliquid => "hyperliquid",
            Market::Polymarket => "polymarket",
        }
    }

    fn tracks_cumulative_fills(&self) -> bool {
        self.market == Market::Polymarket && self.network == "synthetic"
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Clone, Debug)]
pub struct Intent {
    client_id: String,
    instrument: String,
    side: Side,
    price: Dec,
    quantity: Dec,
    reduce_only: bool,
}

impl Intent {
    pub fn new(
        client_id: &str,
        instrument: &str,
        side: Side,
        price: Dec,
        quantity: Dec,
        reduce_only: bool,
    ) -> Result<Self, Error> {
        validate_text(client_id)?;
        validate_text(instrument)?;
        let zero = Dec::parse("0")?;
        if price.compare(&zero) != Ordering::Greater || quantity.compare(&zero) != Ordering::Greater
        {
            return Err(Error::InvalidInput);
        }
        Ok(Self {
            client_id: client_id.into(),
            instrument: instrument.into(),
            side,
            price,
            quantity,
            reduce_only,
        })
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn instrument(&self) -> &str {
        &self.instrument
    }

    pub fn side(&self) -> Side {
        self.side
    }

    pub fn price(&self) -> Dec {
        self.price
    }

    pub fn quantity(&self) -> Dec {
        self.quantity
    }

    pub fn reduce_only(&self) -> bool {
        self.reduce_only
    }

    fn matches(&self, other: &Self) -> bool {
        self.client_id == other.client_id
            && self.instrument == other.instrument
            && self.side == other.side
            && self.reduce_only == other.reduce_only
            && self.price.compare(&other.price) == Ordering::Equal
            && self.quantity.compare(&other.quantity) == Ordering::Equal
    }
}

fn validate_text(value: &str) -> Result<(), Error> {
    if value.is_empty() || value.trim() != value || value.chars().any(char::is_control) {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Accepted,
    Rejected,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VenueStatus {
    Open,
    Filled,
    Canceled,
    Rejected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Pending,
    Accepted,
    Rejected,
    Unknown,
    Reconciled(VenueStatus),
}

impl State {
    fn permits(self, next: Self) -> bool {
        use State::{Accepted, Pending, Reconciled, Rejected, Unknown};
        match self {
            Pending => matches!(next, Accepted | Rejected | Unknown | Reconciled(_)),
            Accepted | Reconciled(VenueStatus::Open) => matches!(next, Unknown | Reconciled(_)),
            Unknown => matches!(next, Reconciled(_)),
            Rejected
            | Reconciled(VenueStatus::Filled | VenueStatus::Canceled | VenueStatus::Rejected) => {
                false
            }
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Unknown => "unknown",
            Self::Reconciled(VenueStatus::Open) => "open",
            Self::Reconciled(VenueStatus::Filled) => "filled",
            Self::Reconciled(VenueStatus::Canceled) => "canceled",
            Self::Reconciled(VenueStatus::Rejected) => "venue_rejected",
        }
    }

    fn from_key(key: &str) -> Result<Self, Error> {
        match key {
            "pending" => Ok(Self::Pending),
            "accepted" => Ok(Self::Accepted),
            "rejected" => Ok(Self::Rejected),
            "unknown" => Ok(Self::Unknown),
            "open" => Ok(Self::Reconciled(VenueStatus::Open)),
            "filled" => Ok(Self::Reconciled(VenueStatus::Filled)),
            "canceled" => Ok(Self::Reconciled(VenueStatus::Canceled)),
            "venue_rejected" => Ok(Self::Reconciled(VenueStatus::Rejected)),
            _ => Err(Error::Format),
        }
    }
}

pub struct Observation {
    binding: Binding,
    intent: Intent,
    status: VenueStatus,
    cumulative_fill: Option<Dec>,
}

impl Observation {
    pub fn new(binding: Binding, intent: Intent, status: VenueStatus) -> Self {
        Self {
            binding,
            intent,
            status,
            cumulative_fill: None,
        }
    }

    pub fn with_cumulative_fill(mut self, quantity: Dec) -> Self {
        self.cumulative_fill = Some(quantity);
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid journal input")]
    InvalidInput,
    #[error("journal is held by another writer")]
    Locked,
    #[error("journal has a different venue, network or account binding")]
    Binding,
    #[error("unrecognized journal format")]
    Format,
    #[error(
        "unresolved-order index disagrees with order history under the rules it was saved with; \
         do not trade from this journal: reconcile open orders with the venue and restore the \
         journal from a backup"
    )]
    UnresolvedIndex,
    #[error("client ID is already recorded")]
    Duplicate,
    #[error("client ID is absent from the journal")]
    Missing,
    #[error("invalid intent state transition")]
    Transition,
    #[error("journal is halted")]
    Halted,
    #[error("halt release confirmation does not match an active halt")]
    HaltConfirmation,
    #[error("order still needs reconciliation")]
    Unresolved,
    #[error("venue evidence disagrees with expected state")]
    Mismatch,
    #[error("intent log has a torn or corrupt record")]
    TornRecord,
    #[error("intent log is full")]
    LogFull,
    #[error("intent log write outcome is uncertain; reopen to rescan")]
    LogUncertain,
    #[error("journal is bound to an intent log; record intents through it")]
    LogBound,
    #[error("opening equity disagrees with the immutable daily opening")]
    DailyOpeningConflict,
    #[error("journal I/O failed")]
    Io(#[from] std::io::Error),
    #[error("journal database operation failed")]
    Database(#[from] rusqlite::Error),
    #[error("journal decimal operation failed")]
    Decimal(#[from] glitch_num::NumError),
}

pub struct Journal {
    db: Connection,
    binding: Binding,
    _lock: File,
}

#[must_use = "submission must consume the permit returned by the journal"]
pub struct SendPermit<'journal> {
    binding: &'journal Binding,
    intent: &'journal Intent,
}

impl SendPermit<'_> {
    pub fn binding(&self) -> &Binding {
        self.binding
    }

    pub fn intent(&self) -> &Intent {
        self.intent
    }
}

#[must_use = "a halt stays active until its release is committed"]
pub struct HaltRelease<'journal> {
    journal: &'journal mut Journal,
    reason: String,
}

impl HaltRelease<'_> {
    pub fn release_halt(self) -> Result<(), Error> {
        self.journal.halt_event(false, &self.reason)
    }
}

impl Journal {
    pub fn open(path: &Path, binding: &Binding) -> Result<Self, Error> {
        let path = match path.canonicalize() {
            Ok(path) => path,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && path
                        .symlink_metadata()
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                parent
                    .canonicalize()?
                    .join(path.file_name().ok_or(Error::InvalidInput)?)
            }
            Err(error) => return Err(error.into()),
        };
        let mut lock_path = path.as_os_str().to_os_string();
        lock_path.push(".glitch-journal.lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::Locked),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        if let Ok(metadata) = path.metadata() {
            if !metadata.is_file() {
                return Err(Error::Format);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.nlink() != 1 {
                    return Err(Error::Format);
                }
            }
        }
        let mut db = Connection::open(path)?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.pragma_update(None, "foreign_keys", true)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let application: i64 = tx.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        match (application, version) {
            (0, 0) => {
                let objects: i64 =
                    tx.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))?;
                if objects != 0 {
                    return Err(Error::Format);
                }
                tx.execute_batch(include_str!("schema.sql"))?;
                tx.execute(
                    "INSERT INTO binding VALUES (1, ?1, ?2, ?3)",
                    params![binding.market_key(), binding.network, binding.account],
                )?;
            }
            (0x474C4A52, 1 | 2) => {
                let saved: (String, String, String) = tx.query_row(
                    "SELECT market, network, account FROM binding WHERE id = 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                if saved.0 != binding.market_key()
                    || saved.1 != binding.network
                    || saved.2 != binding.account
                {
                    return Err(Error::Binding);
                }
                if version == 2 && !binding.tracks_cumulative_fills() {
                    return Err(Error::Format);
                }
            }
            _ => return Err(Error::Format),
        }
        tx.execute_batch(include_str!("compound.sql"))?;
        tx.execute_batch(include_str!("fill_watermark.sql"))?;
        tx.execute_batch(include_str!("intent_log.sql"))?;
        open_unresolved_index(&tx, UNRESOLVED_RULES)?;
        if binding.tracks_cumulative_fills() && version < 2 {
            tx.execute_batch(
                "ALTER TABLE events ADD COLUMN cumulative_fill TEXT;
                 PRAGMA user_version = 2;",
            )?;
        }
        tx.commit()?;
        Ok(Self {
            db,
            binding: binding.clone(),
            _lock: lock,
        })
    }

    pub fn pin_daily_opening(&mut self, venue: &str, day: i64, equity: Dec) -> Result<(), Error> {
        if self.binding.market() != Market::Hyperliquid
            || !matches!(venue, "" | "xyz")
            || !equity.compare(&Dec::parse("0")?).is_gt()
        {
            return Err(Error::InvalidInput);
        }
        let tx = self.db.transaction()?;
        tx.execute_batch(include_str!("daily_openings.sql"))?;
        tx.execute(
            "INSERT INTO daily_openings VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            params![venue, day, equity.to_canonical_string()],
        )?;
        let saved: String = tx.query_row(
            "SELECT equity FROM daily_openings WHERE venue = ?1 AND utc_day = ?2",
            params![venue, day],
            |row| row.get(0),
        )?;
        if !Dec::parse(&saved)?.compare(&equity).is_eq() {
            return Err(Error::DailyOpeningConflict);
        }
        tx.commit()?;
        Ok(())
    }

    pub fn fill_watermark(&self) -> Result<Option<i64>, Error> {
        Ok(self
            .db
            .query_row("SELECT through_ms FROM fill_watermark", [], |row| {
                row.get(0)
            })
            .optional()?)
    }

    pub fn advance_fill_watermark(&mut self, through_ms: i64) -> Result<(), Error> {
        self.confirm_fills(through_ms, &[], usize::MAX)
    }

    pub fn checked_fill(&self, key: &str) -> Result<Option<String>, Error> {
        Ok(self
            .db
            .query_row(
                "SELECT detail FROM checked_fills WHERE fill_key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn confirm_fills(
        &mut self,
        through_ms: i64,
        checked: &[(String, String)],
        keep: usize,
    ) -> Result<(), Error> {
        require_running(&self.db)?;
        if through_ms < 0
            || self
                .fill_watermark()?
                .is_some_and(|saved| through_ms < saved)
        {
            return Err(Error::InvalidInput);
        }
        let keep = i64::try_from(keep).unwrap_or(i64::MAX);
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO fill_watermark VALUES (1, ?1)
             ON CONFLICT (id) DO UPDATE SET through_ms = excluded.through_ms",
            [through_ms],
        )?;
        for (key, detail) in checked {
            validate_text(key)?;
            validate_text(detail)?;
            tx.execute(
                "INSERT INTO checked_fills (fill_key, detail) VALUES (?1, ?2)",
                params![key, detail],
            )?;
        }
        tx.execute(
            "DELETE FROM checked_fills WHERE seq NOT IN
             (SELECT seq FROM checked_fills ORDER BY seq DESC LIMIT ?1)",
            [keep],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// ```compile_fail
    /// use glitch_journal::{Binding, Intent, SendPermit};
    /// fn forge<'a>(binding: &'a Binding, intent: &'a Intent) -> SendPermit<'a> {
    ///     SendPermit { binding, intent }
    /// }
    /// ```
    /// ```compile_fail
    /// use glitch_journal::SendPermit;
    /// fn submit(_permit: SendPermit<'_>) {}
    /// fn retry(permit: SendPermit<'_>) {
    ///     submit(permit);
    ///     submit(permit);
    /// }
    /// ```
    /// ```compile_fail
    /// use glitch_journal::{Error, Intent, Journal, SendPermit};
    /// fn submit(_permit: SendPermit<'_>) {}
    /// fn halt_then_submit(journal: &mut Journal, intent: &Intent) -> Result<(), Error> {
    ///     let permit = journal.record_intent(intent)?;
    ///     journal.halt("venue mismatch")?;
    ///     submit(permit);
    ///     Ok(())
    /// }
    /// ```
    pub fn record_intent<'a>(&'a mut self, intent: &'a Intent) -> Result<SendPermit<'a>, Error> {
        let tx = self.db.transaction()?;
        require_running(&tx)?;
        refuse_bound_log(&tx)?;
        if current_state(&tx, &intent.client_id)?.is_some()
            || compound::exists(&tx, &intent.client_id)?
        {
            return Err(Error::Duplicate);
        }
        if !lookup_ids(&tx)?.is_empty() {
            return Err(Error::Unresolved);
        }
        insert_intent(&tx, intent)?;
        append(&tx, &intent.client_id, State::Pending)?;
        tx.commit()?;
        Ok(SendPermit {
            binding: &self.binding,
            intent,
        })
    }

    pub fn record_logged_intent<'a>(
        &'a mut self,
        log: &mut IntentLog,
        intent: &'a Intent,
    ) -> Result<SendPermit<'a>, Error> {
        let tx = self.db.transaction()?;
        bind_log(&tx, &self.binding, log)?;
        require_running(&tx)?;
        if log.contains(&intent.client_id)
            || current_state(&tx, &intent.client_id)?.is_some()
            || compound::exists(&tx, &intent.client_id)?
        {
            return Err(Error::Duplicate);
        }
        if !log.is_projected() || !lookup_ids(&tx)?.is_empty() {
            return Err(Error::Unresolved);
        }
        tx.commit()?;
        log.append(intent)?;
        Ok(SendPermit {
            binding: &self.binding,
            intent,
        })
    }

    pub fn project(&mut self, log: &mut IntentLog) -> Result<(), Error> {
        let tx = self.db.transaction()?;
        bind_log(&tx, &self.binding, log)?;
        let mut conflict = false;
        for intent in log.intents() {
            match saved_intent(&tx, &intent.client_id)? {
                Some(saved) => conflict |= !saved.matches(intent),
                None if compound::exists(&tx, &intent.client_id)? => conflict = true,
                None => {
                    insert_intent(&tx, intent)?;
                    append(&tx, &intent.client_id, State::Pending)?;
                }
            }
        }
        if conflict {
            drop(tx);
            return self.mismatch("intent log differs from journal intent");
        }
        tx.commit()?;
        log.mark_projected();
        Ok(())
    }

    pub fn mark(&mut self, id: &str, outcome: Outcome) -> Result<(), Error> {
        let next = match outcome {
            Outcome::Accepted => State::Accepted,
            Outcome::Rejected => State::Rejected,
            Outcome::Unknown => State::Unknown,
        };
        self.transition(id, next)
    }

    pub fn binding(&self) -> &Binding {
        &self.binding
    }

    pub fn state(&self, id: &str) -> Result<State, Error> {
        current_state(&self.db, id)?.ok_or(Error::Missing)
    }

    pub fn history(&self, id: &str) -> Result<Vec<State>, Error> {
        self.state(id)?;
        let mut query = self
            .db
            .prepare("SELECT state FROM events WHERE client_id = ?1 ORDER BY seq")?;
        query
            .query_map([id], |r| r.get::<_, String>(0))?
            .map(|state| State::from_key(&state?))
            .collect()
    }

    pub fn unresolved(&self) -> Result<Vec<String>, Error> {
        lookup_ids(&self.db)
    }

    pub fn cumulative_fill(&self, id: &str) -> Result<Option<Dec>, Error> {
        if !self.binding.tracks_cumulative_fills() {
            return Err(Error::InvalidInput);
        }
        self.state(id)?;
        let quantity: Option<String> = self
            .db
            .query_row(
                "SELECT cumulative_fill FROM events
                 WHERE client_id = ?1 AND cumulative_fill IS NOT NULL ORDER BY seq DESC LIMIT 1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        quantity
            .map(|value| Dec::parse(&value).map_err(Error::from))
            .transpose()
    }

    pub fn intent(&self, id: &str) -> Result<Intent, Error> {
        saved_intent(&self.db, id)?.ok_or(Error::Missing)
    }

    pub fn reconcile(&mut self, id: &str, observation: Observation) -> Result<(), Error> {
        require_running(&self.db)?;
        let saved = self.intent(id)?;
        if observation.binding != self.binding || !saved.matches(&observation.intent) {
            return self.mismatch("venue order differs from journal intent");
        }
        match (
            self.binding.tracks_cumulative_fills(),
            observation.cumulative_fill,
        ) {
            (false, None) => self.transition(id, State::Reconciled(observation.status)),
            (true, Some(quantity)) => self.reconcile_fill(&saved, observation.status, quantity),
            _ => Err(Error::InvalidInput),
        }
    }

    fn reconcile_fill(
        &mut self,
        intent: &Intent,
        status: VenueStatus,
        quantity: Dec,
    ) -> Result<(), Error> {
        let id = intent.client_id();
        let current = self.state(id)?;
        let next = State::Reconciled(status);
        let prior = self.cumulative_fill(id)?;
        if current == next && prior.is_some_and(|prior| quantity.compare(&prior).is_eq()) {
            return Ok(());
        }
        if !current.permits(next) {
            return Err(Error::Transition);
        }
        let zero = Dec::parse("0")?;
        let valid_status = match status {
            VenueStatus::Open | VenueStatus::Canceled => {
                quantity.compare(&intent.quantity()).is_lt()
            }
            VenueStatus::Filled => quantity.compare(&intent.quantity()).is_eq(),
            VenueStatus::Rejected => quantity.compare(&zero).is_eq(),
        };
        if !valid_status || quantity.compare(&prior.unwrap_or(zero)).is_lt() {
            return self.mismatch("venue cumulative fill differs from journal intent or history");
        }
        self.db.execute(
            "INSERT INTO events (client_id, state, cumulative_fill) VALUES (?1, ?2, ?3)",
            params![id, next.key(), quantity.to_canonical_string()],
        )?;
        Ok(())
    }

    pub fn recover<T: Eq>(
        &mut self,
        mut lookup: impl FnMut(&Binding, &str) -> Option<Observation>,
        expected: &T,
        snapshot: impl FnOnce(&Binding) -> Option<(Binding, T)>,
    ) -> Result<(), Error> {
        require_running(&self.db)?;
        let unresolved = self.unresolved()?;
        for id in &unresolved {
            if compound::exists(&self.db, id)? {
                return Err(Error::Unresolved);
            }
        }
        for id in unresolved {
            let observation = lookup(&self.binding, &id).ok_or(Error::Unresolved)?;
            self.reconcile(&id, observation)?;
        }
        if !self.unresolved()?.is_empty() {
            return Err(Error::Unresolved);
        }
        match snapshot(&self.binding) {
            Some((binding, state)) if binding == self.binding && &state == expected => Ok(()),
            _ => self.mismatch("venue snapshot differs from expected state or is unavailable"),
        }
    }

    pub fn halt_reason(&self) -> Result<Option<String>, Error> {
        current_halt(&self.db)
    }

    pub fn halt(&mut self, reason: &str) -> Result<(), Error> {
        self.halt_event(true, reason)
    }

    pub fn confirm_halt_release(
        &mut self,
        reviewed_halt: &str,
        release_reason: &str,
    ) -> Result<HaltRelease<'_>, Error> {
        validate_text(release_reason)?;
        if self.halt_reason()?.as_deref() != Some(reviewed_halt) {
            return Err(Error::HaltConfirmation);
        }
        Ok(HaltRelease {
            journal: self,
            reason: release_reason.into(),
        })
    }

    fn halt_event(&mut self, active: bool, reason: &str) -> Result<(), Error> {
        validate_text(reason)?;
        self.db.execute(
            "INSERT INTO halt_events (active, reason) VALUES (?1, ?2)",
            params![active, reason],
        )?;
        Ok(())
    }

    fn mismatch(&mut self, reason: &str) -> Result<(), Error> {
        self.halt(reason)?;
        Err(Error::Mismatch)
    }

    fn transition(&mut self, id: &str, next: State) -> Result<(), Error> {
        let tx = self.db.transaction()?;
        require_running(&tx)?;
        let current = current_state(&tx, id)?.ok_or(Error::Missing)?;
        if !current.permits(next) {
            return Err(Error::Transition);
        }
        append(&tx, id, next)?;
        tx.commit()?;
        Ok(())
    }
}

fn insert_intent(db: &Connection, intent: &Intent) -> Result<(), Error> {
    db.execute(
        "INSERT INTO intents VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            intent.client_id,
            intent.instrument,
            intent.side == Side::Buy,
            intent.price.to_canonical_string(),
            intent.quantity.to_canonical_string(),
            intent.reduce_only
        ],
    )?;
    Ok(())
}

fn saved_intent(db: &Connection, id: &str) -> Result<Option<Intent>, Error> {
    let row: Option<(String, bool, String, String, bool)> = db
        .query_row(
            "SELECT instrument, buy, price, quantity, reduce_only FROM intents WHERE client_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    row.map(|(instrument, buy, price, quantity, reduce_only)| {
        Intent::new(
            id,
            &instrument,
            if buy { Side::Buy } else { Side::Sell },
            Dec::parse(&price)?,
            Dec::parse(&quantity)?,
            reduce_only,
        )
    })
    .transpose()
}

fn append(db: &Connection, id: &str, state: State) -> Result<(), Error> {
    db.execute(
        "INSERT INTO events (client_id, state) VALUES (?1, ?2)",
        params![id, state.key()],
    )?;
    Ok(())
}

fn current_state(db: &Connection, id: &str) -> Result<Option<State>, Error> {
    let key: Option<String> = db
        .query_row(
            "SELECT state FROM events WHERE client_id = ?1 ORDER BY seq DESC LIMIT 1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    key.as_deref().map(State::from_key).transpose()
}

fn lookup_ids(db: &Connection) -> Result<Vec<String>, Error> {
    let mut query =
        db.prepare("SELECT DISTINCT client_id FROM unresolved_orders ORDER BY client_id")?;
    Ok(query
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

fn bind_log(db: &Connection, binding: &Binding, log: &IntentLog) -> Result<(), Error> {
    if log.binding() != binding {
        return Err(Error::Binding);
    }
    let saved: Option<Vec<u8>> = db
        .query_row("SELECT log_id FROM intent_log", [], |r| r.get(0))
        .optional()?;
    match saved {
        Some(saved) if saved != log.id() => Err(Error::Binding),
        Some(_) => Ok(()),
        None => {
            db.execute("INSERT INTO intent_log VALUES (1, ?1)", [log.id()])?;
            Ok(())
        }
    }
}

fn refuse_bound_log(db: &Connection) -> Result<(), Error> {
    if db.query_row("SELECT EXISTS(SELECT 1 FROM intent_log)", [], |r| r.get(0))? {
        return Err(Error::LogBound);
    }
    Ok(())
}

struct UnresolvedRules {
    scan: &'static str,
    schema: &'static str,
}

// keep: append-only; a saved version N index is checked against entry N - 1 before a rebuild.
const UNRESOLVED_RULES: &[UnresolvedRules] = &[UnresolvedRules {
    scan: SCAN_UNRESOLVED_V1,
    schema: include_str!("unresolved.sql"),
}];

const SCAN_UNRESOLVED_V1: &str = "SELECT 'intent', client_id FROM intents AS intent WHERE (
        SELECT state FROM events WHERE client_id = intent.client_id ORDER BY seq DESC LIMIT 1
    ) IN ('pending', 'accepted', 'unknown', 'open')
    UNION SELECT 'position', client FROM position_attempts AS a
    WHERE coalesce((SELECT state FROM position_events WHERE client=a.client
                    ORDER BY sequence DESC LIMIT 1),'pending')
                IN ('pending','accepted','partial','unknown')
       OR EXISTS(SELECT 1 FROM position_events WHERE client=a.client
                 GROUP BY client HAVING count(*)<>max(sequence))";

const UNRESOLVED_SCHEMA: &str = "SELECT group_concat(name || char(0) || sql, char(0)) FROM (
    SELECT name, sql FROM sqlite_schema WHERE name IN ('unresolved_orders',
        'unresolved_intent_event', 'unresolved_position_attempt', 'unresolved_position_event')
    ORDER BY name)";

fn open_unresolved_index(db: &Connection, rules: &[UnresolvedRules]) -> Result<(), Error> {
    let current = rules.last().ok_or(Error::Format)?;
    let current_version = i64::try_from(rules.len()).map_err(|_| Error::Format)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS unresolved_rules (
             id INTEGER PRIMARY KEY CHECK (id = 1),
             version INTEGER NOT NULL CHECK (version > 0)
         ) STRICT;",
    )?;
    let version: Option<i64> = db
        .query_row("SELECT version FROM unresolved_rules", [], |r| r.get(0))
        .optional()?;
    let saved: Option<String> = db.query_row(UNRESOLVED_SCHEMA, [], |r| r.get(0))?;
    let indexed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'unresolved_orders')",
        [],
        |r| r.get(0),
    )?;
    if indexed {
        let scan = usize::try_from(version.unwrap_or(1) - 1)
            .ok()
            .and_then(|index| rules.get(index))
            .ok_or(Error::Format)?
            .scan;
        let differs: bool = db.query_row(
            &format!(
                "SELECT EXISTS(SELECT * FROM ({scan})
                               EXCEPT SELECT kind, client_id FROM unresolved_orders)
                     OR EXISTS(SELECT kind, client_id FROM unresolved_orders
                               EXCEPT SELECT * FROM ({scan}))"
            ),
            [],
            |r| r.get(0),
        )?;
        if differs {
            return Err(Error::UnresolvedIndex);
        }
    }
    db.execute_batch(
        "SAVEPOINT unresolved_schema;
         DROP TRIGGER IF EXISTS unresolved_intent_event;
         DROP TRIGGER IF EXISTS unresolved_position_attempt;
         DROP TRIGGER IF EXISTS unresolved_position_event;
         DROP TABLE IF EXISTS unresolved_orders;",
    )?;
    db.execute_batch(current.schema)?;
    let rebuilt: Option<String> = db.query_row(UNRESOLVED_SCHEMA, [], |r| r.get(0))?;
    if saved == rebuilt && version == Some(current_version) {
        db.execute_batch("ROLLBACK TO unresolved_schema;")?;
    } else {
        db.execute(
            &format!("INSERT INTO unresolved_orders {}", current.scan),
            [],
        )?;
        db.execute(
            "INSERT OR REPLACE INTO unresolved_rules VALUES (1, ?1)",
            [current_version],
        )?;
    }
    db.execute_batch("RELEASE unresolved_schema;")?;
    Ok(())
}

fn require_running(db: &Connection) -> Result<(), Error> {
    if current_halt(db)?.is_some() {
        return Err(Error::Halted);
    }
    Ok(())
}

fn current_halt(db: &Connection) -> Result<Option<String>, Error> {
    Ok(db
        .query_row(
            "SELECT CASE WHEN active THEN reason END FROM halt_events ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}
