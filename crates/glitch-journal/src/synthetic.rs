use std::path::Path;
use std::sync::Arc;

use rusqlite::{Connection, TransactionBehavior, params};

const APPLICATION_ID: i64 = 0x474C5359;

use crate::Binding;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    View,
    Edit,
    Increase,
    Reduce,
    ReleaseHalt,
}

pub struct Permission<'a> {
    pub operator: &'a str,
    pub capability: Capability,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Review {
    pub source: [u8; 32],
    pub plan: [u8; 32],
    pub limits: [u8; 32],
    pub revision: u32,
}

pub struct Config<'a> {
    pub alias: &'a str,
    pub binding: &'a Binding,
    pub review: Review,
    pub permissions: &'a [Permission<'a>],
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Action<'a> {
    pub id: [u8; 32],
    pub alias: &'a str,
    pub binding: &'a Binding,
    pub operator: &'a str,
    pub review: Review,
    pub capability: Capability,
    pub payload: [u8; 32],
}

pub struct Grant<'a> {
    action: Action<'a>,
    issuer: Arc<()>,
    epoch: i64,
    issued_at: u64,
    expires_at: u64,
}

pub struct Preview<'a> {
    pub action: &'a Action<'a>,
    pub observed_at: u64,
    pub expires_at: u64,
}

pub struct RiskApproval<'a> {
    pub action: &'a Action<'a>,
    pub expires_at: u64,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Denied {
    #[error("synthetic execution is disabled")]
    Disabled,
    #[error("synthetic execution scope mismatch")]
    Scope,
    #[error("synthetic authorization or preview is outside its validity window")]
    Expired,
    #[error("current action preview required")]
    Preview,
    #[error("independent risk approval required")]
    Risk,
    #[error("synthetic action already recorded")]
    Duplicate,
    #[error("synthetic execution storage unavailable")]
    Storage,
}

impl From<rusqlite::Error> for Denied {
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage
    }
}

pub struct Control<'a> {
    db: Connection,
    config: &'a Config<'a>,
    identity: Arc<()>,
    enabled_epoch: Option<i64>,
}

impl<'a> Control<'a> {
    pub fn open(path: &Path, config: &'a Config<'a>) -> Result<Self, Denied> {
        if config.binding.network() != "synthetic" || crate::validate_text(config.alias).is_err() {
            return Err(Denied::Scope);
        }
        let permissions = permission_policy(config.permissions)?;
        let mut db = Connection::open(path)?;
        db.pragma_update(None, "synchronous", "FULL")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let application: i64 = tx.pragma_query_value(None, "application_id", |row| row.get(0))?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match (application, version) {
            (0, 0) => {
                let objects: i64 =
                    tx.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
                if objects != 0 {
                    return Err(Denied::Storage);
                }
                tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            }
            (APPLICATION_ID, 1) => {
                tx.execute(
                    "ALTER TABLE synthetic_control ADD COLUMN permissions TEXT",
                    [],
                )?;
            }
            (APPLICATION_ID, 2) => {}
            _ => return Err(Denied::Storage),
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS synthetic_control (
                id INTEGER PRIMARY KEY CHECK(id = 1),
                alias TEXT NOT NULL,
                market TEXT NOT NULL,
                account TEXT NOT NULL,
                epoch INTEGER NOT NULL CHECK(epoch >= 0),
                revision INTEGER NOT NULL CHECK(revision >= 0),
                source BLOB NOT NULL CHECK(length(source) = 32),
                plan BLOB NOT NULL CHECK(length(plan) = 32),
                limits BLOB NOT NULL CHECK(length(limits) = 32),
                permissions TEXT
            ) STRICT;
            CREATE TABLE IF NOT EXISTS synthetic_actions (
                id BLOB PRIMARY KEY CHECK(length(id) = 32)
            ) STRICT;",
        )?;
        tx.execute(
            "INSERT INTO synthetic_control VALUES (1, ?1, ?2, ?3, 0, ?4, ?5, ?6, ?7, ?8) ON CONFLICT DO NOTHING",
            params![
                config.alias,
                config.binding.market_key(),
                config.binding.account(),
                config.review.revision,
                config.review.source.as_slice(),
                config.review.plan.as_slice(),
                config.review.limits.as_slice(),
                permissions,
            ],
        )?;
        let matches: bool = tx.query_row(
            "SELECT alias = ?1 AND market = ?2 AND account = ?3 FROM synthetic_control WHERE id = 1",
            params![config.alias, config.binding.market_key(), config.binding.account()],
            |row| row.get(0),
        )?;
        if !matches {
            return Err(Denied::Scope);
        }
        tx.execute(
            "UPDATE synthetic_control
             SET epoch = epoch + 1, revision = ?1, source = ?2, plan = ?3, limits = ?4, permissions = ?5
             WHERE id = 1 AND revision < ?1",
            params![
                config.review.revision,
                config.review.source.as_slice(),
                config.review.plan.as_slice(),
                config.review.limits.as_slice(),
                permissions,
            ],
        )?;
        let policy_matches: bool = tx.query_row(
            "SELECT permissions IS ?1 FROM synthetic_control WHERE id = 1",
            [&permissions],
            |row| row.get(0),
        )?;
        if !policy_matches {
            return Err(Denied::Scope);
        }
        let _ = epoch(&tx, config.review)?;
        tx.pragma_update(None, "user_version", 2)?;
        tx.commit()?;
        Ok(Self {
            db,
            config,
            identity: Arc::new(()),
            enabled_epoch: None,
        })
    }

    pub fn enable(&mut self) -> Result<(), Denied> {
        self.enabled_epoch = Some(epoch(&self.db, self.config.review)?);
        Ok(())
    }

    pub fn disable(&mut self) -> Result<(), Denied> {
        self.enabled_epoch = None;
        self.db.execute(
            "UPDATE synthetic_control SET epoch = epoch + 1 WHERE id = 1",
            [],
        )?;
        Ok(())
    }

    fn permits(&self, operator: &str, alias: &str, capability: Capability) -> bool {
        alias == self.config.alias
            && self.config.permissions.iter().any(|permission| {
                permission.operator == operator && permission.capability == capability
            })
    }

    fn check_scope(&self, action: &Action<'_>) -> Result<(), Denied> {
        if !matches!(action.capability, Capability::Increase | Capability::Reduce)
            || !self.permits(action.operator, action.alias, action.capability)
            || action.binding != self.config.binding
            || action.review != self.config.review
        {
            return Err(Denied::Scope);
        }
        Ok(())
    }

    pub fn authorize(
        &self,
        action: &Action<'a>,
        preview: Option<&Preview<'_>>,
        now: u64,
        session_expires_at: u64,
    ) -> Result<Grant<'a>, Denied> {
        let epoch = require_enabled(&self.db, self.enabled_epoch, self.config.review)?;
        self.check_scope(action)?;
        if now >= session_expires_at {
            return Err(Denied::Expired);
        }
        let preview = preview
            .filter(|preview| {
                preview.action == action && preview.observed_at <= now && now < preview.expires_at
            })
            .ok_or(Denied::Preview)?;
        Ok(Grant {
            action: *action,
            issuer: Arc::clone(&self.identity),
            epoch,
            issued_at: now,
            expires_at: session_expires_at.min(preview.expires_at),
        })
    }

    pub fn record(
        &mut self,
        action: &Action<'a>,
        grant: &Grant<'a>,
        risk: Option<&RiskApproval<'_>>,
        now: u64,
    ) -> Result<(), Denied> {
        self.check_scope(action)?;
        if grant.action != *action || !Arc::ptr_eq(&grant.issuer, &self.identity) {
            return Err(Denied::Scope);
        }
        if now < grant.issued_at || now >= grant.expires_at {
            return Err(Denied::Expired);
        }
        if !risk.is_some_and(|risk| risk.action == action && now < risk.expires_at) {
            return Err(Denied::Risk);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if require_enabled(&tx, self.enabled_epoch, self.config.review)? != grant.epoch {
            return Err(Denied::Scope);
        }
        if tx.execute(
            "INSERT INTO synthetic_actions VALUES (?1) ON CONFLICT DO NOTHING",
            [action.id.as_slice()],
        )? == 0
        {
            return Err(Denied::Duplicate);
        }
        tx.commit()?;
        Ok(())
    }

    pub fn recorded(&self, operator: &str, alias: &str, id: [u8; 32]) -> Result<bool, Denied> {
        if !self.permits(operator, alias, Capability::View) {
            return Err(Denied::Scope);
        }
        self.db
            .query_row(
                "SELECT CASE WHEN revision = ?1 THEN
                 EXISTS(SELECT 1 FROM synthetic_actions WHERE id = ?2) END
             FROM synthetic_control WHERE id = 1",
                params![self.config.review.revision, id.as_slice()],
                |row| row.get::<_, Option<bool>>(0),
            )?
            .ok_or(Denied::Scope)
    }
}

fn permission_policy(permissions: &[Permission<'_>]) -> Result<String, Denied> {
    let mut entries = Vec::with_capacity(permissions.len());
    for permission in permissions {
        crate::validate_text(permission.operator).map_err(|_| Denied::Scope)?;
        let capability = match permission.capability {
            Capability::View => "view",
            Capability::Edit => "edit",
            Capability::Increase => "increase",
            Capability::Reduce => "reduce",
            Capability::ReleaseHalt => "release_halt",
        };
        entries.push((permission.operator, capability));
    }
    entries.sort_unstable();
    entries.dedup();

    let mut policy = String::new();
    for (operator, capability) in entries {
        policy.push_str(operator);
        policy.push('\t');
        policy.push_str(capability);
        policy.push('\n');
    }
    Ok(policy)
}

fn epoch(db: &Connection, review: Review) -> Result<i64, Denied> {
    let epoch = db.query_row(
        "SELECT CASE WHEN revision = ?1 AND source = ?2 AND plan = ?3 AND limits = ?4 THEN epoch END
         FROM synthetic_control WHERE id = 1",
        params![review.revision, review.source.as_slice(), review.plan.as_slice(), review.limits.as_slice()],
        |row| row.get::<_, Option<i64>>(0),
    )?;
    epoch.ok_or(Denied::Scope)
}

fn require_enabled(
    db: &Connection,
    enabled_epoch: Option<i64>,
    review: Review,
) -> Result<i64, Denied> {
    let enabled = enabled_epoch.ok_or(Denied::Disabled)?;
    if epoch(db, review)? != enabled {
        return Err(Denied::Disabled);
    }
    Ok(enabled)
}
