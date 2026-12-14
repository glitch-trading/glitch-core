use std::collections::{BTreeSet, VecDeque};

use glitch_collect::coinbase::PageResponse;

use super::*;

#[derive(Deserialize)]
struct ProductTrade {
    trade_id: i64,
    time: String,
    price: String,
    size: String,
    side: MakerSide,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum MakerSide {
    Buy,
    Sell,
}

pub(super) struct TradePage {
    received_ms: i64,
    newest: (i64, i64),
    trades: Vec<Trade>,
}

impl TradePage {
    pub(super) fn parse(response: PageResponse) -> Result<Self> {
        let received_ms = i64::try_from(response.received_ms)?;
        let rows: Vec<ProductTrade> = serde_json::from_slice(&response.bytes)?;
        if rows.is_empty() || rows.len() > CoinbaseClient::MARKET_TRADE_LIMIT {
            return Err("unexpected Coinbase trade page length".into());
        }
        let mut ids = BTreeSet::new();
        let mut trades = Vec::with_capacity(rows.len());
        for row in rows {
            let time = source_time(&row.time)?.millis;
            if row.trade_id <= 0 || !ids.insert(row.trade_id) || time > received_ms {
                return Err("invalid Coinbase trade ID or timestamp".into());
            }
            trades.push(Trade {
                id: row.trade_id,
                source_time_ms: time,
                side: match row.side {
                    MakerSide::Buy => Side::Sell,
                    MakerSide::Sell => Side::Buy,
                },
                level: Level::parse(&row.price, &row.size)?,
            });
        }
        trades.sort_unstable_by_key(|row| (row.source_time_ms, row.id));
        let newest = trades.last().ok_or("missing Coinbase trade")?;
        Ok(Self {
            received_ms,
            newest: (newest.source_time_ms, newest.id),
            trades,
        })
    }

    fn view(page: Option<&Self>, now: i64) -> Value {
        let cutoff = now - RETENTION;
        let Some(page) = page.filter(|page| page.received_ms <= now && page.newest.0 >= cutoff)
        else {
            return json!({"status": "missing", "coverage": "latest_page", "trades": []});
        };
        let rows = page
            .trades
            .iter()
            .filter(|trade| trade.source_time_ms >= cutoff)
            .map(Trade::view)
            .collect::<Vec<_>>();
        json!({
            "status": freshness(page.newest.0, now),
            "coverage": "latest_page",
            "source_time_ms": page.newest.0,
            "time_basis": "venue",
            "received_at_ms": page.received_ms,
            "trades": rows,
        })
    }
}

const MAX_PAGES: usize = 1_440;
const MAX_HISTORY_ROWS: usize = 1_000;

#[derive(Clone, Default)]
pub(super) struct TradeHistory {
    pages: VecDeque<Arc<TradePage>>,
}

impl TradeHistory {
    pub(super) fn record(&mut self, page: TradePage) -> Result<()> {
        if self
            .pages
            .back()
            .is_some_and(|last| page.received_ms < last.received_ms || page.newest < last.newest)
        {
            return Err("trade page regressed".into());
        }
        let cutoff = page.received_ms - RETENTION;
        while self
            .pages
            .front()
            .is_some_and(|old| old.received_ms < cutoff)
            || self.pages.len() >= MAX_PAGES
        {
            drop(self.pages.pop_front());
        }
        self.pages.push_back(Arc::new(page));
        Ok(())
    }

    pub(super) fn latest(&self, now: i64) -> Value {
        let page = self.pages.iter().rev().find(|page| page.received_ms <= now);
        TradePage::view(page.map(Arc::as_ref), now)
    }

    pub(super) fn sampled(&self, now: i64, window: i64) -> Value {
        let cutoff = now - window;
        let mut unique = BTreeMap::new();
        let mut last_receipt = None;
        for page in self.pages.iter().filter(|page| page.received_ms <= now) {
            for trade in page
                .trades
                .iter()
                .filter(|trade| trade.source_time_ms >= cutoff)
            {
                unique.entry(trade.id).or_insert(trade);
                last_receipt = Some(page.received_ms);
            }
        }
        let mut trades = unique.into_values().collect::<Vec<_>>();
        trades.sort_unstable_by_key(|row| (row.source_time_ms, row.id));
        let omitted = trades.len().saturating_sub(MAX_HISTORY_ROWS);
        let rows = trades
            .iter()
            .skip(omitted)
            .map(|row| row.view())
            .collect::<Vec<_>>();
        let Some((newest, received_ms)) = trades.last().zip(last_receipt) else {
            return json!({
                "coverage": "sampled_pages", "window_ms": window,
                "truncated": false, "trades": [], "status": "missing",
            });
        };
        json!({
            "coverage": "sampled_pages", "window_ms": window,
            "truncated": omitted > 0, "trades": rows,
            "status": freshness(newest.source_time_ms, now),
            "source_time_ms": newest.source_time_ms, "time_basis": "venue",
            "latest_page_received_at_ms": received_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampled_history_caps_pages_and_rows() -> Result<()> {
        let start = RETENTION;
        let mut history = TradeHistory::default();
        for index in 0..=i64::try_from(MAX_PAGES)? {
            let time = start + index;
            history.record(TradePage {
                received_ms: time,
                newest: (time, index),
                trades: vec![Trade {
                    id: index,
                    source_time_ms: time,
                    side: Side::Buy,
                    level: Level::parse("100", "1")?,
                }],
            })?;
        }
        assert_eq!(history.pages.len(), MAX_PAGES);
        assert_eq!(
            history.pages.front().map(|page| page.received_ms),
            Some(start + 1)
        );
        let now = start + i64::try_from(MAX_PAGES)?;
        let sample = history.sampled(now, RETENTION);
        assert_eq!(sample.get("truncated"), Some(&json!(true)));
        let rows = sample
            .get("trades")
            .and_then(Value::as_array)
            .ok_or("expected trade rows")?;
        assert_eq!(rows.len(), MAX_HISTORY_ROWS);
        assert_eq!(
            rows.first().and_then(|row| row["source_time_ms"].as_i64()),
            Some(now - i64::try_from(MAX_HISTORY_ROWS)? + 1)
        );
        assert_eq!(
            rows.last().and_then(|row| row["source_time_ms"].as_i64()),
            Some(now)
        );

        let received_ms = now + RETENTION + 1;
        history.record(TradePage {
            received_ms,
            newest: (received_ms, 2_000),
            trades: vec![Trade {
                id: 2_000,
                source_time_ms: received_ms,
                side: Side::Buy,
                level: Level::parse("100", "1")?,
            }],
        })?;
        assert_eq!(history.pages.len(), 1);
        Ok(())
    }
}
