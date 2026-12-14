use num_bigint::{BigInt, BigUint, Sign};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    ETH, Failure, Read, RpcResult, SELECTOR as EXACT_INPUT, USDC, address, quantity, read,
    rpc::{Transport, valid_endpoint},
    swaps::{signed_word, valid_hash},
};

pub(crate) const CHAIN_ID: u64 = 1;
const QUOTER_V2: &str = "0x61ffe014ba17989e743c5f6cb21bf9697530b21e";
const EXACT_OUTPUT: &str = "bd21704a";
const FACTORY: &str = "0xc45a0155";
const TOKEN0: &str = "0x0dfe1681";
const TOKEN1: &str = "0xd21220a7";
const FEE: &str = "0xddca3f43";
const RESERVES: &str = "0x0902f1ac";
const SLOT0: &str = "0x3850c7bd";
const LIQUIDITY: &str = "0x1a686502";
const V2_SWAP: &str = "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822";
const V3_SWAP: &str = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67";
const MAX_LOGS: usize = 512;
const PRICE_SCALE: u32 = 12;
const WHOLE_DIGITS: u32 = 18;
pub(crate) const SIZES: [(&str, i32); 5] =
    [("0.01", -2), ("0.1", -1), ("1", 0), ("10", 1), ("100", 2)];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) symbol: &'static str,
    pub(crate) asset: &'static str,
    pub(crate) address: &'static str,
    pub(crate) decimals: u32,
}

impl Token {
    pub(crate) fn identity_view(self) -> Value {
        json!({"id": self.address, "decimals": self.decimals})
    }
}

pub(crate) const WETH: Token = Token {
    symbol: "WETH",
    asset: "ETH",
    address: ETH,
    decimals: 18,
};
pub(crate) const USDC_TOKEN: Token = Token {
    symbol: "USDC",
    asset: "USDC",
    address: USDC,
    decimals: 6,
};
const PAIRS: [(&str, Token, Token); 1] = [("WETH/USDC", WETH, USDC_TOKEN)];

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Protocol {
    UniswapV2,
    SushiswapV2,
    UniswapV3,
}

impl Protocol {
    fn factory(self) -> &'static str {
        match self {
            Self::UniswapV2 => "0x5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f",
            Self::SushiswapV2 => "0xc0aee478e3658e2610c5f7a4a2e1777ce9e4f2ac",
            Self::UniswapV3 => "0x1f98431c8ad98523631ae4a59f267346ea31f984",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::UniswapV2 => "Uniswap v2",
            Self::SushiswapV2 => "SushiSwap",
            Self::UniswapV3 => "Uniswap v3",
        }
    }

    pub(crate) fn concentrated(self) -> bool {
        matches!(self, Self::UniswapV3)
    }
}

#[derive(Clone)]
pub(crate) struct Pool {
    pub(crate) id: String,
    pub(crate) protocol: Protocol,
    pub(crate) address: String,
    pub(crate) pair: &'static str,
    pub(crate) base: Token,
    pub(crate) quote: Token,
    pub(crate) fee_pips: u32,
}

impl Pool {
    pub(crate) fn new(
        id: &str,
        protocol: Protocol,
        contract: &str,
        pair: &str,
        fee_pips: Option<u32>,
    ) -> Result<Self, String> {
        if id.is_empty()
            || id.len() > 64
            || !id.starts_with(|c: char| c.is_ascii_lowercase())
            || !id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err(format!(
                "pool id {id:?} must be 1-64 lowercase letters, digits or hyphens"
            ));
        }
        if address(contract).is_none() {
            return Err(format!("pool {id} address is not a 20-byte hex address"));
        }
        let (pair, base, quote) = PAIRS
            .into_iter()
            .find(|(name, ..)| *name == pair)
            .ok_or_else(|| {
                let allowed = PAIRS.map(|(name, ..)| name).join(", ");
                format!("pool {id} pair {pair:?} is not supported; allowed: {allowed}")
            })?;
        let fee_pips = match (protocol.concentrated(), fee_pips) {
            (true, Some(fee @ (100 | 500 | 3000 | 10_000))) => fee,
            (true, _) => {
                return Err(format!(
                    "pool {id} needs fee_pips of 100, 500, 3000 or 10000"
                ));
            }
            (false, None) => 3000,
            (false, Some(_)) => {
                return Err(format!(
                    "pool {id}: fee_pips applies only to uniswap-v3 pools"
                ));
            }
        };
        Ok(Self {
            id: id.into(),
            protocol,
            address: contract.to_ascii_lowercase(),
            pair,
            base,
            quote,
            fee_pips,
        })
    }

    fn base_is_token0(&self) -> bool {
        self.base.address < self.quote.address
    }
}

pub(crate) fn check_endpoint(raw: &str) -> bool {
    valid_endpoint(raw)
}

pub(crate) fn connect(
    endpoint: &str,
    pools: &[Pool],
) -> RpcResult<impl FnMut(Value) -> RpcResult<Value>> {
    let contracts = pools
        .iter()
        .map(|pool| pool.address.as_str())
        .chain([QUOTER_V2]);
    let mut transport = Transport::new(CHAIN_ID, endpoint, contracts)?;
    Ok(move |request| transport.request(request))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Head {
    pub(crate) number: u64,
    pub(crate) hash: String,
    pub(crate) parent: String,
    pub(crate) time_ms: i64,
}

pub(crate) fn chain_id(rpc: &mut impl FnMut(Value) -> RpcResult<Value>) -> RpcResult<u64> {
    quantity(Some(&read(rpc, Read::ChainId, json!([]))?))
}

pub(crate) fn head_number(rpc: &mut impl FnMut(Value) -> RpcResult<Value>) -> RpcResult<u64> {
    quantity(Some(&read(rpc, Read::BlockNumber, json!([]))?))
}

pub(crate) fn header(
    rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
    number: u64,
) -> RpcResult<Head> {
    let header = read(rpc, Read::Block, json!([format!("0x{number:x}"), false]))?;
    if quantity(header.get("number"))? != number {
        return Err(Failure::InvalidResponse);
    }
    let hash = |field: &str| {
        header
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| valid_hash(value))
            .map(str::to_ascii_lowercase)
            .ok_or(Failure::InvalidResponse)
    };
    let time_ms = quantity(header.get("timestamp"))?
        .checked_mul(1000)
        .and_then(|time| i64::try_from(time).ok())
        .ok_or(Failure::InvalidResponse)?;
    Ok(Head {
        number,
        hash: hash("hash")?,
        parent: hash("parentHash")?,
        time_ms,
    })
}

fn words(data: Option<&str>, count: usize) -> RpcResult<Vec<BigUint>> {
    let hex = data
        .and_then(|data| data.strip_prefix("0x"))
        .filter(|hex| hex.len() == 64 * count && hex.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or(Failure::InvalidResponse)?;
    let (chunks, _) = hex.as_bytes().as_chunks::<64>();
    chunks
        .iter()
        .map(|word| BigUint::parse_bytes(word, 16).ok_or(Failure::InvalidResponse))
        .collect()
}

fn call(
    rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
    to: &str,
    data: &str,
    head: &Head,
    count: usize,
) -> RpcResult<Vec<BigUint>> {
    let reply = read(
        rpc,
        Read::Call,
        json!([{"to": to, "data": data}, {"blockHash": head.hash, "requireCanonical": true}]),
    )?;
    words(reply.as_str(), count)
}

fn word(
    rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
    to: &str,
    data: &str,
    head: &Head,
) -> RpcResult<BigUint> {
    call(rpc, to, data, head, 1)?
        .pop()
        .ok_or(Failure::InvalidResponse)
}

fn address_word(word: &BigUint) -> RpcResult<String> {
    if word.bits() > 160 {
        return Err(Failure::InvalidResponse);
    }
    Ok(format!("0x{word:040x}"))
}

pub(crate) fn verify(
    rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
    pool: &Pool,
    head: &Head,
) -> RpcResult<bool> {
    let read_address =
        |rpc: &mut _, selector| address_word(&word(rpc, &pool.address, selector, head)?);
    let factory = read_address(rpc, FACTORY)?;
    let token0 = read_address(rpc, TOKEN0)?;
    let token1 = read_address(rpc, TOKEN1)?;
    let (expected0, expected1) = if pool.base_is_token0() {
        (pool.base.address, pool.quote.address)
    } else {
        (pool.quote.address, pool.base.address)
    };
    let mut matches =
        factory == pool.protocol.factory() && token0 == expected0 && token1 == expected1;
    if pool.protocol.concentrated() {
        matches &= word(rpc, &pool.address, FEE, head)? == BigUint::from(pool.fee_pips);
    }
    Ok(matches)
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RungFailure {
    Reverted,
    InsufficientLiquidity,
    NoOutput,
}

pub(crate) struct Fill {
    pub(crate) price: String,
    pub(crate) marginal: String,
    quote_atomic: BigUint,
}

pub(crate) struct Rung {
    pub(crate) size: &'static str,
    base_atomic: BigUint,
    pub(crate) bid: Result<Fill, RungFailure>,
    pub(crate) ask: Result<Fill, RungFailure>,
}

pub(crate) enum Curve {
    ConstantProduct {
        base_reserve: String,
        quote_reserve: String,
    },
    Concentrated {
        liquidity: String,
        sqrt_price_x96: String,
    },
}

pub(crate) struct State {
    pub(crate) price: String,
    pub(crate) curve: Curve,
    pub(crate) rungs: Vec<Rung>,
}

fn pow10(exponent: u32) -> BigUint {
    BigUint::from(10u8).pow(exponent)
}

#[derive(Clone, Copy)]
enum Round {
    Down,
    Up,
    HalfUp,
}

fn divide(numerator: &BigUint, denominator: &BigUint, round: Round) -> RpcResult<BigUint> {
    if denominator.bits() == 0 {
        return Err(Failure::InvalidResponse);
    }
    let quotient = numerator / denominator;
    let remainder = numerator % denominator;
    let up = match round {
        Round::Down => false,
        Round::Up => remainder.bits() > 0,
        Round::HalfUp => remainder * 2u8 >= *denominator,
    };
    Ok(if up { quotient + 1u8 } else { quotient })
}

fn fixed(value: &BigUint, scale: u32) -> String {
    let scale = scale as usize;
    let digits = format!("{value:0width$}", width = scale + 1);
    let (whole, fraction) = digits.split_at(digits.len() - scale);
    let fraction = fraction.trim_end_matches('0');
    if fraction.is_empty() {
        whole.to_owned()
    } else {
        format!("{whole}.{fraction}")
    }
}

impl Pool {
    fn scaled_price(
        &self,
        quote_raw: &BigUint,
        base_raw: &BigUint,
        round: Round,
    ) -> RpcResult<BigUint> {
        divide(
            &(quote_raw * pow10(self.base.decimals + PRICE_SCALE)),
            &(base_raw * pow10(self.quote.decimals)),
            round,
        )
    }

    fn price(&self, quote_raw: &BigUint, base_raw: &BigUint, round: Round) -> RpcResult<String> {
        let scaled = self.scaled_price(quote_raw, base_raw, round)?;
        if scaled.bits() == 0 || scaled >= pow10(WHOLE_DIGITS + PRICE_SCALE) {
            return Err(Failure::InvalidResponse);
        }
        Ok(fixed(&scaled, PRICE_SCALE))
    }

    fn sqrt_price(&self, sqrt: &BigUint, round: Round) -> RpcResult<String> {
        let squared = sqrt * sqrt;
        let q192 = BigUint::from(1u8) << 192usize;
        if self.base_is_token0() {
            self.price(&squared, &q192, round)
        } else {
            self.price(&q192, &squared, round)
        }
    }

    fn sizes(&self) -> RpcResult<Vec<(&'static str, BigUint)>> {
        SIZES
            .into_iter()
            .map(|(text, exponent)| {
                let exponent = i64::from(self.base.decimals) + i64::from(exponent);
                let exponent =
                    u32::try_from(exponent).map_err(|_| Failure::InvalidConfiguration)?;
                Ok((text, pow10(exponent)))
            })
            .collect()
    }
}

pub(crate) fn sample(
    rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
    pool: &Pool,
    head: &Head,
) -> RpcResult<State> {
    if pool.protocol.concentrated() {
        concentrated(rpc, pool, head)
    } else {
        constant_product(rpc, pool, head)
    }
}

fn constant_product(
    rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
    pool: &Pool,
    head: &Head,
) -> RpcResult<State> {
    let [reserve0, reserve1, timestamp]: [BigUint; 3] =
        call(rpc, &pool.address, RESERVES, head, 3)?
            .try_into()
            .map_err(|_| Failure::InvalidResponse)?;
    if !(1..=112).contains(&reserve0.bits())
        || !(1..=112).contains(&reserve1.bits())
        || timestamp.bits() > 32
    {
        return Err(Failure::InvalidResponse);
    }
    let (base, quote) = if pool.base_is_token0() {
        (reserve0, reserve1)
    } else {
        (reserve1, reserve0)
    };
    let product = &base * &quote;
    let mut rungs = Vec::with_capacity(SIZES.len());
    for (size, amount) in pool.sizes()? {
        let output = &quote * &amount * 997u32 / (&base * 1000u32 + &amount * 997u32);
        let after_sell = &base + &amount;
        let bid = if output.bits() == 0 {
            Err(RungFailure::NoOutput)
        } else {
            Ok(Fill {
                price: pool.price(&output, &amount, Round::Down)?,
                marginal: pool.price(&product, &(&after_sell * &after_sell), Round::HalfUp)?,
                quote_atomic: output,
            })
        };
        let ask = if amount >= base {
            Err(RungFailure::InsufficientLiquidity)
        } else {
            let remaining = &base - &amount;
            let input = &quote * &amount * 1000u32 / (&remaining * 997u32) + 1u8;
            Ok(Fill {
                price: pool.price(&input, &amount, Round::Up)?,
                marginal: pool.price(&product, &(&remaining * &remaining), Round::HalfUp)?,
                quote_atomic: input,
            })
        };
        rungs.push(Rung {
            size,
            base_atomic: amount,
            bid,
            ask,
        });
    }
    Ok(State {
        price: pool.price(&quote, &base, Round::HalfUp)?,
        curve: Curve::ConstantProduct {
            base_reserve: fixed(&base, pool.base.decimals),
            quote_reserve: fixed(&quote, pool.quote.decimals),
        },
        rungs,
    })
}

fn quoter_data(
    selector: &str,
    input: Token,
    output: Token,
    amount: &BigUint,
    fee: u32,
) -> RpcResult<String> {
    let (Some(input), Some(output)) = (address(input.address), address(output.address)) else {
        return Err(Failure::InvalidConfiguration);
    };
    if amount.bits() > 256 {
        return Err(Failure::InvalidConfiguration);
    }
    let limit = 0;
    Ok(format!(
        "0x{selector}{input:0>64}{output:0>64}{amount:064x}{fee:064x}{limit:064x}"
    ))
}

fn quoter(
    rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
    data: &str,
    head: &Head,
) -> RpcResult<Result<(BigUint, BigUint), RungFailure>> {
    let reply = match call(rpc, QUOTER_V2, data, head, 4) {
        Err(Failure::Reverted) => return Ok(Err(RungFailure::Reverted)),
        other => other?,
    };
    let [amount, sqrt_after, ticks, _gas]: [BigUint; 4] =
        reply.try_into().map_err(|_| Failure::InvalidResponse)?;
    if !(1..=160).contains(&sqrt_after.bits()) || ticks.bits() > 32 {
        return Err(Failure::InvalidResponse);
    }
    Ok(if amount.bits() == 0 {
        Err(RungFailure::NoOutput)
    } else {
        Ok((amount, sqrt_after))
    })
}

fn concentrated(
    rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
    pool: &Pool,
    head: &Head,
) -> RpcResult<State> {
    let slot0 = call(rpc, &pool.address, SLOT0, head, 7)?;
    let sqrt = slot0.first().ok_or(Failure::InvalidResponse)?;
    if !(1..=160).contains(&sqrt.bits()) {
        return Err(Failure::InvalidResponse);
    }
    let liquidity = word(rpc, &pool.address, LIQUIDITY, head)?;
    if liquidity.bits() > 128 {
        return Err(Failure::InvalidResponse);
    }
    let mut rungs = Vec::with_capacity(SIZES.len());
    for (size, amount) in pool.sizes()? {
        let sell = quoter_data(EXACT_INPUT, pool.base, pool.quote, &amount, pool.fee_pips)?;
        let bid = match quoter(rpc, &sell, head)? {
            Ok((output, after)) => Ok(Fill {
                price: pool.price(&output, &amount, Round::Down)?,
                marginal: pool.sqrt_price(&after, Round::HalfUp)?,
                quote_atomic: output,
            }),
            Err(failure) => Err(failure),
        };
        let buy = quoter_data(EXACT_OUTPUT, pool.quote, pool.base, &amount, pool.fee_pips)?;
        let ask = match quoter(rpc, &buy, head)? {
            Ok((input, after)) => Ok(Fill {
                price: pool.price(&input, &amount, Round::Up)?,
                marginal: pool.sqrt_price(&after, Round::HalfUp)?,
                quote_atomic: input,
            }),
            Err(failure) => Err(failure),
        };
        rungs.push(Rung {
            size,
            base_atomic: amount,
            bid,
            ask,
        });
    }
    Ok(State {
        price: pool.sqrt_price(sqrt, Round::HalfUp)?,
        curve: Curve::Concentrated {
            liquidity: liquidity.to_string(),
            sqrt_price_x96: sqrt.to_string(),
        },
        rungs,
    })
}

impl State {
    pub(crate) fn levels(&self, pool: &Pool, bids: bool) -> RpcResult<Vec<(String, String)>> {
        let mut levels = Vec::new();
        let mut previous = (BigUint::default(), BigUint::default());
        let mut last_price: Option<BigUint> = None;
        for rung in &self.rungs {
            let fill = if bids { &rung.bid } else { &rung.ask };
            let Ok(fill) = fill else { break };
            let (base, quote) = (&rung.base_atomic, &fill.quote_atomic);
            if *base <= previous.0 || *quote <= previous.1 {
                break;
            }
            let (base_step, quote_step) = (base - &previous.0, quote - &previous.1);
            let round = if bids { Round::Down } else { Round::Up };
            let scaled = pool.scaled_price(&quote_step, &base_step, round)?;
            if scaled.bits() == 0
                || last_price.as_ref().is_some_and(|last| {
                    if bids {
                        scaled >= *last
                    } else {
                        scaled <= *last
                    }
                })
            {
                break;
            }
            levels.push((
                fixed(&scaled, PRICE_SCALE),
                fixed(&base_step, pool.base.decimals),
            ));
            last_price = Some(scaled);
            previous = (base.clone(), quote.clone());
        }
        Ok(levels)
    }
}

pub(crate) struct Swap {
    pub(crate) log_index: u64,
    pub(crate) sell: bool,
    pub(crate) size: String,
    pub(crate) price: String,
}

pub(crate) fn swaps(
    rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
    pool: &Pool,
    head: &Head,
) -> RpcResult<(Vec<Swap>, u32)> {
    let topic = if pool.protocol.concentrated() {
        V3_SWAP
    } else {
        V2_SWAP
    };
    let result = read(
        rpc,
        Read::Logs,
        json!([{"address": pool.address, "blockHash": head.hash, "topics": [topic]}]),
    )?;
    let logs = result
        .as_array()
        .filter(|logs| logs.len() <= MAX_LOGS)
        .ok_or(Failure::InvalidResponse)?;
    let mut swaps: Vec<Swap> = Vec::with_capacity(logs.len());
    let mut unpriced = 0u32;
    for log in logs {
        let matches = |field: &str, expected: &str| {
            log.get(field)
                .and_then(Value::as_str)
                .is_some_and(|value| value.eq_ignore_ascii_case(expected))
        };
        let Some([signature, sender, recipient]) = log
            .get("topics")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
        else {
            return Err(Failure::InvalidResponse);
        };
        if !matches("address", &pool.address)
            || !matches("blockHash", &head.hash)
            || quantity(log.get("blockNumber"))? != head.number
            || log.get("removed").and_then(Value::as_bool) != Some(false)
            || !signature
                .as_str()
                .is_some_and(|value| value.eq_ignore_ascii_case(topic))
            || [sender, recipient].iter().any(|topic| {
                !topic.as_str().is_some_and(|value| {
                    valid_hash(value) && value.starts_with("0x000000000000000000000000")
                })
            })
        {
            return Err(Failure::InvalidResponse);
        }
        let log_index = quantity(log.get("logIndex"))?;
        if swaps.iter().any(|swap| swap.log_index == log_index) {
            return Err(Failure::InvalidResponse);
        }
        let data = log.get("data").and_then(Value::as_str);
        let (base_in, quote_in) = if pool.protocol.concentrated() {
            v3_deltas(pool, data)?
        } else {
            v2_deltas(pool, data)?
        };
        let direction = match (base_in.sign(), quote_in.sign()) {
            (Sign::Plus, Sign::Minus) => Some(true),
            (Sign::Minus, Sign::Plus) => Some(false),
            _ => None,
        };
        let swap = direction.and_then(|sell| {
            let (base, quote) = (base_in.magnitude(), quote_in.magnitude());
            let price = pool.price(quote, base, Round::HalfUp).ok()?;
            (*base < pow10(WHOLE_DIGITS + pool.base.decimals)).then(|| Swap {
                log_index,
                sell,
                size: fixed(base, pool.base.decimals),
                price,
            })
        });
        match swap {
            Some(swap) => swaps.push(swap),
            None => unpriced += 1,
        }
    }
    swaps.sort_unstable_by_key(|swap| swap.log_index);
    Ok((swaps, unpriced))
}

fn v2_deltas(pool: &Pool, data: Option<&str>) -> RpcResult<(BigInt, BigInt)> {
    let [in0, in1, out0, out1]: [BigUint; 4] = words(data, 4)?
        .try_into()
        .map_err(|_| Failure::InvalidResponse)?;
    let delta0 = BigInt::from(in0) - BigInt::from(out0);
    let delta1 = BigInt::from(in1) - BigInt::from(out1);
    Ok(if pool.base_is_token0() {
        (delta0, delta1)
    } else {
        (delta1, delta0)
    })
}

fn v3_deltas(pool: &Pool, data: Option<&str>) -> RpcResult<(BigInt, BigInt)> {
    let data = data
        .and_then(|data| data.strip_prefix("0x"))
        .filter(|hex| hex.len() == 320)
        .ok_or(Failure::InvalidResponse)?;
    let (amount0, amount1) = (signed_word(data, 0)?, signed_word(data, 64)?);
    Ok(if pool.base_is_token0() {
        (amount0, amount1)
    } else {
        (amount1, amount0)
    })
}

#[cfg(test)]
pub(crate) mod fixture;
#[cfg(test)]
mod tests;
