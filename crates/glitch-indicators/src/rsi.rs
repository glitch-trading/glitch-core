use glitch_num::Dec;

use crate::{CTX, Clock, IndicatorError, Result, integer, wilder, zero};

#[derive(Debug, Clone)]
pub struct Rsi {
    period: usize,
    previous: Option<Dec>,
    changes: usize,
    gain: Dec,
    loss: Dec,
    clock: Clock,
}

impl Rsi {
    pub fn new(period: usize) -> Result<Self> {
        if period == 0 {
            return Err(IndicatorError::InvalidParameter);
        }
        Ok(Self {
            period,
            previous: None,
            changes: 0,
            gain: zero()?,
            loss: zero()?,
            clock: Clock::default(),
        })
    }

    pub fn update(&mut self, ts_ms: i64, close: Dec) -> Result<()> {
        self.clock.check(ts_ms)?;
        let (mut changes, mut gain, mut loss) = (self.changes, self.gain, self.loss);
        if let Some(previous) = self.previous {
            let change = CTX.sub(&close, &previous)?;
            let (up, down) = if change.compare(&zero()?).is_gt() {
                (change, zero()?)
            } else {
                (zero()?, CTX.sub(&zero()?, &change)?)
            };
            changes += 1;
            if changes <= self.period {
                gain = CTX.add(&gain, &up)?;
                loss = CTX.add(&loss, &down)?;
                if changes == self.period {
                    let period = integer(self.period)?;
                    gain = CTX.div(&gain, &period)?;
                    loss = CTX.div(&loss, &period)?;
                }
            } else {
                gain = wilder(gain, up, self.period)?;
                loss = wilder(loss, down, self.period)?;
            }
        }
        (self.changes, self.gain, self.loss) = (changes, gain, loss);
        self.previous = Some(close);
        self.clock = Clock(Some(ts_ms));
        Ok(())
    }

    pub fn ready(&self) -> bool {
        self.changes >= self.period
    }

    pub fn value(&self) -> Result<Dec> {
        if !self.ready() {
            return Err(IndicatorError::NotReady);
        }
        let total = CTX.add(&self.gain, &self.loss)?;
        if total.compare(&zero()?).is_eq() {
            return integer(50);
        }
        let scaled = CTX.mul(&integer(100)?, &self.gain)?;
        Ok(CTX.div(&scaled, &total)?)
    }

    pub fn reset(&mut self) -> Result<()> {
        *self = Self::new(self.period)?;
        Ok(())
    }
}
