use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use glitch_canon::sha256_hex;
use glitch_data::archived_series::{Quarantine, Reason, ValidatedArchive};
use glitch_num::Dec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{BudgetScope, Error, PublicClient, client::RawResponse, plain_decimal::plain_decimal};

pub mod depth;
mod funding;

use funding::{FundingRow, parse_funding};

const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 24 * HOUR_MS;
const POLL_OFFSET_MS: u64 = 5_000;
const MICROSECOND_CUTOVER_MS: u64 = 1_735_689_600_000;
pub const SPOT_SYMBOL_PATTERN: &str = "^[A-Z0-9]{2,32}$";

pub fn valid_spot_symbol(symbol: &str) -> bool {
    (2..=32).contains(&symbol.len())
        && symbol
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
}
pub const USD_M_SYMBOLS: &[&str] = &["BTCUSDT", "ETHUSDT", "SOLUSDT"];
const INTERVALS: &[(&str, u64)] = &[
    ("1m", 60_000),
    ("5m", 300_000),
    ("15m", 900_000),
    ("1h", 3_600_000),
    ("4h", 14_400_000),
    ("1d", DAY_MS),
];

#[derive(Debug, thiserror::Error)]
pub enum Failure {
    #[error("undeclared Binance symbol, interval or invalid UTC period")]
    Declaration,
    #[error("archive not published")]
    MissingArchive,
    #[error("archive checksum missing, malformed or mismatched")]
    Checksum,
    #[error("invalid ZIP or missing expected CSV member")]
    Zip,
    #[error("quarantined Binance response: {0:?}")]
    Quarantine(Quarantine),
    #[error(transparent)]
    Request(#[from] Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl Failure {
    pub fn stops_run(&self) -> bool {
        matches!(
            self,
            Self::Request(
                Error::RateLimited
                    | Error::GeoBlocked
                    | Error::HttpStatus(401 | 403 | 418 | 429 | 451)
                    | Error::InvalidPacing
                    | Error::BudgetExhausted
            )
        )
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveCapability {
    None,
    Poll,
}

#[derive(Clone, Copy, Serialize)]
pub struct Freshness {
    pub live: LiveCapability,
    pub poll_offset_ms: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UsdM {
    Klines,
    MarkPriceKlines,
    FundingRate,
}

impl UsdM {
    pub fn path(self) -> &'static str {
        match self {
            Self::Klines => "klines",
            Self::MarkPriceKlines => "markPriceKlines",
            Self::FundingRate => "fundingRate",
        }
    }
}

#[derive(Clone)]
pub struct Feed {
    usd_m: Option<UsdM>,
    symbol: String,
    interval: &'static str,
    step_ms: u64,
}

impl Feed {
    pub fn new(symbol: &str, interval: &str) -> Result<Self, Failure> {
        if !valid_spot_symbol(symbol) {
            return Err(Failure::Declaration);
        }
        Self::declare(None, symbol, interval)
    }

    pub fn usd_m(dataset: UsdM, symbol: &str, interval: &str) -> Result<Self, Failure> {
        if !USD_M_SYMBOLS.contains(&symbol) {
            return Err(Failure::Declaration);
        }
        Self::declare(Some(dataset), symbol, interval)
    }

    fn declare(usd_m: Option<UsdM>, symbol: &str, interval: &str) -> Result<Self, Failure> {
        let interval = if usd_m == Some(UsdM::FundingRate) {
            (interval.is_empty()).then_some(("", HOUR_MS))
        } else {
            INTERVALS
                .iter()
                .copied()
                .find(|candidate| candidate.0 == interval)
        };
        let Some((interval, step_ms)) = interval else {
            return Err(Failure::Declaration);
        };
        Ok(Self {
            usd_m,
            symbol: symbol.to_owned(),
            interval,
            step_ms,
        })
    }
    pub fn freshness(&self) -> Freshness {
        if self.usd_m.is_some() {
            Freshness {
                live: LiveCapability::None,
                poll_offset_ms: None,
            }
        } else {
            Freshness {
                live: LiveCapability::Poll,
                poll_offset_ms: Some(POLL_OFFSET_MS),
            }
        }
    }
}

pub struct Unit {
    period: String,
    feed: Feed,
    start_ms: u64,
    end_ms: u64,
    kind: UnitKind,
}

#[derive(PartialEq, Eq)]
enum UnitKind {
    Month,
    Day,
    Poll,
}

impl Unit {
    pub fn new(feed: Feed, period: &str) -> Result<Self, Failure> {
        let parts: Vec<_> = period.split('-').collect();
        let (year, month, day) = match parts.as_slice() {
            [year, month] => (*year, *month, None),
            [year, month, day] => (*year, *month, Some(*day)),
            _ => return Err(Failure::Declaration),
        };
        let number = |part: &str, width| {
            (part.len() == width && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse::<u64>().ok())
                .flatten()
                .ok_or(Failure::Declaration)
        };
        let year = number(year, 4)?;
        let month = number(month, 2)?;
        if !(1970..=9998).contains(&year) || !(1..=12).contains(&month) {
            return Err(Failure::Declaration);
        }
        let leap = |year: u64| {
            year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
        };
        let lengths = |year| {
            [
                31,
                28 + u64::from(leap(year)),
                31,
                30,
                31,
                30,
                31,
                31,
                30,
                31,
                30,
                31,
            ]
        };
        let days = lengths(year);
        let month_index = (month - 1) as usize;
        let month_days = *days.get(month_index).ok_or(Failure::Declaration)?;
        let daily = day.is_some();
        let day = day.map(|day| number(day, 2)).transpose()?.unwrap_or(1);
        if !(1..=month_days).contains(&day) {
            return Err(Failure::Declaration);
        }
        let prior_years: u64 = (1970..year).map(|year| 365 + u64::from(leap(year))).sum();
        let prior_months: u64 = days.iter().take(month_index).sum();
        let start_ms = (prior_years + prior_months + day - 1) * DAY_MS;
        Ok(Self {
            period: period.into(),
            feed,
            start_ms,
            end_ms: start_ms + if daily { DAY_MS } else { month_days * DAY_MS },
            kind: if daily {
                UnitKind::Day
            } else {
                UnitKind::Month
            },
        })
    }

    pub fn period(&self) -> &str {
        &self.period
    }

    fn name(&self) -> String {
        let interval = if self.feed.usd_m == Some(UsdM::FundingRate) {
            UsdM::FundingRate.path()
        } else {
            self.feed.interval
        };
        format!("{}-{interval}-{}", self.feed.symbol, self.period)
    }

    fn stem(&self) -> String {
        match self.feed.usd_m {
            Some(dataset) => format!("usd-m-{}-{}", dataset.path(), self.name()),
            None => self.name(),
        }
    }

    fn archive_url(&self) -> String {
        let cadence = if self.kind == UnitKind::Day {
            "daily"
        } else {
            "monthly"
        };
        let (market, dataset) = match self.feed.usd_m {
            Some(dataset) => ("futures/um", dataset.path()),
            None => ("spot", "klines"),
        };
        let interval = if self.feed.usd_m == Some(UsdM::FundingRate) {
            String::new()
        } else {
            format!("{}/", self.feed.interval)
        };
        format!(
            "https://data.binance.vision/data/{market}/{cadence}/{dataset}/{}/{interval}{}.zip",
            self.feed.symbol,
            self.name()
        )
    }

    pub fn is_complete(&self, now_ms: u64) -> bool {
        self.end_ms <= now_ms
    }

    pub fn days(&self, now_ms: u64) -> impl Iterator<Item = Self> + '_ {
        let completed_days = if self.kind == UnitKind::Month {
            now_ms
                .saturating_sub(self.start_ms)
                .min(self.end_ms - self.start_ms)
                / DAY_MS
        } else {
            0
        };
        (1..=completed_days).rev().map(move |day| {
            let start_ms = self.start_ms + (day - 1) * DAY_MS;
            Self {
                period: format!("{}-{day:02}", self.period),
                feed: self.feed.clone(),
                start_ms,
                end_ms: start_ms + DAY_MS,
                kind: UnitKind::Day,
            }
        })
    }

    pub fn candle_windows(&self, directory: &Path) -> Result<Vec<CandleWindow>, Failure> {
        if self.feed.usd_m == Some(UsdM::FundingRate) {
            return Err(Failure::Declaration);
        }
        self.collected_windows(directory)
    }

    pub fn collected_windows(&self, directory: &Path) -> Result<Vec<CandleWindow>, Failure> {
        if self.feed.usd_m == Some(UsdM::FundingRate) {
            self.load_funding(directory)?;
        }
        let stem = self.stem();
        let (_, metadata) = read_cached(
            &directory.join(format!("{stem}.json")),
            &directory.join(format!("{stem}.provenance.json")),
        )?;
        let sources: Vec<Source> = serde_json::from_value(
            metadata
                .get("sources")
                .cloned()
                .ok_or(Failure::Declaration)?,
        )?;
        let from_rest = match metadata.get("source_kind").and_then(Value::as_str) {
            Some("archive") => false,
            Some("rest") => true,
            _ => return Err(Failure::Declaration),
        };
        let count = if from_rest { sources.len() } else { 1 };
        let mut cursor = self.start_ms;
        let mut windows = Vec::new();
        for source in sources.into_iter().take(count) {
            let end = source.window_end_utc_ms;
            if source.status != 200
                || source.window_start_utc_ms != cursor
                || end <= cursor
                || end > self.end_ms
                || !(end - cursor).is_multiple_of(self.feed.step_ms)
                || source.retrieved_utc_ms < end
            {
                return Err(Failure::Declaration);
            }
            windows.push(CandleWindow {
                from_rest,
                start_ms: cursor,
                end_ms: end,
                retrieved_at_ms: source.retrieved_utc_ms,
                source_rtt_ms: source.round_trip_ms,
            });
            cursor = end;
        }
        if cursor != self.end_ms {
            return Err(Failure::Declaration);
        }
        Ok(windows)
    }

    fn poll(feed: Feed, open_utc_ms: u64, now_utc_ms: u64) -> Result<Self, Failure> {
        let end_ms = open_utc_ms
            .checked_add(feed.step_ms)
            .ok_or(Failure::Declaration)?;
        let due = feed
            .freshness()
            .poll_offset_ms
            .and_then(|offset| end_ms.checked_add(offset))
            .ok_or(Failure::Declaration)?;
        if !open_utc_ms.is_multiple_of(feed.step_ms) || now_utc_ms < due {
            return Err(Failure::Declaration);
        }
        Ok(Self {
            period: format!("poll-{open_utc_ms}"),
            feed,
            start_ms: open_utc_ms,
            end_ms,
            kind: UnitKind::Poll,
        })
    }

    fn quarantine(&self, reason: Reason, row: Option<usize>, hash: &str) -> Failure {
        Failure::Quarantine(Quarantine {
            source_sha256: hash.into(),
            reason,
            instrument: Some(self.feed.symbol.clone()),
            row,
        })
    }
}

#[derive(Serialize)]
struct Candle {
    open_utc_ms: u64,
    available_utc_ms: u64,
    venue_close_utc_us: u64,
    open: String,
    high: String,
    low: String,
    close: String,
    volume: String,
}

fn decimal(text: &str) -> Option<Dec> {
    plain_decimal(text, 24, false)
}

fn candle(fields: &[&str], unit: u64, step: u64, mark: bool) -> Result<Candle, Reason> {
    let [
        open_time,
        open,
        high,
        low,
        close,
        volume,
        close_time,
        quote,
        trades,
        taker,
        taker_quote,
        ignore,
    ] = fields
    else {
        return Err(Reason::MalformedArchive);
    };
    let integer = |text: &str| {
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        text.parse::<u64>().ok()
    };
    let open_raw = integer(open_time)
        .filter(|time| time.is_multiple_of(unit * step))
        .ok_or(Reason::InvalidTimestamp)?;
    let close_exclusive = open_raw
        .checked_add(step * unit)
        .ok_or(Reason::InvalidTimestamp)?;
    let venue_close_utc_us = integer(close_time)
        .filter(|close| *close == close_exclusive - 1)
        .and_then(|close| close.checked_mul(1000 / unit))
        .ok_or(Reason::InvalidTimestamp)?;
    let (Some(o), Some(h), Some(l), Some(c)) =
        (decimal(open), decimal(high), decimal(low), decimal(close))
    else {
        return Err(Reason::InvalidPrice);
    };
    let zero = Dec::parse("0").map_err(|_| Reason::InvalidPrice)?;
    if !l.compare(&zero).is_gt()
        || [o, c]
            .iter()
            .any(|price| l.compare(price).is_gt() || h.compare(price).is_lt())
    {
        return Err(Reason::InvalidPrice);
    }
    if !mark {
        let (Some(v), Some(q), Some(t), Some(tq)) = (
            decimal(volume),
            decimal(quote),
            decimal(taker),
            decimal(taker_quote),
        ) else {
            return Err(Reason::InvalidVolume);
        };
        if t.compare(&v).is_gt() || tq.compare(&q).is_gt() {
            return Err(Reason::InvalidVolume);
        }
        if integer(trades).is_none() || decimal(ignore).is_none() {
            return Err(Reason::MalformedArchive);
        }
    }
    Ok(Candle {
        open_utc_ms: open_raw / unit,
        available_utc_ms: close_exclusive / unit,
        venue_close_utc_us,
        open: (*open).into(),
        high: (*high).into(),
        low: (*low).into(),
        close: (*close).into(),
        volume: if mark { "0" } else { volume }.to_string(),
    })
}

fn parse_csv(reader: impl Read, unit: &Unit, hash: &str) -> Result<Vec<Candle>, Failure> {
    let scale = if unit.feed.usd_m.is_none() && unit.start_ms >= MICROSECOND_CUTOVER_MS {
        1000
    } else {
        1
    };
    read_rows(reader, unit, hash, |fields| {
        candle(
            fields,
            scale,
            unit.feed.step_ms,
            unit.feed.usd_m == Some(UsdM::MarkPriceKlines),
        )
    })
}

fn read_rows<T>(
    reader: impl Read,
    unit: &Unit,
    hash: &str,
    mut parse: impl FnMut(&[&str]) -> Result<T, Reason>,
) -> Result<Vec<T>, Failure> {
    let mut reader = BufReader::new(reader);
    let mut rows = Vec::new();
    let mut line = String::new();
    let header = match unit.feed.usd_m {
        Some(UsdM::FundingRate) => "calc_time,funding_interval_hours,last_funding_rate",
        Some(_) => {
            "open_time,open,high,low,close,volume,close_time,quote_volume,count,taker_buy_volume,taker_buy_quote_volume,ignore"
        }
        None => "",
    };
    let mut first = true;
    loop {
        line.clear();
        let read = reader
            .by_ref()
            .take(513)
            .read_line(&mut line)
            .map_err(|_| unit.quarantine(Reason::MalformedArchive, Some(rows.len()), hash))?;
        if read == 0 {
            return Ok(rows);
        }
        let text = line.trim_end_matches(['\r', '\n']);
        if first && !header.is_empty() && text == header {
            first = false;
            continue;
        }
        first = false;
        if read > 512 || rows.len() as u64 >= (unit.end_ms - unit.start_ms) / unit.feed.step_ms {
            return Err(unit.quarantine(Reason::MalformedArchive, Some(rows.len()), hash));
        }
        let fields: Vec<_> = text.split(',').collect();
        rows.push(
            parse(&fields).map_err(|reason| unit.quarantine(reason, Some(rows.len()), hash))?,
        );
    }
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _cleanup = fs::remove_file(&self.0);
    }
}

fn parse_zip<T>(
    unit: &Unit,
    zip: &[u8],
    checksum: &[u8],
    scratch: &Path,
    parse: impl FnOnce(std::process::ChildStdout, &Unit, &str) -> Result<Vec<T>, Failure>,
) -> Result<(Vec<T>, String), Failure> {
    let hash = sha256_hex(zip);
    let checksum = std::str::from_utf8(checksum).map_err(|_| Failure::Checksum)?;
    let name = unit.name();
    let mut fields = checksum.split_ascii_whitespace();
    if fields.next() != Some(&hash)
        || fields.next().map(|name| name.trim_start_matches('*')) != Some(&format!("{name}.zip"))
        || fields.next().is_some()
    {
        return Err(Failure::Checksum);
    }
    let path = scratch
        .canonicalize()?
        .join(format!(".{}.zip.tmp", unit.stem()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    let path = Scratch(path);
    file.write_all(zip)?;
    drop(file);
    let mut child = Command::new("unzip")
        .env_remove("UNZIP")
        .env_remove("UNZIPOPT")
        .arg("-p")
        .arg(&path.0)
        .arg(format!("{name}.csv"))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().ok_or(Failure::Zip)?;
    let rows = parse(stdout, unit, &hash);
    let status = child.wait()?;
    let rows = rows?;
    if !status.success() {
        return Err(Failure::Zip);
    }
    Ok((rows, hash))
}

fn validate(
    unit: &Unit,
    candles: &[Candle],
    hash: &str,
    source_url: &str,
) -> Result<Value, Failure> {
    let instrument = &unit.feed.symbol;
    let rows: Vec<_> = candles
        .iter()
        .map(|row| {
            json!({
                "observed_at_utc_ms": row.open_utc_ms,
                "public_at_utc_ms": row.available_utc_ms,
                "price": row.close,
                "volume": row.volume,
            })
        })
        .collect();
    if candles
        .first()
        .is_none_or(|row| row.open_utc_ms > unit.start_ms)
    {
        return Err(unit.quarantine(Reason::Gap, Some(0), hash));
    }
    if let Some(index) = candles
        .iter()
        .position(|row| row.open_utc_ms < unit.start_ms || row.available_utc_ms > unit.end_ms)
    {
        return Err(unit.quarantine(Reason::InvalidTimestamp, Some(index), hash));
    }
    let archive = json!({
        "schema_version": 1,
        "census_source": source_url,
        "census": [instrument],
        "series": [{
            "instrument": instrument,
            "status": "active",
            "listed_public_at_utc_ms": unit.start_ms,
            "status_public_at_utc_ms": unit.start_ms,
            "max_gap_ms": unit.feed.step_ms,
            "max_volume": "999999999999999999999999",
            "rows": rows,
            "events": [],
        }],
    });
    ValidatedArchive::from_json(&serde_json::to_vec(&archive)?)
        .map_err(|q| unit.quarantine(q.reason, q.row, hash))?;
    if candles
        .last()
        .is_none_or(|row| row.available_utc_ms != unit.end_ms)
    {
        return Err(unit.quarantine(Reason::Gap, Some(candles.len()), hash));
    }
    if let Some(index) = candles.iter().enumerate().position(|(index, row)| {
        row.open_utc_ms != unit.start_ms + index as u64 * unit.feed.step_ms
    }) {
        return Err(unit.quarantine(Reason::InvalidTimestamp, Some(index), hash));
    }
    Ok(archive)
}

pub struct CandleWindow {
    pub from_rest: bool,
    pub start_ms: u64,
    pub end_ms: u64,
    pub retrieved_at_ms: u64,
    pub source_rtt_ms: u64,
}

#[derive(Deserialize, Serialize)]
struct Source {
    url: String,
    window_start_utc_ms: u64,
    window_end_utc_ms: u64,
    retrieved_utc_ms: u64,
    round_trip_ms: u64,
    status: u16,
    sha256: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    CachedArchive,
    CachedRest,
    Archived(usize),
    Rest(usize),
}

type Fetch<'a> = dyn FnMut(&str, u64) -> Result<RawResponse, Error> + 'a;

fn fetch_window(
    ledger: &mut File,
    fetch: &mut Fetch<'_>,
    url: String,
    weight: u64,
    start: u64,
    end: u64,
) -> Result<(RawResponse, Source), Failure> {
    let response = fetch(&url, weight)?;
    let source = Source {
        url,
        window_start_utc_ms: start,
        window_end_utc_ms: end,
        retrieved_utc_ms: response.received_ms,
        round_trip_ms: response.round_trip_ms,
        status: response.status,
        sha256: (response.status == 200).then(|| sha256_hex(&response.bytes)),
    };
    let mut entry = serde_json::to_vec(&source)?;
    entry.push(b'\n');
    ledger.write_all(&entry)?;
    ledger.sync_data()?;
    match source.status {
        200 | 404 => Ok((response, source)),
        429 => Err(Error::RateLimited.into()),
        451 => Err(Error::GeoBlocked.into()),
        status => Err(Error::HttpStatus(status).into()),
    }
}

fn rest(
    unit: &Unit,
    ledger: &mut File,
    fetch: &mut Fetch<'_>,
) -> Result<(Vec<Candle>, Vec<Source>), Failure> {
    let mut candles = Vec::new();
    let mut sources = Vec::new();
    let mut cursor = unit.start_ms;
    while cursor < unit.end_ms {
        let end = (cursor + 1000 * unit.feed.step_ms).min(unit.end_ms);
        let (endpoint, extra) = match unit.feed.usd_m {
            Some(UsdM::Klines) => ("https://fapi.binance.com/fapi/v1/klines", ""),
            Some(UsdM::MarkPriceKlines) => ("https://fapi.binance.com/fapi/v1/markPriceKlines", ""),
            Some(UsdM::FundingRate) => return Err(Failure::Declaration),
            None => (
                "https://data-api.binance.vision/api/v3/klines",
                "&timeZone=0",
            ),
        };
        let url = format!(
            "{endpoint}?symbol={}&interval={}&startTime={cursor}&endTime={}&limit=1000{extra}",
            unit.feed.symbol,
            unit.feed.interval,
            end - 1
        );
        let (response, source) = fetch_window(ledger, fetch, url, 2, cursor, end)?;
        let hash = source
            .sha256
            .as_deref()
            .ok_or(Error::HttpStatus(source.status))?;
        candles.extend(rest_rows(
            unit,
            &response.bytes,
            (end - cursor) / unit.feed.step_ms,
            candles.len(),
            hash,
        )?);
        cursor = end;
        sources.push(source);
    }
    Ok((candles, sources))
}

fn rest_rows(
    unit: &Unit,
    bytes: &[u8],
    expected: u64,
    offset: usize,
    hash: &str,
) -> Result<Vec<Candle>, Failure> {
    let mut candles = Vec::new();
    let failure = |reason, row| unit.quarantine(reason, row, hash);
    let rows: Vec<Vec<Value>> =
        serde_json::from_slice(bytes).map_err(|_| failure(Reason::MalformedArchive, None))?;
    if rows.len() as u64 != expected {
        return Err(failure(Reason::Gap, None));
    }
    for row in rows {
        let at = Some(offset + candles.len());
        let fields: Option<Vec<_>> = row
            .iter()
            .enumerate()
            .map(|(index, value)| {
                if matches!(index, 0 | 6 | 8) {
                    value.as_u64().map(|number| number.to_string())
                } else {
                    value.as_str().map(str::to_owned)
                }
            })
            .collect();
        let fields = fields.ok_or_else(|| failure(Reason::MalformedArchive, at))?;
        let fields: Vec<_> = fields.iter().map(String::as_str).collect();
        candles.push(
            candle(
                &fields,
                1,
                unit.feed.step_ms,
                unit.feed.usd_m == Some(UsdM::MarkPriceKlines),
            )
            .map_err(|reason| failure(reason, at))?,
        );
    }
    Ok(candles)
}

pub struct Collector(PublicClient);

impl Collector {
    pub fn new() -> Result<Self, Failure> {
        Ok(Self(PublicClient::binance()?))
    }

    pub fn poll(
        &mut self,
        feed: Feed,
        open_utc_ms: u64,
        directory: &Path,
        scope: &mut BudgetScope<'_>,
    ) -> Result<Outcome, Failure> {
        let unit = Unit::poll(feed, open_utc_ms, crate::client::epoch_ms()?)?;
        collect(&unit, directory, false, &mut |url, weight| {
            self.0.binance_get(url, weight, scope)
        })
    }

    pub fn collect(
        &mut self,
        unit: &Unit,
        directory: &Path,
        allow_rest_tail: bool,
        scope: &mut BudgetScope<'_>,
    ) -> Result<Outcome, Failure> {
        if !unit.is_complete(crate::client::epoch_ms()?) {
            return Err(Failure::Declaration);
        }
        collect(unit, directory, allow_rest_tail, &mut |url, weight| {
            self.0.binance_get(url, weight, scope)
        })
    }
}

fn collect(
    unit: &Unit,
    directory: &Path,
    allow_rest_tail: bool,
    fetch: &mut Fetch<'_>,
) -> Result<Outcome, Failure> {
    fs::create_dir_all(directory)?;
    let stem = unit.stem();
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join(format!(".{stem}.lock")))?;
    lock.lock()?;
    let archive_path = directory.join(format!("{stem}.json"));
    let metadata_path = directory.join(format!("{stem}.provenance.json"));
    let cached = |source_kind: &str| match source_kind {
        "archive" => Ok(Outcome::CachedArchive),
        "rest" => Ok(Outcome::CachedRest),
        _ => Err(Failure::Declaration),
    };
    if metadata_path.try_exists()? {
        let (_, metadata) = read_cached(&archive_path, &metadata_path)?;
        return cached(
            metadata
                .get("source_kind")
                .and_then(Value::as_str)
                .ok_or(Failure::Declaration)?,
        );
    }
    let mut ledger = OpenOptions::new()
        .append(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join(format!("{stem}.fetch.jsonl")))?;
    let (rows, sources, source_kind, gap_events) = if unit.kind == UnitKind::Poll {
        let (candles, sources) = rest(unit, &mut ledger, fetch)?;
        (Rows::Candles(candles), sources, "rest", json!([]))
    } else {
        let url = unit.archive_url();
        let (zip, zip_source) =
            fetch_window(&mut ledger, fetch, url, 1, unit.start_ms, unit.end_ms)?;
        if zip_source.status == 404 {
            if unit.kind != UnitKind::Day
                || !allow_rest_tail
                || unit.feed.usd_m == Some(UsdM::FundingRate)
                || unit.feed.usd_m.is_some()
            {
                return Err(Failure::MissingArchive);
            }
            let (candles, sources) = rest(unit, &mut ledger, fetch)?;
            (
                Rows::Candles(candles),
                sources,
                "rest",
                json!([{"reason": "archive_not_published", "source": zip_source}]),
            )
        } else {
            let checksum_url = format!("{}.CHECKSUM", zip_source.url);
            let (checksum, checksum_source) = fetch_window(
                &mut ledger,
                fetch,
                checksum_url,
                1,
                unit.start_ms,
                unit.end_ms,
            )?;
            if checksum_source.status == 404 {
                return Err(Failure::Checksum);
            }
            let rows = if unit.feed.usd_m == Some(UsdM::FundingRate) {
                Rows::Funding(
                    parse_zip(unit, &zip.bytes, &checksum.bytes, directory, parse_funding)?.0,
                )
            } else {
                Rows::Candles(parse_zip(unit, &zip.bytes, &checksum.bytes, directory, parse_csv)?.0)
            };
            (
                rows,
                vec![zip_source, checksum_source],
                "archive",
                json!([]),
            )
        }
    };
    let first_source = sources.first().ok_or(Failure::Declaration)?;
    let response_hash = if source_kind == "archive" {
        first_source.sha256.clone().ok_or(Failure::Checksum)?
    } else {
        sha256_hex(&serde_json::to_vec(&sources)?)
    };
    let (bytes, count, candles) = match rows {
        Rows::Candles(candles) => {
            let archive = validate(unit, &candles, &response_hash, &first_source.url)?;
            (serde_json::to_vec(&archive)?, candles.len(), Some(candles))
        }
        Rows::Funding(funding) => {
            let count = funding.len();
            let archive = funding::FundingArchive {
                schema_version: 1,
                live_eligible: false,
                symbol: unit.feed.symbol.clone(),
                start_utc_ms: unit.start_ms,
                end_utc_ms: unit.end_ms,
                funding,
            };
            (serde_json::to_vec(&archive)?, count, None)
        }
    };
    let mut metadata = json!({
        "schema_version": 1,
        "live_eligible": false,
        "freshness": unit.feed.freshness(),
        "symbol": unit.feed.symbol,
        "interval": unit.feed.interval,
        "start_utc_ms": unit.start_ms,
        "end_utc_ms": unit.end_ms,
        "source_kind": source_kind,
        "sources": sources,
        "validation_source_sha256": response_hash,
        "gap_events": gap_events,
        "archive_sha256": sha256_hex(&bytes),
    });
    let fields = metadata.as_object_mut().ok_or(Failure::Declaration)?;
    if let Some(dataset) = unit.feed.usd_m {
        fields.insert("market".into(), json!("futures/um"));
        fields.insert("dataset".into(), json!(dataset.path()));
        if dataset == UsdM::FundingRate {
            fields.insert("interval".into(), Value::Null);
        }
    }
    if let Some(candles) = candles {
        fields.insert("candles".into(), json!(candles));
    }
    atomic_write(&archive_path, &bytes)?;
    atomic_write(&metadata_path, &serde_json::to_vec(&metadata)?)?;
    Ok(if source_kind == "archive" {
        Outcome::Archived(count)
    } else {
        Outcome::Rest(count)
    })
}

enum Rows {
    Candles(Vec<Candle>),
    Funding(Vec<FundingRow>),
}

fn read_cached(archive_path: &Path, metadata_path: &Path) -> Result<(Vec<u8>, Value), Failure> {
    let metadata: Value = serde_json::from_reader(File::open(metadata_path)?)?;
    let bytes = fs::read(archive_path)?;
    if metadata.get("archive_sha256").and_then(Value::as_str) != Some(sha256_hex(&bytes).as_str()) {
        return Err(Failure::Checksum);
    }
    Ok((bytes, metadata))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    let scratch = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&scratch)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(scratch, path)?;
    Ok(())
}

#[cfg(test)]
#[path = "binance_test.rs"]
mod tests;
