mod capture;
pub(crate) mod pools;
pub(crate) use capture::capture_amm;

mod operator;
pub(crate) use operator::sample_rpc;

mod rpc;
pub(crate) use rpc::{public_client, public_host, resolve_public};
mod swaps;

use num_bigint::BigUint;
use serde::Serialize;
use serde_json::{Value, json};

const QUOTE_COST_LABEL: &str =
    "Quoter gas units × block base fee only. Excludes priority fee and other transaction costs.";
const SWAP_COST_LABEL: &str =
    "Pool token deltas. Transaction gas and a separate pool fee are unavailable.";

const ETH: &str = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";
const USDC: &str = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";
const SELECTOR: &str = "c6a5026a";
const MAX_RUNGS: usize = 8;
#[derive(Clone, Copy)]
enum Abi {
    QuoterV2 { fee_pips: u32 },
}

struct Venue<'a> {
    id: &'a str,
    contract: &'a str,
    abi: Abi,
    swaps: Option<swaps::Source<'a>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Failure {
    InvalidConfiguration,
    InvalidResponse,
    RpcError,
    Reverted,
    RateLimited,
    Transport,
}

#[derive(Clone, Copy)]
pub(crate) enum Read {
    ChainId,
    BlockNumber,
    Block,
    Call,
    Logs,
}

impl Read {
    fn method(self) -> &'static str {
        match self {
            Self::ChainId => "eth_chainId",
            Self::BlockNumber => "eth_blockNumber",
            Self::Block => "eth_getBlockByNumber",
            Self::Call => "eth_call",
            Self::Logs => "eth_getLogs",
        }
    }
}

pub(crate) type RpcResult<T> = Result<T, Failure>;

pub(crate) fn read(
    rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
    method: Read,
    params: Value,
) -> RpcResult<Value> {
    let reply =
        rpc(json!({"jsonrpc": "2.0", "id": 1, "method": method.method(), "params": params}))?;
    if reply.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || reply.get("id").and_then(Value::as_u64) != Some(1)
    {
        return Err(Failure::InvalidResponse);
    }
    match (reply.get("result"), reply.get("error")) {
        (Some(result), None) => Ok(result.clone()),
        (None, Some(error)) if error.get("message").and_then(Value::as_str).is_some() => {
            match error.get("code").and_then(Value::as_i64) {
                Some(3) if matches!(method, Read::Call) => Err(Failure::Reverted),
                Some(_) => Err(Failure::RpcError),
                None => Err(Failure::InvalidResponse),
            }
        }
        _ => Err(Failure::InvalidResponse),
    }
}

fn quantity(value: Option<&Value>) -> RpcResult<u64> {
    let digits = value
        .and_then(Value::as_str)
        .and_then(|s| s.strip_prefix("0x"))
        .filter(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_hexdigit()))
        .filter(|s| *s == "0" || !s.starts_with('0'))
        .ok_or(Failure::InvalidResponse)?;
    u64::from_str_radix(digits, 16).map_err(|_| Failure::InvalidResponse)
}

pub(crate) fn address(raw: &str) -> Option<&str> {
    raw.strip_prefix("0x").filter(|hex| {
        hex.len() == 40
            && hex.bytes().all(|c| c.is_ascii_hexdigit())
            && hex.bytes().any(|c| c != b'0')
    })
}

fn calldata(abi: Abi, token_in: &str, token_out: &str, amount: u128) -> RpcResult<String> {
    let Abi::QuoterV2 { fee_pips } = abi;
    let input = address(token_in).ok_or(Failure::InvalidConfiguration)?;
    let output = address(token_out).ok_or(Failure::InvalidConfiguration)?;
    if input.eq_ignore_ascii_case(output) || fee_pips >= 1_000_000 {
        return Err(Failure::InvalidConfiguration);
    }
    let limit = 0;
    Ok(format!(
        "0x{SELECTOR}{input:0>64}{output:0>64}{amount:064x}{fee_pips:064x}{limit:064x}"
    ))
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Quote {
    amount_out: String,
    quoter_gas_units: String,
    estimated_base_fee_wei: Option<String>,
}

fn reply_quote(result: &Value, base_fee: Option<u64>) -> RpcResult<Quote> {
    let words = result
        .as_str()
        .and_then(|s| s.strip_prefix("0x"))
        .filter(|s| s.len() == 256 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or(Failure::InvalidResponse)?;
    let word = |range| words.get(range).ok_or(Failure::InvalidResponse);
    if !word(64..88)?.bytes().all(|c| c == b'0') || !word(128..184)?.bytes().all(|c| c == b'0') {
        return Err(Failure::InvalidResponse);
    }
    let hex_quantity = |word: &str| {
        let digits = word.trim_start_matches('0').to_ascii_lowercase();
        if digits.is_empty() {
            "0x0".into()
        } else {
            format!("0x{digits}")
        }
    };
    let amount_out = hex_quantity(word(0..64)?);
    if amount_out == "0x0" {
        return Err(Failure::InvalidResponse);
    }
    let gas_word = word(192..256)?;
    let estimated_base_fee_wei = base_fee
        .map(|fee| -> RpcResult<String> {
            let gas =
                BigUint::parse_bytes(gas_word.as_bytes(), 16).ok_or(Failure::InvalidResponse)?;
            Ok((gas * fee).to_string())
        })
        .transpose()?;
    Ok(Quote {
        amount_out,
        quoter_gas_units: hex_quantity(gas_word),
        estimated_base_fee_wei,
    })
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Sample {
    Quoted { quote: Quote },
    Unavailable { reason: Failure },
}

#[derive(Debug, Serialize)]
struct QuoteBatch<'a> {
    chain_id: u64,
    block: Value,
    block_hash: String,
    block_base_fee_wei: Option<String>,
    source_time_ms: u64,
    samples: Vec<QuoteRow<'a>>,
    swap_logs: Vec<swaps::Batch<'a>>,
}

#[derive(Debug, Serialize)]
struct QuoteRow<'a> {
    venue: &'a str,
    kind: &'static str,
    token_in: &'a str,
    token_out: &'a str,
    amount_in: String,
    source_time_ms: u64,
    block: Value,
    configured_fee_pips: u32,
    sample: Sample,
}

struct Snapshot {
    block: Value,
    height: u64,
    header: Value,
    source_time_ms: u64,
}

fn snapshot(rpc: &mut impl FnMut(Value) -> RpcResult<Value>, chain_id: u64) -> RpcResult<Snapshot> {
    if quantity(Some(&read(rpc, Read::ChainId, json!([]))?))? != chain_id {
        return Err(Failure::InvalidConfiguration);
    }
    let block = read(rpc, Read::BlockNumber, json!([]))?;
    let height = quantity(Some(&block))?;
    let header = read(rpc, Read::Block, json!([block, false]))?;
    if quantity(header.get("number"))? != height {
        return Err(Failure::InvalidResponse);
    }
    let source_time_ms = quantity(header.get("timestamp"))?
        .checked_mul(1000)
        .ok_or(Failure::InvalidResponse)?;

    Ok(Snapshot {
        block,
        height,
        header,
        source_time_ms,
    })
}

fn read_config(path: &std::path::Path) -> crate::Result<String> {
    use std::io::Read as _;

    const MAX_CONFIG: u64 = 16 * 1024;
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_CONFIG + 1).read_to_string(&mut text))
        .map_err(|_| "cannot read EVM RPC configuration")?;
    if text.len() as u64 > MAX_CONFIG {
        return Err("EVM RPC configuration exceeds size limit".into());
    }
    Ok(text)
}

pub(crate) fn check_rpc(path: &std::path::Path) -> crate::Result<Value> {
    let text = read_config(path)?;
    let report = || {
        let mut transport = rpc::Transport::parse(&text)?;
        let chain_id = transport.chain_id;
        let snapshot = snapshot(&mut |request| transport.request(request), chain_id)?;
        Ok(json!({
            "chain_id": chain_id,
            "block_number": snapshot.height,
            "source_time_ms": snapshot.source_time_ms,
        }))
    };
    report().map_err(|reason: Failure| format!("EVM RPC check failed: {reason:?}").into())
}

fn sample<'a>(
    rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
    chain_id: u64,
    venues: &[Venue<'a>],
    directions: [(&'a str, &'a str, &[u128]); 2],
) -> RpcResult<QuoteBatch<'a>> {
    let [(base, quote, _), (reverse_in, reverse_out, _)] = directions;
    if venues.is_empty()
        || venues.len() > 8
        || !base.eq_ignore_ascii_case(reverse_out)
        || !quote.eq_ignore_ascii_case(reverse_in)
    {
        return Err(Failure::InvalidConfiguration);
    }
    for (input, output, sizes) in directions {
        let first = *sizes.first().ok_or(Failure::InvalidConfiguration)?;
        if sizes.len() > MAX_RUNGS
            || first == 0
            || sizes
                .iter()
                .zip(sizes.iter().skip(1))
                .any(|(left, right)| left >= right)
        {
            return Err(Failure::InvalidConfiguration);
        }
        for venue in venues {
            if address(venue.contract).is_none() {
                return Err(Failure::InvalidConfiguration);
            }
            calldata(venue.abi, input, output, first)?;
        }
    }
    let Snapshot {
        block,
        height,
        header,
        source_time_ms,
    } = snapshot(rpc, chain_id)?;

    let block_hash = header
        .get("hash")
        .and_then(Value::as_str)
        .filter(|hash| swaps::valid_hash(hash))
        .ok_or(Failure::InvalidResponse)?;
    let call_block = json!({"blockHash": block_hash, "requireCanonical": true});
    let base_fee = header
        .get("baseFeePerGas")
        .map(|value| quantity(Some(value)))
        .transpose()?;
    let mut rows = Vec::new();
    let mut rate_limited = false;
    for venue in venues {
        let Abi::QuoterV2 { fee_pips } = venue.abi;
        for (input, output, sizes) in directions {
            for &size in sizes {
                let result = if rate_limited {
                    Err(Failure::RateLimited)
                } else {
                    let data = calldata(venue.abi, input, output, size)?;
                    read(
                        rpc,
                        Read::Call,
                        json!([{"to": venue.contract, "data": data}, call_block]),
                    )
                    .and_then(|value| reply_quote(&value, base_fee))
                };
                rate_limited |= result == Err(Failure::RateLimited);
                let sample = match result {
                    Ok(quote) => Sample::Quoted { quote },
                    Err(reason) => Sample::Unavailable { reason },
                };
                rows.push(QuoteRow {
                    venue: venue.id,
                    kind: "pamm",
                    token_in: input,
                    token_out: output,
                    amount_in: size.to_string(),
                    source_time_ms,
                    block: block.clone(),
                    configured_fee_pips: fee_pips,
                    sample,
                });
            }
        }
    }
    let mut swap_logs = Vec::new();
    for venue in venues {
        let observation = swaps::observe(rpc, venue.swaps, block_hash, height, &mut rate_limited);
        swap_logs.push(swaps::Batch {
            venue: venue.id,
            block: block.clone(),
            block_hash: block_hash.to_owned(),
            source_time_ms,
            observation,
        });
    }
    Ok(QuoteBatch {
        chain_id,
        block,
        block_hash: block_hash.to_owned(),
        block_base_fee_wei: base_fee.map(|fee| fee.to_string()),
        source_time_ms,
        samples: rows,
        swap_logs,
    })
}

#[cfg(test)]
mod fixture;

#[cfg(test)]
mod tests;
