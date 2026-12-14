use std::{
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use serde::Deserialize;
use serde_json::Value;

use super::{
    Event, GapReason, MAX_BATCH, PoolCurve, PoolRung, Record, RungQuote, Side, Source, Sources,
    WireLevel, append,
    bitget::{write_gap, write_line},
    last_pool_block,
    stream::{APPEND, Health},
};
use crate::{
    Result,
    evm_quotes::{
        Failure, RpcResult,
        pools::{self, Curve, Head, Pool, Protocol},
    },
    http::now_ms,
};

pub(crate) const VENUE: &str = "ethereum";
const POLL: Duration = Duration::from_secs(3);
const MAX_CATCH_UP: u64 = 3;
const MAX_POOLS: usize = 8;
const BACKOFF_FLOOR_MS: u64 = 12_000;
const BACKOFF_CEILING_MS: u64 = 300_000;
const LOG_SLOTS: u64 = 100_000;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PoolConfig {
    id: String,
    protocol: Protocol,
    address: String,
    pair: String,
    #[serde(default)]
    fee_pips: Option<u32>,
}

#[derive(Clone)]
pub(crate) struct Chain {
    endpoint: String,
    pub(super) pools: Vec<Pool>,
}

impl Chain {
    pub(super) fn parse(source: &Source) -> Result<Self> {
        if !source.instruments.is_empty() {
            return Err("[venues.ethereum] lists pools, not instruments".into());
        }
        if source.chain_id != Some(pools::CHAIN_ID) {
            return Err(format!(
                "[venues.ethereum] chain_id must be {}: pool factories and the quoter are verified on mainnet only",
                pools::CHAIN_ID
            )
            .into());
        }
        let endpoint = source
            .rpc
            .clone()
            .filter(|endpoint| pools::check_endpoint(endpoint))
            .ok_or("[venues.ethereum] rpc must be an https URL on a public host")?;
        if source.pools.is_empty() || source.pools.len() > MAX_POOLS {
            return Err(format!("[venues.ethereum] needs 1 to {MAX_POOLS} pools").into());
        }
        let mut parsed: Vec<Pool> = Vec::with_capacity(source.pools.len());
        for config in &source.pools {
            let pool = Pool::new(
                &config.id,
                config.protocol,
                &config.address,
                &config.pair,
                config.fee_pips,
            )?;
            if parsed
                .iter()
                .any(|other| other.id == pool.id || other.address == pool.address)
            {
                return Err(format!("pool {} repeats an id or address", pool.id).into());
            }
            parsed.push(pool);
        }
        Ok(Self {
            endpoint,
            pools: parsed,
        })
    }

    pub(super) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub(super) fn pool(&self, id: &str) -> Option<&Pool> {
        self.pools.iter().find(|pool| pool.id == id)
    }
}

struct Tracked {
    pool: Pool,
    recorded: Option<u64>,
    active: bool,
}

struct Batch {
    pool: usize,
    head: Head,
    records: Vec<Record>,
}

struct Poller {
    pools: Vec<Tracked>,
    last: Option<(u64, String)>,
}

impl Poller {
    fn verify(&mut self, rpc: &mut impl FnMut(Value) -> RpcResult<Value>) -> RpcResult<Vec<usize>> {
        if pools::chain_id(rpc)? != pools::CHAIN_ID {
            return Err(Failure::InvalidConfiguration);
        }
        let number = pools::head_number(rpc)?;
        let head = pools::header(rpc, number)?;
        let mut rejected = Vec::new();
        for (index, tracked) in self.pools.iter_mut().enumerate() {
            if tracked.active && !pools::verify(rpc, &tracked.pool, &head)? {
                tracked.active = false;
                rejected.push(index);
            }
        }
        Ok(rejected)
    }

    fn cycle(
        &mut self,
        rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
        received_ms: i64,
    ) -> RpcResult<Vec<Batch>> {
        let number = pools::head_number(rpc)?;
        let pending = |tracked: &Tracked| {
            tracked.active && tracked.recorded.is_none_or(|block| block < number)
        };
        if self.last.as_ref().is_some_and(|(last, _)| number <= *last)
            || !self.pools.iter().any(pending)
        {
            return Ok(Vec::new());
        }
        let head = pools::header(rpc, number)?;
        let (blocks, linked) = self.since_last(rpc, &head)?;
        let mut batches = Vec::new();
        for (index, tracked) in self.pools.iter().enumerate() {
            if !pending(tracked) {
                continue;
            }
            let pool = &tracked.pool;
            let state = pools::sample(rpc, pool, &head)?;
            let mut records = Vec::new();
            if !linked {
                records.push(Record {
                    received_ms,
                    venue_ms: None,
                    event: Event::Gap {
                        reason: GapReason::Sequence,
                    },
                });
            }
            let mut unpriced = 0;
            for block in blocks.iter().filter(|block| {
                tracked
                    .recorded
                    .is_none_or(|recorded| block.number > recorded)
            }) {
                let (swaps, skipped) = pools::swaps(rpc, pool, block)?;
                unpriced += skipped;
                for swap in swaps {
                    records.push(trade(block, swap, received_ms)?);
                }
            }
            if let Some(book) = book(&state, pool, &head, received_ms)? {
                records.push(book);
            }
            records.push(snapshot(
                state,
                &tracked.pool.address,
                &head,
                unpriced,
                received_ms,
            ));
            batches.push(Batch {
                pool: index,
                head: head.clone(),
                records,
            });
        }
        for batch in &batches {
            if let Some(tracked) = self.pools.get_mut(batch.pool) {
                tracked.recorded = Some(head.number);
            }
        }
        self.last = Some((head.number, head.hash.clone()));
        Ok(batches)
    }

    fn since_last(
        &self,
        rpc: &mut impl FnMut(Value) -> RpcResult<Value>,
        head: &Head,
    ) -> RpcResult<(Vec<Head>, bool)> {
        let Some((last, hash)) = &self.last else {
            return Ok((vec![head.clone()], true));
        };
        let mut blocks = Vec::new();
        let mut linked = head.number - last - 1 <= MAX_CATCH_UP;
        if linked {
            let mut parent = hash.clone();
            for height in last + 1..head.number {
                let block = pools::header(rpc, height)?;
                if block.parent != parent {
                    linked = false;
                    break;
                }
                parent.clone_from(&block.hash);
                blocks.push(block);
            }
            linked &= head.parent == parent;
        }
        if !linked {
            blocks.clear();
        }
        blocks.push(head.clone());
        Ok((blocks, linked))
    }
}

fn trade(block: &Head, swap: pools::Swap, received_ms: i64) -> RpcResult<Record> {
    if swap.log_index >= LOG_SLOTS {
        return Err(Failure::InvalidResponse);
    }
    let id = block
        .number
        .checked_mul(LOG_SLOTS)
        .and_then(|id| id.checked_add(swap.log_index))
        .and_then(|id| i64::try_from(id).ok())
        .ok_or(Failure::InvalidResponse)?;
    Ok(Record {
        received_ms,
        venue_ms: Some(block.time_ms),
        event: Event::Trade {
            id,
            side: Some(if swap.sell { Side::Sell } else { Side::Buy }),
            price: swap.price,
            size: swap.size,
        },
    })
}

fn book(
    state: &pools::State,
    pool: &Pool,
    head: &Head,
    received_ms: i64,
) -> RpcResult<Option<Record>> {
    let wire = |levels: Vec<(String, String)>| {
        levels
            .into_iter()
            .map(|(price, size)| WireLevel { price, size })
            .collect::<Vec<_>>()
    };
    let (bids, asks) = (
        wire(state.levels(pool, true)?),
        wire(state.levels(pool, false)?),
    );
    if bids.is_empty() || asks.is_empty() {
        return Ok(None);
    }
    Ok(Some(Record {
        received_ms,
        venue_ms: Some(head.time_ms),
        event: Event::Book { bids, asks },
    }))
}

fn snapshot(
    state: pools::State,
    pool_address: &str,
    head: &Head,
    unpriced_swaps: u32,
    received_ms: i64,
) -> Record {
    let quote = |fill: std::result::Result<pools::Fill, pools::RungFailure>| match fill {
        Ok(fill) => RungQuote::Ok {
            price: fill.price,
            marginal: fill.marginal,
        },
        Err(reason) => RungQuote::Failed { reason },
    };
    Record {
        received_ms,
        venue_ms: Some(head.time_ms),
        event: Event::Pool {
            pool_address: Some(pool_address.into()),
            block: head.number,
            block_hash: head.hash.clone(),
            price: state.price,
            curve: match state.curve {
                Curve::ConstantProduct {
                    base_reserve,
                    quote_reserve,
                } => PoolCurve::ConstantProduct {
                    base_reserve,
                    quote_reserve,
                },
                Curve::Concentrated {
                    liquidity,
                    sqrt_price_x96,
                } => PoolCurve::ConcentratedLiquidity {
                    liquidity,
                    sqrt_price_x96,
                },
            },
            ladder: state
                .rungs
                .into_iter()
                .map(|rung| PoolRung {
                    size: rung.size.into(),
                    bid: quote(rung.bid),
                    ask: quote(rung.ask),
                })
                .collect(),
            unpriced_swaps,
        },
    }
}

fn reason(failure: Failure) -> &'static str {
    match failure {
        Failure::RateLimited => "rpc_rate_limited",
        Failure::Transport => "rpc_unreachable",
        Failure::RpcError => "rpc_error",
        Failure::Reverted => "rpc_reverted",
        Failure::InvalidResponse => "rpc_invalid_response",
        Failure::InvalidConfiguration => "rpc_configuration",
    }
}

struct Writer<'a> {
    root: &'a Path,
    sources: &'a Sources,
    ids: Vec<String>,
    health: Vec<Health>,
}

impl Writer<'_> {
    fn publish(&self, index: usize) {
        if let (Some(id), Some(health)) = (self.ids.get(index), self.health.get(index)) {
            self.sources.streams.set(VENUE, id, health.clone());
        }
    }

    fn append(&self, index: usize, time: i64, lines: &[u8]) -> Result<()> {
        let id = self.ids.get(index).ok_or("unknown pool stream")?;
        let _serial = APPEND
            .lock()
            .map_err(|_| "recording append lock poisoned")?;
        append(self.root, self.sources, VENUE, id, time, lines)?;
        Ok(())
    }

    fn write(&mut self, batches: Vec<Batch>, received_ms: i64) -> Result<()> {
        for batch in batches {
            let mut health = self
                .health
                .get(batch.pool)
                .ok_or("unknown pool stream")?
                .clone();
            for record in &batch.records {
                if record.kind() == "pool" {
                    health.observe(record, self.sources.recording.depth, None, None)?;
                }
            }
            let mut lines = Vec::new();
            for record in &batch.records {
                let mut line = Vec::new();
                write_line(&mut line, record)?;
                if (lines.len() + line.len()) as u64 > MAX_BATCH {
                    self.append(batch.pool, received_ms, &lines)?;
                    lines.clear();
                }
                lines.extend(line);
            }
            self.append(batch.pool, received_ms, &lines)?;
            health.state = "live";
            health.last_error = None;
            health.last_message_ms = Some(received_ms);
            health.latency_ms = Some(received_ms - batch.head.time_ms);
            health.records += batch.records.len();
            health.books += batch
                .records
                .iter()
                .filter(|record| record.kind() == "book")
                .count();
            *self
                .health
                .get_mut(batch.pool)
                .ok_or("unknown pool stream")? = health;
            self.publish(batch.pool);
        }
        Ok(())
    }

    fn interrupt(
        &mut self,
        active: &[bool],
        reason: GapReason,
        error: Option<&'static str>,
    ) -> Result<()> {
        let time = now_ms()?;
        for (index, _) in active.iter().enumerate().filter(|(_, active)| **active) {
            let mut lines = Vec::new();
            write_gap(&mut lines, time, reason)?;
            self.append(index, time, &lines)?;
            if let Some(health) = self.health.get_mut(index) {
                health.latest.clear();
                health.gap_count += 1;
                health.last_error = error;
                if error.is_some() {
                    health.state = "reconnecting";
                    health.reconnect_count += 1;
                }
            }
            self.publish(index);
        }
        Ok(())
    }

    fn block(&mut self, index: usize, reason: &'static str) {
        if let Some(health) = self.health.get_mut(index) {
            health.state = "blocked";
            health.blocked_reason = Some(reason);
            health.last_error = None;
        }
        self.publish(index);
    }
}

pub(super) fn start(root: &Path, sources: &Sources) -> Result<()> {
    if sources.ethereum.is_none() || !sources.venues.get(VENUE).is_some_and(|source| source.real) {
        return Ok(());
    }
    let (root, sources): (PathBuf, Sources) = (root.to_path_buf(), sources.clone());
    drop(
        thread::Builder::new()
            .name(format!("live-{VENUE}"))
            .spawn(move || {
                if let Err(error) = run(&root, &sources) {
                    eprintln!("live stream {VENUE} stopped: {error}");
                    if let Some(chain) = &sources.ethereum {
                        for pool in &chain.pools {
                            sources.streams.set(
                                VENUE,
                                &pool.id,
                                Health {
                                    state: "blocked",
                                    blocked_reason: Some("stream_error"),
                                    ..Health::default()
                                },
                            );
                        }
                    }
                }
            })?,
    );
    Ok(())
}

fn run(root: &Path, sources: &Sources) -> Result<()> {
    let chain = sources
        .ethereum
        .as_ref()
        .ok_or("Ethereum venue is not configured")?;
    let mut poller = Poller {
        pools: chain
            .pools
            .iter()
            .map(|pool| {
                Ok(Tracked {
                    pool: pool.clone(),
                    recorded: last_pool_block(root, VENUE, &pool.id)?,
                    active: true,
                })
            })
            .collect::<Result<_>>()?,
        last: None,
    };
    let mut writer = Writer {
        root,
        sources,
        ids: chain.pools.iter().map(|pool| pool.id.clone()).collect(),
        health: vec![
            Health {
                state: "connecting",
                ..Health::default()
            };
            chain.pools.len()
        ],
    };
    let all = vec![true; chain.pools.len()];
    writer.interrupt(&all, GapReason::CaptureBoundary, None)?;
    let mut verified = false;
    let mut failures = 0_u32;
    loop {
        let failure = poll(
            chain,
            sources,
            &mut poller,
            &mut writer,
            &mut verified,
            &mut failures,
        )?;
        let active: Vec<bool> = poller.pools.iter().map(|tracked| tracked.active).collect();
        let Some(failure) = failure else {
            poller.last = None;
            writer.interrupt(&active, GapReason::Disconnect, None)?;
            failures = 0;
            continue;
        };
        if failure == Failure::InvalidConfiguration || !active.contains(&true) {
            let code = if failure == Failure::InvalidConfiguration {
                "rpc_configuration"
            } else {
                "pool_mismatch"
            };
            for (index, active) in active.iter().enumerate() {
                if *active {
                    writer.block(index, code);
                }
            }
            let blocked_on = active_rpc(chain, sources);
            while active_rpc(chain, sources) == blocked_on {
                thread::sleep(POLL);
            }
            for tracked in &mut poller.pools {
                tracked.active = true;
            }
            poller.last = None;
            verified = false;
            failures = 0;
            continue;
        }
        poller.last = None;
        writer.interrupt(&active, GapReason::Disconnect, Some(reason(failure)))?;
        failures = failures.saturating_add(1);
        let ceiling = (BACKOFF_FLOOR_MS << (failures - 1).min(5)).min(BACKOFF_CEILING_MS);
        thread::sleep(Duration::from_millis(fastrand::u64(ceiling / 2..=ceiling)));
    }
}

fn active_rpc(chain: &Chain, sources: &Sources) -> String {
    sources
        .endpoints
        .custom(crate::services::RPC_ETHEREUM)
        .unwrap_or_else(|| chain.endpoint.clone())
}

fn poll(
    chain: &Chain,
    sources: &Sources,
    poller: &mut Poller,
    writer: &mut Writer<'_>,
    verified: &mut bool,
    failures: &mut u32,
) -> Result<Option<Failure>> {
    let endpoint = active_rpc(chain, sources);
    let mut rpc = match pools::connect(&endpoint, &chain.pools) {
        Ok(rpc) => rpc,
        Err(failure) => return Ok(Some(failure)),
    };
    if !*verified {
        match poller.verify(&mut rpc) {
            Ok(rejected) => {
                for index in rejected {
                    eprintln!(
                        "live {VENUE}: pool {} failed on-chain verification",
                        writer.ids.get(index).map_or("?", String::as_str)
                    );
                    writer.block(index, "pool_mismatch");
                }
            }
            Err(failure) => return Ok(Some(failure)),
        }
        *verified = true;
        if !poller.pools.iter().any(|tracked| tracked.active) {
            return Ok(Some(Failure::InvalidResponse));
        }
    }
    loop {
        if active_rpc(chain, sources) != endpoint {
            *verified = false;
            return Ok(None);
        }
        match poller.cycle(&mut rpc, now_ms()?) {
            Ok(batches) if batches.is_empty() => thread::sleep(POLL),
            Ok(batches) => {
                writer.write(batches, now_ms()?)?;
                *failures = 0;
            }
            Err(failure) => return Ok(Some(failure)),
        }
    }
}

pub(crate) fn check(sources: &Sources) -> Result<Value> {
    let chain = sources
        .ethereum
        .as_ref()
        .ok_or("live sources have no [venues.ethereum]")?;
    let failed = |failure: Failure| format!("Ethereum pool check failed: {}", reason(failure));
    let endpoint = active_rpc(chain, sources);
    let mut rpc = pools::connect(&endpoint, &chain.pools).map_err(failed)?;
    let mut poller = Poller {
        pools: chain
            .pools
            .iter()
            .map(|pool| Tracked {
                pool: pool.clone(),
                recorded: None,
                active: true,
            })
            .collect(),
        last: None,
    };
    let rejected = poller.verify(&mut rpc).map_err(failed)?;
    let batches = poller.cycle(&mut rpc, now_ms()?).map_err(failed)?;
    let mut rows = Vec::new();
    for (index, tracked) in poller.pools.iter().enumerate() {
        let mut row = serde_json::json!({
            "id": tracked.pool.id, "protocol": tracked.pool.protocol.name(),
            "address": tracked.pool.address, "verified": !rejected.contains(&index),
        });
        if let Some(batch) = batches.iter().find(|batch| batch.pool == index) {
            let trades = batch
                .records
                .iter()
                .filter(|record| record.kind() == "trade")
                .count();
            let pool = batch
                .records
                .iter()
                .find(|record| record.kind() == "pool")
                .ok_or("missing pool record")?;
            let fields = row.as_object_mut().ok_or("expected pool row")?;
            fields.insert("swaps".into(), trades.into());
            fields.insert("block_time_ms".into(), batch.head.time_ms.into());
            fields.extend(pool.view(1)?);
        }
        rows.push(row);
    }
    Ok(serde_json::json!({"chain_id": pools::CHAIN_ID, "pools": rows}))
}

#[cfg(test)]
mod tests;
