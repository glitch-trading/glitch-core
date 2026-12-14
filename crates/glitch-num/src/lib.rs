//! ```compile_fail,E0369
//! use glitch_num::Dec;
//! let a = Dec::parse("1.2").unwrap();
//! let b = Dec::parse("3").unwrap();
//! let _ = a * b;
//! ```
//! ```compile_fail,E0369
//! use glitch_num::Dec;
//! let a = Dec::parse("1.2").unwrap();
//! let b = Dec::parse("3").unwrap();
//! let _ = a / b;
//! ```
#![forbid(unsafe_code)]
#![deny(clippy::float_cmp)]

use std::cmp::Ordering;
use std::fmt;

use dec::{Context, Decimal, Rounding, Status};

pub mod py_context;
mod units;

pub use units::{Instrument, Lots, Money, Price, Qty, Rate, Ticks};

const MAX_PRECISION: usize = 96;
type Backend = Decimal<32>;
type Wide = Decimal<65>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundingMode {
    Ceiling,
    Down,
    Floor,
    HalfDown,
    HalfEven,
    HalfUp,
    Up,
    ZeroFiveUp,
}

impl From<RoundingMode> for Rounding {
    fn from(mode: RoundingMode) -> Self {
        match mode {
            RoundingMode::Ceiling => Self::Ceiling,
            RoundingMode::Down => Self::Down,
            RoundingMode::Floor => Self::Floor,
            RoundingMode::HalfDown => Self::HalfDown,
            RoundingMode::HalfEven => Self::HalfEven,
            RoundingMode::HalfUp => Self::HalfUp,
            RoundingMode::Up => Self::Up,
            RoundingMode::ZeroFiveUp => Self::ZeroFiveUp,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumError {
    InvalidSyntax,
    InvalidContext,
    InvalidOperation,
    DivisionByZero,
    Overflow,
    Underflow,
    Inexact,
    Rounded,
    Subnormal,
    Clamped,
    InexactConversion,
    InvalidFinancialValue,
    InvalidInstrument,
}

impl fmt::Display for NumError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for NumError {}

#[derive(Debug, Clone, Copy)]
pub struct Dec(Backend);

impl Dec {
    pub fn parse(text: &str) -> Result<Self, NumError> {
        let mut ctx: Context<Backend> = Context::default();
        let value = ctx.parse(text).map_err(|_| NumError::InvalidSyntax)?;
        ensure_exact(ctx.status())?;
        if !value.is_finite() {
            return Err(NumError::InvalidSyntax);
        }
        Ok(Self(value))
    }

    pub fn digit_bounds(&self) -> (u32, i64) {
        let digits = self.0.digits();
        (digits, i64::from(self.0.exponent()) + i64::from(digits) - 1)
    }

    pub fn to_canonical_string(&self) -> String {
        self.0.to_string()
    }

    #[expect(clippy::expect_used, reason = "Dec stores finite values only")]
    pub fn compare(&self, rhs: &Self) -> Ordering {
        self.0
            .partial_cmp(&rhs.0)
            .expect("finite decimals are ordered")
    }

    pub fn checked_add(&self, rhs: &Self) -> Result<Self, NumError> {
        self.exact_binary(rhs, Context::<Backend>::add)
    }

    pub fn checked_mul(&self, rhs: &Self) -> Result<Self, NumError> {
        self.exact_binary(rhs, Context::<Backend>::mul)
    }

    pub fn checked_sub(&self, rhs: &Self) -> Result<Self, NumError> {
        self.exact_binary(rhs, Context::<Backend>::sub)
    }

    fn exact_binary(
        &self,
        rhs: &Self,
        operation: fn(&mut Context<Backend>, &mut Backend, &Backend),
    ) -> Result<Self, NumError> {
        let mut ctx: Context<Backend> = Context::default();
        let mut value = self.0;
        operation(&mut ctx, &mut value, &rhs.0);
        ensure_exact(ctx.status())?;
        Ok(Self(value))
    }

    pub fn mul_round(
        &self,
        rhs: &Self,
        exponent: i32,
        mode: RoundingMode,
    ) -> Result<Self, NumError> {
        let (mut value, mut ctx) = self.widen()?;
        ctx.mul(&mut value, &rhs.0);
        ensure_exact(ctx.status())?;
        Self::quantize_wide(value, exponent, mode)
    }

    pub fn div_round(
        &self,
        rhs: &Self,
        exponent: i32,
        mode: RoundingMode,
    ) -> Result<Self, NumError> {
        let (mut value, mut ctx) = self.widen()?;
        ctx.set_precision(MAX_PRECISION + 2)
            .map_err(|_| NumError::InvalidContext)?;
        ctx.set_rounding(Rounding::ZeroFiveUp);
        ctx.div(&mut value, &rhs.0);
        let status = ctx.status();
        check_fatal(status)?;
        if status.underflow() || status.clamped() {
            return Err(NumError::Underflow);
        }
        Self::quantize_wide(value, exponent, mode)
    }

    pub fn sqrt_ceil(&self, exponent: i32) -> Result<Self, NumError> {
        let (original, mut ctx) = self.widen()?;
        let mut root = original;
        ctx.sqrt(&mut root);
        check_fatal(ctx.status())?;
        let rounded = Self::quantize_wide(root, exponent, RoundingMode::Ceiling)?;

        let (mut square, mut ctx) = rounded.widen()?;
        ctx.mul(&mut square, &rounded.0);
        ensure_exact(ctx.status())?;
        if square < original {
            let mut step = Backend::from(1u32);
            step.set_exponent(exponent);
            rounded.checked_add(&Self(step))
        } else {
            Ok(rounded)
        }
    }

    fn widen(&self) -> Result<(Wide, Context<Wide>), NumError> {
        let mut ctx: Context<Wide> = Context::default();
        let value = if self.0.is_zero() {
            // decNumber's unary-plus conversion can change the sign of zero.
            ctx.parse(self.to_canonical_string())
                .map_err(|_| NumError::InvalidOperation)?
        } else {
            ctx.to_width(self.0)
        };
        ensure_exact(ctx.status())?;
        Ok((value, ctx))
    }

    fn quantize_wide(mut value: Wide, exponent: i32, mode: RoundingMode) -> Result<Self, NumError> {
        let mut ctx: Context<Wide> = Context::default();
        ctx.set_precision(MAX_PRECISION)
            .map_err(|_| NumError::InvalidContext)?;
        ctx.set_rounding(mode.into());
        ctx.quantize(&mut value, &quantum(exponent)?);
        check_fatal(ctx.status())?;
        Self::narrow(value)
    }

    fn narrow(value: Wide) -> Result<Self, NumError> {
        if value.is_zero() || !value.is_finite() {
            return Self::parse(&value.to_string());
        }
        let mut ctx: Context<Backend> = Context::default();
        let narrowed = ctx.to_width(value);
        ensure_exact(ctx.status())?;
        Ok(Self(narrowed))
    }

    pub fn quantize(&self, exponent: i32, mode: RoundingMode) -> Result<Self, NumError> {
        let mut ctx: Context<Backend> = Context::default();
        ctx.set_rounding(mode.into());
        let mut value = self.0;
        ctx.quantize(&mut value, &quantum(exponent)?);
        check_fatal(ctx.status())?;
        Ok(Self(value))
    }
}

fn quantum(exponent: i32) -> Result<Backend, NumError> {
    if i64::from(exponent).abs() > 999_999_999 + MAX_PRECISION as i64 - 1 {
        return Err(NumError::InvalidOperation);
    }
    let mut value = Backend::zero();
    value.set_exponent(exponent);
    Ok(value)
}

fn check_fatal(status: Status) -> Result<(), NumError> {
    if status.division_by_zero() {
        return Err(NumError::DivisionByZero);
    }
    if status.invalid_operation() || status.division_undefined() || status.division_impossible() {
        return Err(NumError::InvalidOperation);
    }
    if status.overflow() {
        return Err(NumError::Overflow);
    }
    if status.invalid_context() || status.insufficient_storage() {
        return Err(NumError::InvalidContext);
    }
    Ok(())
}

fn ensure_exact(status: Status) -> Result<(), NumError> {
    check_fatal(status)?;
    if status.underflow() {
        return Err(NumError::Underflow);
    }
    if status.rounded() || status.clamped() {
        return Err(NumError::Overflow);
    }
    Ok(())
}

#[cfg(test)]
mod width_tests {
    use super::*;

    #[test]
    #[allow(
        clippy::unwrap_used,
        reason = "test corpus contains valid finite decimals"
    )]
    fn native_width_conversion_matches_the_text_reference() {
        let coefficients = [
            "0",
            "-0.000",
            "1",
            "-1",
            "123.4500",
            "-999999999999999999999999999999",
            "0.000000040500000",
        ];
        let wide_only = format!("-1{}23", "0".repeat(115));
        for coefficient in coefficients.into_iter().chain([wide_only.as_str()]) {
            for exponent in [-1_000_000_094, -999_999_999, -97, -6, 0, 3, 95, 999_999_999] {
                let text = format!("{coefficient}E{exponent:+}");
                let mut wide_context: Context<Wide> = Context::default();
                if let Ok(value) = wide_context.parse(text.as_str())
                    && value.is_finite()
                    && ensure_exact(wide_context.status()).is_ok()
                {
                    assert_eq!(
                        Dec::narrow(value).map(|decimal| decimal.to_canonical_string()),
                        Dec::parse(&value.to_string()).map(|decimal| decimal.to_canonical_string()),
                        "narrowing {text}",
                    );
                }
                if let Ok(value) = Dec::parse(&text) {
                    let mut reference: Context<Wide> = Context::default();
                    let reparsed = reference.parse(value.to_canonical_string()).unwrap();
                    ensure_exact(reference.status()).unwrap();
                    assert_eq!(
                        value.widen().unwrap().0.to_string(),
                        reparsed.to_string(),
                        "widening {text}",
                    );
                }
            }
        }
    }
}
