use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
};

use glitch_canon::{DecimalString, Strict};
use glitch_engine::group_sizing::{Account, Fx, LegSnapshot, SizedLeg, SizingError, size_group};
use glitch_engine::position_plan::{Action, ExecutionPolicy, GroupAction, PositionPlanV2};
use glitch_num::Dec;
use serde::{Deserialize, Serialize};

use crate::instrument_catalog::{Catalog, Operation};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewRequest {
    schema_version: u32,
    strategy_id: String,
    strategy_version: String,
    plan_hash: String,
    runner_revision: String,
    group_key: String,
    account_aliases: BTreeMap<String, String>,
    group_budget: DecimalString,
    mode: Mode,
    policy: ExecutionPolicy,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Paper,
}

impl PreviewRequest {
    pub fn decode(body: &[u8]) -> Result<Self, PreviewBlocker> {
        if body.len() > 16 * 1024 {
            return Err(PreviewBlocker::InvalidRequest);
        }
        let request: Self = Strict::decode(body).map_err(|_| PreviewBlocker::InvalidRequest)?;
        if request.schema_version != 1 {
            return Err(PreviewBlocker::InvalidRequest);
        }
        Ok(request)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewBlocker {
    InvalidRequest,
    UnknownPreview,
    Unavailable,
    Conflict,
    Expired,
    UnsupportedCapability,
    UnsupportedAccount,
    StaleData,
    InsufficientBalance,
    OpenOrders,
    BelowMinimum,
    MissingFx,
    InvalidSnapshot,
}

impl From<SizingError> for PreviewBlocker {
    fn from(error: SizingError) -> Self {
        match error {
            SizingError::InvalidBudget => Self::InvalidRequest,
            SizingError::StaleData { .. } => Self::StaleData,
            SizingError::InsufficientBalance { .. } => Self::InsufficientBalance,
            SizingError::UnsupportedAccount { .. } => Self::UnsupportedAccount,
            SizingError::OpenOrders { .. } => Self::OpenOrders,
            SizingError::BelowMinimum { .. } => Self::BelowMinimum,
            SizingError::MissingFx { .. } => Self::MissingFx,
            _ => Self::InvalidSnapshot,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PreviewResponse {
    schema_version: u32,
    preview_ref: String,
    catalog_revision: String,
    snapshot_ms: u64,
    expires_ms: u64,
    mode: Mode,
    policy: ExecutionPolicy,
    valuation_currency: String,
    legs: Vec<PreviewLeg>,
}

#[derive(Clone, Debug, Serialize)]
struct PreviewLeg {
    leg_key: String,
    allocation: String,
    quantity_delta: String,
    unit_notional: String,
    cash: String,
    estimated_margin: String,
    fee_buffer: String,
    funding_buffer: String,
    idle: String,
}

impl From<SizedLeg> for PreviewLeg {
    fn from(leg: SizedLeg) -> Self {
        Self {
            leg_key: leg.leg_key,
            allocation: leg.allocation.to_canonical_string(),
            quantity_delta: leg.delta.to_canonical_string(),
            unit_notional: leg.unit_notional.to_canonical_string(),
            cash: leg.cash.to_canonical_string(),
            estimated_margin: leg.margin.to_canonical_string(),
            fee_buffer: leg.fee_buffer.to_canonical_string(),
            funding_buffer: leg.funding_buffer.to_canonical_string(),
            idle: leg.idle.to_canonical_string(),
        }
    }
}

// keep: The review record stays server-side because it binds canonical custody account IDs.
pub struct ReviewedPreview {
    request: PreviewRequest,
    response: PreviewResponse,
    custody_by_leg: BTreeMap<String, String>,
    max_budget: Dec,
    max_age_ms: u64,
}

impl ReviewedPreview {
    pub fn response(&self) -> &PreviewResponse {
        &self.response
    }
}

pub struct PreviewRegistry {
    capacity: NonZeroUsize,
    entries: Mutex<BTreeMap<String, PreviewEntry>>,
}

struct PreviewEntry {
    operator: String,
    reviewed: Arc<ReviewedPreview>,
}

impl PreviewRegistry {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    // keep: Only the authenticated server caller supplies the operator and a fresh opaque reference.
    pub fn issue(
        &self,
        context: &PreviewContext<'_>,
        operator: &str,
        request: PreviewRequest,
        preview_ref: String,
    ) -> Result<PreviewResponse, PreviewBlocker> {
        if operator.trim().is_empty() {
            return Err(PreviewBlocker::InvalidRequest);
        }
        let reviewed = context.preview(request, preview_ref)?;
        let response = reviewed.response().clone();
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| PreviewBlocker::Unavailable)?;
        if entries.contains_key(&response.preview_ref) {
            return Err(PreviewBlocker::Conflict);
        }
        if entries.len() == self.capacity.get() {
            entries.retain(|_, entry| entry.reviewed.response.expires_ms > context.now_ms);
            if entries.len() == self.capacity.get() {
                return Err(PreviewBlocker::Unavailable);
            }
        }
        entries.insert(
            response.preview_ref.clone(),
            PreviewEntry {
                operator: operator.into(),
                reviewed: Arc::new(reviewed),
            },
        );
        Ok(response)
    }

    pub fn check_start(
        &self,
        context: &PreviewContext<'_>,
        operator: &str,
        preview_ref: &str,
    ) -> Result<Vec<SizedLeg>, PreviewBlocker> {
        let reviewed = self
            .entries
            .lock()
            .map_err(|_| PreviewBlocker::Unavailable)?
            .get(preview_ref)
            .filter(|entry| entry.operator == operator)
            .map(|entry| Arc::clone(&entry.reviewed))
            .ok_or(PreviewBlocker::UnknownPreview)?;
        context.check_start(&reviewed)
    }
}

// keep: Only the server supplies saved revisions, limits, authorized aliases and current snapshots.
pub struct PreviewContext<'a> {
    pub strategy_id: &'a str,
    pub strategy_version: &'a str,
    pub runner_revision: &'a str,
    pub plan: &'a PositionPlanV2,
    pub catalog: &'a Catalog,
    pub max_budget: Dec,
    pub aliases: &'a BTreeMap<String, String>,
    pub snapshots: &'a BTreeMap<String, LegSnapshot>,
    pub accounts: &'a BTreeMap<String, Account>,
    pub fx: &'a BTreeMap<String, Fx>,
    pub now_ms: u64,
    pub max_age_ms: u64,
    pub ttl_ms: u64,
}

impl PreviewContext<'_> {
    pub fn preview(
        &self,
        request: PreviewRequest,
        preview_ref: String,
    ) -> Result<ReviewedPreview, PreviewBlocker> {
        let expires_ms = self
            .now_ms
            .checked_add(self.ttl_ms)
            .filter(|expires| *expires > self.now_ms)
            .ok_or(PreviewBlocker::InvalidRequest)?;
        if preview_ref.is_empty() {
            return Err(PreviewBlocker::InvalidRequest);
        }
        let (custody_by_leg, valuation_currency, legs) = self.size(&request)?;
        let response = PreviewResponse {
            schema_version: 1,
            preview_ref,
            catalog_revision: self.catalog.revision().into(),
            snapshot_ms: self.now_ms,
            expires_ms,
            mode: request.mode,
            policy: request.policy,
            valuation_currency: valuation_currency.into(),
            legs: legs.into_iter().map(PreviewLeg::from).collect(),
        };
        Ok(ReviewedPreview {
            request,
            response,
            custody_by_leg,
            max_budget: self.max_budget,
            max_age_ms: self.max_age_ms,
        })
    }

    pub fn check_start(&self, reviewed: &ReviewedPreview) -> Result<Vec<SizedLeg>, PreviewBlocker> {
        if self.now_ms >= reviewed.response.expires_ms {
            return Err(PreviewBlocker::Expired);
        }
        if self.now_ms < reviewed.response.snapshot_ms {
            return Err(PreviewBlocker::StaleData);
        }
        if self.catalog.revision() != reviewed.response.catalog_revision
            || !self.max_budget.compare(&reviewed.max_budget).is_eq()
            || self.max_age_ms != reviewed.max_age_ms
        {
            return Err(PreviewBlocker::Conflict);
        }
        let (custody, _, legs) = self.size(&reviewed.request)?;
        if custody != reviewed.custody_by_leg {
            return Err(PreviewBlocker::Conflict);
        }
        Ok(legs)
    }

    fn size<'a>(&'a self, request: &PreviewRequest) -> Result<CheckedSizing<'a>, PreviewBlocker> {
        let canonical = self
            .plan
            .to_canonical_json()
            .map_err(|_| PreviewBlocker::InvalidSnapshot)?;
        if request.strategy_id != self.strategy_id
            || request.strategy_version != self.strategy_version
            || request.plan_hash != glitch_canon::sha256_hex(canonical.as_bytes())
            || request.runner_revision != self.runner_revision
        {
            return Err(PreviewBlocker::Conflict);
        }
        let budget = Dec::parse(request.group_budget.as_str())
            .map_err(|_| PreviewBlocker::InvalidRequest)?;
        if budget.compare(&self.max_budget).is_gt() {
            return Err(PreviewBlocker::InvalidRequest);
        }
        let group = self
            .plan
            .groups()
            .iter()
            .find(|group| {
                group.key == request.group_key && group.execution_policy == request.policy
            })
            .filter(|group| group.legs.len() == request.account_aliases.len())
            .ok_or(PreviewBlocker::InvalidRequest)?;
        for subscription in self.plan.subscriptions() {
            self.catalog
                .revalidate_binding(
                    self.catalog.revision(),
                    &subscription.instrument,
                    subscription.stream.into(),
                )
                .map_err(|_| PreviewBlocker::UnsupportedCapability)?;
        }
        let custody_by_leg = group
            .legs
            .iter()
            .map(|leg| {
                self.catalog
                    .revalidate_binding(
                        self.catalog.revision(),
                        &leg.instrument,
                        Operation::PaperModeling,
                    )
                    .map_err(|_| PreviewBlocker::UnsupportedCapability)?;
                let alias = request
                    .account_aliases
                    .get(&leg.key)
                    .ok_or(PreviewBlocker::InvalidRequest)?;
                let account = self
                    .aliases
                    .get(alias)
                    .ok_or(PreviewBlocker::UnsupportedAccount)?;
                let snapshot = self
                    .snapshots
                    .get(&leg.key)
                    .ok_or(PreviewBlocker::InvalidSnapshot)?;
                if &snapshot.account != account {
                    return Err(PreviewBlocker::UnsupportedAccount);
                }
                Ok((leg.key.clone(), account.clone()))
            })
            .collect::<Result<_, _>>()?;
        let action = serde_json::to_vec(&GroupAction {
            group_key: group.key.clone(),
            action: Action::Open {},
        })
        .map_err(|_| PreviewBlocker::InvalidRequest)?;
        let legs = size_group(
            self.plan,
            &action,
            budget,
            self.snapshots,
            self.accounts,
            self.fx,
            self.now_ms.saturating_sub(self.max_age_ms)..=self.now_ms,
        )?;
        Ok((
            custody_by_leg,
            &group.sizing_policy.valuation_currency,
            legs,
        ))
    }
}

type CheckedSizing<'a> = (BTreeMap<String, String>, &'a str, Vec<SizedLeg>);
