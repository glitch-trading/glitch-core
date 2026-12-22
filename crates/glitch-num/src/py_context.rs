use dec::{Context, Status};

use crate::{Backend, Dec, NumError, RoundingMode, check_fatal, quantum};

#[derive(Debug, Default, Clone, Copy)]
pub struct Traps {
    pub underflow: bool,
    pub inexact: bool,
    pub rounded: bool,
    pub subnormal: bool,
    pub clamped: bool,
}

impl Traps {
    fn check(self, status: Status) -> Result<(), NumError> {
        check_fatal(status)?;
        for (trapped, error) in [
            (self.underflow && status.underflow(), NumError::Underflow),
            (self.subnormal && status.subnormal(), NumError::Subnormal),
            (self.inexact && status.inexact(), NumError::Inexact),
            (self.rounded && status.rounded(), NumError::Rounded),
            (self.clamped && status.clamped(), NumError::Clamped),
        ] {
            if trapped {
                return Err(error);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PyContext {
    precision: usize,
    rounding: RoundingMode,
    emin: i32,
    emax: i32,
    traps: Traps,
}

impl PyContext {
    pub fn new(
        precision: usize,
        rounding: RoundingMode,
        emin: i32,
        emax: i32,
        traps: Traps,
    ) -> Result<Self, NumError> {
        let context = Self {
            precision,
            rounding,
            emin,
            emax,
            traps,
        };
        context.backend(rounding)?;
        Ok(context)
    }

    pub const fn default28() -> Self {
        Self {
            precision: 28,
            rounding: RoundingMode::HalfEven,
            emin: -999_999,
            emax: 999_999,
            traps: Traps {
                underflow: false,
                inexact: false,
                rounded: false,
                subnormal: false,
                clamped: false,
            },
        }
    }

    pub fn half_even(precision: usize) -> Result<Self, NumError> {
        Self::new(
            precision,
            RoundingMode::HalfEven,
            -999_999,
            999_999,
            Traps::default(),
        )
    }

    fn backend(&self, mode: RoundingMode) -> Result<Context<Backend>, NumError> {
        let mut ctx = Context::default();
        ctx.set_precision(self.precision)
            .map_err(|_| NumError::InvalidContext)?;
        ctx.set_min_exponent(self.emin as isize)
            .map_err(|_| NumError::InvalidContext)?;
        ctx.set_max_exponent(self.emax as isize)
            .map_err(|_| NumError::InvalidContext)?;
        ctx.set_rounding(mode.into());
        ctx.set_clamp(false);
        Ok(ctx)
    }

    fn evaluate(
        &self,
        input: &Dec,
        mode: RoundingMode,
        operation: impl FnOnce(&mut Context<Backend>, &mut Backend),
    ) -> Result<Dec, NumError> {
        let mut ctx = self.backend(mode)?;
        let mut value = input.0;
        operation(&mut ctx, &mut value);
        self.traps.check(ctx.status())?;
        Ok(Dec(value))
    }

    pub fn add(&self, lhs: &Dec, rhs: &Dec) -> Result<Dec, NumError> {
        self.evaluate(lhs, self.rounding, |ctx, value| ctx.add(value, &rhs.0))
    }

    pub fn sub(&self, lhs: &Dec, rhs: &Dec) -> Result<Dec, NumError> {
        self.evaluate(lhs, self.rounding, |ctx, value| ctx.sub(value, &rhs.0))
    }

    pub fn mul(&self, lhs: &Dec, rhs: &Dec) -> Result<Dec, NumError> {
        self.evaluate(lhs, self.rounding, |ctx, value| ctx.mul(value, &rhs.0))
    }

    pub fn div(&self, lhs: &Dec, rhs: &Dec) -> Result<Dec, NumError> {
        self.evaluate(lhs, self.rounding, |ctx, value| ctx.div(value, &rhs.0))
    }

    pub fn quantize(
        &self,
        value: &Dec,
        exponent: i32,
        mode: RoundingMode,
    ) -> Result<Dec, NumError> {
        let target = quantum(exponent)?;
        self.evaluate(value, mode, |ctx, value| ctx.quantize(value, &target))
    }

    pub fn sqrt(&self, value: &Dec) -> Result<Dec, NumError> {
        self.evaluate(value, self.rounding, |ctx, value| ctx.sqrt(value))
    }

    pub fn normalize(&self, value: &Dec) -> Result<Dec, NumError> {
        self.evaluate(value, self.rounding, |ctx, value| ctx.reduce(value))
    }
}
