mod backtests;
mod binance;
mod coinbase;
mod companies;
mod coverage;
mod custom_candles;
mod evm_quotes;
mod freshness;
mod http;
mod hyperliquid;
mod markets;
mod news;
mod queue;
mod research_notes;
mod rest_endpoint;
mod sandbox_runner;
mod services;
mod strategies;
mod uniswap;
mod user_feeds;

use std::{
    env, fs, io,
    net::{Ipv4Addr, SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use coinbase::Coinbase;
use coverage::{FetcherName, Period, Registry};
use custom_candles::{Connector, RestDefinition};
use glitch_collect::{
    Error as CollectError, FeedClient, InfoRequest, Network, PublicClient, RawResponse,
    RequestBudget,
    binance::{CandleWindow, Unit},
    coinbase::{Backfill, CoinbaseClient, PageResponse},
};
use http::{Api, now_ms};
use queue::{Fetcher, Job, Noop, Queue, Work};
use rusqlite::Connection;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const USAGE: &str = "usage: glitch-feeds recordings-import LIVE_SOURCES.toml ARCHIVE_ROOT VENUE INSTRUMENT [--hyperliquid-wire] < events.ndjson\n       glitch-feeds recordings-import-binance LIVE_SOURCES.toml ARCHIVE_ROOT INSTRUMENT < capture.ndjson\n       glitch-feeds recordings-import-coinbase LIVE_SOURCES.toml ARCHIVE_ROOT INSTRUMENT < frames.ndjson\n       glitch-feeds recordings-import-bitget LIVE_SOURCES.toml ARCHIVE_ROOT INSTRUMENT < frames.ndjson\n       glitch-feeds recordings-capture-bitget LIVE_SOURCES.toml ARCHIVE_ROOT INSTRUMENT SECONDS\n       glitch-feeds rest-connector-schema\n       glitch-feeds test-rest-endpoint (--public | --auth-env FILE | --fixture FILE) < feed.json\n       glitch-feeds collect-rest-window --public CANDLES < feed.json\n       glitch-feeds evm-rpc-check CONFIG.toml\n       glitch-feeds recordings-check-ethereum LIVE_SOURCES.toml\n       glitch-feeds evm-pamm-sample RPC.toml LADDER.toml\n       glitch-feeds evm-amm-capture RPC.toml FIRST_BLOCK BLOCK_COUNT [--secondary]\n       glitch-feeds evm-amm-assemble BATCH.json [BATCH.json ...]\n       glitch-feeds serve REGISTRY ARCHIVE_ROOT JOBS.sqlite3 [BIND] [WORKERS] [MIN_FREE_BYTES] [--allowed-host HOST]... [--web-dir DIR] [--live-sources FILE] [--allow-wildcard --proxy-token-file FILE] [--research-registry FILE]";

struct ServeOptions {
    bind: SocketAddr,
    workers: usize,
    min_free_bytes: u64,
    allowed_hosts: Vec<String>,
    proxy_token: Option<String>,
    web_dir: Option<PathBuf>,
    research_registry: Option<PathBuf>,
    live_sources: Option<PathBuf>,
}

impl ServeOptions {
    fn parse(args: impl IntoIterator<Item = String>) -> Result<Self> {
        let mut args = args.into_iter();
        let mut positional = Vec::new();
        let mut allowed_hosts = Vec::new();
        let mut web_dir = None;
        let mut wildcard = false;
        let mut proxy_token_file = None;
        let mut research_registry = None;
        let mut live_sources = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--allowed-host" => {
                    let host = args.next().ok_or("missing --allowed-host value")?;
                    if !glitch_web::valid_proxy_host(&host) {
                        return Err(
                            "--allowed-host requires a DNS name without a scheme or port".into(),
                        );
                    }
                    allowed_hosts.push(host);
                }
                "--web-dir" if web_dir.is_none() => {
                    let dir = args
                        .next()
                        .filter(|dir| !dir.is_empty() && !dir.starts_with("--"));
                    web_dir = Some(PathBuf::from(dir.ok_or("missing --web-dir value")?));
                }
                "--proxy-token-file" if proxy_token_file.is_none() => {
                    proxy_token_file = Some(args.next().ok_or("missing --proxy-token-file value")?);
                }
                "--live-sources" if live_sources.is_none() => {
                    let path = args
                        .next()
                        .filter(|path| !path.is_empty() && !path.starts_with("--"));
                    live_sources = Some(PathBuf::from(path.ok_or("missing --live-sources file")?));
                }
                "--research-registry" if research_registry.is_none() => {
                    let path = args
                        .next()
                        .filter(|path| !path.is_empty() && !path.starts_with("--"));
                    research_registry = Some(PathBuf::from(
                        path.ok_or("missing --research-registry file")?,
                    ));
                }
                "--allow-wildcard" if !wildcard => wildcard = true,
                _ if arg.starts_with('-') => return Err(USAGE.into()),
                _ => positional.push(arg),
            }
        }
        let mut positional = positional.iter().map(String::as_str);
        let value = positional.next().unwrap_or("127.0.0.1:8080");
        let addr: SocketAddr = value
            .parse()
            .map_err(|_| "bind must be a numeric IP address and port")?;
        let (bind, proxy_token) = if wildcard {
            if addr.ip() != Ipv4Addr::UNSPECIFIED || allowed_hosts.is_empty() {
                return Err(
                    "--allow-wildcard requires an IPv4 wildcard and an allowed host".into(),
                );
            }
            let path = proxy_token_file.ok_or("--allow-wildcard requires --proxy-token-file")?;
            (addr, Some(glitch_web::read_proxy_token(Path::new(&path))?))
        } else {
            if proxy_token_file.is_some() {
                return Err("--proxy-token-file requires --allow-wildcard".into());
            }
            (glitch_web::parse_bind(value)?, None)
        };
        let workers = positional.next().unwrap_or("2").parse()?;
        let min_free_bytes = positional.next().unwrap_or("1073741824").parse()?;
        if !(1..=16).contains(&workers) || positional.next().is_some() {
            return Err(USAGE.into());
        }
        Ok(Self {
            bind,
            workers,
            min_free_bytes,
            allowed_hosts,
            proxy_token,
            web_dir,
            research_registry,
            live_sources,
        })
    }
}

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    use markets::recordings::{self, Sources};
    match args.next().as_deref() {
        Some("rest-connector-schema") if args.next().is_none() => {
            println!("{}", RestDefinition::schema());
            return Ok(());
        }
        Some("rest-connector-schema") => return Err(USAGE.into()),
        Some("test-rest-endpoint") => {
            let mode = match (args.next().as_deref(), args.next(), args.next()) {
                (Some("--public"), None, None) => rest_endpoint::Mode::Public,
                (Some("--auth-env"), Some(path), None) => {
                    rest_endpoint::Mode::Authorized(PathBuf::from(path))
                }
                (Some("--fixture"), Some(path), None) => {
                    let rows = rest_endpoint::run_fixture(io::stdin().lock(), Path::new(&path))?;
                    println!("{rows}");
                    return Ok(());
                }
                _ => return Err(USAGE.into()),
            };
            println!("{}", rest_endpoint::run(io::stdin().lock(), &mode)?);
            return Ok(());
        }
        Some("collect-rest-window") => {
            let candles = match (args.next().as_deref(), args.next(), args.next()) {
                (Some("--public"), Some(count), None) => count.parse::<usize>()?,
                _ => return Err(USAGE.into()),
            };
            println!(
                "{}",
                rest_endpoint::collect_public(io::stdin().lock(), candles)?
            );
            return Ok(());
        }
        Some("recordings-import") => {
            let config = args.next().ok_or(USAGE)?;
            let root = args.next().ok_or(USAGE)?;
            let venue = args.next().ok_or(USAGE)?;
            let instrument = args.next().ok_or(USAGE)?;
            let wire = match args.next().as_deref() {
                None => false,
                Some("--hyperliquid-wire") if venue == "hyperliquid" && args.next().is_none() => {
                    true
                }
                _ => return Err(USAGE.into()),
            };
            let sources = Sources::load(Some(Path::new(&config)))?;
            let input = std::io::stdin().lock();
            let root = Path::new(&root);
            let count = if wire {
                recordings::import_frames(root, &sources, &instrument, now_ms, input)?
            } else {
                recordings::append(root, &sources, &venue, &instrument, now_ms()?, input)?
            };
            println!("{count} records imported");
            return Ok(());
        }
        Some(command @ ("recordings-import-coinbase" | "recordings-import-binance")) => {
            let config = args.next().ok_or(USAGE)?;
            let root = args.next().ok_or(USAGE)?;
            let instrument = args.next().ok_or(USAGE)?;
            if args.next().is_some() {
                return Err(USAGE.into());
            }
            let sources = Sources::load(Some(Path::new(&config)))?;
            let import = if command == "recordings-import-binance" {
                recordings::import_binance
            } else {
                recordings::import_coinbase
            };
            let count = import(
                Path::new(&root),
                &sources,
                &instrument,
                now_ms()?,
                std::io::stdin().lock(),
            )?;
            println!("{count} records imported");
            return Ok(());
        }
        Some("recordings-import-bitget") => {
            let config = args.next().ok_or(USAGE)?;
            let root = args.next().ok_or(USAGE)?;
            let instrument = args.next().ok_or(USAGE)?;
            if args.next().is_some() {
                return Err(USAGE.into());
            }
            let sources = Sources::load(Some(Path::new(&config)))?;
            let count = recordings::bitget::import(
                Path::new(&root),
                &sources,
                &instrument,
                now_ms()?,
                std::io::stdin().lock(),
            )?;
            println!("{count} Bitget records imported");
            return Ok(());
        }
        Some("recordings-capture-bitget") => {
            let config = args.next().ok_or(USAGE)?;
            let root = args.next().ok_or(USAGE)?;
            let instrument = args.next().ok_or(USAGE)?;
            let seconds = args.next().ok_or(USAGE)?.parse()?;
            if args.next().is_some() {
                return Err(USAGE.into());
            }
            let sources = Sources::load(Some(Path::new(&config)))?;
            let health =
                recordings::stream::record(Path::new(&root), &sources, &instrument, seconds)?;
            println!("{}", serde_json::to_string(&health)?);
            if !health.completed() {
                return Err(
                    "Bitget capture ended without usable completion; see capture status".into(),
                );
            }
            return Ok(());
        }
        Some("recordings-check-ethereum") => {
            let config = args.next().ok_or(USAGE)?;
            if args.next().is_some() {
                return Err(USAGE.into());
            }
            let sources = Sources::load(Some(Path::new(&config)))?;
            println!("{}", recordings::ethereum::check(&sources)?);
            return Ok(());
        }
        Some("evm-rpc-check") => {
            let path = args.next().ok_or(USAGE)?;
            if args.next().is_some() {
                return Err(USAGE.into());
            }
            println!("{}", evm_quotes::check_rpc(Path::new(&path))?);
            return Ok(());
        }
        Some("evm-amm-capture") => {
            let rpc = args.next().ok_or(USAGE)?;
            let first = args.next().ok_or(USAGE)?.parse()?;
            let count = args.next().ok_or(USAGE)?.parse()?;
            let secondary = match args.next().as_deref() {
                None => false,
                Some("--secondary") if args.next().is_none() => true,
                _ => return Err(USAGE.into()),
            };
            println!(
                "{}",
                evm_quotes::capture_amm(Path::new(&rpc), first, count, secondary)?
            );
            return Ok(());
        }
        Some("evm-amm-assemble") => {
            let capture = markets::replay::assembly::assemble(args, now_ms()?)?;
            let mut stdout = io::stdout().lock();
            io::Write::write_all(&mut stdout, &capture)?;
            io::Write::write_all(&mut stdout, b"\n")?;
            return Ok(());
        }
        Some("evm-pamm-sample") => {
            let rpc = args.next().ok_or(USAGE)?;
            let ladder = args.next().ok_or(USAGE)?;
            if args.next().is_some() {
                return Err(USAGE.into());
            }
            println!(
                "{}",
                evm_quotes::sample_rpc(Path::new(&rpc), Path::new(&ladder))?
            );
            return Ok(());
        }
        Some("serve") => {}
        _ => return Err(USAGE.into()),
    }
    let registry = Registry::parse(&fs::read_to_string(args.next().ok_or("missing registry")?)?)?;
    let root = PathBuf::from(args.next().ok_or("missing archive root")?);
    let database = args.next().ok_or("missing jobs database")?;
    let options = ServeOptions::parse(args)?;
    let mut live_sources = Sources::load(options.live_sources.as_deref())?;
    let bundle = options
        .web_dir
        .as_deref()
        .map(glitch_web::WebBundle::load)
        .transpose()?;
    if registry.0.values().any(coverage::Feed::is_coinbase) {
        require_worker_priority()?;
    }
    fs::create_dir_all(&root)?;
    let _archive_guard = lock_archive_root(&root)?;
    let listener = TcpListener::bind(options.bind)?;
    // One serve process per jobs database. The lock sits on a sidecar file because on macOS a
    // `flock` on the database inode blocks SQLite's own `fcntl` locks ("database is locked").
    let mut guard_path = Path::new(&database).as_os_str().to_os_string();
    guard_path.push(".serve-lock");
    let guard = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(guard_path)?;
    guard.try_lock()?;
    let evidence_path = options
        .research_registry
        .unwrap_or_else(|| Path::new(&database).with_file_name("registry.sqlite3"));
    let queue = Queue::open(
        Connection::open(&database)?,
        Some(glitch_store::Registry::open_rw(&evidence_path)?),
    )?;
    companies::validate_configuration()?;
    live_sources.endpoints = services::Endpoints::load(&root)?;
    let markets = markets::MarketData::from_env(&root, &live_sources)?;
    let news = news::LiveNews::from_env(&root)?;
    let api = Arc::new(Api {
        registry,
        root,
        queue,
        min_free_bytes: options.min_free_bytes,
        markets,
        news,
        live_sources: Some(live_sources),
    });
    for index in 0..options.workers {
        let api = Arc::clone(&api);
        let database = PathBuf::from(&database);
        drop(
            thread::Builder::new()
                .name(format!("feed-worker-{index}"))
                .spawn(move || {
                    let mut next_schedule_check = Instant::now();
                    loop {
                        if index == 0 && Instant::now() >= next_schedule_check {
                            next_schedule_check = Instant::now() + Duration::from_secs(1);
                            let result = http::now_ms().and_then(|now| {
                                api.run_scheduled(now, || {
                                    let floor = api.registry.disk_floor_bytes();
                                    Ok(disk_available(&api.root, floor)?
                                        && disk_available(&database, floor)?)
                                })
                            });
                            if let Err(error) = result {
                                eprintln!("feed scheduler error: {error}");
                            }
                        }
                        match api.run_next() {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(error) => eprintln!("feed worker error: {error}"),
                        }
                        thread::sleep(Duration::from_millis(250));
                    }
                })?,
        );
    }
    let backtest_api = Arc::clone(&api);
    let runner = sandbox_runner::SandboxRunner(
        std::env::var_os("GLITCH_BACKTEST_PYTHON").map(PathBuf::from),
    );
    drop(
        thread::Builder::new()
            .name("backtest-worker".into())
            .spawn(move || {
                loop {
                    match backtests::work_one(&backtest_api.queue, &backtest_api.root, &runner) {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(error) => eprintln!("backtest worker error: {error}"),
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            })?,
    );
    serve_with_streams(&api.root, api.live_sources.as_ref(), || {
        http::serve(
            &api,
            listener,
            &options.allowed_hosts,
            options.proxy_token,
            bundle.as_ref(),
        )
    })
}

fn serve_with_streams(
    root: &Path,
    sources: Option<&markets::recordings::Sources>,
    serve: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let _subscriptions = sources
        .map(|sources| markets::recordings::stream::start(root, sources))
        .transpose()?;
    serve()
}

pub(crate) fn lock_archive_root(root: &Path) -> Result<fs::File> {
    let lock = fs::File::open(root)?;
    lock.try_lock_shared()?;
    Ok(lock)
}

fn require_worker_priority() -> Result<()> {
    let output = Command::new("ps")
        .args(["-o", "ni=", "-p", &std::process::id().to_string()])
        .output()?;
    if !output.status.success() || std::str::from_utf8(&output.stdout)?.trim().parse::<i8>()? < 10 {
        return Err("start real feed workers with nice -n 10".into());
    }
    Ok(())
}

fn disk_available(path: &Path, floor_bytes: u64) -> Result<bool> {
    let filesystem = rustix::fs::statvfs(path)?;
    let available_bytes = u128::from(filesystem.f_bavail) * u128::from(filesystem.f_frsize);
    Ok(available_bytes >= u128::from(floor_bytes))
}

type HyperliquidPost<'a> =
    dyn FnMut(&InfoRequest<'_>) -> std::result::Result<RawResponse, CollectError> + 'a;
type SubgraphPost<'a> =
    dyn FnMut(&url::Url, Vec<u8>) -> std::result::Result<Vec<u8>, CollectError> + 'a;

struct Remote<'a> {
    hyperliquid: Box<HyperliquidPost<'a>>,
    subgraph: Box<SubgraphPost<'a>>,
}

impl Remote<'_> {
    fn unavailable(reason: &'static str) -> Self {
        Self {
            hyperliquid: Box::new(move |_| Err(io::Error::other(reason).into())),
            subgraph: Box::new(move |_, _| Err(io::Error::other(reason).into())),
        }
    }
}

fn coinbase_fetch() -> std::result::Result<
    impl FnMut(Backfill) -> std::result::Result<PageResponse, CollectError>,
    CollectError,
> {
    let mut client = None;
    let mut budget = RequestBudget::new(coinbase::REQUEST_BUDGET)?;
    Ok(move |request| {
        let client = match &mut client {
            Some(client) => client,
            slot @ None => slot.insert(CoinbaseClient::new()?),
        };
        client.fetch_page(request, &mut budget.scope())
    })
}

impl Api {
    fn run_scheduled(&self, now: i64, disk_ok: impl Fn() -> Result<bool>) -> Result<()> {
        self.run_scheduled_with(now, disk_ok, |request| coinbase_fetch()?(request))
    }

    fn run_scheduled_with(
        &self,
        now: i64,
        disk_ok: impl Fn() -> Result<bool>,
        mut fetch: impl FnMut(Backfill) -> std::result::Result<PageResponse, CollectError>,
    ) -> Result<()> {
        for feed in self.registry.0.values() {
            let Some(schedule) = feed.keep_fresh else {
                continue;
            };
            let (close, due) = schedule.latest_due(now);
            let Some(period) = feed.scheduled_bucket(close)? else {
                continue;
            };
            if !self.queue.scheduled_candidate(&feed.id, close)? {
                continue;
            }
            if !disk_ok()? {
                break;
            }
            if let Some(job) = self.queue.claim_scheduled(&feed.id, period, close, due)? {
                self.run_job(
                    &job,
                    &mut fetch,
                    |_, _, _| Err("scheduled archive sync is unavailable".into()),
                    Remote::unavailable("scheduled Hyperliquid and Uniswap sync is unavailable"),
                )?;
            }
        }
        Ok(())
    }

    fn run_next(&self) -> Result<bool> {
        let mut hyperliquid = None;
        let mut hyperliquid_budget = RequestBudget::new(hyperliquid::REQUEST_BUDGET)?;
        let mut hyperliquid_scope = hyperliquid_budget.scope();
        let mut subgraph = None;
        let mut subgraph_budget = RequestBudget::new(uniswap::REQUEST_BUDGET)?;
        let mut subgraph_scope = subgraph_budget.scope();
        self.run_next_checked(
            coinbase_fetch()?,
            binance::collector()?,
            Remote {
                hyperliquid: Box::new(|request| {
                    let client = match &mut hyperliquid {
                        Some(client) => client,
                        slot @ None => slot.insert(PublicClient::new(Network::Mainnet)?),
                    };
                    client.post_history(request, &mut hyperliquid_scope)
                }),
                subgraph: Box::new(|url, body| {
                    let client = match &mut subgraph {
                        Some(client) => client,
                        slot @ None => slot.insert(FeedClient::new()?),
                    };
                    client.post_json(url, body, &mut subgraph_scope)
                }),
            },
            require_worker_priority,
        )
    }

    #[cfg(test)]
    fn run_next_with(
        &self,
        fetch: impl FnMut(Backfill) -> std::result::Result<PageResponse, CollectError>,
    ) -> Result<bool> {
        self.run_next_checked(
            fetch,
            binance::collector()?,
            Remote::unavailable("test transport is offline"),
            || Ok(()),
        )
    }

    fn run_next_checked(
        &self,
        fetch: impl FnMut(Backfill) -> std::result::Result<PageResponse, CollectError>,
        collect: impl FnMut(&Unit, &Path, bool) -> Result<Vec<CandleWindow>>,
        remote: Remote<'_>,
        priority: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        let Some(job) = self.queue.claim()? else {
            return Ok(false);
        };
        if job.feed.starts_with(user_feeds::PREFIX)
            && let Err(error) = priority()
        {
            self.queue.finish(job.id, Some(&error.to_string()), false)?;
        } else {
            self.run_job(&job, fetch, collect, remote)?;
        }
        Ok(true)
    }

    fn run_job(
        &self,
        job: &Job,
        fetch: impl FnMut(Backfill) -> std::result::Result<PageResponse, CollectError>,
        collect: impl FnMut(&Unit, &Path, bool) -> Result<Vec<CandleWindow>>,
        remote: Remote<'_>,
    ) -> Result<()> {
        let period = Period::selection(&job.period)?;
        let now = now_ms()?;
        let user = if job.feed.starts_with(user_feeds::PREFIX) {
            self.queue
                .user_feeds()?
                .into_iter()
                .find(|user| user.enabled && user.feed.id == job.feed)
        } else {
            None
        };
        let feed = self
            .registry
            .0
            .get(&job.feed)
            .or(user.as_ref().map(|user| &user.feed))
            .filter(|feed| {
                job.scheduled_bucket_end_ms.is_some()
                    || feed.expected_at(period, now).is_ok_and(|buckets| {
                        i64::try_from(buckets.len()).is_ok_and(|total| {
                            job.buckets_total == total
                                || (feed.closes_each_interval() && job.buckets_total < total)
                                || (feed.uses_daily_sync()
                                    && job.buckets_total < total
                                    && job.buckets_total % (coverage::DAY / feed.interval_minutes)
                                        == 0)
                        })
                    })
            });
        if let Some((feed, fetcher)) = feed.and_then(|feed| Some((feed, feed.fetcher?))) {
            let work = Work {
                job,
                check_cancel: &|| self.queue.check_cancel(job.id),
                progress: &|done| self.queue.progress(job.id, done),
                record_window: &|window| {
                    self.queue.record_window(job, feed.interval_minutes, window)
                },
            };
            let result = match fetcher {
                FetcherName::Noop => Noop.run(work),
                FetcherName::CoinbaseCandles => Coinbase {
                    feed,
                    root: &self.root,
                    period,
                    min_free_bytes: self.min_free_bytes,
                    fetch,
                }
                .run(work),
                FetcherName::BinanceKlines
                | FetcherName::BinanceUsdMKlines
                | FetcherName::BinanceUsdMMarkPriceKlines
                | FetcherName::BinanceUsdMFunding => binance::Binance {
                    feed,
                    root: &self.root,
                    period,
                    min_free_bytes: self.min_free_bytes,
                    collect,
                }
                .run(work),
                FetcherName::HyperliquidCandles | FetcherName::HyperliquidFunding => {
                    hyperliquid::Hyperliquid {
                        feed,
                        root: &self.root,
                        period,
                        min_free_bytes: self.min_free_bytes,
                        post: remote.hyperliquid,
                    }
                    .run(work)
                }
                FetcherName::UniswapV3 => uniswap::Uniswap {
                    feed,
                    root: &self.root,
                    period,
                    min_free_bytes: self.min_free_bytes,
                    post: remote.subgraph,
                }
                .run(work),
            };
            let error = result.err();
            if (user.is_some() || feed.keep_fresh.is_some())
                && matches!(
                    error.as_deref().and_then(|error| error.downcast_ref()),
                    Some(CollectError::RateLimited)
                )
            {
                self.queue
                    .stop_rate_limited(job, feed.keep_fresh.is_some())?;
            } else {
                let quarantined = error.as_deref().is_some_and(|error| {
                    matches!(
                        error.downcast_ref(),
                        Some(CollectError::CoinbaseQuarantine(_))
                    ) || matches!(
                        error.downcast_ref(),
                        Some(glitch_collect::binance::Failure::Quarantine(_))
                    ) || error
                        .downcast_ref::<glitch_collect::hyperliquid_history::HistoryError>()
                        .is_some()
                        || error.downcast_ref::<uniswap::Quarantine>().is_some()
                });
                let message = error.map(|error| error.to_string());
                self.queue.finish(job.id, message.as_deref(), quarantined)?;
            }
        } else {
            self.queue.cancel_unavailable(job.id)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
