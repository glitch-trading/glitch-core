use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use crate::{
    Result,
    freshness::{MINUTE_MS, Policy},
};

pub(crate) const DAY: i64 = 1440;
const MAX_SCHEDULES: usize = 16;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Schedule {
    pub interval_minutes: i64,
    pub poll_offset_ms: i64,
}

impl Schedule {
    fn valid(self, bucket_minutes: i64) -> bool {
        (bucket_minutes..=DAY).contains(&self.interval_minutes)
            && self.interval_minutes % bucket_minutes == 0
            && DAY % self.interval_minutes == 0
            && (0..bucket_minutes * MINUTE_MS).contains(&self.poll_offset_ms)
    }

    pub fn latest_due(self, now: i64) -> (i64, i64) {
        let step = self.interval_minutes * MINUTE_MS;
        let close = (now - self.poll_offset_ms).div_euclid(step) * step;
        (close, close + self.poll_offset_ms)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Period {
    year: i64,
    month: u8,
    range: Option<(i64, i64)>,
}

impl Period {
    pub fn parse(input: &str) -> Result<Self> {
        let (year, month) = input.split_once('-').ok_or("expected YYYY-MM")?;
        if year.len() != 4
            || month.len() != 2
            || !input.bytes().all(|c| c.is_ascii_digit() || c == b'-')
        {
            return Err("expected YYYY-MM".into());
        }
        let (year, month) = (year.parse()?, month.parse()?);
        if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
            return Err("period out of range".into());
        }
        Ok(Self {
            year,
            month,
            range: None,
        })
    }

    pub fn selection(input: &str) -> Result<Self> {
        let Some((from, to)) = input.split_once("..") else {
            return Self::parse(input);
        };
        let (start, last) = (date(from)?, date(to)?);
        if start > last {
            return Err("date range is reversed".into());
        }
        let mut period = Self::containing(start)?;
        period.range = Some((start, last + DAY));
        Ok(period)
    }

    pub fn available_at(self, now_ms: i64) -> bool {
        let today = now_ms / MINUTE_MS / DAY * DAY;
        self.range
            .map_or_else(|| self.bounds().0 <= today, |(_, end)| end <= today + DAY)
    }

    pub fn sync_allowed(self) -> bool {
        let (start, end) = self.bounds();
        end - start <= 31 * DAY
    }

    pub fn containing(minute: i64) -> Result<Self> {
        if !(0..month_start(10_000, 1)).contains(&minute) {
            return Err("period out of range".into());
        }
        let mut low = 1970;
        let mut high = 10_000;
        while high - low > 1 {
            let year = (low + high) / 2;
            if month_start(year, 1) <= minute {
                low = year;
            } else {
                high = year;
            }
        }
        let mut month = 12;
        while month_start(low, month) > minute {
            month -= 1;
        }
        Ok(Self {
            year: low,
            month,
            range: None,
        })
    }

    pub fn bounds(self) -> (i64, i64) {
        if let Some(bounds) = self.range {
            return bounds;
        }
        let start = month_start(self.year, self.month);
        (start, start + DAY * days(self.year, self.month))
    }
}

impl std::fmt::Display for Period {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some((start, end)) = self.range {
            return write!(
                out,
                "{}..{}",
                date_label(start).map_err(|_| std::fmt::Error)?,
                date_label(end - DAY).map_err(|_| std::fmt::Error)?
            );
        }
        write!(out, "{:04}-{:02}", self.year, self.month)
    }
}

pub(crate) fn date_label(minute: i64) -> Result<String> {
    let month = Period::containing(minute)?;
    let day = (minute - month.bounds().0) / DAY + 1;
    Ok(format!("{month}-{day:02}"))
}

fn days(year: i64, month: u8) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn month_start(year: i64, month: u8) -> i64 {
    let leaps = |y: i64| y / 4 - y / 100 + y / 400;
    DAY * (365 * (year - 1970) + leaps(year - 1) - leaps(1969)
        + (1..month).map(|m| days(year, m)).sum::<i64>())
}

pub(crate) fn date(input: &str) -> Result<i64> {
    let (month, day) = input.rsplit_once('-').ok_or("expected YYYY-MM-DD")?;
    let period = Period::parse(month)?;
    if day.len() != 2 || !day.bytes().all(|c| c.is_ascii_digit()) {
        return Err("expected YYYY-MM-DD".into());
    }
    let day = day.parse::<i64>()?;
    if !(1..=days(period.year, period.month)).contains(&day) {
        return Err("invalid day".into());
    }
    Ok(period.bounds().0 + DAY * (day - 1))
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Dataset {
    Candles,
    Funding,
    Ticks,
    Snapshots,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Session {
    weekdays: Vec<i64>,
    open_minute: i64,
    close_minute: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CalendarDeclaration {
    start: String,
    end_exclusive: String,
    sessions: Vec<CalendarWindow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CalendarWindow {
    open: String,
    close: String,
}

struct Calendar {
    start: i64,
    end: i64,
    windows: Vec<(i64, i64)>,
}

impl Calendar {
    fn parse(declaration: CalendarDeclaration) -> Result<Self> {
        let start = date(&declaration.start)?;
        let end = date(&declaration.end_exclusive)?;
        if start >= end {
            return Err("calendar date range must be nonempty".into());
        }
        let mut windows = declaration
            .sessions
            .into_iter()
            .map(|window| {
                Ok((
                    calendar_minute(&window.open)?,
                    calendar_minute(&window.close)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        windows.sort_unstable();
        if windows
            .iter()
            .any(|&(open, close)| open < start || close > end || open >= close)
            || windows
                .iter()
                .zip(windows.iter().skip(1))
                .any(|(left, right)| left.1 > right.0)
        {
            return Err(
                "calendar windows must be nonempty, disjoint and within the calendar dates".into(),
            );
        }
        Ok(Self {
            start,
            end,
            windows,
        })
    }

    fn contains(&self, minute: i64, interval: i64) -> bool {
        let index = self.windows.partition_point(|&(open, _)| open <= minute);
        self.windows
            .get(..index)
            .and_then(|windows| windows.last())
            .is_some_and(|&(_, close)| minute + interval <= close)
    }
}

fn calendar_minute(value: &str) -> Result<i64> {
    let timestamp =
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)?;
    if timestamp.offset() != time::UtcOffset::UTC
        || timestamp.second() != 0
        || timestamp.nanosecond() != 0
    {
        return Err("calendar timestamps must be whole UTC minutes".into());
    }
    Ok(timestamp.unix_timestamp() / 60)
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Format {
    TimestampRows,
    HyperliquidCandles,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FetcherName {
    Noop,
    CoinbaseCandles,
    BinanceKlines,
    BinanceUsdMKlines,
    BinanceUsdMMarkPriceKlines,
    BinanceUsdMFunding,
    HyperliquidCandles,
    HyperliquidFunding,
    UniswapV3,
}

impl FetcherName {
    pub fn managed_only(self) -> bool {
        matches!(
            self,
            Self::BinanceKlines
                | Self::BinanceUsdMKlines
                | Self::BinanceUsdMMarkPriceKlines
                | Self::BinanceUsdMFunding
                | Self::HyperliquidCandles
                | Self::HyperliquidFunding
                | Self::UniswapV3
        )
    }

    pub fn is_hyperliquid(self) -> bool {
        matches!(self, Self::HyperliquidCandles | Self::HyperliquidFunding)
    }

    pub fn managed_dataset(self) -> Dataset {
        match self {
            Self::BinanceUsdMFunding | Self::HyperliquidFunding => Dataset::Funding,
            _ => Dataset::Candles,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AssetClass {
    #[default]
    Crypto,
    Rwa,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Feed {
    pub id: String,
    #[serde(default, rename = "class")]
    pub asset_class: AssetClass,
    source: String,
    pub venue: String,
    pub instrument: String,
    dataset: Dataset,
    pub interval_minutes: i64,
    #[serde(default = "default_lag")]
    max_lag_intervals: i64,
    #[serde(default = "default_stall")]
    stall_intervals: i64,
    timezone: String,
    pub start: String,
    #[serde(default)]
    session: Vec<Session>,
    #[serde(skip_serializing_if = "Option::is_none")]
    calendar: Option<String>,
    #[serde(skip)]
    resolved_calendar: Option<Arc<Calendar>>,
    archive: Option<PathBuf>,
    format: Option<Format>,
    pub fetcher: Option<FetcherName>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_budget: Option<u64>,
    pub keep_fresh: Option<Schedule>,
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    parent: Option<String>,
}

const fn default_lag() -> i64 {
    2
}
const fn default_stall() -> i64 {
    5
}

impl Feed {
    pub fn managed(
        id: String,
        instrument: String,
        interval_minutes: i64,
        start: String,
        fetcher: FetcherName,
    ) -> Self {
        let (source, venue) = match fetcher {
            FetcherName::BinanceKlines => ("binance-spot", "binance"),
            FetcherName::BinanceUsdMKlines => ("binance-usd-m", "binance"),
            FetcherName::BinanceUsdMMarkPriceKlines => ("binance-usd-m-mark-price", "binance"),
            FetcherName::BinanceUsdMFunding => ("binance-usd-m-funding", "binance"),
            FetcherName::CoinbaseCandles => ("coinbase-exchange", "coinbase"),
            FetcherName::HyperliquidCandles | FetcherName::HyperliquidFunding => {
                ("hyperliquid-info", "hyperliquid")
            }
            FetcherName::UniswapV3 => ("uniswap-v3-subgraph", "uniswap"),
            FetcherName::Noop => {
                unreachable!("not a managed connector")
            }
        };
        Self {
            id,
            asset_class: AssetClass::Crypto,
            source: source.into(),
            venue: venue.into(),
            instrument,
            interval_minutes,
            start,
            dataset: fetcher.managed_dataset(),
            max_lag_intervals: default_lag(),
            stall_intervals: default_stall(),
            timezone: "UTC".into(),
            session: Vec::new(),
            calendar: None,
            resolved_calendar: None,
            archive: None,
            format: None,
            fetcher: Some(fetcher),
            byte_budget: Some(2 * 1024 * 1024 * 1024),
            keep_fresh: None,
            endpoint: None,
            parent: None,
        }
    }

    pub fn hourly_backtest_archive(&self) -> Option<&Path> {
        (self.dataset == Dataset::Candles
            && self.interval_minutes == 60
            && matches!(self.format, Some(Format::HyperliquidCandles)))
        .then_some(self.archive.as_deref())
        .flatten()
    }

    pub fn policy(&self) -> Policy {
        Policy {
            interval: self.interval_minutes,
            static_archive: self.fetcher.is_none(),
            follows: self.keep_fresh.is_some(),
            max_lag_intervals: self.max_lag_intervals,
            stall_intervals: self.stall_intervals,
        }
    }

    pub fn monthly_sync(&self) -> bool {
        matches!(self.fetcher, Some(FetcherName::BinanceUsdMFunding))
    }

    pub fn sync_allowed(&self, period: Period, now_ms: i64) -> Result<bool> {
        if self.monthly_sync() {
            let (start, end) = period.bounds();
            Ok(period.range.is_none() && start >= date(&self.start)? && end <= now_ms / MINUTE_MS)
        } else {
            Ok(period.sync_allowed())
        }
    }

    pub fn expected_at(&self, period: Period, now_ms: i64) -> Result<Vec<i64>> {
        let limit = if self.uses_daily_sync() {
            now_ms / MINUTE_MS / DAY * DAY
        } else if self.closes_each_interval() {
            now_ms / MINUTE_MS / self.interval_minutes * self.interval_minutes
        } else {
            i64::MAX
        };
        self.expected_until(period, limit)
    }

    pub fn uses_daily_sync(&self) -> bool {
        matches!(
            self.fetcher,
            Some(
                FetcherName::CoinbaseCandles
                    | FetcherName::BinanceKlines
                    | FetcherName::BinanceUsdMKlines
                    | FetcherName::BinanceUsdMMarkPriceKlines
                    | FetcherName::UniswapV3
            )
        )
    }

    pub fn closes_each_interval(&self) -> bool {
        self.fetcher.is_some_and(FetcherName::is_hyperliquid)
    }

    pub fn uses_ledger_coverage(&self) -> bool {
        self.monthly_sync() || self.uses_daily_sync() || self.closes_each_interval()
    }

    pub fn is_coinbase(&self) -> bool {
        matches!(self.fetcher, Some(FetcherName::CoinbaseCandles))
    }

    pub fn scheduled_bucket(&self, close_ms: i64) -> Result<Option<Period>> {
        let start = close_ms / MINUTE_MS - self.interval_minutes;
        if start < date(&self.start)? || !self.in_session(start) {
            return Ok(None);
        }
        Period::containing(start).map(Some)
    }

    pub fn expected(&self, period: Period) -> Result<Vec<i64>> {
        self.expected_until(period, i64::MAX)
    }

    fn expected_until(&self, period: Period, limit: i64) -> Result<Vec<i64>> {
        let (start, end) = period.bounds();
        let end = end.min(limit);
        let lower = start.max(date(&self.start)?);
        if let Some(calendar) = &self.resolved_calendar
            && lower < end
            && (lower < calendar.start || end > calendar.end)
        {
            return Err(format!(
                "coverage period {period} exceeds calendar dates for {}",
                self.id
            )
            .into());
        }
        Ok((lower..end)
            .step_by(usize::try_from(self.interval_minutes)?)
            .filter(|minute| self.in_session(*minute))
            .collect())
    }

    fn in_session(&self, minute: i64) -> bool {
        if let Some(calendar) = &self.resolved_calendar {
            return calendar.contains(minute, self.interval_minutes);
        }
        let time = minute % DAY;
        let weekday = (minute / DAY + 3) % 7 + 1;
        self.session.is_empty()
            || self.session.iter().any(|session| {
                session.weekdays.contains(&weekday)
                    && time >= session.open_minute
                    && time + self.interval_minutes <= session.close_minute
            })
    }

    pub fn read(&self, root: &std::path::Path) -> Result<ArchiveEvidence> {
        let path = root.join(self.archive.as_ref().ok_or("missing archive")?);
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ArchiveEvidence::default());
            }
            Err(error) => return Err(error.into()),
        };
        let reader = io::BufReader::new(file);
        match self.format.ok_or("missing archive format")? {
            Format::TimestampRows => {
                let rows: Vec<TimestampRow> = serde_json::from_reader(reader)?;
                let latest_timestamp_ms = rows.iter().map(|row| row.timestamp_ms).max();
                let buckets = rows
                    .into_iter()
                    .map(|row| {
                        let minute = row.timestamp_ms / MINUTE_MS;
                        if row.timestamp_ms < 0
                            || (self.dataset == Dataset::Candles
                                && row.timestamp_ms % (MINUTE_MS * self.interval_minutes) != 0)
                        {
                            return Err("invalid archive timestamp".into());
                        }
                        Ok(minute - minute % self.interval_minutes)
                    })
                    .collect::<Result<_>>()?;
                Ok(ArchiveEvidence {
                    buckets,
                    latest_timestamp_ms,
                })
            }
            Format::HyperliquidCandles => {
                let archive: CandleArchive = serde_json::from_reader(reader)?;
                if archive.schema_version != 1
                    || archive.network != "mainnet"
                    || archive.source != "https://api.hyperliquid.xyz/info"
                    || archive.coin != self.instrument
                    || archive.interval
                        != if self.interval_minutes == 60 {
                            "1h".to_owned()
                        } else {
                            format!("{}m", self.interval_minutes)
                        }
                {
                    return Err("candle archive identity mismatch".into());
                }
                let step = self.interval_minutes * MINUTE_MS;
                let buckets = archive
                    .candles
                    .into_iter()
                    .map(|row| {
                        if row.start_ms < 0
                            || row.start_ms % step != 0
                            || row.start_ms.checked_add(step) != Some(row.end_ms)
                        {
                            return Err("invalid candle bounds".into());
                        }
                        Ok(row.start_ms / MINUTE_MS)
                    })
                    .collect::<Result<_>>()?;
                Ok(ArchiveEvidence {
                    buckets,
                    latest_timestamp_ms: None,
                })
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct ArchiveEvidence {
    pub buckets: BTreeSet<i64>,
    pub latest_timestamp_ms: Option<i64>,
}

#[derive(Deserialize)]
struct TimestampRow {
    timestamp_ms: i64,
}

#[derive(Deserialize)]
struct CandleArchive {
    schema_version: u32,
    network: String,
    source: String,
    coin: String,
    interval: String,
    candles: Vec<CandleBounds>,
}

#[derive(Deserialize)]
struct CandleBounds {
    start_ms: i64,
    end_ms: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    feeds: Vec<Feed>,
    #[serde(default)]
    calendars: BTreeMap<String, CalendarDeclaration>,
    #[serde(default = "default_disk_floor")]
    disk_floor_bytes: u64,
}

pub(crate) fn merge_spans(spans: impl IntoIterator<Item = (i64, i64)>) -> Vec<(i64, i64)> {
    let mut spans: Vec<_> = spans.into_iter().collect();
    spans.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (start, end) in spans {
        if let Some((_, previous_end)) = merged.last_mut()
            && start <= *previous_end
        {
            *previous_end = (*previous_end).max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

pub(crate) fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

const fn default_disk_floor() -> u64 {
    1024 * 1024 * 1024
}

pub(crate) struct Registry(pub BTreeMap<String, Feed>, u64);

impl Registry {
    pub fn disk_floor_bytes(&self) -> u64 {
        self.1
    }

    pub fn parse(raw: &str) -> Result<Self> {
        let mut registry = BTreeMap::new();
        let Declaration {
            feeds,
            calendars,
            disk_floor_bytes,
        } = toml::from_str(raw)?;
        if disk_floor_bytes == 0 {
            return Err("disk floor must be positive".into());
        }
        let calendars = calendars
            .into_iter()
            .map(|(id, declaration)| {
                if !valid_id(&id) {
                    return Err(format!("invalid calendar ID: {id}").into());
                }
                let calendar = Calendar::parse(declaration)
                    .map_err(|error| format!("invalid calendar {id}: {error}"))?;
                Ok((id, Arc::new(calendar)))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let mut schedules = 0;
        for mut feed in feeds {
            date(&feed.start)?;
            if !valid_id(&feed.id)
                || feed.id.starts_with(crate::user_feeds::PREFIX)
                || feed.source.is_empty()
                || !valid_id(&feed.venue)
                || feed.instrument.is_empty()
                || feed.timezone != "UTC"
                || !(1..=1440).contains(&feed.max_lag_intervals)
                || !(feed.max_lag_intervals..=1440).contains(&feed.stall_intervals)
                || !(1..=DAY).contains(&feed.interval_minutes)
                || DAY % feed.interval_minutes != 0
                || feed.session.iter().any(|s| {
                    s.weekdays.is_empty()
                        || s.weekdays.iter().any(|d| !(1..=7).contains(d))
                        || s.open_minute < 0
                        || s.close_minute > DAY
                        || s.open_minute >= s.close_minute
                        || s.open_minute % feed.interval_minutes != 0
                        || s.close_minute % feed.interval_minutes != 0
                })
            {
                return Err(format!("invalid feed: {}", feed.id).into());
            }
            if let Some(id) = &feed.calendar {
                let calendar = calendars
                    .get(id)
                    .ok_or_else(|| format!("unknown calendar {id} for {}", feed.id))?;
                if !feed.session.is_empty() || feed.is_coinbase() {
                    return Err(
                        format!("calendar conflicts with feed schedule: {}", feed.id).into(),
                    );
                }
                feed.resolved_calendar = Some(Arc::clone(calendar));
            }
            if feed.fetcher.is_some_and(FetcherName::managed_only) {
                return Err(
                    "Binance, Hyperliquid and Uniswap connectors require managed feeds".into(),
                );
            }
            if feed.is_coinbase() {
                let product = feed
                    .instrument
                    .parse::<glitch_collect::coinbase::Product>()?;
                if feed.venue != "coinbase"
                    || feed.source != "coinbase-exchange"
                    || feed.dataset != Dataset::Candles
                    || !matches!(feed.interval_minutes, 1 | 60)
                    || !feed.session.is_empty()
                    || feed.byte_budget.is_none_or(|bytes| bytes == 0)
                    || feed.start.as_str() < "2020-01-01"
                    || product == glitch_collect::coinbase::Product::Sol
                {
                    return Err(format!("invalid Coinbase feed: {}", feed.id).into());
                }
            } else if feed.byte_budget.is_some() {
                return Err("byte_budget requires a real fetcher".into());
            }
            if let Some(schedule) = feed.keep_fresh {
                schedules += 1;
                if schedules > MAX_SCHEDULES
                    || !matches!(
                        feed.fetcher,
                        Some(FetcherName::Noop | FetcherName::CoinbaseCandles)
                    )
                    || !schedule.valid(feed.interval_minutes)
                {
                    return Err(format!("invalid keep-fresh schedule: {}", feed.id).into());
                }
            }
            match (&feed.parent, &feed.archive, feed.format, feed.fetcher) {
                (Some(_), None, None, None)
                | (None, None, None, Some(FetcherName::CoinbaseCandles)) => {}
                (None, Some(path), Some(format), _)
                    if !path.as_os_str().is_empty()
                        && path
                            .components()
                            .all(|part| matches!(part, std::path::Component::Normal(_)))
                        && !feed.is_coinbase()
                        && (!matches!(format, Format::HyperliquidCandles)
                            || feed.dataset == Dataset::Candles) => {}
                _ => return Err(format!("invalid archive or parent: {}", feed.id).into()),
            }
            if registry.insert(feed.id.clone(), feed).is_some() {
                return Err("duplicate feed ID".into());
            }
        }
        for feed in registry.values() {
            if let Some(parent) = &feed.parent {
                let parent = registry.get(parent).ok_or("unknown parent")?;
                if feed.venue != parent.venue
                    || parent.is_coinbase()
                    || feed.source != parent.source
                    || feed.instrument != parent.instrument
                    || feed.asset_class != parent.asset_class
                    || feed.dataset != parent.dataset
                    || feed.session != parent.session
                    || feed.calendar != parent.calendar
                    || feed.start < parent.start
                    || feed.interval_minutes <= parent.interval_minutes
                    || feed.interval_minutes % parent.interval_minutes != 0
                {
                    return Err(format!("incompatible parent: {}", feed.id).into());
                }
            }
        }
        Ok(Self(registry, disk_floor_bytes))
    }

    pub fn coverage(
        &self,
        id: &str,
        period: Period,
        now_ms: i64,
        read: impl FnOnce(&Feed) -> Result<ArchiveEvidence>,
    ) -> Result<ArchiveCoverage> {
        let feed = self.0.get(id).ok_or("unknown feed")?;
        let expected = feed.expected(period)?;
        let mut archive = feed;
        while let Some(parent) = &archive.parent {
            archive = self.0.get(parent).ok_or("unknown parent")?;
        }
        let ArchiveEvidence {
            buckets: evidence,
            latest_timestamp_ms,
        } = read(archive)?;
        let step = usize::try_from(archive.interval_minutes)?;
        let complete = |minute| {
            (minute..minute + feed.interval_minutes)
                .step_by(step)
                .all(|part| evidence.contains(&part))
        };
        let (covered, gaps) = expected
            .iter()
            .copied()
            .partition(|minute| complete(*minute));
        let since = date(&feed.start)?;
        let mut clock_skew = latest_timestamp_ms.is_some_and(|timestamp| timestamp > now_ms);
        let mut latest = None;
        let mut previous = None;
        for minute in evidence.iter().rev() {
            let start = minute - minute % feed.interval_minutes;
            if start < since {
                break;
            }
            if previous == Some(start) || !feed.in_session(start) {
                continue;
            }
            previous = Some(start);
            let close = (start + feed.interval_minutes).checked_mul(MINUTE_MS);
            match close {
                Some(close) if close <= now_ms && complete(start) => {
                    latest = Some(close);
                    break;
                }
                Some(close) if close <= now_ms => {}
                _ if minute.saturating_mul(MINUTE_MS) <= now_ms
                    && feed.dataset != Dataset::Candles => {}
                _ => clock_skew = true,
            }
        }
        Ok(ArchiveCoverage {
            buckets: Buckets {
                expected,
                covered,
                gaps,
            },
            latest,
            clock_skew,
        })
    }
}

#[derive(Serialize)]
pub(crate) struct Buckets {
    pub expected: Vec<i64>,
    pub covered: Vec<i64>,
    pub gaps: Vec<i64>,
}

pub(crate) struct ArchiveCoverage {
    pub buckets: Buckets,
    pub latest: Option<i64>,
    pub clock_skew: bool,
}
