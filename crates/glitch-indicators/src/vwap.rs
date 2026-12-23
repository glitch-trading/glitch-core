use std::cmp::Ordering;

use glitch_num::Dec;

use crate::{CTX, Clock, IndicatorError, Result, integer, zero};

#[derive(Debug, Clone)]
pub struct SessionVwap {
    session_ms: i64,
    session: Option<i64>,
    volume: Dec,
    turnover: Dec,
    positive: bool,
    clock: Clock,
}

impl SessionVwap {
    pub fn new(session_ms: i64) -> Result<Self> {
        if session_ms <= 0 {
            return Err(IndicatorError::InvalidParameter);
        }
        Ok(Self {
            session_ms,
            session: None,
            volume: zero()?,
            turnover: zero()?,
            positive: false,
            clock: Clock::default(),
        })
    }

    pub fn update(
        &mut self,
        ts_ms: i64,
        high: Dec,
        low: Dec,
        close: Dec,
        volume: Dec,
    ) -> Result<()> {
        self.clock.check(ts_ms)?;
        if low.compare(&close).is_gt()
            || close.compare(&high).is_gt()
            || volume.compare(&zero()?).is_lt()
        {
            return Err(IndicatorError::InvalidInput);
        }
        let session = ts_ms.div_euclid(self.session_ms);
        let (total, turnover) = if self.session == Some(session) {
            (self.volume, self.turnover)
        } else {
            (zero()?, zero()?)
        };
        let total = CTX.add(&total, &volume)?;
        let typical = CTX.add(&CTX.add(&high, &low)?, &close)?;
        self.turnover = CTX.add(&turnover, &CTX.mul(&typical, &volume)?)?;
        self.positive = total.compare(&zero()?).is_gt();
        self.volume = total;
        self.session = Some(session);
        self.clock = Clock(Some(ts_ms));
        Ok(())
    }

    pub fn ready(&self) -> bool {
        self.positive
    }

    pub fn value(&self) -> Result<Dec> {
        self.check_ready()?;
        Ok(CTX.div(&self.turnover, &CTX.mul(&integer(3)?, &self.volume)?)?)
    }

    pub fn compare(&self, price: Dec) -> Result<Ordering> {
        self.check_ready()?;
        let weighted = CTX.mul(&CTX.mul(&price, &integer(3)?)?, &self.volume)?;
        Ok(weighted.compare(&self.turnover))
    }

    fn check_ready(&self) -> Result<()> {
        if self.ready() {
            Ok(())
        } else {
            Err(IndicatorError::NotReady)
        }
    }

    pub fn reset(&mut self) -> Result<()> {
        *self = Self::new(self.session_ms)?;
        Ok(())
    }
}
