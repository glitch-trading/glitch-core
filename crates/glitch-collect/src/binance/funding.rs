use std::{io::Read, path::Path};

use glitch_canon::sha256_hex;
use glitch_data::archived_series::Reason;
use glitch_engine::carry_v1::Funding;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Failure, HOUR_MS, Unit, UsdM, read_cached, read_rows};
use crate::plain_decimal::plain_decimal;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FundingArchive {
    pub(super) schema_version: u32,
    pub(super) live_eligible: bool,
    pub(super) symbol: String,
    pub(super) start_utc_ms: u64,
    pub(super) end_utc_ms: u64,
    pub(super) funding: Vec<FundingRow>,
}

impl Unit {
    pub fn load_funding(&self, directory: &Path) -> Result<Vec<Funding>, Failure> {
        if self.feed.usd_m != Some(UsdM::FundingRate) {
            return Err(Failure::Declaration);
        }
        let stem = self.stem();
        let (bytes, metadata) = read_cached(
            &directory.join(format!("{stem}.json")),
            &directory.join(format!("{stem}.provenance.json")),
        )?;
        let archive: FundingArchive = serde_json::from_slice(&bytes)?;
        if archive.schema_version != 1
            || archive.live_eligible
            || archive.symbol != self.feed.symbol
            || archive.start_utc_ms != self.start_ms
            || archive.end_utc_ms != self.end_ms
            || metadata.get("source_kind").and_then(Value::as_str) != Some("archive")
        {
            return Err(Failure::Declaration);
        }
        validate_funding(&archive.funding, self, &sha256_hex(&bytes))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FundingRow {
    time_ms: u64,
    interval_hours: u64,
    rate: String,
}

pub(super) fn parse_funding(
    reader: impl Read,
    unit: &Unit,
    hash: &str,
) -> Result<Vec<FundingRow>, Failure> {
    let rows = read_rows(reader, unit, hash, |fields| {
        let [time, hours, rate] = fields else {
            return Err(Reason::MalformedArchive);
        };
        Ok(FundingRow {
            time_ms: time.parse().map_err(|_| Reason::InvalidTimestamp)?,
            interval_hours: hours.parse().map_err(|_| Reason::InvalidEvent)?,
            rate: (*rate).into(),
        })
    })?;
    validate_funding(&rows, unit, hash)?;
    Ok(rows)
}

fn validate_funding(rows: &[FundingRow], unit: &Unit, hash: &str) -> Result<Vec<Funding>, Failure> {
    let mut events = Vec::with_capacity(rows.len());
    let mut previous = None;
    for (index, row) in rows.iter().enumerate() {
        let reject = |reason| unit.quarantine(reason, Some(index), hash);
        if !(unit.start_ms..unit.end_ms).contains(&row.time_ms) {
            return Err(reject(Reason::InvalidTimestamp));
        }
        if !(1..=24).contains(&row.interval_hours) {
            return Err(reject(Reason::InvalidEvent));
        }
        let rate =
            plain_decimal(&row.rate, 24, true).ok_or_else(|| reject(Reason::InvalidEvent))?;
        let hour = row.time_ms / HOUR_MS;
        if let Some((prior_hour, prior_interval)) = previous {
            if hour <= prior_hour {
                return Err(reject(Reason::TimestampOrder));
            }
            let elapsed = hour - prior_hour;
            if elapsed != prior_interval && elapsed != row.interval_hours {
                return Err(reject(Reason::Gap));
            }
        } else if hour - unit.start_ms / HOUR_MS >= row.interval_hours {
            return Err(reject(Reason::Gap));
        }
        previous = Some((hour, row.interval_hours));
        events.push(Funding {
            time_ms: row.time_ms,
            rate,
        });
    }
    if previous.is_none_or(|(hour, interval)| unit.end_ms / HOUR_MS - hour > interval) {
        return Err(unit.quarantine(Reason::Gap, Some(rows.len()), hash));
    }
    Ok(events)
}
