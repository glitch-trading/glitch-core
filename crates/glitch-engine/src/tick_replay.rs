use std::collections::{BTreeMap, BTreeSet, VecDeque};

use glitch_canon::sha256_parts;
use glitch_num::Dec;

use crate::contract::{
    CensoredPosition, Depth, Engine, EngineError, EngineSpec, EquityPoint, Event, EventTime, Fill,
    FillSource, Gap, Liquidity, MAX_JSON_INTEGER, OrderIntent, PitFeed, Rejection, Remainder,
    RunLedger, Side, TICK_REPLAY_V1,
};

#[derive(Clone, Debug)]
pub struct Level {
    pub price: Dec,
    pub size: Dec,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub instrument: String,
    pub source_ms: u64,
    pub received_ms: u64,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
}

#[derive(Clone, Debug)]
pub struct Trade {
    pub instrument: String,
    pub source_ms: u64,
    pub received_ms: u64,
    pub aggressor: Side,
    pub price: Dec,
    pub size: Dec,
}

#[derive(Clone, Debug)]
pub enum MarketEvent {
    Snapshot(Snapshot),
    Trade(Trade),
    Gap {
        instrument: String,
        received_ms: u64,
        reason: String,
    },
}

impl MarketEvent {
    fn instrument(&self) -> &str {
        match self {
            Self::Snapshot(snapshot) => &snapshot.instrument,
            Self::Trade(trade) => &trade.instrument,
            Self::Gap { instrument, .. } => instrument,
        }
    }

    fn times(&self) -> (u64, u64) {
        match self {
            Self::Snapshot(snapshot) => (snapshot.source_ms, snapshot.received_ms),
            Self::Trade(trade) => (trade.source_ms, trade.received_ms),
            Self::Gap { received_ms, .. } => (*received_ms, *received_ms),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReplayFeed {
    pub regime_tag: Option<String>,
    pub max_snapshot_interval_ms: u64,
    pub depth_cap: usize,
    pub events: Vec<MarketEvent>,
}

impl PitFeed for ReplayFeed {
    fn depth(&self, id: &str) -> Option<Depth> {
        let (index, rest) = id.split_once(':')?;
        let depth = |snapshot_side: (u64, u64, &str), side, level: &Level, valid_through_ms| {
            let (source_ms, received_ms, instrument) = snapshot_side;
            Depth {
                regime_tag: self.regime_tag.clone(),
                source_ms,
                received_ms,
                available_ms: received_ms,
                valid_through_ms,
                instrument: instrument.into(),
                side,
                price: level.price,
                quantity: level.size,
            }
        };
        match (self.events.get(index.parse::<usize>().ok()?)?, rest) {
            (MarketEvent::Trade(trade), "trade") => Some(depth(
                (trade.source_ms, trade.received_ms, &trade.instrument),
                opposite(trade.aggressor),
                &Level {
                    price: trade.price,
                    size: trade.size,
                },
                trade.received_ms,
            )),
            (MarketEvent::Snapshot(snapshot), rest) => {
                let (book, level) = rest.split_once(':')?;
                let (levels, side) = match book {
                    "ask" => (&snapshot.asks, Side::Buy),
                    "bid" => (&snapshot.bids, Side::Sell),
                    _ => return None,
                };
                Some(depth(
                    (
                        snapshot.source_ms,
                        snapshot.received_ms,
                        &snapshot.instrument,
                    ),
                    side,
                    levels.get(level.parse::<usize>().ok()?)?,
                    snapshot
                        .received_ms
                        .checked_add(self.max_snapshot_interval_ms.checked_sub(1)?)?,
                ))
            }
            _ => None,
        }
    }

    fn next_open_ms(&self, _: &str, _: u64) -> Option<u64> {
        None
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Latency {
    pub min_ms: u64,
    pub max_ms: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct LatencyModel {
    pub submit: Latency,
    pub cancel: Latency,
}

#[derive(Clone, Copy, Debug)]
pub enum OrderKind {
    Taker,
    Maker { cancel_ms: Option<u64> },
}

#[derive(Clone, Debug)]
pub struct OrderRequest {
    pub id: String,
    pub instrument: String,
    pub decision_ms: u64,
    pub side: Side,
    pub limit: Dec,
    pub quantity: Dec,
    pub kind: OrderKind,
}

#[derive(Clone, Debug)]
pub struct Pipeline {
    pub start_ms: u64,
    pub end_ms: u64,
    pub initial_equity: Dec,
    pub maker_fee_bps: Dec,
    pub latency: LatencyModel,
    pub orders: Vec<OrderRequest>,
}

pub struct TickReplay;

impl Engine for TickReplay {
    type Feed = ReplayFeed;
    type Pipeline = Pipeline;

    fn engine_id(&self) -> &'static str {
        TICK_REPLAY_V1
    }

    fn min_fill_delay_ms(&self, pipeline: &Pipeline) -> Option<u64> {
        Some(pipeline.latency.submit.min_ms)
    }

    fn evaluate(
        &self,
        spec: &EngineSpec,
        feed: &ReplayFeed,
        pipeline: &Pipeline,
    ) -> Result<RunLedger, EngineError> {
        let seed = check(spec, feed, pipeline)?;
        let zero = Dec::parse("0")?;
        let mut replay = Replay {
            spec,
            feed,
            pipeline,
            zero,
            instruments: feed
                .events
                .iter()
                .map(MarketEvent::instrument)
                .chain(
                    pipeline
                        .orders
                        .iter()
                        .map(|order| order.instrument.as_str()),
                )
                .map(|instrument| {
                    let state = Instrument {
                        book: None,
                        invalid: Some((pipeline.start_ms, NO_SNAPSHOT.into())),
                    };
                    (instrument, state)
                })
                .collect(),
            arrivals: Vec::with_capacity(pipeline.orders.len()),
            resting: Vec::new(),
            lots: BTreeMap::new(),
            cash: zero,
            events: Vec::new(),
        };
        let mut actions = Vec::new();
        for (index, order) in pipeline.orders.iter().enumerate() {
            let arrival = add(
                order.decision_ms,
                draw(seed, &order.id, b"submit", pipeline.latency.submit)?,
            )?;
            replay.arrivals.push(arrival);
            actions.push((arrival, Action::Submit, index));
            if let OrderKind::Maker {
                cancel_ms: Some(cancel_ms),
            } = order.kind
            {
                let cancel = add(
                    cancel_ms,
                    draw(seed, &order.id, b"cancel", pipeline.latency.cancel)?,
                )?;
                actions.push((cancel.max(arrival), Action::Cancel, index));
            }
        }
        actions.sort_unstable();
        let mut next = 0;
        for &(time, action, order) in actions
            .iter()
            .take_while(|(time, ..)| *time <= pipeline.end_ms)
        {
            while let Some(event) = feed
                .events
                .get(next)
                .filter(|event| event.times().1 <= time)
            {
                replay.observe(next, event)?;
                next += 1;
            }
            match action {
                Action::Submit => replay.submit(order, time)?,
                Action::Cancel => replay.cancel(order, time)?,
            }
        }
        for (index, event) in feed.events.iter().enumerate().skip(next) {
            replay.observe(index, event)?;
        }
        replay.finish()
    }
}

fn check(spec: &EngineSpec, feed: &ReplayFeed, pipeline: &Pipeline) -> Result<u64, EngineError> {
    let zero = Dec::parse("0")?;
    let positive = |value: &Dec| value.compare(&zero).is_gt();
    let LatencyModel { submit, cancel } = pipeline.latency;
    let seed = spec
        .seed
        .ok_or(EngineError::Invalid("tick replay requires a seed"))?;
    if submit.min_ms > submit.max_ms
        || cancel.min_ms > cancel.max_ms
        || cancel.max_ms > MAX_JSON_INTEGER
        || submit.max_ms != spec.costs.taker_delay_ms
    {
        return Err(EngineError::Invalid(
            "latency bounds must be ordered and submit.max_ms must equal taker_delay_ms",
        ));
    }
    if pipeline.start_ms >= pipeline.end_ms
        || pipeline.end_ms > MAX_JSON_INTEGER
        || pipeline.initial_equity.compare(&zero).is_lt()
        || pipeline.maker_fee_bps.compare(&zero).is_lt()
        || feed.depth_cap == 0
        || feed.max_snapshot_interval_ms == 0
        || feed.regime_tag != spec.costs.regime_tag
    {
        return Err(EngineError::Invalid(
            "invalid tick replay window, fees or feed",
        ));
    }
    let window = pipeline.start_ms..pipeline.end_ms;
    let mut previous = pipeline.start_ms;
    for event in &feed.events {
        let (source_ms, received_ms) = event.times();
        if source_ms > received_ms || !window.contains(&received_ms) || received_ms < previous {
            return Err(EngineError::Invalid("tick events out of order or window"));
        }
        previous = received_ms;
        let valid = !event.instrument().trim().is_empty()
            && match event {
                MarketEvent::Snapshot(snapshot) => {
                    let sorted = |levels: &[Level], descending: bool| {
                        levels.len() <= feed.depth_cap
                            && levels
                                .iter()
                                .all(|level| positive(&level.price) && positive(&level.size))
                            && levels.windows(2).all(|pair| match pair {
                                [a, b] => {
                                    a.price.compare(&b.price).is_gt() == descending
                                        && a.price.compare(&b.price).is_ne()
                                }
                                _ => false,
                            })
                    };
                    sorted(&snapshot.bids, true)
                        && sorted(&snapshot.asks, false)
                        && match (snapshot.bids.first(), snapshot.asks.first()) {
                            (Some(bid), Some(ask)) => bid.price.compare(&ask.price).is_lt(),
                            _ => true,
                        }
                }
                MarketEvent::Trade(trade) => positive(&trade.price) && positive(&trade.size),
                MarketEvent::Gap { reason, .. } => !reason.trim().is_empty(),
            };
        if !valid {
            return Err(EngineError::Invalid("malformed tick event"));
        }
    }
    let mut ids = BTreeSet::new();
    let mut previous = pipeline.start_ms;
    for order in &pipeline.orders {
        if order.id.trim().is_empty()
            || !ids.insert(&order.id)
            || order.instrument.trim().is_empty()
            || order.decision_ms < previous
            || !window.contains(&order.decision_ms)
            || !positive(&order.limit)
            || !positive(&order.quantity)
            || matches!(order.kind, OrderKind::Maker { cancel_ms: Some(at) }
                if at <= order.decision_ms || at > MAX_JSON_INTEGER)
        {
            return Err(EngineError::Invalid("invalid tick replay order"));
        }
        previous = order.decision_ms;
    }
    Ok(seed)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Action {
    Submit,
    Cancel,
}

struct Instrument {
    book: Option<(usize, Snapshot)>,
    invalid: Option<(u64, String)>,
}

impl Instrument {
    fn unavailable_until(&self, interval: u64, now: u64) -> Vec<(u64, u64, String)> {
        let stale = self
            .book
            .as_ref()
            .map(|(_, snapshot)| snapshot.received_ms.saturating_add(interval))
            .filter(|stale| *stale < now);
        match (stale, &self.invalid) {
            (Some(stale), Some((start, reason))) if stale < *start => {
                vec![(stale, *start, STALE.into()), (*start, now, reason.clone())]
            }
            (_, Some((start, reason))) => vec![(*start, now, reason.clone())],
            (Some(stale), None) => vec![(stale, now, STALE.into())],
            (None, None) => Vec::new(),
        }
    }
}

struct Resting {
    order: usize,
    queue_ahead: Dec,
    remaining: Dec,
    requeue: bool,
    hidden_since: Option<u64>,
}

struct Lot {
    quantity: Dec,
    price: Dec,
}

struct Replay<'a> {
    spec: &'a EngineSpec,
    feed: &'a ReplayFeed,
    pipeline: &'a Pipeline,
    zero: Dec,
    instruments: BTreeMap<&'a str, Instrument>,
    arrivals: Vec<u64>,
    resting: Vec<Resting>,
    lots: BTreeMap<&'a str, VecDeque<Lot>>,
    cash: Dec,
    events: Vec<Event>,
}

const HIDDEN: &str = "depth cap hides resting price";
const STALE: &str = "snapshot interval exceeded";
const NO_SNAPSHOT: &str = "no snapshot received";

impl<'a> Replay<'a> {
    fn order(&self, index: usize) -> Result<&'a OrderRequest, EngineError> {
        self.pipeline
            .orders
            .get(index)
            .ok_or(EngineError::Invalid("unknown order"))
    }

    fn book_at(&self, instrument: &str, at: u64) -> Option<&(usize, Snapshot)> {
        let state = self.instruments.get(instrument)?;
        state.book.as_ref().filter(|(_, snapshot)| {
            state.invalid.is_none()
                && at.saturating_sub(snapshot.received_ms) < self.feed.max_snapshot_interval_ms
        })
    }

    fn hidden(&self, snapshot: &Snapshot, side: Side, limit: &Dec) -> bool {
        let levels = resting_levels(snapshot, side);
        levels.len() >= self.feed.depth_cap
            && levels.last().is_some_and(|last| match side {
                Side::Buy => limit.compare(&last.price).is_lt(),
                Side::Sell => limit.compare(&last.price).is_gt(),
            })
    }

    fn instrument(&mut self, instrument: &str) -> Result<&mut Instrument, EngineError> {
        self.instruments
            .get_mut(instrument)
            .ok_or(EngineError::Invalid("unknown instrument"))
    }

    fn close_unavailable(&mut self, instrument: &str, now: u64) -> Result<bool, EngineError> {
        let interval = self.feed.max_snapshot_interval_ms;
        let gaps = self
            .instrument(instrument)?
            .unavailable_until(interval, now);
        for (start, end, reason) in &gaps {
            self.gap(instrument, *start, *end, reason, now);
        }
        Ok(!gaps.is_empty())
    }

    fn gap(&mut self, instrument: &str, start_ms: u64, end_ms: u64, reason: &str, now: u64) {
        if start_ms < end_ms {
            self.events.push(Event::Gap(Gap {
                time: timed(end_ms, now),
                instrument: instrument.into(),
                start_ms,
                end_ms,
                reason: reason.into(),
            }));
        }
    }

    fn observe(&mut self, index: usize, event: &'a MarketEvent) -> Result<(), EngineError> {
        let instrument = event.instrument();
        match event {
            MarketEvent::Gap {
                received_ms,
                reason,
                ..
            } => {
                let state = self.instrument(instrument)?;
                if state.invalid.is_none() {
                    state.invalid = Some((*received_ms, reason.clone()));
                }
                self.requeue(instrument)?;
            }
            MarketEvent::Snapshot(snapshot) => {
                let now = snapshot.received_ms;
                if self.close_unavailable(instrument, now)? {
                    self.requeue(instrument)?;
                }
                let state = self.instrument(instrument)?;
                state.invalid = None;
                state.book = Some((index, snapshot.clone()));
                for slot in 0..self.resting.len() {
                    let Some(resting) = self.resting.get(slot) else {
                        continue;
                    };
                    let order = self.order(resting.order)?;
                    if order.instrument != instrument {
                        continue;
                    }
                    let hidden = self.hidden(snapshot, order.side, &order.limit);
                    let visible = level_size(
                        resting_levels(snapshot, order.side),
                        &order.limit,
                        self.zero,
                    );
                    let Some(resting) = self.resting.get_mut(slot) else {
                        continue;
                    };
                    if hidden {
                        resting.hidden_since.get_or_insert(now);
                        resting.requeue = true;
                        continue;
                    }
                    let since = resting.hidden_since.take();
                    resting.queue_ahead = if std::mem::take(&mut resting.requeue) {
                        visible
                    } else {
                        min(resting.queue_ahead, visible)
                    };
                    if let Some(since) = since {
                        self.gap(instrument, since, now, HIDDEN, now);
                    }
                }
            }
            MarketEvent::Trade(trade) => {
                if self.book_at(instrument, trade.received_ms).is_none() {
                    return Ok(());
                }
                let side = opposite(trade.aggressor);
                let mut matched = None;
                for (slot, resting) in self.resting.iter_mut().enumerate() {
                    let order = self
                        .pipeline
                        .orders
                        .get(resting.order)
                        .ok_or(EngineError::Invalid("unknown order"))?;
                    let arrival = self.arrivals.get(resting.order).copied();
                    if order.instrument != instrument
                        || order.side != side
                        // keep: trades through the limit neither fill nor advance the queue (pessimistic).
                        || order.limit.compare(&trade.price).is_ne()
                        || resting.requeue
                        || resting.hidden_since.is_some()
                        || arrival.is_none_or(|arrival| trade.source_ms < arrival)
                    {
                        continue;
                    }
                    let ahead = min(resting.queue_ahead, trade.size);
                    resting.queue_ahead = resting.queue_ahead.checked_sub(&ahead)?;
                    let quantity = min(trade.size.checked_sub(&ahead)?, resting.remaining);
                    if quantity.compare(&self.zero).is_gt() {
                        resting.remaining = resting.remaining.checked_sub(&quantity)?;
                        matched = Some((slot, resting.order, quantity));
                    }
                    break;
                }
                if let Some((slot, order, quantity)) = matched {
                    self.fill(
                        order,
                        trade.received_ms,
                        trade.price,
                        quantity,
                        Liquidity::Maker,
                        format!("{index}:trade"),
                    )?;
                    if self
                        .resting
                        .get(slot)
                        .is_some_and(|resting| resting.remaining.compare(&self.zero).is_eq())
                    {
                        self.resting.remove(slot);
                    }
                }
            }
        }
        Ok(())
    }

    fn requeue(&mut self, instrument: &str) -> Result<(), EngineError> {
        for resting in &mut self.resting {
            let order = self
                .pipeline
                .orders
                .get(resting.order)
                .ok_or(EngineError::Invalid("unknown order"))?;
            if order.instrument == instrument {
                resting.requeue = true;
            }
        }
        Ok(())
    }

    fn submit(&mut self, index: usize, arrival: u64) -> Result<(), EngineError> {
        let order = self.order(index)?;
        let time = timed(order.decision_ms, arrival);
        self.events.push(Event::OrderIntent(OrderIntent {
            time,
            instrument: order.instrument.clone(),
            side: order.side,
            quantity: order.quantity,
        }));
        let Some((book_index, snapshot)) = self.book_at(&order.instrument, arrival).cloned() else {
            return self.reject(order, time, "book unavailable at arrival");
        };
        match order.kind {
            OrderKind::Taker => {
                let (book, levels) = match order.side {
                    Side::Buy => ("ask", &snapshot.asks),
                    Side::Sell => ("bid", &snapshot.bids),
                };
                let mut remaining = order.quantity;
                let mut walked = Vec::new();
                for (level_index, level) in levels.iter().enumerate() {
                    let marketable = match order.side {
                        Side::Buy => level.price.compare(&order.limit).is_le(),
                        Side::Sell => level.price.compare(&order.limit).is_ge(),
                    };
                    if !marketable || remaining.compare(&self.zero).is_eq() {
                        break;
                    }
                    let quantity = min(remaining, level.size);
                    if quantity.compare(&self.zero).is_gt() {
                        remaining = remaining.checked_sub(&quantity)?;
                        walked.push((level_index, level.price, quantity));
                    }
                }
                for &(level_index, price, quantity) in &walked {
                    self.fill(
                        index,
                        arrival,
                        price,
                        quantity,
                        Liquidity::Taker,
                        format!("{book_index}:{book}:{level_index}"),
                    )?;
                    self.consume(&order.instrument, order.side, level_index, quantity)?;
                }
                if remaining.compare(&self.zero).is_gt() {
                    self.remainder(
                        order,
                        time,
                        remaining,
                        "ioc remainder beyond visible depth or limit",
                    );
                }
                Ok(())
            }
            OrderKind::Maker { .. } => {
                let crosses = match order.side {
                    Side::Buy => snapshot
                        .asks
                        .first()
                        .is_some_and(|ask| order.limit.compare(&ask.price).is_ge()),
                    Side::Sell => snapshot
                        .bids
                        .first()
                        .is_some_and(|bid| order.limit.compare(&bid.price).is_le()),
                };
                if crosses {
                    return self.reject(order, time, "post-only order would cross");
                }
                if self.hidden(&snapshot, order.side, &order.limit) {
                    return self.reject(order, time, HIDDEN);
                }
                let duplicate = self.resting.iter().any(|resting| {
                    self.pipeline
                        .orders
                        .get(resting.order)
                        .is_some_and(|other| {
                            other.instrument == order.instrument
                                && other.side == order.side
                                && other.limit.compare(&order.limit).is_eq()
                        })
                });
                if duplicate {
                    return self.reject(order, time, "another order already rests at this price");
                }
                self.resting.push(Resting {
                    order: index,
                    queue_ahead: level_size(
                        resting_levels(&snapshot, order.side),
                        &order.limit,
                        self.zero,
                    ),
                    remaining: order.quantity,
                    requeue: false,
                    hidden_since: None,
                });
                Ok(())
            }
        }
    }

    fn consume(
        &mut self,
        instrument: &str,
        side: Side,
        level: usize,
        quantity: Dec,
    ) -> Result<(), EngineError> {
        let Some((_, snapshot)) = self
            .instruments
            .get_mut(instrument)
            .and_then(|state| state.book.as_mut())
        else {
            return Err(EngineError::Invalid("missing book"));
        };
        let levels = match side {
            Side::Buy => &mut snapshot.asks,
            Side::Sell => &mut snapshot.bids,
        };
        let level = levels
            .get_mut(level)
            .ok_or(EngineError::Invalid("missing level"))?;
        level.size = level.size.checked_sub(&quantity)?;
        Ok(())
    }

    fn cancel(&mut self, index: usize, effective_ms: u64) -> Result<(), EngineError> {
        let Some(slot) = self
            .resting
            .iter()
            .position(|resting| resting.order == index)
        else {
            return Ok(());
        };
        let resting = self.resting.remove(slot);
        let order = self.order(index)?;
        if let Some(since) = resting.hidden_since {
            self.gap(&order.instrument, since, effective_ms, HIDDEN, effective_ms);
        }
        let OrderKind::Maker {
            cancel_ms: Some(cancel_ms),
        } = order.kind
        else {
            return Err(EngineError::Invalid("cancel without cancel time"));
        };
        self.remainder(
            order,
            timed(cancel_ms, effective_ms),
            resting.remaining,
            "cancelled",
        );
        Ok(())
    }

    fn reject(
        &mut self,
        order: &OrderRequest,
        time: EventTime,
        reason: &str,
    ) -> Result<(), EngineError> {
        self.events.push(Event::Rejection(Rejection {
            time,
            instrument: order.instrument.clone(),
            reason: reason.into(),
        }));
        Ok(())
    }

    fn remainder(&mut self, order: &OrderRequest, time: EventTime, quantity: Dec, reason: &str) {
        self.events.push(Event::Remainder(Remainder {
            time,
            instrument: order.instrument.clone(),
            side: order.side,
            quantity,
            reason: reason.into(),
        }));
    }

    fn fill(
        &mut self,
        index: usize,
        effective_ms: u64,
        price: Dec,
        quantity: Dec,
        liquidity: Liquidity,
        depth_id: String,
    ) -> Result<(), EngineError> {
        let order = self.order(index)?;
        let (bps, source) = match liquidity {
            Liquidity::Maker => (self.pipeline.maker_fee_bps, FillSource::QueueTrade),
            _ => (
                self.spec
                    .costs
                    .fee_bps_taker
                    .ok_or(EngineError::Invalid("missing taker fee"))?,
                FillSource::BookWalk,
            ),
        };
        let fee = price
            .checked_mul(&quantity)?
            .checked_mul(&bps)?
            .checked_mul(&Dec::parse("0.0001")?)?;
        let pnl = self.close_lots(&order.instrument, order.side, price, quantity)?;
        self.cash = self.cash.checked_add(&pnl)?.checked_sub(&fee)?;
        self.events.push(Event::Fill(Fill {
            time: timed(order.decision_ms, effective_ms),
            instrument: order.instrument.clone(),
            side: order.side,
            price,
            quantity,
            fee,
            pnl,
            liquidity,
            source,
            depth_id: Some(depth_id),
            regime_tag: self.spec.costs.regime_tag.clone(),
        }));
        Ok(())
    }

    fn close_lots(
        &mut self,
        instrument: &'a str,
        side: Side,
        price: Dec,
        quantity: Dec,
    ) -> Result<Dec, EngineError> {
        let zero = self.zero;
        let lots = self.lots.entry(instrument).or_default();
        let mut left = quantity;
        let mut pnl = zero;
        while left.compare(&zero).is_gt() {
            match lots.front_mut() {
                Some(lot) if lot.quantity.compare(&zero).is_gt() == (side == Side::Sell) => {
                    let open = abs(lot.quantity, zero)?;
                    let matched = min(open, left);
                    let (gain, step) = match side {
                        Side::Sell => (price.checked_sub(&lot.price)?, zero.checked_sub(&matched)?),
                        Side::Buy => (lot.price.checked_sub(&price)?, matched),
                    };
                    pnl = pnl.checked_add(&gain.checked_mul(&matched)?)?;
                    lot.quantity = lot.quantity.checked_add(&step)?;
                    left = left.checked_sub(&matched)?;
                    if lot.quantity.compare(&zero).is_eq() {
                        lots.pop_front();
                    }
                }
                _ => {
                    let quantity = match side {
                        Side::Buy => left,
                        Side::Sell => zero.checked_sub(&left)?,
                    };
                    lots.push_back(Lot { quantity, price });
                    break;
                }
            }
        }
        Ok(pnl)
    }

    fn finish(mut self) -> Result<RunLedger, EngineError> {
        let end = self.pipeline.end_ms;
        let instruments: Vec<&str> = self.instruments.keys().copied().collect();
        for instrument in instruments {
            self.close_unavailable(instrument, end)?;
        }
        for resting in std::mem::take(&mut self.resting) {
            let order = self.order(resting.order)?;
            if let Some(since) = resting.hidden_since {
                self.gap(&order.instrument, since, end, HIDDEN, end);
            }
            self.remainder(
                order,
                timed(order.decision_ms, end),
                resting.remaining,
                "resting at replay end",
            );
        }
        for (index, arrival) in self.arrivals.clone().into_iter().enumerate() {
            if arrival > end {
                let order = self.order(index)?;
                self.remainder(
                    order,
                    timed(order.decision_ms, end),
                    order.quantity,
                    "submission latency beyond replay end",
                );
            }
        }
        let mut censored_positions = Vec::new();
        let mut equity = self.pipeline.initial_equity.checked_add(&self.cash)?;
        for (instrument, lots) in &self.lots {
            let mut quantity = self.zero;
            let mut unrealized = self.zero;
            for lot in lots {
                quantity = quantity.checked_add(&lot.quantity)?;
            }
            if quantity.compare(&self.zero).is_eq() {
                continue;
            }
            let long = quantity.compare(&self.zero).is_gt();
            let mark = self
                .book_at(instrument, end)
                .and_then(|(_, snapshot)| {
                    if long { &snapshot.bids } else { &snapshot.asks }
                        .first()
                        .map(|level| level.price)
                })
                .ok_or_else(|| {
                    EngineError::Rejected(
                        "censored position has no valid mark at replay end".into(),
                    )
                })?;
            for lot in lots {
                unrealized = unrealized
                    .checked_add(&mark.checked_sub(&lot.price)?.checked_mul(&lot.quantity)?)?;
            }
            equity = equity.checked_add(&unrealized)?;
            censored_positions.push(CensoredPosition {
                instrument: (*instrument).into(),
                quantity,
                unrealized_pnl: unrealized,
            });
        }
        Ok(RunLedger {
            equity: vec![
                EquityPoint {
                    effective_ms: self.pipeline.start_ms,
                    equity: self.pipeline.initial_equity,
                },
                EquityPoint {
                    effective_ms: end,
                    equity,
                },
            ],
            events: self.events,
            censored_positions,
        })
    }
}

fn draw(seed: u64, order: &str, action: &[u8], bounds: Latency) -> Result<u64, EngineError> {
    let span = bounds.max_ms - bounds.min_ms + 1;
    let hex = sha256_parts([
        TICK_REPLAY_V1.as_bytes(),
        &seed.to_be_bytes(),
        &(order.len() as u64).to_be_bytes(),
        order.as_bytes(),
        action,
    ]);
    let value = hex
        .get(..16)
        .and_then(|prefix| u64::from_str_radix(prefix, 16).ok())
        .ok_or(EngineError::Invalid("latency draw"))?;
    Ok(bounds.min_ms + value % span)
}

fn add(left: u64, right: u64) -> Result<u64, EngineError> {
    left.checked_add(right)
        .ok_or(EngineError::Invalid("timestamp overflow"))
}

fn timed(decision_ms: u64, effective_ms: u64) -> EventTime {
    EventTime {
        source_ms: decision_ms,
        received_ms: decision_ms,
        decision_ms,
        effective_ms,
    }
}

fn opposite(side: Side) -> Side {
    match side {
        Side::Buy => Side::Sell,
        Side::Sell => Side::Buy,
    }
}

fn resting_levels(snapshot: &Snapshot, side: Side) -> &[Level] {
    match side {
        Side::Buy => &snapshot.bids,
        Side::Sell => &snapshot.asks,
    }
}

fn level_size(levels: &[Level], price: &Dec, zero: Dec) -> Dec {
    levels
        .iter()
        .find(|level| level.price.compare(price).is_eq())
        .map_or(zero, |level| level.size)
}

fn min(left: Dec, right: Dec) -> Dec {
    if left.compare(&right).is_le() {
        left
    } else {
        right
    }
}

fn abs(value: Dec, zero: Dec) -> Result<Dec, EngineError> {
    Ok(if value.compare(&zero).is_lt() {
        zero.checked_sub(&value)?
    } else {
        value
    })
}
