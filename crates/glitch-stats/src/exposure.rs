use glitch_num::{Dec, NumError, RoundingMode};
use serde::Serialize;

#[allow(clippy::disallowed_types)]
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Regression {
    pub observations: usize,
    pub beta: f64,
    pub alpha: f64,
    pub beta_t: Option<f64>,
    pub alpha_t: Option<f64>,
}

#[allow(clippy::disallowed_types, clippy::float_arithmetic)]
pub fn regress(strategy: &[f64], reference: &[f64]) -> Option<Regression> {
    let observations = strategy.len();
    if observations != reference.len()
        || observations < 3
        || strategy.iter().chain(reference).any(|v| !v.is_finite())
    {
        return None;
    }
    let n = f64::from(u32::try_from(observations).ok()?);
    let mean_x = reference.iter().sum::<f64>() / n;
    let mean_y = strategy.iter().sum::<f64>() / n;
    let (mut sxx, mut sxy, mut syy) = (0.0, 0.0, 0.0);
    for (y, x) in strategy.iter().zip(reference) {
        sxx += (x - mean_x) * (x - mean_x);
        sxy += (x - mean_x) * (y - mean_y);
        syy += (y - mean_y) * (y - mean_y);
    }
    if sxx <= 0.0 || !sxx.is_finite() {
        return None;
    }
    let beta = sxy / sxx;
    let alpha = mean_y - beta * mean_x;
    let residual: f64 = strategy
        .iter()
        .zip(reference)
        .map(|(y, x)| (y - alpha - beta * x).powi(2))
        .sum();
    let variance = residual / (n - 2.0);
    let exact_fit = residual <= syy * f64::EPSILON;
    let t = |coefficient: f64, error_squared: f64| {
        (!exact_fit)
            .then(|| coefficient / error_squared.sqrt())
            .filter(|t| t.is_finite())
    };
    (beta.is_finite() && alpha.is_finite()).then(|| Regression {
        observations,
        beta,
        alpha,
        beta_t: t(beta, variance / sxx),
        alpha_t: t(alpha, variance * (1.0 / n + mean_x * mean_x / sxx)),
    })
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Drawdown {
    pub depth: String,
    pub peak_bar: usize,
    pub trough_bar: usize,
    pub underwater_bars: usize,
    pub recovered: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Month {
    pub month: String,
    pub net: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Tails {
    pub max_drawdown: Drawdown,
    pub longest_underwater_bars: usize,
    pub worst_month: Month,
    pub expected_shortfall_level: String,
    pub expected_shortfall_bars: usize,
    pub expected_shortfall: String,
}

#[derive(Debug, thiserror::Error)]
pub enum TailError {
    #[error("tail metrics need at least one bar and one end time per bar")]
    Input,
    #[error("expected shortfall level must be in (0, 1)")]
    Level,
    #[error(transparent)]
    Decimal(#[from] NumError),
}

pub const EXPECTED_SHORTFALL_EXPONENT: i32 = -18;

pub fn tails(net: &[Dec], end_ms: &[u64], level: &Dec) -> Result<Tails, TailError> {
    if net.is_empty() || net.len() != end_ms.len() {
        return Err(TailError::Input);
    }
    let zero = Dec::parse("0")?;
    if !level.compare(&zero).is_gt() || !level.compare(&Dec::parse("1")?).is_lt() {
        return Err(TailError::Level);
    }
    let mut cumulative = zero;
    let (mut peak, mut peak_bar) = (zero, 0);
    let mut worst = (zero, 0, 0);
    let mut longest = 0;
    let mut recovery = None;
    for (index, value) in net.iter().enumerate() {
        let bar = index + 1;
        cumulative = cumulative.checked_add(value)?;
        if !cumulative.compare(&peak).is_lt() {
            if worst.1 == peak_bar && recovery.is_none() && worst.0.compare(&zero).is_gt() {
                recovery = Some(bar);
            }
            longest = longest.max(bar - peak_bar - 1);
            (peak, peak_bar) = (cumulative, bar);
            continue;
        }
        let depth = peak.checked_sub(&cumulative)?;
        if depth.compare(&worst.0).is_gt() {
            worst = (depth, peak_bar, bar);
            recovery = None;
        }
    }
    longest = longest.max(net.len() - peak_bar);
    let flat = worst.0.compare(&zero).is_eq();
    let max_drawdown = Drawdown {
        depth: worst.0.to_canonical_string(),
        peak_bar: worst.1,
        trough_bar: worst.2,
        underwater_bars: match recovery {
            _ if flat => 0,
            Some(bar) => bar - worst.1 - 1,
            None => net.len() - worst.1,
        },
        recovered: flat || recovery.is_some(),
    };

    let mut months: Vec<(String, Dec)> = Vec::new();
    for (value, end) in net.iter().zip(end_ms) {
        let month = utc_month(*end);
        match months.last_mut() {
            Some((last, total)) if *last == month => *total = total.checked_add(value)?,
            _ => months.push((month, *value)),
        }
    }
    let worst_month = months
        .into_iter()
        .reduce(|best, next| {
            if next.1.compare(&best.1).is_lt() {
                next
            } else {
                best
            }
        })
        .map(|(month, net)| Month {
            month,
            net: net.to_canonical_string(),
        })
        .ok_or(TailError::Input)?;

    let mut sorted = net.to_vec();
    sorted.sort_by(Dec::compare);
    let count = level
        .checked_mul(&Dec::parse(&net.len().to_string())?)?
        .quantize(0, RoundingMode::Ceiling)?
        .to_canonical_string()
        .parse::<usize>()
        .map_err(|_| TailError::Input)?
        .clamp(1, net.len());
    let sum = sorted
        .get(..count)
        .ok_or(TailError::Input)?
        .iter()
        .try_fold(zero, |sum, value| sum.checked_add(value))?;
    let shortfall = sum.div_round(
        &Dec::parse(&count.to_string())?,
        EXPECTED_SHORTFALL_EXPONENT,
        RoundingMode::Floor,
    )?;
    Ok(Tails {
        max_drawdown,
        longest_underwater_bars: longest,
        worst_month,
        expected_shortfall_level: level.to_canonical_string(),
        expected_shortfall_bars: count,
        expected_shortfall: shortfall.to_canonical_string(),
    })
}

pub fn utc_month(ms: u64) -> String {
    let z = ms / 86_400_000 + 719_468;
    let day_of_era = z % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + z / 146_097 * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}")
}

#[cfg(test)]
#[path = "exposure_test.rs"]
mod tests;
