use std::{collections::HashSet, path::Path};

use super::{
    Failure, Read, RpcResult, Value, json,
    pools::{Head, chain_id, header},
    quantity, read, read_config,
    rpc::Transport,
};
use crate::markets::replay::{CONTRACT, Replay, SECOND_CONTRACT};

const MAX_BLOCKS: u64 = 16;
const MAX_LOGS: usize = 256;
const SWAP_TOPIC: &str = "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822";

pub(crate) fn capture_amm(
    config: &Path,
    first: u64,
    count: u64,
    secondary: bool,
) -> crate::Result<Value> {
    let capture = || {
        let config = read_config(config).map_err(|_| Failure::InvalidConfiguration)?;
        let mut transport = Transport::parse(&config)?;
        if transport.chain_id != 1
            || !transport.allows_contract(CONTRACT)
            || (secondary && !transport.allows_contract(SECOND_CONTRACT))
        {
            return Err(Failure::InvalidConfiguration);
        }
        observe(first, count, secondary, &mut |request| {
            transport.request(request)
        })
    };
    let value = capture().map_err(|reason| format!("AMM capture failed: {reason:?}"))?;
    Replay::parse(&serde_json::to_vec(&value)?, crate::http::now_ms()?)
        .map_err(|_| "AMM capture does not satisfy market replay validation")?;
    Ok(value)
}

impl Head {
    fn pool(
        &self,
        contract: &str,
        rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
    ) -> RpcResult<Value> {
        let reserves = read(
            rpc,
            Read::Call,
            json!([
                {"to": contract, "data": "0x0902f1ac"},
                {"blockHash": self.hash, "requireCanonical": true}
            ]),
        )?;
        let result = read(
            rpc,
            Read::Logs,
            json!([{
                "address": contract, "blockHash": self.hash, "topics": [SWAP_TOPIC]
            }]),
        )?;
        let logs = result
            .as_array()
            .filter(|logs| logs.len() <= MAX_LOGS)
            .ok_or(Failure::InvalidResponse)?;
        let mut indices = HashSet::new();
        let swaps = logs
            .iter()
            .map(|log| {
                let matches = |field: &str, expected: &str| {
                    log.get(field)
                        .and_then(Value::as_str)
                        .is_some_and(|value| value.eq_ignore_ascii_case(expected))
                };
                let Some([topic, sender, recipient]) = log.get("topics").and_then(Value::as_array).map(Vec::as_slice)
                else {
                    return Err(Failure::InvalidResponse);
                };
                if !matches("address", contract)
                    || !matches("blockHash", &self.hash)
                    || quantity(log.get("blockNumber"))? != self.number
                    || log.get("removed").and_then(Value::as_bool) != Some(false)
                    || !topic
                        .as_str()
                        .is_some_and(|value| value.eq_ignore_ascii_case(SWAP_TOPIC))
                    || [sender, recipient].iter().any(|topic| {
                        !topic.as_str().is_some_and(|value| {
                            super::swaps::valid_hash(value)
                                && value.starts_with("0x000000000000000000000000")
                        })
                    })
                {
                    return Err(Failure::InvalidResponse);
                }
                let index = quantity(log.get("logIndex"))?;
                if !indices.insert(index) {
                    return Err(Failure::InvalidResponse);
                }
                Ok(json!({"log_index": index, "data": log.get("data").ok_or(Failure::InvalidResponse)?}))
            })
            .collect::<RpcResult<Vec<_>>>()?;
        Ok(json!({
            "block_number": self.number, "block_hash": self.hash, "parent_hash": self.parent,
            "block_timestamp_ms": self.time_ms, "get_reserves_result": reserves, "swap_logs": swaps
        }))
    }
}

fn observe(
    first: u64,
    count: u64,
    secondary: bool,
    rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
) -> RpcResult<Value> {
    if first == 0 || !(1..=MAX_BLOCKS).contains(&count) {
        return Err(Failure::InvalidConfiguration);
    }
    let last = first
        .checked_add(count - 1)
        .ok_or(Failure::InvalidConfiguration)?;
    if chain_id(rpc)? != 1 {
        return Err(Failure::InvalidResponse);
    }
    let mut previous: Option<Head> = None;
    let mut primary = Vec::new();
    let mut other = Vec::new();
    for height in first..=last {
        let block = header(rpc, height)?;
        if previous
            .as_ref()
            .is_some_and(|parent| block.parent != parent.hash || block.time_ms <= parent.time_ms)
        {
            return Err(Failure::InvalidResponse);
        }
        primary.push(block.pool(CONTRACT, rpc)?);
        if secondary {
            other.push(block.pool(SECOND_CONTRACT, rpc)?);
        }
        previous = Some(block);
    }
    if previous.as_ref() != Some(&header(rpc, last)?) {
        return Err(Failure::InvalidResponse);
    }
    Ok(if secondary {
        json!({"chain_id": 1, "contract": CONTRACT, "snapshots": primary,
            "secondary": {"contract": SECOND_CONTRACT, "snapshots": other}})
    } else {
        json!({"chain_id": 1, "contract": CONTRACT, "snapshots": primary})
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing)]

    use super::*;

    const START: i64 = 1_767_225_600_000;

    fn fixture(request: &Value) -> RpcResult<Value> {
        let params = &request["params"];
        let hash = format!("0x{:064x}", 20);
        let result = match request["method"].as_str() {
            Some("eth_chainId") => json!("0x1"),
            Some("eth_getBlockByNumber") => {
                let number = quantity(params.get(0))?;
                let timestamp = START / 1000
                    + (i64::try_from(number).map_err(|_| Failure::InvalidResponse)? - 20) * 12;
                json!({"number": params[0], "hash": format!("0x{number:064x}"),
                    "parentHash": format!("0x{:064x}", number - 1), "timestamp": format!("0x{timestamp:x}")})
            }
            Some("eth_call")
                if params[0]["data"] == "0x0902f1ac"
                    && params[1]["requireCanonical"] == true
                    && params[1]["blockHash"]
                        .as_str()
                        .is_some_and(super::super::swaps::valid_hash) =>
            {
                json!(format!(
                    "0x{:064x}{:064x}{:064x}",
                    2_500_000_000_000_u64,
                    10_u128.pow(21),
                    0
                ))
            }
            Some("eth_getLogs") if params[0]["topics"] == json!([SWAP_TOPIC]) => {
                if params[0]["blockHash"] == hash {
                    json!([{
                        "address": params[0]["address"], "blockHash": hash, "blockNumber": "0x14",
                        "removed": false, "logIndex": "0x2",
                        "topics": [SWAP_TOPIC, format!("0x{:064x}", 1), format!("0x{:064x}", 2)],
                        "data": format!("0x{:064x}{:064x}{:064x}{:064x}", 2_500_000_000_u64, 0, 0, 10_u128.pow(18))
                    }])
                } else {
                    json!([])
                }
            }
            _ => return Err(Failure::InvalidResponse),
        };
        Ok(json!({"jsonrpc": "2.0", "id": 1, "result": result}))
    }

    #[test]
    fn bounded_capture_produces_replay_input_for_both_pools() -> crate::Result<()> {
        let mut requests = Vec::new();
        let value = observe(20, 2, true, &mut |request| {
            let response = fixture(&request);
            requests.push(request);
            response
        })
        .map_err(|error| format!("{error:?}"))?;
        assert_eq!(requests.len(), 12);
        assert_eq!(
            value.pointer("/snapshots/0/swap_logs/0/log_index"),
            Some(&json!(2))
        );
        assert_eq!(
            value.pointer("/secondary/snapshots/1/swap_logs"),
            Some(&json!([]))
        );
        Replay::parse(&serde_json::to_vec(&value)?, START + 12_000)?;
        Ok(())
    }

    #[test]
    fn rejects_wrong_log_binding_broken_links_and_changed_tip() {
        for failure in ["wrong log", "broken link", "changed tip"] {
            let mut final_header_reads = 0;
            let result = observe(20, 2, false, &mut |request| {
                let mut reply = fixture(&request)?;
                if request["method"] == "eth_getLogs" && failure == "wrong log" {
                    reply["result"][0]["removed"] = json!(true);
                }
                if request["method"] == "eth_getBlockByNumber" && request["params"][0] == "0x15" {
                    final_header_reads += 1;
                    if failure == "changed tip" && final_header_reads == 2 {
                        reply["result"]["hash"] = json!(format!("0x{:064x}", 22));
                    }
                    if failure == "broken link" {
                        reply["result"]["parentHash"] = json!(format!("0x{:064x}", 19));
                    }
                }
                Ok(reply)
            });
            assert_eq!(result, Err(Failure::InvalidResponse), "{failure}");
        }
    }

    #[test]
    fn rejects_invalid_ranges_before_rpc_and_stops_on_rate_limit() {
        for (first, count) in [(0, 1), (20, 0), (20, 17), (u64::MAX, 2)] {
            assert_eq!(
                observe(first, count, false, &mut |_| unreachable!()),
                Err(Failure::InvalidConfiguration)
            );
        }
        let mut calls = 0;
        assert_eq!(
            observe(20, 2, false, &mut |request| {
                calls += 1;
                if request["method"] == "eth_call" {
                    return Err(Failure::RateLimited);
                }
                fixture(&request)
            }),
            Err(Failure::RateLimited)
        );
        assert_eq!(calls, 3);
    }

    #[test]
    fn snapshots_bind_lowercase_hashes_and_millisecond_timestamps() -> crate::Result<()> {
        let value = observe(21, 1, false, &mut |request| {
            let mut reply = fixture(&request)?;
            if request["method"] == "eth_getBlockByNumber" {
                reply["result"]["hash"] = json!(format!("0x{:064X}", 0xab));
            }
            Ok(reply)
        })
        .map_err(|error| format!("{error:?}"))?;
        assert_eq!(
            value["snapshots"][0]["block_hash"],
            format!("0x{:064x}", 0xab)
        );
        assert_eq!(value["snapshots"][0]["block_timestamp_ms"], START + 12_000);
        Ok(())
    }

    #[test]
    fn rejects_non_advancing_and_overflowing_timestamps() {
        for timestamp in [START / 1000, u64::MAX.cast_signed()] {
            let result = observe(20, 2, false, &mut |request| {
                let mut reply = fixture(&request)?;
                if request["method"] == "eth_getBlockByNumber" && request["params"][0] == "0x15" {
                    reply["result"]["timestamp"] =
                        json!(format!("0x{:x}", timestamp.cast_unsigned()));
                }
                Ok(reply)
            });
            assert_eq!(result, Err(Failure::InvalidResponse), "{timestamp}");
        }
    }
}
