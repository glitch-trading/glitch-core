use glitch_data::archived_series::ValidatedArchive;
use glitch_engine::carry_v1::{Candle, Funding};
use glitch_num::Dec;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{CANDLE_LIMIT, FUNDING_SLOTS, Feed, HistoryError, Window};
use crate::plain_decimal::plain_decimal;

#[derive(Debug)]
pub struct Page {
    candles: Vec<Candle>,
    funding: Vec<Funding>,
    series_archive: Option<Vec<u8>>,
}

impl Page {
    pub fn candles(&self) -> &[Candle] {
        &self.candles
    }

    pub fn funding(&self) -> &[Funding] {
        &self.funding
    }

    pub fn series_archive(&self) -> Option<&[u8]> {
        self.series_archive.as_deref()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CandleRow {
    #[serde(rename = "T")]
    last_ms: u64,
    t: u64,
    s: String,
    i: String,
    o: String,
    h: String,
    l: String,
    c: String,
    v: String,
    n: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct FundingRow {
    coin: String,
    time: u64,
    funding_rate: String,
    premium: String,
}

fn decimal(text: &str) -> Option<Dec> {
    plain_decimal(text, 24, true)
}

impl CandleRow {
    fn normalize(&self, step: u64, zero: Dec) -> Option<Candle> {
        let bar = Candle {
            start_ms: self.t,
            end_ms: self.t.checked_add(step)?,
            open: decimal(&self.o)?,
            high: decimal(&self.h)?,
            low: decimal(&self.l)?,
            close: decimal(&self.c)?,
            volume: decimal(&self.v)?,
            trades: self.n,
        };
        (bar.low.compare(&zero).is_gt()
            && bar.low.compare(&bar.open).is_le()
            && bar.low.compare(&bar.close).is_le()
            && bar.high.compare(&bar.open).is_ge()
            && bar.high.compare(&bar.close).is_ge()
            && bar.volume.compare(&zero).is_ge()
            && (bar.trades > 0) == (bar.volume.compare(&zero).is_gt())
            && bar.end_ms - 1 == self.last_ms)
            .then_some(bar)
    }
}

pub(super) fn page(
    feed: Feed<'_>,
    window: Window,
    received_ms: u64,
    raw: &[u8],
) -> Result<Page, HistoryError> {
    let rows: Vec<Value> = serde_json::from_value(crate::wire::decode(raw)?)?;
    let step = feed.step_ms();
    let expected = (window.end_ms - window.start_ms) / step;
    let limit = feed.interval.map_or(FUNDING_SLOTS, |_| CANDLE_LIMIT);
    if expected > limit || rows.len() as u64 != expected {
        return Err(HistoryError::Coverage);
    }
    let mut page = Page {
        candles: Vec::new(),
        funding: Vec::new(),
        series_archive: None,
    };
    let mut observations = Vec::new();
    let zero = Dec::parse("0").map_err(|_| HistoryError::Coverage)?;
    for (index, row) in rows.into_iter().enumerate() {
        let slot = window.start_ms + index as u64 * step;
        let reject = |_| HistoryError::Row { index };
        if let Some(interval) = feed.interval {
            let row: CandleRow = serde_json::from_value(row).map_err(reject)?;
            if row.t != slot || row.s != feed.market || row.i != interval.as_str() {
                return Err(HistoryError::Row { index });
            }
            let candle = row
                .normalize(step, zero)
                .ok_or(HistoryError::Row { index })?;
            observations.push(json!({
                "observed_at_utc_ms": candle.end_ms,
                "public_at_utc_ms": received_ms,
                "price": row.c,
                "volume": row.v
            }));
            page.candles.push(candle);
        } else {
            let row: FundingRow = serde_json::from_value(row).map_err(reject)?;
            if row.coin != feed.market
                || row.time / step != slot / step
                || decimal(&row.premium).is_none()
            {
                return Err(HistoryError::Row { index });
            }
            let rate = decimal(&row.funding_rate).ok_or(HistoryError::Row { index })?;
            page.funding.push(Funding {
                time_ms: row.time,
                rate,
            });
        }
    }
    if let Some(interval) = feed.interval {
        let archive = serde_json::to_vec(&json!({
            "schema_version": 1,
            "census_source": format!("Hyperliquid declared feed {} {}", feed.market, interval.as_str()),
            "census": [feed.market],
            "series": [{
                "instrument": feed.market,
                "status": "active",
                "listed_public_at_utc_ms": received_ms,
                "status_public_at_utc_ms": received_ms,
                "max_gap_ms": step,
                "max_volume": "999999999999999999999999.999999999999999999999999",
                "rows": observations,
                "events": []
            }]
        }))?;
        ValidatedArchive::from_json(&archive).map_err(HistoryError::Quarantine)?;
        page.series_archive = Some(archive);
    }
    Ok(page)
}
