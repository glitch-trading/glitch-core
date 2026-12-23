#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    reason = "fixed golden fixtures"
)]

use std::fmt::Write as _;

use glitch_exec_hl::btc_signal::{Candle, Strategy, evaluate};
use glitch_num::Dec;

const STEP_MS: i64 = 180_000;
const DAY_MS: i64 = 86_400_000;
const BARS_PER_DAY: i64 = DAY_MS / STEP_MS;
// keep: captured at a2382c85 before the shared indicators; never recapture to absorb a change.
const GOLDEN: &str = include_str!("fixtures/signal_golden.txt");

struct Lcg(u64);

impl Lcg {
    fn next(&mut self, bound: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % bound
    }
}

struct Bar {
    start_ms: i64,
    high: String,
    low: String,
    close: String,
    volume: String,
}

fn bars(seed: u64, first_start_ms: i64, count: usize, allow_zero_volume: bool) -> Vec<Bar> {
    let mut rng = Lcg(seed);
    let mut close: u64 = 600_000 + rng.next(10_000);
    (0..count)
        .map(|index| {
            close = close + rng.next(61) - 30;
            let high = close + rng.next(25);
            let low = close - rng.next(25);
            let volume = if allow_zero_volume && rng.next(7) == 0 {
                0
            } else {
                1 + rng.next(9_000_000)
            };
            let tenths = |value: u64| format!("{}.{}", value / 10, value % 10);
            Bar {
                start_ms: first_start_ms + i64::try_from(index).unwrap() * STEP_MS,
                high: tenths(high),
                low: tenths(low),
                close: tenths(close),
                volume: format!("{}.{:05}", volume / 100_000, volume % 100_000),
            }
        })
        .collect()
}

fn render_signals(out: &mut String) {
    for (seed, first_bar, count) in [(1, 0, 3), (2, 470, 40), (3, 955, 600), (4, 1, 1_000)] {
        let candles: Vec<_> = bars(seed, first_bar * STEP_MS, count, false)
            .into_iter()
            .map(|bar| {
                let close = Dec::parse(&bar.close).unwrap();
                Candle {
                    start_ms: bar.start_ms,
                    open: close,
                    high: Dec::parse(&bar.high).unwrap(),
                    low: Dec::parse(&bar.low).unwrap(),
                    close,
                    volume: Dec::parse(&bar.volume).unwrap(),
                    trades: 1,
                }
            })
            .collect();
        writeln!(out, "signal seed={seed} EmaVwap3").unwrap();
        for (bar, signal) in (first_bar..).zip(evaluate(Strategy::EmaVwap3, &candles).unwrap()) {
            if (bar + 10) % BARS_PER_DAY < 20 {
                let diagnostics = signal.ema_vwap.map(|value| {
                    (
                        value.ema.to_canonical_string(),
                        value.vwap.to_canonical_string(),
                    )
                });
                writeln!(
                    out,
                    "{} {:?} {:?} {:?}",
                    signal.bar_end_ms, signal.entry, signal.target, diagnostics
                )
                .unwrap();
            }
        }
    }
}

fn render_replays(out: &mut String) {
    for (seed, day, bars_today) in [
        (11, 1, 1),
        (12, 1, 8),
        (13, 1, 9),
        (14, 2, 30),
        (15, 3, 240),
        (16, 1, 480),
        (21, 1, 1),
        (22, 1, 1),
        (23, 1, 1),
        (24, 1, 1),
        (25, 1, 1),
        (26, 1, 1),
        (27, 1, 1),
        (28, 1, 1),
    ] {
        let session_start = day * DAY_MS;
        let cutoff = session_start + bars_today * STEP_MS;
        let decision_ms = cutoff + 100;
        let observed_ms = decision_ms - 50;
        let count = usize::try_from(480 + bars_today).unwrap();
        let candles: Vec<_> = bars(seed, session_start - DAY_MS, count, true)
            .into_iter()
            .map(|bar| {
                serde_json::json!({
                    "start_ms": bar.start_ms, "high": bar.high, "low": bar.low,
                    "close": bar.close, "volume": bar.volume
                })
            })
            .collect();
        let record = serde_json::json!({
            "market": "BTC", "decision_ms": decision_ms,
            "snapshot": {
                "observed_ms": observed_ms, "positions": [], "open_orders": [],
                "available": "1000", "equity": "1060", "entry_limit": "110",
                "baseline": {"utc_day": (decision_ms - 1) / DAY_MS, "opening_equity": "1000",
                             "net_transfers": "51", "transfers_through_ms": observed_ms}
            },
            "candles": candles
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let mut output = Vec::new();
        let result =
            glitch_exec_hl::btc_replay::run(&path, &dir.path().join("journal"), &mut output);
        writeln!(out, "replay seed={seed} day={day} bars_today={bars_today}").unwrap();
        match result {
            Ok(()) => out.push_str(&String::from_utf8(output).unwrap()),
            Err(error) => writeln!(out, "error: {error}").unwrap(),
        }
    }
}

fn render() -> String {
    let mut out = String::new();
    render_signals(&mut out);
    render_replays(&mut out);
    out
}

#[test]
fn signal_and_replay_outputs_match_the_pre_refactor_capture() {
    assert!(render() == GOLDEN, "signal or replay output changed");
}
