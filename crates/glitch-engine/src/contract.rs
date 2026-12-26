use std::collections::BTreeMap;

use glitch_canon::{Jcs, Strict};
use glitch_num::{Dec, NumError};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const CANDLE_PERP_V1: &str = "candle_perp_v1";
pub const CANDLE_PERP_LEVERAGED_V1: &str = "candle_perp_leveraged_v1";
pub const BINARY_BOOK_V1: &str = "binary_book_v1";
pub const TICK_REPLAY_V1: &str = "tick_replay_v1";

pub(crate) const MAX_JSON_INTEGER: u64 = (1 << 53) - 1;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FundingPolicy {
    CreditAndDebit,
    DiscardReceipts,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalPolicy {
    LastCoveredOpenAfterBoundaryFundingNoNewEntry,
    LeaveOpenCensored,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CostModel {
    #[serde(with = "decimal::optional")]
    pub fee_bps_taker: Option<Dec>,
    #[serde(with = "decimal")]
    pub slippage_bps: Dec,
    pub funding_policy: FundingPolicy,
    pub taker_delay_ms: u64,
    #[serde(deserialize_with = "present")]
    pub regime_tag: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineSpec {
    pub engine: String,
    pub costs: CostModel,
    pub terminal_policy: TerminalPolicy,
    #[serde(with = "decimal")]
    pub reconciliation_tolerance: Dec,
    #[serde(deserialize_with = "present")]
    pub seed: Option<u64>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventTime {
    pub source_ms: u64,
    pub received_ms: u64,
    pub decision_ms: u64,
    pub effective_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Liquidity {
    Maker,
    Taker,
    Settlement,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FillSource {
    CandleOpen,
    Liquidation,
    LimitExit,
    BookWalk,
    QueueTrade,
    Settlement,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub time: EventTime,
    pub instrument: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderIntent {
    pub time: EventTime,
    pub instrument: String,
    pub side: Side,
    #[serde(with = "decimal")]
    pub quantity: Dec,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fill {
    pub time: EventTime,
    pub instrument: String,
    pub side: Side,
    #[serde(with = "decimal")]
    pub price: Dec,
    #[serde(with = "decimal")]
    pub quantity: Dec,
    #[serde(with = "decimal")]
    pub fee: Dec,
    #[serde(with = "decimal")]
    pub pnl: Dec,
    pub liquidity: Liquidity,
    pub source: FillSource,
    #[serde(deserialize_with = "present")]
    pub depth_id: Option<String>,
    #[serde(deserialize_with = "present")]
    pub regime_tag: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingEvent {
    pub time: EventTime,
    pub instrument: String,
    #[serde(with = "decimal")]
    pub paid: Dec,
    #[serde(deserialize_with = "present")]
    pub regime_tag: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settlement {
    #[serde(deserialize_with = "present")]
    pub regime_tag: Option<String>,
    pub time: EventTime,
    pub instrument: String,
    #[serde(with = "decimal")]
    pub quantity: Dec,
    #[serde(with = "decimal")]
    pub pnl: Dec,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gap {
    pub time: EventTime,
    pub instrument: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remainder {
    pub time: EventTime,
    pub instrument: String,
    pub side: Side,
    #[serde(with = "decimal")]
    pub quantity: Dec,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rejection {
    pub time: EventTime,
    pub instrument: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "event",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Event {
    Decision(Decision),
    OrderIntent(OrderIntent),
    Fill(Fill),
    Funding(FundingEvent),
    Settlement(Settlement),
    Gap(Gap),
    Remainder(Remainder),
    Rejection(Rejection),
}

impl Event {
    pub fn time(&self) -> EventTime {
        match self {
            Self::Decision(event) => event.time,
            Self::OrderIntent(event) => event.time,
            Self::Fill(event) => event.time,
            Self::Funding(event) => event.time,
            Self::Settlement(event) => event.time,
            Self::Gap(event) => event.time,
            Self::Remainder(event) => event.time,
            Self::Rejection(event) => event.time,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EquityPoint {
    pub effective_ms: u64,
    #[serde(with = "decimal")]
    pub equity: Dec,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CensoredPosition {
    pub instrument: String,
    #[serde(with = "decimal")]
    pub quantity: Dec,
    #[serde(with = "decimal")]
    pub unrealized_pnl: Dec,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunLedger {
    pub equity: Vec<EquityPoint>,
    pub events: Vec<Event>,
    pub censored_positions: Vec<CensoredPosition>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reconciliation {
    #[serde(with = "decimal")]
    pub tolerance: Dec,
    #[serde(with = "decimal")]
    pub equity_change: Dec,
    #[serde(with = "decimal")]
    pub ledger_change: Dec,
}

#[derive(Clone, Debug, Serialize)]
pub struct EngineResult {
    spec: EngineSpec,
    ledger: RunLedger,
    reconciliation: Reconciliation,
}

impl EngineResult {
    pub fn spec(&self) -> &EngineSpec {
        &self.spec
    }

    pub fn ledger(&self) -> &RunLedger {
        &self.ledger
    }

    pub fn reconciliation(&self) -> &Reconciliation {
        &self.reconciliation
    }

    pub fn to_canonical_json(&self) -> Result<Vec<u8>, EngineError> {
        let wire = serde_json::to_vec(self)?;
        Ok(Jcs::encode(&Strict::value(&wire)?)?.into_bytes())
    }

    pub fn from_json(json: &[u8]) -> Result<Self, EngineError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Report {
            spec: EngineSpec,
            ledger: RunLedger,
            reconciliation: Reconciliation,
        }

        let report: Report = Strict::decode(json)?;
        let reconciliation = validate(&report.spec, &report.ledger)?;
        if serde_json::to_vec(&reconciliation)? != serde_json::to_vec(&report.reconciliation)? {
            return Err(EngineError::Invalid(
                "reconciliation evidence differs from ledger",
            ));
        }
        Ok(Self {
            spec: report.spec,
            ledger: report.ledger,
            reconciliation,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Depth {
    pub regime_tag: Option<String>,
    pub source_ms: u64,
    pub received_ms: u64,
    pub available_ms: u64,
    pub valid_through_ms: u64,
    pub instrument: String,
    pub side: Side,
    pub price: Dec,
    pub quantity: Dec,
}

pub trait PitFeed {
    fn depth(&self, id: &str) -> Option<Depth>;

    fn next_open_ms(&self, instrument: &str, decision_ms: u64) -> Option<u64>;
}

pub trait Engine {
    type Feed: PitFeed;
    type Pipeline;

    fn engine_id(&self) -> &'static str;

    fn min_fill_delay_ms(&self, _pipeline: &Self::Pipeline) -> Option<u64> {
        None
    }

    fn evaluate(
        &self,
        spec: &EngineSpec,
        feed: &Self::Feed,
        pipeline: &Self::Pipeline,
    ) -> Result<RunLedger, EngineError>;
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("run rejected: {0}")]
    Rejected(String),
    #[error("decimal arithmetic: {0}")]
    Decimal(#[from] NumError),
    #[error("invalid engine JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid canonical engine JSON: {0}")]
    Canonical(#[from] glitch_canon::EncodeError),
}

pub fn run<E: Engine>(
    engine: &E,
    spec: &EngineSpec,
    feed: &E::Feed,
    pipeline: &E::Pipeline,
) -> Result<EngineResult, EngineError> {
    validate_spec(spec)?;
    if spec.engine != engine.engine_id() {
        return Err(EngineError::Invalid("engine does not match spec"));
    }
    let ledger = engine.evaluate(spec, feed, pipeline)?;
    let reconciliation = validate(spec, &ledger)?;
    validate_depth(spec, &ledger, feed)?;
    if let Some(min_delay) = engine.min_fill_delay_ms(pipeline) {
        validate_min_delay(&ledger, min_delay)?;
    }
    Ok(EngineResult {
        spec: spec.clone(),
        ledger,
        reconciliation,
    })
}

pub fn check_conformance<E: Engine>(
    engine: &E,
    spec: &EngineSpec,
    inputs: impl Fn() -> (E::Feed, E::Pipeline),
) -> Result<EngineResult, EngineError> {
    let (feed, pipeline) = inputs();
    let first = run(engine, spec, &feed, &pipeline)?;
    let (feed, pipeline) = inputs();
    let second = run(engine, spec, &feed, &pipeline)?;
    if first.to_canonical_json()? != second.to_canonical_json()? {
        return Err(EngineError::Invalid("engine determinism violated"));
    }
    Ok(first)
}

fn validate_spec(spec: &EngineSpec) -> Result<(), EngineError> {
    let zero = Dec::parse("0")?;
    let costs = &spec.costs;
    if !matches!(
        spec.engine.as_str(),
        CANDLE_PERP_V1 | CANDLE_PERP_LEVERAGED_V1 | BINARY_BOOK_V1 | TICK_REPLAY_V1
    ) || spec.seed.is_some_and(|seed| seed > MAX_JSON_INTEGER)
        || costs.taker_delay_ms > MAX_JSON_INTEGER
        || spec.reconciliation_tolerance.compare(&zero).is_lt()
        || costs.slippage_bps.compare(&zero).is_lt()
        || costs
            .fee_bps_taker
            .is_some_and(|fee| fee.compare(&zero).is_lt())
        || costs
            .regime_tag
            .as_ref()
            .is_some_and(|tag| tag.trim().is_empty())
    {
        return Err(EngineError::Invalid("invalid engine spec"));
    }
    match spec.engine.as_str() {
        CANDLE_PERP_V1 | CANDLE_PERP_LEVERAGED_V1
            if costs.fee_bps_taker.is_none()
                || costs.taker_delay_ms != 0
                || !matches!(
                    spec.terminal_policy,
                    TerminalPolicy::LastCoveredOpenAfterBoundaryFundingNoNewEntry
                ) =>
        {
            Err(EngineError::Invalid(
                "invalid candle engine costs or terminal policy",
            ))
        }
        BINARY_BOOK_V1 if costs.fee_bps_taker.is_some() || costs.taker_delay_ms != 50 => {
            Err(EngineError::Invalid("invalid binary engine fee or delay"))
        }
        TICK_REPLAY_V1
            if spec.seed.is_none()
                || costs.fee_bps_taker.is_none()
                || !costs.slippage_bps.compare(&zero).is_eq()
                || !matches!(spec.terminal_policy, TerminalPolicy::LeaveOpenCensored) =>
        {
            Err(EngineError::Invalid(
                "tick replay requires a seed, taker fee, book-walk slippage and censored terminal policy",
            ))
        }
        _ => Ok(()),
    }
}

fn validate(spec: &EngineSpec, ledger: &RunLedger) -> Result<Reconciliation, EngineError> {
    validate_spec(spec)?;
    let (Some(first), Some(last)) = (ledger.equity.first(), ledger.equity.last()) else {
        return Err(EngineError::Invalid("missing equity baseline"));
    };
    if last.effective_ms > MAX_JSON_INTEGER {
        return Err(EngineError::Invalid(
            "equity timestamp outside JSON integer range",
        ));
    }
    let zero = Dec::parse("0")?;
    if ledger
        .equity
        .iter()
        .any(|point| point.equity.compare(&zero).is_lt())
    {
        return Err(EngineError::Rejected("insolvency".into()));
    }
    if ledger
        .equity
        .iter()
        .zip(ledger.equity.iter().skip(1))
        .any(|(a, b)| a.effective_ms > b.effective_ms)
    {
        return Err(EngineError::Invalid("equity timestamp order"));
    }
    let mut previous = first.effective_ms;
    let mut net = zero;
    for event in &ledger.events {
        let time = event.time();
        if time.source_ms > time.received_ms
            || time.received_ms > time.decision_ms
            || time.decision_ms > time.effective_ms
            || time.effective_ms > last.effective_ms
        {
            return Err(EngineError::Invalid("invalid event timestamp"));
        }
        if time.effective_ms < previous {
            return Err(EngineError::Invalid("invalid event order"));
        }
        previous = time.effective_ms;
        match event {
            Event::Fill(fill) => {
                validate_fill(spec, fill, &zero)?;
                net = net.checked_add(&fill.pnl)?.checked_sub(&fill.fee)?;
            }
            Event::Funding(funding) => {
                if funding.regime_tag != spec.costs.regime_tag {
                    return Err(EngineError::Invalid("mixed funding regime tags"));
                }
                if spec.engine == BINARY_BOOK_V1 {
                    return Err(EngineError::Invalid("binary engine cannot report funding"));
                }
                if matches!(spec.costs.funding_policy, FundingPolicy::DiscardReceipts)
                    && funding.paid.compare(&zero).is_lt()
                {
                    return Err(EngineError::Invalid("funding policy discards receipts"));
                }
                net = net.checked_sub(&funding.paid)?;
            }
            Event::Settlement(settlement) => {
                if settlement.regime_tag != spec.costs.regime_tag {
                    return Err(EngineError::Invalid("mixed settlement regime tags"));
                }
                if spec.engine != BINARY_BOOK_V1 || !settlement.quantity.compare(&zero).is_gt() {
                    return Err(EngineError::Invalid(
                        "invalid settlement engine or quantity",
                    ));
                }
                net = net.checked_add(&settlement.pnl)?;
            }
            Event::Gap(gap)
                if gap.start_ms >= gap.end_ms
                    || gap.end_ms > MAX_JSON_INTEGER
                    || gap.reason.trim().is_empty() =>
            {
                return Err(EngineError::Invalid("invalid unavailable interval"));
            }
            Event::Remainder(remainder)
                if !remainder.quantity.compare(&zero).is_gt()
                    || remainder.reason.trim().is_empty() =>
            {
                return Err(EngineError::Invalid("invalid order remainder"));
            }
            Event::Rejection(rejection) if rejection.reason.trim().is_empty() => {
                return Err(EngineError::Invalid("missing rejection reason"));
            }
            Event::OrderIntent(intent) if !intent.quantity.compare(&zero).is_gt() => {
                return Err(EngineError::Invalid("invalid order quantity"));
            }
            _ => {}
        }
    }
    for position in &ledger.censored_positions {
        if position.quantity.compare(&zero).is_eq() {
            return Err(EngineError::Invalid("zero censored quantity"));
        }
        net = net.checked_add(&position.unrealized_pnl)?;
    }
    let equity_change = last.equity.checked_sub(&first.equity)?;
    if equity_change
        .checked_sub(&net)?
        .compare(&spec.reconciliation_tolerance)
        .is_gt()
        || net
            .checked_sub(&equity_change)?
            .compare(&spec.reconciliation_tolerance)
            .is_gt()
    {
        return Err(EngineError::Invalid("equity reconciliation failed"));
    }
    Ok(Reconciliation {
        tolerance: spec.reconciliation_tolerance,
        equity_change,
        ledger_change: net,
    })
}

fn validate_fill(spec: &EngineSpec, fill: &Fill, zero: &Dec) -> Result<(), EngineError> {
    if fill.regime_tag != spec.costs.regime_tag {
        return Err(EngineError::Invalid("mixed fill regime tags"));
    }
    if !fill.quantity.compare(zero).is_gt()
        || fill.price.compare(zero).is_lt()
        || fill.fee.compare(zero).is_lt()
    {
        return Err(EngineError::Invalid("invalid fill amount"));
    }
    let candle = is_candle(spec);
    match (fill.source, fill.liquidity, &fill.depth_id) {
        (FillSource::BookWalk, Liquidity::Taker, Some(_)) if !candle => {
            let deadline = fill.time.decision_ms.checked_add(spec.costs.taker_delay_ms);
            let delayed = if spec.engine == TICK_REPLAY_V1 {
                deadline.is_some_and(|deadline| fill.time.effective_ms <= deadline)
            } else {
                deadline == Some(fill.time.effective_ms)
            };
            if fill.time.received_ms != fill.time.decision_ms || !delayed {
                return Err(EngineError::Invalid(
                    "book fill timestamp or delay mismatch",
                ));
            }
        }
        (FillSource::CandleOpen, Liquidity::Taker, None) if candle => {}
        (FillSource::Liquidation, Liquidity::Taker, None)
            if spec.engine == CANDLE_PERP_LEVERAGED_V1 => {}
        (FillSource::LimitExit, Liquidity::Taker, None) if candle => {}
        (FillSource::QueueTrade, Liquidity::Maker, Some(_)) if spec.engine == TICK_REPLAY_V1 => {}
        (FillSource::Settlement, Liquidity::Settlement, None)
            if spec.engine == BINARY_BOOK_V1 && fill.pnl.compare(zero).is_eq() => {}
        _ => {
            return Err(EngineError::Invalid(
                "invalid fill source, liquidity or depth reference",
            ));
        }
    }
    Ok(())
}

fn is_candle(spec: &EngineSpec) -> bool {
    matches!(
        spec.engine.as_str(),
        CANDLE_PERP_V1 | CANDLE_PERP_LEVERAGED_V1
    )
}

fn validate_min_delay(ledger: &RunLedger, min_delay: u64) -> Result<(), EngineError> {
    for event in &ledger.events {
        if let Event::Fill(fill) = event
            && fill
                .time
                .decision_ms
                .checked_add(min_delay)
                .is_none_or(|earliest| fill.time.effective_ms < earliest)
        {
            return Err(EngineError::Invalid("fill precedes the minimum latency"));
        }
    }
    Ok(())
}

fn validate_depth(
    spec: &EngineSpec,
    ledger: &RunLedger,
    feed: &impl PitFeed,
) -> Result<(), EngineError> {
    let mut consumed = BTreeMap::<&str, Dec>::new();
    let zero = Dec::parse("0")?;
    for event in &ledger.events {
        let Event::Fill(fill) = event else { continue };
        if fill.source == FillSource::CandleOpen
            && (fill.time.source_ms != fill.time.decision_ms
                || feed.next_open_ms(&fill.instrument, fill.time.decision_ms)
                    != Some(fill.time.effective_ms))
        {
            return Err(EngineError::Invalid(
                "candle fill is outside the covered next open",
            ));
        }
        let inside_bar = match fill.source {
            FillSource::Liquidation => Some("liquidation fill is outside a covered bar"),
            FillSource::LimitExit => Some("limit-exit fill is outside a covered bar"),
            _ => None,
        };
        if let Some(message) = inside_bar
            && (fill.time.source_ms != fill.time.effective_ms
                || fill
                    .time
                    .effective_ms
                    .checked_sub(1)
                    .and_then(|before| feed.next_open_ms(&fill.instrument, before))
                    != Some(fill.time.effective_ms))
        {
            return Err(EngineError::Invalid(message));
        }
        let Some(id) = fill.depth_id.as_deref() else {
            continue;
        };
        let depth = feed
            .depth(id)
            .ok_or(EngineError::Invalid("missing fill depth"))?;
        if depth.regime_tag != spec.costs.regime_tag {
            return Err(EngineError::Invalid("mixed depth regime tags"));
        }
        let at = fill.time.effective_ms;
        if depth.instrument != fill.instrument
            || depth.side != fill.side
            || depth.price.compare(&fill.price).is_ne()
            || depth.source_ms > depth.received_ms
            || depth.received_ms > depth.available_ms
            || depth.available_ms > at
            || at > depth.valid_through_ms
        {
            return Err(EngineError::Invalid(
                "fill depth unavailable at effective timestamp",
            ));
        }
        let total = consumed.entry(id).or_insert(zero);
        *total = total.checked_add(&fill.quantity)?;
        if total.compare(&depth.quantity).is_gt() {
            return Err(EngineError::Invalid("fill exceeds available depth"));
        }
    }
    Ok(())
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(decoder: D) -> Result<T, D::Error> {
    T::deserialize(decoder)
}

mod decimal {
    use super::*;
    use glitch_canon::DecimalString;

    pub fn serialize<S: Serializer>(value: &Dec, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_canonical_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(decoder: D) -> Result<Dec, D::Error> {
        let wire = DecimalString::deserialize(decoder)?;
        parse(wire)
    }

    fn parse<E: serde::de::Error>(wire: DecimalString) -> Result<Dec, E> {
        let value = Dec::parse(wire.as_str()).map_err(E::custom)?;
        if value.to_canonical_string() != wire.as_str() {
            return Err(E::custom("expected canonical decimal spelling"));
        }
        Ok(value)
    }

    pub mod optional {
        use super::*;

        pub fn serialize<S: Serializer>(
            value: &Option<Dec>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            value
                .as_ref()
                .map(Dec::to_canonical_string)
                .serialize(serializer)
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(decoder: D) -> Result<Option<Dec>, D::Error> {
            Option::<DecimalString>::deserialize(decoder)?
                .map(parse)
                .transpose()
        }
    }
}
