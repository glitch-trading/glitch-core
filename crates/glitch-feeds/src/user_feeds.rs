use glitch_collect::binance::{SPOT_SYMBOL_PATTERN, USD_M_SYMBOLS, valid_spot_symbol};
use glitch_collect::hyperliquid_history::MARKETS;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Queue, Result,
    coverage::{Feed, FetcherName, date, valid_id},
    custom_candles::RestSettings,
};

pub(crate) const PREFIX: &str = "user-";
pub(crate) const COINBASE: &str = "coinbase_candles";
pub(crate) const BINANCE: &str = "binance_klines";
const BINANCE_MARK: &str = "binance_usd_m_mark_price_klines";
const BINANCE_FUNDING: &str = "binance_usd_m_funding";
const BINANCE_USD_M: &str = "binance_usd_m_klines";
const HL_CANDLES: &str = "hyperliquid_candles";
const HL_FUNDING: &str = "hyperliquid_funding";
const UNISWAP: &str = "uniswap_v3";
const POOL_PATTERN: &str = "^0x[0-9a-f]{40}$";
const BINANCE_TERMS: &str = "binance-vision-v1";
const BINANCE_INTERVALS: &[i64] = &[1, 5, 15, 60, 240, 1440];
const CAPACITY: usize = 16;

struct Connector {
    kind: &'static str,
    label: &'static str,
    endpoint: &'static str,
    fetcher: FetcherName,
    instrument: Instrument,
    intervals: &'static [i64],
    earliest: &'static str,
    terms: Option<&'static str>,
    custom_endpoint: Option<&'static str>,
}

enum Instrument {
    Listed(&'static [&'static str]),
    BinanceSpot,
    Pool,
}

impl Instrument {
    fn accepts(&self, symbol: &str) -> bool {
        match self {
            Self::Listed(symbols) => symbols.contains(&symbol),
            Self::BinanceSpot => valid_spot_symbol(symbol),
            Self::Pool => symbol.strip_prefix("0x").is_some_and(|hex| {
                hex.len() == 40
                    && hex
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            }),
        }
    }

    fn schema(&self) -> Value {
        match self {
            Self::Listed(symbols) => json!({"type": "string", "enum": symbols}),
            Self::BinanceSpot => {
                json!({"type": "string", "pattern": SPOT_SYMBOL_PATTERN, "placeholder": "ETHUSDT"})
            }
            Self::Pool => {
                json!({"type": "string", "pattern": POOL_PATTERN, "title": "Pool address", "placeholder": "0x…"})
            }
        }
    }
}

const CONNECTORS: &[Connector] = &[
    Connector {
        kind: COINBASE,
        fetcher: FetcherName::CoinbaseCandles,
        label: "Coinbase Exchange",
        endpoint: "https://api.exchange.coinbase.com",
        instrument: Instrument::Listed(&["BTC-USD", "ETH-USD"]),
        intervals: &[1, 60],
        earliest: "2020-01-01",
        terms: None,
        custom_endpoint: None,
    },
    Connector {
        kind: BINANCE,
        fetcher: FetcherName::BinanceKlines,
        label: "Binance Spot",
        endpoint: "https://data.binance.vision",
        instrument: Instrument::BinanceSpot,
        intervals: BINANCE_INTERVALS,
        earliest: "2017-08-18",
        terms: Some(BINANCE_TERMS),
        custom_endpoint: None,
    },
    Connector {
        kind: BINANCE_USD_M,
        fetcher: FetcherName::BinanceUsdMKlines,
        label: "Binance USD-M trade candles",
        endpoint: "https://data.binance.vision",
        instrument: Instrument::Listed(USD_M_SYMBOLS),
        intervals: BINANCE_INTERVALS,
        earliest: "2019-09-08",
        terms: Some(BINANCE_TERMS),
        custom_endpoint: None,
    },
    Connector {
        kind: BINANCE_MARK,
        fetcher: FetcherName::BinanceUsdMMarkPriceKlines,
        label: "Binance USD-M mark-price candles",
        endpoint: "https://data.binance.vision",
        instrument: Instrument::Listed(USD_M_SYMBOLS),
        intervals: BINANCE_INTERVALS,
        earliest: "2019-09-08",
        terms: Some(BINANCE_TERMS),
        custom_endpoint: None,
    },
    Connector {
        kind: BINANCE_FUNDING,
        fetcher: FetcherName::BinanceUsdMFunding,
        label: "Binance USD-M funding (monthly archive)",
        endpoint: "https://data.binance.vision",
        instrument: Instrument::Listed(USD_M_SYMBOLS),
        intervals: &[60],
        earliest: "2019-10-01",
        terms: Some(BINANCE_TERMS),
        custom_endpoint: None,
    },
    Connector {
        kind: HL_CANDLES,
        fetcher: FetcherName::HyperliquidCandles,
        label: "Hyperliquid perpetual candles",
        endpoint: "https://api.hyperliquid.xyz/info",
        instrument: Instrument::Listed(MARKETS),
        intervals: &[1, 5, 15, 60, 240, 1440],
        earliest: "2023-01-01",
        terms: None,
        custom_endpoint: None,
    },
    Connector {
        kind: HL_FUNDING,
        fetcher: FetcherName::HyperliquidFunding,
        label: "Hyperliquid perpetual funding",
        endpoint: "https://api.hyperliquid.xyz/info",
        instrument: Instrument::Listed(MARKETS),
        intervals: &[60],
        earliest: "2023-01-01",
        terms: None,
        custom_endpoint: None,
    },
    Connector {
        kind: UNISWAP,
        fetcher: FetcherName::UniswapV3,
        label: "Uniswap v3 pool days",
        endpoint: "",
        instrument: Instrument::Pool,
        intervals: &[1440],
        earliest: "2021-05-05",
        terms: None,
        custom_endpoint: Some("Subgraph HTTPS endpoint"),
    },
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Create {
    id: String,
    connector: String,
    instrument: String,
    interval_minutes: i64,
    start: String,
    terms_acceptance: Option<String>,
    endpoint: Option<String>,
    auth_ref: Option<String>,
    rest_settings: Option<RestSettings>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Batch {
    feeds: Vec<Create>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum CreateRequest {
    Single(Box<Create>),
    Batch(Batch),
}

impl CreateRequest {
    pub fn into_feeds(self) -> Vec<Create> {
        match self {
            Self::Single(feed) => vec![*feed],
            Self::Batch(batch) => batch.feeds,
        }
    }
}

impl Create {
    pub fn valid(&self) -> bool {
        self.auth_ref.is_none()
            && self.rest_settings.is_none()
            && valid_identity(&self.id, &self.start)
            && CONNECTORS.iter().any(|connector| {
                self.connector == connector.kind
                    && match connector.custom_endpoint {
                        Some(_) => self
                            .endpoint
                            .as_deref()
                            .is_some_and(valid_subgraph_endpoint),
                        None => self.endpoint.is_none(),
                    }
                    && connector.instrument.accepts(&self.instrument)
                    && connector.intervals.contains(&self.interval_minutes)
                    && self.start.as_str() >= connector.earliest
                    && self.terms_acceptance.as_deref() == connector.terms
                    && (connector.kind != BINANCE_FUNDING || self.start.ends_with("-01"))
            })
    }
}

pub(crate) fn valid_identity(id: &str, start: &str) -> bool {
    id.starts_with(PREFIX) && id.len() > PREFIX.len() && valid_id(id) && date(start).is_ok()
}

pub(crate) fn valid_subgraph_endpoint(value: &str) -> bool {
    crate::custom_candles::definition::valid_endpoint(value)
        && url::Url::parse(value).is_ok_and(|url| glitch_collect::valid_feed_url(&url))
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Edit {
    Enabled(EnabledEdit),
    Endpoint(EndpointEdit),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EnabledEdit {
    pub enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EndpointEdit {
    pub endpoint: String,
}

pub(crate) fn connectors() -> Value {
    let connectors: Vec<_> = CONNECTORS.iter().map(|connector| {
        let terms_notice = connector.terms.map(|version| json!({
            "version": version,
            "text": "Binance Vision data is for specified noncommercial uses. Review the dataset license and Binance Terms of Use before collecting data.",
            "url": "https://github.com/binance/binance-public-data/blob/master/TERMS_AND_CONDITIONS.md"
        }));
        let mut required = vec!["id", "connector", "instrument", "interval_minutes", "start"];
        let mut properties = serde_json::Map::from_iter([
            ("id".into(), json!({"type": "string", "pattern": r"^user-[a-z0-9\-]{1,75}$"})),
            ("connector".into(), json!({"const": connector.kind})),
            ("instrument".into(), connector.instrument.schema()),
            ("interval_minutes".into(), json!({"type": "integer", "enum": connector.intervals})),
            ("start".into(), json!({"type": "string", "format": "date", "minimum_date": connector.earliest})),
        ]);
        if let Some(title) = connector.custom_endpoint {
            required.push("endpoint");
            drop(properties.insert("endpoint".into(), json!({"type": "string", "format": "uri", "title": title, "maxLength": 2048})));
        }
        if let Some(version) = connector.terms {
            required.push("terms_acceptance");
            drop(properties.insert("terms_acceptance".into(), json!({"const": version})));
        }
        json!({
            "kind": connector.kind,
            "label": connector.label,
            "endpoint": connector.endpoint,
            "dataset": connector.fetcher.managed_dataset(),
            "terms_notice": terms_notice,
            "params_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": required,
                "properties": properties
            }
        })
    }).collect();
    json!({"connectors": connectors})
}

pub(crate) fn migrate(db: &mut rusqlite::Connection) -> Result<()> {
    let tx = db.transaction()?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version < 7 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS rest_candle_settings (
                feed TEXT PRIMARY KEY NOT NULL,
                settings TEXT NOT NULL
            ) STRICT;",
        )?;
    }
    if version < 8 {
        migrate_feed_table(&tx, version)?;
    }
    if version < 9 {
        tx.execute_batch(
            "ALTER TABLE user_feeds ADD COLUMN auth_ref TEXT CHECK(
                auth_ref IS NULL OR (endpoint IS NOT NULL AND length(auth_ref) BETWEEN 8 AND 64
                    AND instr(auth_ref, char(0))=0 AND auth_ref NOT GLOB '*[^A-Z0-9_]*'
                    AND substr(auth_ref, 1, 7)='GLITCH_' AND substr(auth_ref, 8, 1) GLOB '[A-Z]')
            );",
        )?;
        tx.pragma_update(None, "user_version", 9)?;
    }
    let removed = tx
        .prepare("SELECT DISTINCT connector FROM user_feeds")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|kind| !CONNECTORS.iter().any(|connector| connector.kind == kind))
        .collect::<Vec<_>>();
    if !removed.is_empty() {
        return Err(format!(
            "jobs database holds user feeds for removed connectors ({}); use a fresh database",
            removed.join(", ")
        )
        .into());
    }
    tx.commit()?;
    Ok(())
}

fn migrate_feed_table(tx: &rusqlite::Transaction<'_>, version: i64) -> Result<()> {
    let has_terms: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('user_feeds') WHERE name='terms_acceptance')",
        [], |row| row.get(0),
    )?;
    tx.execute_batch(
        "
            CREATE TABLE user_feeds_next (
                id TEXT PRIMARY KEY NOT NULL,
                connector TEXT NOT NULL,
                instrument TEXT NOT NULL,
                interval_minutes INTEGER NOT NULL,
                start TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0, 1)),
                deleted INTEGER NOT NULL DEFAULT 0 CHECK(deleted IN (0, 1)),
                terms_acceptance TEXT,
                endpoint TEXT,
                keep_fresh INTEGER NOT NULL DEFAULT 0 CHECK(keep_fresh=0 OR (keep_fresh=1 AND connector='hyperliquid_candles')),
                CHECK(
                    (connector='coinbase_candles' AND endpoint IS NULL AND instrument IN ('BTC-USD','ETH-USD')
                       AND interval_minutes IN (1,60) AND terms_acceptance IS NULL)
                    OR
                    (connector='binance_klines' AND endpoint IS NULL AND length(instrument) BETWEEN 2 AND 32
                       AND instr(instrument, char(0))=0 AND instrument NOT GLOB '*[^A-Z0-9]*'
                       AND interval_minutes IN (1,5,15,60,240,1440)
                       AND terms_acceptance IS 'binance-vision-v1')
                    OR
                    (connector IN ('binance_usd_m_klines','binance_usd_m_mark_price_klines','binance_usd_m_funding') AND endpoint IS NULL
                       AND instrument IN ('BTCUSDT','ETHUSDT','SOLUSDT')
                       AND (connector!='binance_usd_m_funding' OR (interval_minutes=60 AND start LIKE '____-__-01'))
                       AND interval_minutes IN (1,5,15,60,240,1440)
                       AND terms_acceptance IS 'binance-vision-v1')
                    OR
                    (connector IN ('hyperliquid_candles','hyperliquid_funding') AND endpoint IS NULL
                       AND instrument IN ('BTC','ETH','SOL','HYPE','xyz:GOLD','xyz:CL','xyz:XYZ100','xyz:NVDA')
                       AND ((connector='hyperliquid_candles' AND interval_minutes IN (1,5,15,60,240,1440))
                            OR (connector='hyperliquid_funding' AND interval_minutes=60))
                       AND terms_acceptance IS NULL)
                    OR
                    (connector='uniswap_v3' AND substr(instrument, 1, 2)='0x' AND length(instrument)=42
                       AND substr(instrument, 3) NOT GLOB '*[^a-f0-9]*' AND interval_minutes=1440
                       AND terms_acceptance IS NULL AND endpoint IS NOT NULL)
                    OR
                    (connector='rest_candles' AND length(instrument) BETWEEN 3 AND 33
                       AND instr(instrument, char(0))=0 AND instrument NOT GLOB '*[^A-Z0-9/-]*'
                       AND interval_minutes IN (60,1440)
                       AND terms_acceptance IS NULL AND endpoint IS NOT NULL)
                )
            ) STRICT;
        ",
    )?;
    let terms = if has_terms {
        "terms_acceptance"
    } else {
        "NULL"
    };
    let endpoint = if version >= 2 { "endpoint" } else { "NULL" };
    tx.execute_batch(&format!(
        "INSERT INTO user_feeds_next (id, connector, instrument, interval_minutes, start, enabled, deleted, terms_acceptance, endpoint)
         SELECT id, connector, instrument, interval_minutes, start, enabled, deleted, {terms}, {endpoint} FROM user_feeds;
         DROP TABLE user_feeds;
         ALTER TABLE user_feeds_next RENAME TO user_feeds;"
    ))?;
    Ok(())
}

pub(crate) enum Mutation {
    Applied,
    Conflict,
    Missing,
}

pub(crate) struct UserFeed {
    pub feed: Feed,
    pub enabled: bool,
}

impl Queue {
    pub fn user_feeds(&self) -> Result<Vec<UserFeed>> {
        self.user_series(false)
    }

    pub fn user_series(&self, archive: bool) -> Result<Vec<UserFeed>> {
        let db = self.db()?;
        let mut query = db.prepare(
            "SELECT id, instrument, interval_minutes, start, enabled, connector, endpoint
             FROM user_feeds WHERE deleted=0 OR (?1 AND EXISTS (
                 SELECT 1 FROM feed_jobs WHERE feed=user_feeds.id
             )) ORDER BY id",
        )?;
        let rows = query.query_map([archive], |row| {
            let kind: String = row.get(5)?;
            let connector = CONNECTORS
                .iter()
                .find(|connector| connector.kind == kind)
                .ok_or(rusqlite::Error::InvalidQuery)?;
            let mut feed = Feed::managed(
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                connector.fetcher,
            );
            feed.endpoint = row.get(6)?;
            if feed.endpoint.is_some() != connector.custom_endpoint.is_some() {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(UserFeed {
                feed,
                enabled: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn create_user_feeds(&self, inputs: &[Create]) -> Result<Option<Mutation>> {
        if inputs.is_empty() || inputs.len() > CAPACITY || inputs.iter().any(|input| !input.valid())
        {
            return Ok(None);
        }

        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing: i64 = tx.query_row(
            "SELECT count(*) FROM user_feeds WHERE deleted=0",
            [],
            |row| row.get(0),
        )?;
        if usize::try_from(existing)? > CAPACITY - inputs.len() {
            return Ok(Some(Mutation::Conflict));
        }
        {
            let mut insert = tx.prepare(
                "INSERT INTO user_feeds (id, connector, instrument, interval_minutes, start, terms_acceptance, endpoint)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT(id) DO NOTHING",
            )?;
            for input in inputs {
                let inserted = insert.execute(params![
                    input.id,
                    input.connector,
                    input.instrument,
                    input.interval_minutes,
                    input.start,
                    input.terms_acceptance,
                    input.endpoint,
                ])?;
                if inserted == 0 {
                    return Ok(Some(Mutation::Conflict));
                }
            }
        }
        tx.commit()?;
        Ok(Some(Mutation::Applied))
    }

    pub fn edit_endpoint(&self, id: &str, endpoint: &str) -> Result<Mutation> {
        if !valid_subgraph_endpoint(endpoint) {
            return Err("expected a validated subgraph endpoint".into());
        }
        let mut db = self.db()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let exists = tx
            .query_row(
                "SELECT 1 FROM user_feeds WHERE id=?1 AND deleted=0",
                [id],
                |_| Ok(()),
            )
            .optional()?;
        if exists.is_none() {
            return Ok(Mutation::Missing);
        }
        let changed = tx.execute(
            "UPDATE user_feeds SET endpoint=?2 WHERE id=?1 AND deleted=0 AND connector=?3
             AND NOT EXISTS (SELECT 1 FROM feed_jobs WHERE feed=?1)",
            params![id, endpoint, UNISWAP],
        )?;
        tx.commit()?;
        Ok(if changed == 1 {
            Mutation::Applied
        } else {
            Mutation::Conflict
        })
    }

    pub fn change_user_feed(&self, id: &str, enabled: Option<bool>) -> Result<Mutation> {
        let mut db = self.db()?;
        let tx = db.transaction()?;
        let exists = tx
            .query_row(
                "SELECT 1 FROM user_feeds WHERE id=?1 AND deleted=0",
                [id],
                |_| Ok(()),
            )
            .optional()?;
        if exists.is_none() {
            return Ok(Mutation::Missing);
        }
        let stopping = enabled != Some(true);
        if stopping {
            let running: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM feed_jobs WHERE feed=?1 AND state='running')",
                [id],
                |row| row.get(0),
            )?;
            if running {
                return Ok(Mutation::Conflict);
            }
            tx.execute(
                "UPDATE feed_jobs SET state='cancelled', error='feed disabled or removed',
                 finished_at=unixepoch() WHERE feed=?1 AND state='queued'",
                [id],
            )?;
        }
        tx.execute(
            "UPDATE user_feeds SET enabled=?2, deleted=?3 WHERE id=?1",
            params![id, enabled.unwrap_or(false), enabled.is_none()],
        )?;
        tx.commit()?;
        Ok(Mutation::Applied)
    }
}
