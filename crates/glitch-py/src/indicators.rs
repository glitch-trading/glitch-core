use glitch_indicators::{Atr, Ema, EmaSeed, RollingZScore, Rsi, SessionVwap};
use glitch_num::Dec;
use pyo3::{create_exception, exceptions::PyValueError, prelude::*};

create_exception!(_native, IndicatorError, PyValueError);

fn rejected(error: impl std::fmt::Display) -> PyErr {
    IndicatorError::new_err(error.to_string())
}

fn int64(value: &Bound<'_, PyAny>, message: &str) -> PyResult<i64> {
    value.extract().map_err(|_| rejected(message))
}

enum Inner {
    Ema(Ema),
    Vwap(SessionVwap),
    Rsi(Rsi),
    Atr(Atr),
    ZScore(RollingZScore),
}

#[pyclass(module = "glitch._native")]
pub(crate) struct Indicator(Inner);

#[pymethods]
impl Indicator {
    #[new]
    fn new(kind: &str, parameter: &Bound<'_, PyAny>) -> PyResult<Self> {
        let parameter = int64(parameter, "invalid indicator parameter")?;
        let period =
            || usize::try_from(parameter).map_err(|_| rejected("invalid indicator parameter"));
        let inner = match kind {
            "ema_mean" => Inner::Ema(Ema::new(period()?, EmaSeed::Mean).map_err(rejected)?),
            "ema_first" => Inner::Ema(Ema::new(period()?, EmaSeed::First).map_err(rejected)?),
            "session_vwap" => Inner::Vwap(SessionVwap::new(parameter).map_err(rejected)?),
            "rsi" => Inner::Rsi(Rsi::new(period()?).map_err(rejected)?),
            "atr" => Inner::Atr(Atr::new(period()?).map_err(rejected)?),
            "zscore" => Inner::ZScore(RollingZScore::new(period()?).map_err(rejected)?),
            _ => return Err(rejected("unknown indicator kind")),
        };
        Ok(Self(inner))
    }

    fn update(&mut self, ts_ms: &Bound<'_, PyAny>, inputs: Vec<String>) -> PyResult<()> {
        let ts_ms = int64(ts_ms, "indicator timestamp must be integer milliseconds")?;
        let inputs = inputs
            .iter()
            .map(|text| Dec::parse(text).map_err(|_| rejected("invalid indicator input")))
            .collect::<PyResult<Vec<_>>>()?;
        match (&mut self.0, inputs.as_slice()) {
            (Inner::Ema(inner), &[close]) => inner.update(ts_ms, close),
            (Inner::Rsi(inner), &[close]) => inner.update(ts_ms, close),
            (Inner::ZScore(inner), &[close]) => inner.update(ts_ms, close),
            (Inner::Atr(inner), &[high, low, close]) => inner.update(ts_ms, high, low, close),
            (Inner::Vwap(inner), &[high, low, close, volume]) => {
                inner.update(ts_ms, high, low, close, volume)
            }
            _ => return Err(rejected("invalid indicator input")),
        }
        .map_err(rejected)
    }

    fn ready(&self) -> bool {
        match &self.0 {
            Inner::Ema(inner) => inner.ready(),
            Inner::Vwap(inner) => inner.ready(),
            Inner::Rsi(inner) => inner.ready(),
            Inner::Atr(inner) => inner.ready(),
            Inner::ZScore(inner) => inner.ready(),
        }
    }

    fn value(&self) -> PyResult<String> {
        match &self.0 {
            Inner::Ema(inner) => inner.value(),
            Inner::Vwap(inner) => inner.value(),
            Inner::Rsi(inner) => inner.value(),
            Inner::Atr(inner) => inner.value(),
            Inner::ZScore(inner) => inner.value(),
        }
        .map(|value| value.to_canonical_string())
        .map_err(rejected)
    }

    fn reset(&mut self) -> PyResult<()> {
        match &mut self.0 {
            Inner::Ema(inner) => inner.reset(),
            Inner::Vwap(inner) => inner.reset(),
            Inner::Rsi(inner) => inner.reset(),
            Inner::Atr(inner) => inner.reset(),
            Inner::ZScore(inner) => {
                inner.reset();
                Ok(())
            }
        }
        .map_err(rejected)
    }
}
