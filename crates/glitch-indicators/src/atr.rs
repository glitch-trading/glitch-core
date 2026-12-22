use glitch_num::Dec;

use crate::{CTX, Clock, IndicatorError, Result, integer, wilder, zero};

#[derive(Debug, Clone)]
pub struct Atr {
    period: usize,
    previous_close: Option<Dec>,
    bars: usize,
    average: Dec,
    clock: Clock,
}

impl Atr {
    pub fn new(period: usize) -> Result<Self> {
        if period == 0 {
            return Err(IndicatorError::InvalidParameter);
        }
        Ok(Self {
            period,
            previous_close: None,
            bars: 0,
            average: zero()?,
            clock: Clock::default(),
        })
    }

    pub fn update(&mut self, ts_ms: i64, high: Dec, low: Dec, close: Dec) -> Result<()> {
        self.clock.check(ts_ms)?;
        if low.compare(&close).is_gt() || close.compare(&high).is_gt() {
            return Err(IndicatorError::InvalidInput);
        }
        let mut range = CTX.sub(&high, &low)?;
        if let Some(previous) = self.previous_close {
            for gap in [CTX.sub(&high, &previous)?, CTX.sub(&previous, &low)?] {
                if gap.compare(&range).is_gt() {
                    range = gap;
                }
            }
        }
        let bars = self.bars + 1;
        self.average = if bars < self.period {
            CTX.add(&self.average, &range)?
        } else if bars == self.period {
            CTX.div(&CTX.add(&self.average, &range)?, &integer(self.period)?)?
        } else {
            wilder(self.average, range, self.period)?
        };
        self.bars = bars;
        self.previous_close = Some(close);
        self.clock = Clock(Some(ts_ms));
        Ok(())
    }

    pub fn ready(&self) -> bool {
        self.bars >= self.period
    }

    pub fn value(&self) -> Result<Dec> {
        if !self.ready() {
            return Err(IndicatorError::NotReady);
        }
        Ok(self.average)
    }

    pub fn reset(&mut self) -> Result<()> {
        *self = Self::new(self.period)?;
        Ok(())
    }
}
