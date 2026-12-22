#![forbid(unsafe_code)]

mod atr;
mod ema;
mod rsi;
mod vwap;
mod zscore;

use std::fmt;

use glitch_num::{Dec, NumError, py_context::PyContext};

pub use atr::Atr;
pub use ema::{Ema, EmaSeed};
pub use rsi::Rsi;
pub use vwap::SessionVwap;
pub use zscore::RollingZScore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndicatorError {
    InvalidParameter,
    InvalidInput,
    NotReady,
    OutOfOrder { last_ms: i64, ts_ms: i64 },
    ZeroDeviation,
    Num(NumError),
}

impl fmt::Display for IndicatorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParameter => formatter.write_str("invalid indicator parameter"),
            Self::InvalidInput => formatter.write_str("invalid indicator input"),
            Self::NotReady => formatter.write_str("indicator read before warmup"),
            Self::OutOfOrder { last_ms, ts_ms } => write!(
                formatter,
                "indicator update at {ts_ms} is not after {last_ms}"
            ),
            Self::ZeroDeviation => formatter.write_str("rolling window has zero deviation"),
            Self::Num(error) => write!(formatter, "indicator arithmetic: {error}"),
        }
    }
}

impl std::error::Error for IndicatorError {}

impl From<NumError> for IndicatorError {
    fn from(error: NumError) -> Self {
        Self::Num(error)
    }
}

pub type Result<T> = std::result::Result<T, IndicatorError>;

const CTX: PyContext = PyContext::default28();

#[derive(Debug, Clone, Copy, Default)]
struct Clock(Option<i64>);

impl Clock {
    fn check(self, ts_ms: i64) -> Result<()> {
        match self.0 {
            Some(last_ms) if ts_ms <= last_ms => Err(IndicatorError::OutOfOrder { last_ms, ts_ms }),
            _ => Ok(()),
        }
    }
}

fn integer(value: usize) -> Result<Dec> {
    Ok(Dec::parse(&value.to_string())?)
}

fn zero() -> Result<Dec> {
    Ok(Dec::parse("0")?)
}

fn wilder(previous: Dec, input: Dec, period: usize) -> Result<Dec> {
    let weighted = CTX.mul(&previous, &integer(period - 1)?)?;
    Ok(CTX.div(&CTX.add(&weighted, &input)?, &integer(period)?)?)
}
