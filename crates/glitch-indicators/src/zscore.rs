use std::collections::VecDeque;

use glitch_num::Dec;

use crate::{CTX, Clock, IndicatorError, Result, integer, zero};

const MAX_WINDOW: usize = 1_000_000;

#[derive(Debug, Clone)]
pub struct RollingZScore {
    window: usize,
    values: VecDeque<Dec>,
    clock: Clock,
}

impl RollingZScore {
    pub fn new(window: usize) -> Result<Self> {
        if !(2..=MAX_WINDOW).contains(&window) {
            return Err(IndicatorError::InvalidParameter);
        }
        Ok(Self {
            window,
            values: VecDeque::new(),
            clock: Clock::default(),
        })
    }

    pub fn update(&mut self, ts_ms: i64, input: Dec) -> Result<()> {
        self.clock.check(ts_ms)?;
        if self.values.len() == self.window {
            self.values.pop_front();
        }
        self.values.push_back(input);
        self.clock = Clock(Some(ts_ms));
        Ok(())
    }

    pub fn ready(&self) -> bool {
        self.values.len() == self.window
    }

    pub fn value(&self) -> Result<Dec> {
        let (true, Some(latest)) = (self.ready(), self.values.back()) else {
            return Err(IndicatorError::NotReady);
        };
        let count = integer(self.window)?;
        let mut sum = zero()?;
        for value in &self.values {
            sum = CTX.add(&sum, value)?;
        }
        let mean = CTX.div(&sum, &count)?;
        let mut squares = zero()?;
        for value in &self.values {
            let deviation = CTX.sub(value, &mean)?;
            squares = CTX.add(&squares, &CTX.mul(&deviation, &deviation)?)?;
        }
        let deviation = CTX.sqrt(&CTX.div(&squares, &count)?)?;
        if deviation.compare(&zero()?).is_eq() {
            return Err(IndicatorError::ZeroDeviation);
        }
        Ok(CTX.div(&CTX.sub(latest, &mean)?, &deviation)?)
    }

    pub fn reset(&mut self) {
        self.values.clear();
        self.clock = Clock::default();
    }
}
