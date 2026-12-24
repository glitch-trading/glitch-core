use glitch_num::{Dec, NumError, RoundingMode};
pub use glitch_risk::paper::{ImpactModel, VolatilityTarget};

const HOUR: u64 = 3_600_000;
const SCALE: i32 = -24;
const ROUND: RoundingMode = RoundingMode::HalfEven;
mod adapter;
mod margin;
pub use adapter::{CandleEngine, CandleFeed, CandlePipeline, LeveragedCandleEngine};
pub use margin::{MarginMode, MarginSpec, MarginTier};

pub const ENGINE_ID: &str = "hourly-paper-v1";
pub const MODELED_ENGINE_ID: &str = "hourly-paper-v2";
pub const LEVERAGED_ENGINE_ID: &str = "hourly-paper-v3";
pub const LIMITS_ENGINE_ID: &str = "hourly-paper-v4";
pub const LEVERAGED_MODELED_ENGINE_ID: &str = "hourly-paper-v5";
const HOURS_PER_YEAR: u32 = 365 * 24;

#[derive(Debug)]
pub struct VolatilitySizing {
    pub target: VolatilityTarget,
    pub seed_variance: Dec,
    pub annual_excess_return: Dec,
}

#[derive(Debug, Default)]
pub struct PaperModels {
    pub volatility_target: Option<VolatilitySizing>,
    pub impact: Option<ImpactModel>,
    pub exit_limits: Option<ExitLimits>,
}

#[derive(Clone, Copy, Debug)]
pub struct ExitLimits {
    pub stop_loss_pct: Option<Dec>,
    pub take_profit_pct: Option<Dec>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitExit {
    StopLoss,
    TakeProfit,
}

#[derive(Clone, Copy, Debug)]
pub struct Bar {
    pub start_ms: u64,
    pub open: Dec,
    pub high: Dec,
    pub low: Dec,
    pub close: Dec,
}

#[derive(Clone, Copy, Debug)]
pub struct Funding {
    pub time_ms: u64,
    pub rate: Dec,
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub initial_cash: Dec,
    pub exposure: Dec,
    pub min_notional: Dec,
    pub size_decimals: u8,
    pub fee_bps: Dec,
    pub slippage_bps: Dec,
    pub credit_funding: bool,
}

#[derive(Debug)]
pub struct Fill {
    pub time_ms: u64,
    pub direction: i8,
    pub quantity: Dec,
    pub price: Dec,
    pub fee: Dec,
    pub impact_cost: Dec,
    pub reduce_only: bool,
    pub exit: Option<LimitExit>,
    pub liquidation: bool,
}

#[derive(Debug)]
pub struct Liquidation {
    pub time_ms: u64,
    pub trigger: Dec,
    pub price: Dec,
    pub at_open: bool,
    pub gap_loss: Dec,
    pub shortfall: Dec,
}

#[derive(Debug)]
pub struct Replay {
    pub engine_id: &'static str,
    pub equity: Vec<Dec>,
    pub fills: Vec<Fill>,
    pub funding_paid: Dec,
    pub skipped_entries: usize,
    pub margin_rejections: usize,
    pub closed_pnl: Vec<Dec>,
    pub stop_and_target_bars: usize,
    pub liquidations: Vec<Liquidation>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid hourly replay inputs")]
    InvalidInput,
    #[error("{0}")]
    ExitLimit(&'static str),
    #[error("insolvent paper account")]
    Insolvent,
    #[error("exposure {exposure} exceeds the venue maximum leverage {max}")]
    Leverage { exposure: String, max: u32 },
    #[error(transparent)]
    Numeric(#[from] NumError),
}

enum Execution<'a> {
    Fill(&'a Fill, Dec),
    Funding(u64, Dec),
}

struct Position {
    direction: i8,
    quantity: Dec,
    entry: Dec,
    reference: Dec,
    cash_before_entry: Dec,
    isolated_margin: Dec,
}

struct Account<'a> {
    cash: Dec,
    position: Option<Position>,
    zero: Dec,
    one: Dec,
    fee: Dec,
    slip: Dec,
    impact: Option<ImpactModel>,
    margin: Option<&'a MarginSpec>,
    liquidation_fee: Dec,
}

fn product(left: Dec, right: Dec) -> Result<Dec, NumError> {
    left.mul_round(&right, SCALE, ROUND)
}

fn beyond(direction: i8, price: &Dec, level: &Dec) -> bool {
    if direction > 0 {
        price.compare(level).is_le()
    } else {
        price.compare(level).is_ge()
    }
}

impl Account<'_> {
    fn price(&self, mark: Dec, direction: i8) -> Result<Dec, NumError> {
        let factor = if direction > 0 {
            self.one.checked_add(&self.slip)?
        } else {
            self.one.checked_sub(&self.slip)?
        };
        product(mark, factor)
    }

    fn impact_cost(&self, notional: Dec) -> Result<Dec, NumError> {
        self.impact
            .as_ref()
            .map_or(Ok(self.zero), |model| model.cost(notional))
    }

    fn pnl(&self, position: &Position, mark: Dec) -> Result<Dec, NumError> {
        let delta = if position.direction > 0 {
            mark.checked_sub(&position.entry)?
        } else {
            position.entry.checked_sub(&mark)?
        };
        product(position.quantity, delta)
    }

    fn equity(&self, mark: Dec) -> Result<Dec, Error> {
        let mut equity = self.cash;
        if let Some(position) = &self.position {
            equity = equity.checked_add(&self.pnl(position, mark)?)?;
        }
        let insolvent = if self.margin.is_some() {
            equity.compare(&self.zero).is_lt()
        } else {
            equity.compare(&self.zero).is_le()
        };
        if insolvent {
            return Err(Error::Insolvent);
        }
        Ok(equity)
    }

    fn check_extreme(
        &mut self,
        bar: &Bar,
        result: &mut Replay,
        record: &mut impl FnMut(Execution<'_>),
    ) -> Result<(), Error> {
        if let Some(position) = &self.position {
            let extreme = if position.direction > 0 {
                bar.low
            } else {
                bar.high
            };
            self.liquidate(bar.start_ms, extreme, bar.open, result, record)?;
            self.equity(extreme)?;
        }
        Ok(())
    }

    fn liquidation(&self, position: &Position) -> Result<Option<(Dec, Dec)>, NumError> {
        let Some(margin) = self.margin else {
            return Ok(None);
        };
        let collateral = match margin.mode {
            MarginMode::Cross => self.cash,
            MarginMode::Isolated => position.isolated_margin,
        };
        Ok(margin
            .liquidation_price(
                position.direction,
                position.quantity,
                position.entry,
                collateral,
            )?
            .map(|trigger| (trigger, collateral)))
    }

    fn liquidate(
        &mut self,
        time_ms: u64,
        extreme: Dec,
        reference: Dec,
        result: &mut Replay,
        record: &mut impl FnMut(Execution<'_>),
    ) -> Result<(), Error> {
        let Some(position) = &self.position else {
            return Ok(());
        };
        let Some((trigger, collateral)) = self.liquidation(position)? else {
            return Ok(());
        };
        if !beyond(position.direction, &extreme, &trigger) {
            return Ok(());
        }
        let at_open = beyond(position.direction, &reference, &trigger);
        let price = if at_open { reference } else { trigger };
        let notional = product(position.quantity, price)?;
        let fee = product(notional, self.liquidation_fee)?;
        let impact_cost = self.impact_cost(notional)?;
        let pnl = self.pnl(position, price)?;
        let gap_loss = self.pnl(position, trigger)?.checked_sub(&pnl)?;
        let remaining = collateral
            .checked_add(&pnl)?
            .checked_sub(&fee)?
            .checked_sub(&impact_cost)?;
        let shortfall = if remaining.compare(&self.zero).is_lt() {
            self.zero.checked_sub(&remaining)?
        } else {
            self.zero
        };
        self.cash = self
            .cash
            .checked_add(&pnl)?
            .checked_sub(&fee)?
            .checked_sub(&impact_cost)?;
        result
            .closed_pnl
            .push(self.cash.checked_sub(&position.cash_before_entry)?);
        let fill = Fill {
            time_ms,
            direction: -position.direction,
            quantity: position.quantity,
            price,
            fee,
            impact_cost,
            reduce_only: true,
            exit: None,
            liquidation: true,
        };
        record(Execution::Fill(&fill, pnl));
        result.fills.push(fill);
        result.liquidations.push(Liquidation {
            time_ms,
            trigger,
            price,
            at_open,
            gap_loss,
            shortfall,
        });
        self.position = None;
        self.equity(price)?;
        Ok(())
    }

    fn settle(&mut self, mark: Dec, event: &Funding, credit: bool) -> Result<Dec, Error> {
        let Some(position) = &self.position else {
            return Ok(self.zero);
        };
        let signed_rate = if position.direction > 0 {
            event.rate
        } else {
            self.zero.checked_sub(&event.rate)?
        };
        let payment = product(product(position.quantity, mark)?, signed_rate)?;
        if !credit && payment.compare(&self.zero).is_lt() {
            return Ok(self.zero);
        }
        if let Some(position) = &mut self.position {
            position.isolated_margin = position.isolated_margin.checked_sub(&payment)?;
        }
        self.cash = self.cash.checked_sub(&payment)?;
        self.equity(mark)?;
        Ok(payment)
    }

    fn close(
        &mut self,
        position: Position,
        time_ms: u64,
        mark: Dec,
        exit: Option<LimitExit>,
        result: &mut Replay,
        record: &mut impl FnMut(Execution<'_>),
    ) -> Result<(), Error> {
        let direction = -position.direction;
        let price = self.price(mark, direction)?;
        let notional = product(position.quantity, price)?;
        let fee = product(notional, self.fee)?;
        let impact_cost = self.impact_cost(notional)?;
        let pnl = self.pnl(&position, price)?;
        self.cash = self
            .cash
            .checked_add(&pnl)?
            .checked_sub(&fee)?
            .checked_sub(&impact_cost)?;
        self.equity(mark)?;
        result
            .closed_pnl
            .push(self.cash.checked_sub(&position.cash_before_entry)?);
        let fill = Fill {
            time_ms,
            direction,
            quantity: position.quantity,
            price,
            fee,
            impact_cost,
            reduce_only: true,
            exit,
            liquidation: false,
        };
        record(Execution::Fill(&fill, pnl));
        result.fills.push(fill);
        Ok(())
    }

    fn limit_exit(
        &mut self,
        bar: &Bar,
        limits: &ExitLimits,
        result: &mut Replay,
        record: &mut impl FnMut(Execution<'_>),
    ) -> Result<Option<i8>, Error> {
        let Some(position) = &self.position else {
            return Ok(None);
        };
        let long = position.direction > 0;
        let hundred = Dec::parse("100")?;
        let level = |pct: Option<Dec>, below: bool| -> Result<Option<(Dec, bool)>, NumError> {
            let Some(pct) = pct else { return Ok(None) };
            let factor = if below {
                hundred.checked_sub(&pct)?
            } else {
                hundred.checked_add(&pct)?
            };
            Ok(Some((position.reference.checked_mul(&factor)?, below)))
        };
        let reached = |price: Dec, level: Option<(Dec, bool)>| -> Result<bool, NumError> {
            let Some((scaled, below)) = level else {
                return Ok(false);
            };
            let ordering = price.checked_mul(&hundred)?.compare(&scaled);
            Ok(if below {
                ordering.is_le()
            } else {
                ordering.is_ge()
            })
        };
        let stop = level(limits.stop_loss_pct, long)?;
        let target = level(limits.take_profit_pct, !long)?;
        let (adverse, favorable) = if long {
            (bar.low, bar.high)
        } else {
            (bar.high, bar.low)
        };
        let at_level = |level: Option<(Dec, bool)>| -> Result<Dec, Error> {
            let (scaled, _) = level.ok_or(Error::InvalidInput)?;
            Ok(scaled.div_round(&hundred, SCALE, ROUND)?)
        };
        let (exit, mark) = if reached(bar.open, stop)? {
            (LimitExit::StopLoss, bar.open)
        } else if reached(bar.open, target)? {
            (LimitExit::TakeProfit, bar.open)
        } else {
            if let Some((trigger, _)) = self.liquidation(position)?
                && beyond(position.direction, &adverse, &trigger)
            {
                let stop_first = match stop {
                    Some((scaled, _)) => {
                        !beyond(position.direction, &scaled, &trigger.checked_mul(&hundred)?)
                    }
                    None => false,
                };
                if !stop_first {
                    return Ok(None);
                }
            }
            match (reached(adverse, stop)?, reached(favorable, target)?) {
                (true, both) => {
                    if both {
                        result.stop_and_target_bars += 1;
                    }
                    (LimitExit::StopLoss, at_level(stop)?)
                }
                (false, true) => (LimitExit::TakeProfit, at_level(target)?),
                (false, false) => return Ok(None),
            }
        };
        let Some(position) = self.position.take() else {
            return Ok(None);
        };
        let direction = position.direction;
        self.close(position, bar.start_ms, mark, Some(exit), result, record)?;
        Ok(Some(direction))
    }

    fn transition(
        &mut self,
        bar: &Bar,
        desired: i8,
        config: Config,
        result: &mut Replay,
        record: &mut impl FnMut(Execution<'_>),
    ) -> Result<(), Error> {
        if let Some(position) = self.position.take() {
            self.close(position, bar.start_ms, bar.open, None, result, record)?;
        }
        if desired == 0 {
            return Ok(());
        }
        let price = self.price(bar.open, desired)?;
        let budget = self
            .cash
            .mul_round(&config.exposure, SCALE, RoundingMode::Floor)?;
        let unit_cost = price.mul_round(
            &self.one.checked_add(&self.fee)?,
            SCALE,
            RoundingMode::Ceiling,
        )?;
        let quantity = budget.div_round(
            &unit_cost,
            -i32::from(config.size_decimals),
            RoundingMode::Down,
        )?;
        let notional = product(quantity, price)?;
        if quantity.compare(&self.zero).is_eq() || notional.compare(&config.min_notional).is_lt() {
            result.skipped_entries += 1;
            return Ok(());
        }
        let isolated_margin = match self.margin {
            Some(margin) if !margin.allows(notional, self.cash)? => {
                result.margin_rejections += 1;
                return Ok(());
            }
            Some(_) => notional.div_round(
                if config.exposure.compare(&self.one).is_gt() {
                    &config.exposure
                } else {
                    &self.one
                },
                SCALE,
                RoundingMode::Floor,
            )?,
            None => self.zero,
        };
        let fee = product(notional, self.fee)?;
        let impact_cost = self.impact_cost(notional)?;
        let cash_before_entry = self.cash;
        self.cash = self.cash.checked_sub(&fee)?.checked_sub(&impact_cost)?;
        self.position = Some(Position {
            direction: desired,
            quantity,
            entry: price,
            reference: bar.open,
            cash_before_entry,
            isolated_margin,
        });
        self.equity(bar.open)?;
        let fill = Fill {
            time_ms: bar.start_ms,
            direction: desired,
            quantity,
            price,
            fee,
            impact_cost,
            reduce_only: false,
            exit: None,
            liquidation: false,
        };
        record(Execution::Fill(&fill, self.zero));
        result.fills.push(fill);
        Ok(())
    }
}

fn validate(
    bars: &[Bar],
    funding: &[Funding],
    signals: &[i8],
    config: Config,
    account: &Account,
    bps: Dec,
) -> Result<(), Error> {
    let (Some(first), Some(last)) = (bars.first(), bars.last()) else {
        return Err(Error::InvalidInput);
    };
    let end = last.start_ms.checked_add(HOUR).ok_or(Error::InvalidInput)?;
    let zero = account.zero;
    if bars.len() < 2
        || bars.len() != signals.len()
        || signals.iter().any(|signal| !(-1..=1).contains(signal))
        || config.size_decimals > 6
        || [config.initial_cash, config.exposure, config.min_notional]
            .iter()
            .any(|v| v.compare(&zero).is_le())
        || (account.margin.is_none() && config.exposure.compare(&account.one).is_gt())
        || config.fee_bps.compare(&zero).is_lt()
        || config.slippage_bps.compare(&zero).is_lt()
        || config
            .fee_bps
            .checked_add(&config.slippage_bps)?
            .compare(&bps)
            .is_ge()
    {
        return Err(Error::InvalidInput);
    }
    if let Some(margin) = account.margin {
        let max = margin.max_leverage();
        if config
            .exposure
            .compare(&Dec::parse(&max.to_string())?)
            .is_gt()
        {
            return Err(Error::Leverage {
                exposure: config.exposure.to_canonical_string(),
                max,
            });
        }
    }

    let mut expected = first.start_ms;
    for bar in bars {
        if bar.start_ms != expected
            || bar.low.compare(&zero).is_le()
            || [bar.open, bar.close]
                .iter()
                .any(|v| v.compare(&bar.low).is_lt() || v.compare(&bar.high).is_gt())
        {
            return Err(Error::InvalidInput);
        }
        expected = expected.checked_add(HOUR).ok_or(Error::InvalidInput)?;
    }
    let mut next = first.start_ms;
    for event in funding {
        if event.time_ms < next || event.time_ms >= end {
            return Err(Error::InvalidInput);
        }
        next = event.time_ms + 1;
    }
    Ok(())
}

pub fn simulate(
    bars: &[Bar],
    funding: &[Funding],
    signals: &[i8],
    config: Config,
) -> Result<Replay, Error> {
    simulate_with_models(bars, funding, signals, config, PaperModels::default())
}

pub fn simulate_with_models(
    bars: &[Bar],
    funding: &[Funding],
    signals: &[i8],
    config: Config,
    models: PaperModels,
) -> Result<Replay, Error> {
    simulate_recorded(bars, funding, signals, config, models, None, |_| {})
}

pub fn simulate_leveraged(
    bars: &[Bar],
    funding: &[Funding],
    signals: &[i8],
    config: Config,
    margin: &MarginSpec,
) -> Result<Replay, Error> {
    simulate_leveraged_with_models(
        bars,
        funding,
        signals,
        config,
        PaperModels::default(),
        margin,
    )
}

pub fn simulate_leveraged_with_models(
    bars: &[Bar],
    funding: &[Funding],
    signals: &[i8],
    config: Config,
    models: PaperModels,
    margin: &MarginSpec,
) -> Result<Replay, Error> {
    simulate_recorded(bars, funding, signals, config, models, Some(margin), |_| {})
}

fn simulate_recorded(
    bars: &[Bar],
    funding: &[Funding],
    signals: &[i8],
    config: Config,
    models: PaperModels,
    margin: Option<&MarginSpec>,
    record: impl FnMut(Execution<'_>),
) -> Result<Replay, Error> {
    if margin.is_some() && models.exit_limits.is_some() {
        return Err(Error::InvalidInput);
    }
    replay(bars, funding, signals, config, models, margin, record)
}

fn validate_limits(limits: &ExitLimits) -> Result<(), Error> {
    let zero = Dec::parse("0")?;
    let hundred = Dec::parse("100")?;
    let fields = [
        (
            limits.stop_loss_pct,
            "exit limit stop_loss_pct must be in (0, 100]",
        ),
        (
            limits.take_profit_pct,
            "exit limit take_profit_pct must be in (0, 100]",
        ),
    ];
    if fields.iter().all(|(pct, _)| pct.is_none()) {
        return Err(Error::ExitLimit(
            "exit limits declare neither stop_loss_pct nor take_profit_pct",
        ));
    }
    for (pct, message) in fields {
        if pct.is_some_and(|pct| pct.compare(&zero).is_le() || pct.compare(&hundred).is_gt()) {
            return Err(Error::ExitLimit(message));
        }
    }
    Ok(())
}

fn replay(
    bars: &[Bar],
    funding: &[Funding],
    signals: &[i8],
    config: Config,
    models: PaperModels,
    margin: Option<&MarginSpec>,
    mut record: impl FnMut(Execution<'_>),
) -> Result<Replay, Error> {
    let zero = Dec::parse("0")?;
    let one = Dec::parse("1")?;
    let bps = Dec::parse("10000")?;
    let limits = models.exit_limits;
    limits.as_ref().map(validate_limits).transpose()?;
    let modeled = models.volatility_target.is_some() || models.impact.is_some();
    let engine_id = match (margin.is_some(), limits.is_some(), modeled) {
        (true, _, true) => LEVERAGED_MODELED_ENGINE_ID,
        (true, _, false) => LEVERAGED_ENGINE_ID,
        (false, true, _) => LIMITS_ENGINE_ID,
        (false, false, true) => MODELED_ENGINE_ID,
        (false, false, false) => ENGINE_ID,
    };
    let mut account = Account {
        cash: config.initial_cash,
        position: None,
        zero,
        one,
        fee: config.fee_bps.div_round(&bps, SCALE, ROUND)?,
        slip: config.slippage_bps.div_round(&bps, SCALE, ROUND)?,
        impact: models.impact,
        margin,
        liquidation_fee: margin.map_or(Ok(zero), |margin| {
            margin.liquidation_fee_bps.div_round(&bps, SCALE, ROUND)
        })?,
    };
    validate(bars, funding, signals, config, &account, bps)?;
    let sizing = models.volatility_target;
    let mut variance = sizing.as_ref().map_or(zero, |model| model.seed_variance);
    if sizing.is_some() && variance.compare(&zero).is_le() {
        return Err(Error::InvalidInput);
    }
    let mut prior_close: Option<Dec> = None;
    let mut result = Replay {
        engine_id,
        equity: vec![config.initial_cash],
        fills: Vec::new(),
        funding_paid: zero,
        skipped_entries: 0,
        margin_rejections: 0,
        closed_pnl: Vec::new(),
        stop_and_target_bars: 0,
        liquidations: Vec::new(),
    };
    let mut previous = 0;
    let mut blocked = 0;
    let mut prior_signal = 0;
    let mut funding = funding.iter().peekable();
    let mut bars = bars.iter().zip(signals).peekable();
    while let Some((bar, signal)) = bars.next() {
        account.liquidate(bar.start_ms, bar.open, bar.open, &mut result, &mut record)?;
        account.equity(bar.open)?;
        if let Some(event) = funding.next_if(|event| event.time_ms == bar.start_ms) {
            let paid = account.settle(bar.open, event, config.credit_funding)?;
            result.funding_paid = result.funding_paid.checked_add(&paid)?;
            if paid.compare(&zero).is_ne() {
                record(Execution::Funding(event.time_ms, paid));
            }
        }
        let mut desired = if bars.peek().is_some() {
            prior_signal
        } else {
            0
        };
        if desired != blocked {
            blocked = 0;
        } else {
            desired = 0;
        }
        if desired != previous {
            let mut entry_config = config;
            if let Some(model) = &sizing
                && desired != 0
            {
                let weight = model.target.weight(
                    variance,
                    &[],
                    HOURS_PER_YEAR,
                    model.annual_excess_return,
                )?;
                if weight.compare(&entry_config.exposure).is_lt() {
                    entry_config.exposure = weight;
                }
            }
            account.transition(bar, desired, entry_config, &mut result, &mut record)?;
        }
        previous = desired;
        prior_signal = *signal;
        if let Some(limits) = &limits
            && let Some(direction) = account.limit_exit(bar, limits, &mut result, &mut record)?
        {
            blocked = direction;
            previous = 0;
        }

        account.check_extreme(bar, &mut result, &mut record)?;
        while let Some(event) = funding.next_if(|event| event.time_ms < bar.start_ms + HOUR) {
            let paid = account.settle(bar.open, event, config.credit_funding)?;
            result.funding_paid = result.funding_paid.checked_add(&paid)?;
            if paid.compare(&zero).is_ne() {
                record(Execution::Funding(event.time_ms, paid));
            }
        }
        account.check_extreme(bar, &mut result, &mut record)?;
        result.equity.push(account.equity(bar.close)?);
        if let Some(model) = &sizing
            && bars.peek().is_some()
        {
            if let Some(close) = prior_close {
                let sample = bar
                    .close
                    .checked_sub(&close)?
                    .div_round(&close, SCALE, ROUND)?;
                variance = model.target.period_variance(variance, &[sample])?;
            }
            prior_close = Some(bar.close);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::{
        Bar, Config, Error, ExitLimits, HOUR, ImpactModel, LEVERAGED_ENGINE_ID,
        LEVERAGED_MODELED_ENGINE_ID, LimitExit, MarginMode, MarginSpec, MarginTier, PaperModels,
        Replay, replay, simulate_recorded,
    };
    use glitch_num::Dec;

    fn dec(text: &str) -> Result<Dec, Error> {
        Ok(Dec::parse(text)?)
    }

    fn bars(shock: [&str; 4]) -> Result<Vec<Bar>, Error> {
        let flat = ["100", "101", "99", "100"];
        [flat, flat, shock, flat]
            .iter()
            .zip(0..)
            .map(|([open, high, low, close], index)| {
                Ok(Bar {
                    start_ms: index * HOUR,
                    open: dec(open)?,
                    high: dec(high)?,
                    low: dec(low)?,
                    close: dec(close)?,
                })
            })
            .collect()
    }

    fn config() -> Result<Config, Error> {
        Ok(Config {
            initial_cash: dec("100")?,
            exposure: dec("10")?,
            min_notional: dec("10")?,
            size_decimals: 2,
            fee_bps: dec("10")?,
            slippage_bps: dec("0")?,
            credit_funding: true,
        })
    }

    fn margin(mode: MarginMode) -> Result<MarginSpec, Error> {
        let tiers = [MarginTier {
            lower_bound: dec("0")?,
            max_leverage: 40,
        }];
        MarginSpec::hyperliquid(mode, &tiers, dec("50")?)
    }

    fn limits(stop: &str, target: Option<&str>) -> Result<PaperModels, Error> {
        Ok(PaperModels {
            exit_limits: Some(ExitLimits {
                stop_loss_pct: Some(dec(stop)?),
                take_profit_pct: target.map(dec).transpose()?,
            }),
            ..PaperModels::default()
        })
    }

    fn unguarded(
        shock: [&str; 4],
        signal: i8,
        mode: MarginMode,
        stop: &str,
        target: Option<&str>,
    ) -> Result<Replay, Error> {
        replay(
            &bars(shock)?,
            &[],
            &[signal; 4],
            config()?,
            limits(stop, target)?,
            Some(&margin(mode)?),
            |_| {},
        )
    }

    #[test]
    fn engine_refuses_margin_with_exit_limits() -> Result<(), Error> {
        let result = simulate_recorded(
            &bars(["100", "101", "99", "100"])?,
            &[],
            &[1; 4],
            config()?,
            limits("5", None)?,
            Some(&margin(MarginMode::Cross)?),
            |_| {},
        );
        assert!(matches!(result, Err(Error::InvalidInput)));
        Ok(())
    }

    #[test]
    fn leverage_with_limits_and_paper_models_keeps_the_stop_and_records_impact() -> Result<(), Error>
    {
        let spec = margin(MarginMode::Cross)?;
        let run = |models: PaperModels| {
            replay(
                &bars(["100", "101", "90", "95"])?,
                &[],
                &[1; 4],
                config()?,
                models,
                Some(&spec),
                |_| {},
            )
        };
        assert_eq!(run(limits("5", None)?)?.engine_id, LEVERAGED_ENGINE_ID);
        let modeled = || {
            Ok::<_, Error>(PaperModels {
                impact: Some(ImpactModel::new(dec("1")?, dec("0.1")?, dec("9990000")?)?),
                ..limits("5", None)?
            })
        };
        let replay = run(modeled()?)?;
        assert_eq!(replay.engine_id, LEVERAGED_MODELED_ENGINE_ID);
        let [entry, exit] = replay.fills.as_slice() else {
            return Err(Error::InvalidInput);
        };
        assert_eq!(exit.exit, Some(LimitExit::StopLoss));
        assert!(!exit.liquidation);
        assert!(entry.impact_cost.compare(&dec("0")?).is_gt());
        assert!(exit.impact_cost.compare(&dec("0")?).is_gt());
        assert!(replay.liquidations.is_empty());
        let refused = simulate_recorded(
            &bars(["100", "101", "90", "95"])?,
            &[],
            &[1; 4],
            config()?,
            modeled()?,
            Some(&spec),
            |_| {},
        );
        assert!(matches!(refused, Err(Error::InvalidInput)));
        Ok(())
    }

    #[test]
    fn stop_nearer_the_open_than_liquidation_fires_first() -> Result<(), Error> {
        for mode in [MarginMode::Cross, MarginMode::Isolated] {
            let replay = unguarded(["100", "101", "90", "95"], 1, mode, "5", None)?;
            let [_, exit] = replay.fills.as_slice() else {
                return Err(Error::InvalidInput);
            };
            assert_eq!(exit.exit, Some(LimitExit::StopLoss));
            assert!(!exit.liquidation);
            assert!(exit.price.compare(&dec("95")?).is_eq());
            assert!(replay.liquidations.is_empty());
        }
        Ok(())
    }

    #[test]
    fn liquidation_nearer_the_open_than_the_stop_fires_first() -> Result<(), Error> {
        for (mode, trigger) in [
            (MarginMode::Cross, "91.230369610116445559483535"),
            (MarginMode::Isolated, "91.139240506329113924050633"),
        ] {
            let replay = unguarded(["100", "103", "90", "95"], 1, mode, "10", Some("2"))?;
            let [_, exit] = replay.fills.as_slice() else {
                return Err(Error::InvalidInput);
            };
            assert!(exit.liquidation, "{mode:?}");
            assert_eq!(exit.exit, None);
            assert!(
                exit.price.compare(&dec(trigger)?).is_eq(),
                "{mode:?} {}",
                exit.price.to_canonical_string()
            );
            assert_eq!(replay.fills.len(), 2);
            assert_eq!(replay.stop_and_target_bars, 0);
        }
        Ok(())
    }

    #[test]
    fn short_stop_beyond_liquidation_yields_to_the_liquidation() -> Result<(), Error> {
        let replay = unguarded(
            ["100", "110", "99", "105"],
            -1,
            MarginMode::Cross,
            "10",
            None,
        )?;
        let [_, exit] = replay.fills.as_slice() else {
            return Err(Error::InvalidInput);
        };
        assert!(exit.liquidation);
        assert!(exit.price.compare(&dec("110")?).is_lt());
        let stopped = unguarded(
            ["100", "110", "99", "105"],
            -1,
            MarginMode::Cross,
            "5",
            None,
        )?;
        assert_eq!(
            stopped.fills.get(1).and_then(|fill| fill.exit),
            Some(LimitExit::StopLoss)
        );
        assert!(stopped.liquidations.is_empty());
        Ok(())
    }
}
