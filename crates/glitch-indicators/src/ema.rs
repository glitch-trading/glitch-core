use glitch_num::Dec;

use crate::{CTX, Clock, IndicatorError, Result, integer, zero};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmaSeed {
    Mean,
    First,
    Expanding,
}

#[derive(Debug, Clone)]
pub struct Ema {
    period: usize,
    alpha: Dec,
    seed: EmaSeed,
    count: usize,
    sum: Dec,
    value: Option<Dec>,
    clock: Clock,
}

impl Ema {
    pub fn new(period: usize, seed: EmaSeed) -> Result<Self> {
        if period == 0 {
            return Err(IndicatorError::InvalidParameter);
        }
        Ok(Self {
            period,
            alpha: CTX.div(&integer(2)?, &integer(period + 1)?)?,
            seed,
            count: 0,
            sum: zero()?,
            value: None,
            clock: Clock::default(),
        })
    }

    pub fn update(&mut self, ts_ms: i64, input: Dec) -> Result<()> {
        self.clock.check(ts_ms)?;
        let count = self.count + 1;
        let mut sum = self.sum;
        let value = match (self.seed, self.value) {
            (EmaSeed::Mean | EmaSeed::Expanding, _) if count <= self.period => {
                sum = CTX.add(&sum, &input)?;
                CTX.div(&sum, &integer(count)?)?
            }
            (_, Some(previous)) => self.step(previous, input)?,
            (EmaSeed::First, None) => self.step(input, input)?,
            (EmaSeed::Mean | EmaSeed::Expanding, None) => return Err(IndicatorError::NotReady),
        };
        self.count = count;
        self.sum = sum;
        self.value = Some(value);
        self.clock = Clock(Some(ts_ms));
        Ok(())
    }

    fn step(&self, previous: Dec, input: Dec) -> Result<Dec> {
        let change = CTX.mul(&self.alpha, &CTX.sub(&input, &previous)?)?;
        Ok(CTX.add(&previous, &change)?)
    }

    pub fn ready(&self) -> bool {
        let warmup = match self.seed {
            EmaSeed::Expanding => 1,
            EmaSeed::Mean | EmaSeed::First => self.period,
        };
        self.count >= warmup
    }

    pub fn value(&self) -> Result<Dec> {
        match self.value {
            Some(value) if self.ready() => Ok(value),
            _ => Err(IndicatorError::NotReady),
        }
    }

    pub fn reset(&mut self) -> Result<()> {
        *self = Self::new(self.period, self.seed)?;
        Ok(())
    }
}
