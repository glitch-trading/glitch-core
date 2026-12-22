mod binary_scenarios;
mod causality;
mod hourly_replay;
mod indicators;
mod lab;
mod pit;
mod study;

use glitch_engine::position_plan::{PositionPlanV2, sandbox_decision::decode_decision};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::wrap_pyfunction;

#[pyfunction]
fn ping() -> &'static str {
    "pong"
}

#[pyfunction]
fn validate_compound_decision(
    payload: &[u8],
    plan_json: &[u8],
    source: &str,
    snapshot_id: &str,
    decision_id: &str,
) -> PyResult<String> {
    let plan = PositionPlanV2::from_json(plan_json)
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    let intents = decode_decision(payload, &plan, source.as_bytes(), snapshot_id, decision_id)
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
    serde_json::to_string(&intents).map_err(|error| PyValueError::new_err(error.to_string()))
}

#[pymodule]
fn _native(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(ping, module)?)?;
    module.add_function(wrap_pyfunction!(causality::causal_difference, module)?)?;
    module.add_function(wrap_pyfunction!(pit::pit_indices, module)?)?;
    module.add_function(wrap_pyfunction!(lab::lab_main, module)?)?;
    module.add_function(wrap_pyfunction!(study::freeze_study, module)?)?;
    module.add_function(wrap_pyfunction!(study::plan_validation, module)?)?;
    module.add_function(wrap_pyfunction!(study::run_offline_study, module)?)?;
    module.add_function(wrap_pyfunction!(study::run_guard_study, module)?)?;
    module.add_function(wrap_pyfunction!(study::start_proxy_archive, module)?)?;
    module.add_function(wrap_pyfunction!(study::finish_proxy_archive, module)?)?;
    module.add_function(wrap_pyfunction!(hourly_replay::replay_hourly, module)?)?;
    module.add_function(wrap_pyfunction!(validate_compound_decision, module)?)?;
    module.add_class::<indicators::Ema>()?;
    module.add_class::<indicators::SessionVwap>()?;
    module.add_class::<indicators::Rsi>()?;
    module.add_class::<indicators::Atr>()?;
    module.add_class::<indicators::RollingZScore>()?;
    Ok(())
}
