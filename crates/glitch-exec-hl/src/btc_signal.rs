use glitch_indicators::{Ema, EmaSeed, SessionVwap};
use glitch_num::Dec;
use glitch_risk::account::check_bounded;

pub(crate) const STEP_MS: i64 = 180_000;
pub(crate) const DAY_MS: i64 = 86_400_000;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Short,
    Flat,
    Long,
}

impl From<std::cmp::Ordering> for Direction {
    fn from(ordering: std::cmp::Ordering) -> Self {
        match ordering {
            std::cmp::Ordering::Less => Self::Short,
            std::cmp::Ordering::Equal => Self::Flat,
            std::cmp::Ordering::Greater => Self::Long,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Strategy {
    EmaVwap3,
    Momentum20,
}

#[derive(Clone, Copy, Debug)]
pub struct Candle {
    pub start_ms: i64,
    pub open: Dec,
    pub high: Dec,
    pub low: Dec,
    pub close: Dec,
    pub volume: Dec,
    pub trades: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct EmaVwap {
    pub ema: Dec,
    pub vwap: Dec,
}

#[derive(Clone, Copy, Debug)]
pub struct Signal {
    pub bar_end_ms: i64,
    pub entry: Direction,
    pub target: Option<Direction>,
    pub ema_vwap: Option<EmaVwap>,
}

pub fn evaluate(strategy: Strategy, candles: &[Candle]) -> Result<Vec<Signal>> {
    validate(candles)?;
    match strategy {
        Strategy::EmaVwap3 => ema_vwap(candles),
        Strategy::Momentum20 => Ok(momentum(candles)),
    }
}

fn validate(candles: &[Candle]) -> Result<()> {
    let [first, _, _, ..] = candles else {
        return Err("at least three candles are required".into());
    };
    let mut expected = first.start_ms;
    for candle in candles {
        if candle.start_ms < 0 || candle.start_ms % STEP_MS != 0 || candle.start_ms != expected {
            return Err("candles must be aligned, ordered and contiguous".into());
        }
        expected = expected
            .checked_add(STEP_MS)
            .ok_or("candle timestamp overflow")?;
        for price in [candle.open, candle.high, candle.low, candle.close] {
            check_bounded(price, "candle price", true)?;
            if price.compare(&candle.low).is_lt() || price.compare(&candle.high).is_gt() {
                return Err("invalid candle price range".into());
            }
        }
        check_bounded(candle.volume, "candle volume", true)?;
        if candle.trades == 0 {
            return Err("candle has no trades".into());
        }
    }
    Ok(())
}

fn momentum(candles: &[Candle]) -> Vec<Signal> {
    let mut previous = Direction::Flat;
    candles
        .iter()
        .enumerate()
        .map(|(index, candle)| {
            let target = index
                .checked_sub(20)
                .and_then(|reference| candles.get(reference))
                .map_or(Direction::Flat, |reference| {
                    candle.close.compare(&reference.close).into()
                });
            let entry = if target == previous {
                Direction::Flat
            } else {
                target
            };
            previous = target;
            Signal {
                bar_end_ms: candle.start_ms + STEP_MS,
                entry,
                target: Some(target),
                ema_vwap: None,
            }
        })
        .collect()
}

fn ema_vwap(candles: &[Candle]) -> Result<Vec<Signal>> {
    let mut ema = Ema::new(3, EmaSeed::Mean)?;
    let mut vwap = SessionVwap::new(DAY_MS)?;
    let mut previous = Direction::Flat;
    candles
        .iter()
        .enumerate()
        .map(|(index, candle)| {
            ema.update(candle.start_ms, candle.close)?;
            vwap.update(
                candle.start_ms,
                candle.high,
                candle.low,
                candle.close,
                candle.volume,
            )?;
            let average = ema.warmup_value()?;
            let direction: Direction = vwap.compare(average)?.into();
            let entry = if index >= 3 && direction != previous {
                direction
            } else {
                Direction::Flat
            };
            previous = direction;
            Ok(Signal {
                bar_end_ms: candle.start_ms + STEP_MS,
                entry,
                target: None,
                ema_vwap: Some(EmaVwap {
                    ema: average,
                    vwap: vwap.value()?,
                }),
            })
        })
        .collect()
}
