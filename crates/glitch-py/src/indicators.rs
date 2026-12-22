use glitch_indicators::Result;
use glitch_num::Dec;
use pyo3::{exceptions::PyValueError, prelude::*};

use crate::hourly_replay::decimal;

fn checked<T>(result: Result<T>) -> PyResult<T> {
    result.map_err(|error| PyValueError::new_err(error.to_string()))
}

fn shown(result: Result<Dec>) -> PyResult<String> {
    checked(result).map(|value| value.to_canonical_string())
}

#[pyclass(module = "glitch._native")]
pub(crate) struct Ema(glitch_indicators::Ema);

#[pymethods]
impl Ema {
    #[new]
    fn new(period: usize, seed: &str) -> PyResult<Self> {
        let seed = match seed {
            "mean" => glitch_indicators::EmaSeed::Mean,
            "first" => glitch_indicators::EmaSeed::First,
            "expanding" => glitch_indicators::EmaSeed::Expanding,
            _ => {
                return Err(PyValueError::new_err(
                    "seed must be mean, first or expanding",
                ));
            }
        };
        checked(glitch_indicators::Ema::new(period, seed)).map(Self)
    }

    fn update(&mut self, ts_ms: i64, value: &str) -> PyResult<()> {
        checked(self.0.update(ts_ms, decimal(value)?))
    }

    fn ready(&self) -> bool {
        self.0.ready()
    }

    fn value(&self) -> PyResult<String> {
        shown(self.0.value())
    }

    fn reset(&mut self) -> PyResult<()> {
        checked(self.0.reset())
    }
}

#[pyclass(module = "glitch._native")]
pub(crate) struct SessionVwap(glitch_indicators::SessionVwap);

#[pymethods]
impl SessionVwap {
    #[new]
    fn new(session_ms: i64) -> PyResult<Self> {
        checked(glitch_indicators::SessionVwap::new(session_ms)).map(Self)
    }

    fn update(
        &mut self,
        ts_ms: i64,
        high: &str,
        low: &str,
        close: &str,
        volume: &str,
    ) -> PyResult<()> {
        let (high, low, close, volume) = (
            decimal(high)?,
            decimal(low)?,
            decimal(close)?,
            decimal(volume)?,
        );
        checked(self.0.update(ts_ms, high, low, close, volume))
    }

    fn ready(&self) -> bool {
        self.0.ready()
    }

    fn value(&self) -> PyResult<String> {
        shown(self.0.value())
    }

    fn reset(&mut self) -> PyResult<()> {
        checked(self.0.reset())
    }
}

#[pyclass(module = "glitch._native")]
pub(crate) struct Rsi(glitch_indicators::Rsi);

#[pymethods]
impl Rsi {
    #[new]
    fn new(period: usize) -> PyResult<Self> {
        checked(glitch_indicators::Rsi::new(period)).map(Self)
    }

    fn update(&mut self, ts_ms: i64, close: &str) -> PyResult<()> {
        checked(self.0.update(ts_ms, decimal(close)?))
    }

    fn ready(&self) -> bool {
        self.0.ready()
    }

    fn value(&self) -> PyResult<String> {
        shown(self.0.value())
    }

    fn reset(&mut self) -> PyResult<()> {
        checked(self.0.reset())
    }
}

#[pyclass(module = "glitch._native")]
pub(crate) struct Atr(glitch_indicators::Atr);

#[pymethods]
impl Atr {
    #[new]
    fn new(period: usize) -> PyResult<Self> {
        checked(glitch_indicators::Atr::new(period)).map(Self)
    }

    fn update(&mut self, ts_ms: i64, high: &str, low: &str, close: &str) -> PyResult<()> {
        let (high, low, close) = (decimal(high)?, decimal(low)?, decimal(close)?);
        checked(self.0.update(ts_ms, high, low, close))
    }

    fn ready(&self) -> bool {
        self.0.ready()
    }

    fn value(&self) -> PyResult<String> {
        shown(self.0.value())
    }

    fn reset(&mut self) -> PyResult<()> {
        checked(self.0.reset())
    }
}

#[pyclass(module = "glitch._native")]
pub(crate) struct RollingZScore(glitch_indicators::RollingZScore);

#[pymethods]
impl RollingZScore {
    #[new]
    fn new(window: usize) -> PyResult<Self> {
        checked(glitch_indicators::RollingZScore::new(window)).map(Self)
    }

    fn update(&mut self, ts_ms: i64, value: &str) -> PyResult<()> {
        checked(self.0.update(ts_ms, decimal(value)?))
    }

    fn ready(&self) -> bool {
        self.0.ready()
    }

    fn value(&self) -> PyResult<String> {
        shown(self.0.value())
    }

    fn reset(&mut self) {
        self.0.reset();
    }
}
