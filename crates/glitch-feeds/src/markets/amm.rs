pub(super) mod state;

use num_bigint::BigUint;

use super::{Dec, Quote, ROUND, Result, Value, json, offset_bps, text};

pub(super) const SIZES: [&str; 5] = ["0.01", "0.1", "1", "10", "100"];

pub(super) fn decimal_units(amount: &BigUint, decimals: usize) -> Result<Dec> {
    Ok(Dec::parse(&decimal_text(amount, decimals))?)
}

fn decimal_text(amount: &BigUint, decimals: usize) -> String {
    let digits = format!("{amount:0width$}", width = decimals + 1);
    let (whole, fraction) = digits.split_at(digits.len() - decimals);
    format!("{whole}.{fraction}")
}

fn base_units(size: Dec) -> Result<u128> {
    let scale = Dec::parse("1000000000000000000")?;
    Ok(text(size.mul_round(&scale, 0, ROUND)?).parse()?)
}

fn price_ratio(numerator: BigUint, denominator: &BigUint) -> Result<Dec> {
    decimal_units(&round_ratio(numerator * 10u128.pow(20), denominator), 8)
}

fn round_ratio(scaled: BigUint, denominator: &BigUint) -> BigUint {
    (scaled * 2u8 + denominator) / (denominator * 2u8)
}

pub(super) struct Pool {
    pub(super) base: BigUint,
    pub(super) counter: BigUint,
}

impl Pool {
    pub(super) fn mid(&self) -> Result<Dec> {
        price_ratio(self.counter.clone(), &self.base)
    }

    pub(super) fn quote(&self, size: Dec) -> Result<(Quote, Quote)> {
        self.quote_atomic(&BigUint::from(base_units(size)?))
    }

    pub(super) fn quote_views(&self, size: Dec) -> Result<(Value, Value)> {
        let amount = BigUint::from(base_units(size)?);
        let (bid, ask) = self.quote_atomic(&amount)?;
        let view = |quote: Quote, buy: bool| -> Result<Value> {
            let priced = matches!(quote, Quote::Priced { .. });
            let mut view = quote.view();
            let fields = view.as_object_mut().ok_or("expected a quote object")?;
            fields.insert(
                "direction".into(),
                json!(if buy { "buy_base" } else { "sell_base" }),
            );
            if priced {
                let remaining = if buy {
                    &self.base - &amount
                } else {
                    &self.base + &amount
                };
                let base_squared = &self.base * &self.base;
                let remaining_squared = &remaining * &remaining;
                let change = if buy {
                    base_squared - &remaining_squared
                } else {
                    &remaining_squared - base_squared
                };
                let impact = round_ratio(change * 10_u64.pow(10), &remaining_squared);
                let sign = if buy || impact.bits() == 0 { "" } else { "-" };
                fields.insert(
                    "price_impact_bps".into(),
                    json!(format!("{sign}{}", decimal_text(&impact, 6))),
                );
            }
            Ok(view)
        };
        Ok((view(bid, false)?, view(ask, true)?))
    }

    fn quote_atomic(&self, base: &BigUint) -> Result<(Quote, Quote)> {
        let sell = |multiplier: u32| {
            let input = base * multiplier;
            &self.counter * &input / (&self.base * 1000u32 + input)
        };
        let bid = priced(sell(997), sell(1000), base)?;
        let ask = if base < &self.base {
            let buy = |multiplier: u32| {
                &self.counter * base * 1000u32 / ((&self.base - base) * multiplier) + 1u32
            };
            priced(buy(997), buy(1000), base)?
        } else {
            Quote::Insufficient(size_on_api(&(&self.base - 1u8))?)
        };
        Ok((bid, ask))
    }

    pub(super) fn depth_side(&self, mid: Dec, buy: bool) -> Result<Vec<Value>> {
        let mut points = Vec::new();
        for size in SIZES {
            let size = Dec::parse(size)?;
            let units = BigUint::from(base_units(size)?);
            if buy && units >= self.base {
                break;
            }
            let remaining = if buy {
                &self.base - units
            } else {
                &self.base + units
            };
            let price = price_ratio(&self.base * &self.counter, &(&remaining * &remaining))?;
            points.push(depth_point(size, price, mid)?);
        }
        Ok(points)
    }
}

fn priced(net: BigUint, gross: BigUint, base: &BigUint) -> Result<Quote> {
    if net.bits() == 0 {
        return Ok(Quote::Unavailable("not_supported"));
    }
    let net = price_ratio(net, base)?;
    if net.compare(&Dec::parse("0")?).is_eq() {
        return Ok(Quote::Unavailable("not_supported"));
    }
    Ok(Quote::Priced {
        net,
        gross: price_ratio(gross, base)?,
    })
}

fn size_on_api(base: &BigUint) -> Result<Dec> {
    decimal_units(&(base / 10u64.pow(10)), 8)
}

fn depth_point(size: Dec, price: Dec, mid: Dec) -> Result<Value> {
    Ok(json!({
        "offset_bps": text(offset_bps(price.checked_sub(&mid)?, mid)?),
        "price": text(price), "cumulative_size": text(size),
    }))
}
