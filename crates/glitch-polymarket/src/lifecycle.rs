use crate::{
    Book, BuyEstimate, Decimal, Error, MAX_TIME, Market, QuoteTime, Result, Side, estimate_buy,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionStatus {
    Unavailable,
    Pending,
    Final,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketLifecycle {
    Scheduled,
    Open,
    Suspended,
    Expired,
    PendingResolution,
    Settled,
}

#[derive(Debug, Clone, Copy)]
pub struct MarketObservation<'a> {
    pub condition_id: &'a str,
    pub source_ms: u64,
    pub active: bool,
    pub closed: bool,
    pub accepting_orders: bool,
    pub resolution: ResolutionStatus,
}

impl Market {
    pub fn lifecycle(
        &self,
        observation: MarketObservation<'_>,
        now_ms: u64,
    ) -> Result<MarketLifecycle> {
        let spec = self.spec();
        if observation.condition_id != spec.condition_id {
            return Err(Error::Identity);
        }
        if now_ms > MAX_TIME || observation.source_ms > now_ms {
            return Err(Error::Timing);
        }
        if observation.source_ms < spec.end_ms
            && observation.resolution != ResolutionStatus::Unavailable
        {
            return Err(Error::Settlement);
        }
        Ok(if now_ms >= spec.end_ms {
            match observation.resolution {
                ResolutionStatus::Unavailable => MarketLifecycle::Expired,
                ResolutionStatus::Pending => MarketLifecycle::PendingResolution,
                ResolutionStatus::Final => MarketLifecycle::Settled,
            }
        } else if now_ms < spec.start_ms {
            MarketLifecycle::Scheduled
        } else if !observation.active || observation.closed || !observation.accepting_orders {
            MarketLifecycle::Suspended
        } else {
            MarketLifecycle::Open
        })
    }

    pub fn estimate_entry(
        &self,
        observation: MarketObservation<'_>,
        side: Side,
        book: &Book,
        shares: Decimal,
        time: QuoteTime,
    ) -> Result<BuyEstimate> {
        let lifecycle = self.lifecycle(observation, time.now_ms)?;
        if lifecycle != MarketLifecycle::Open {
            return Err(Error::EntryClosed(lifecycle));
        }
        time.check(observation.source_ms)?;
        if book.token_id() != self.token_for(side) {
            return Err(Error::Identity);
        }
        estimate_buy(self, book, shares, time)
    }
}
