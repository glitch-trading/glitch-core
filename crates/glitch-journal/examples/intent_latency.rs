use glitch_journal::intent_log::IntentLog;
use glitch_journal::{Binding, Intent, Journal, Market, Outcome, Side};
use glitch_num::Dec;
use std::path::Path;
use std::time::{Duration, Instant};

const WARMUP: usize = 50;
const USAGE: &str = "usage: intent_latency DIR [SAMPLES] [HISTORY]";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let root = args.next().ok_or(USAGE)?;
    let samples: usize = args.next().map_or(Ok(2000), |n| n.parse())?;
    let history: usize = args.next().map_or(Ok(0), |n| n.parse())?;
    if samples == 0 || args.next().is_some() {
        return Err(USAGE.into());
    }
    let dir = tempfile::Builder::new()
        .prefix("intent-latency-")
        .tempdir_in(root)?;
    report(
        "record_intent (SQLite synchronous=FULL)",
        &mut journal(dir.path(), samples, history)?,
    );
    report(
        "IntentLog::append (preallocated record + fdatasync)",
        &mut log(dir.path(), samples)?,
    );
    report(
        "record_logged_intent (checks + IntentLog::append; projection after send)",
        &mut logged(dir.path(), samples, history)?,
    );
    Ok(())
}

fn journal(
    dir: &Path,
    samples: usize,
    history: usize,
) -> Result<Vec<Duration>, Box<dyn std::error::Error>> {
    let binding = Binding::new(Market::Hyperliquid, "latency", "example-account")?;
    let mut journal = Journal::open(&dir.join("journal.sqlite3"), &binding)?;
    let (price, quantity) = (Dec::parse("100.5")?, Dec::parse("0.01")?);
    let mut timings = Vec::with_capacity(samples);
    for index in 0..history + WARMUP + samples {
        let id = format!("latency-{index:08}");
        let intent = Intent::new(&id, "BTC", Side::Buy, price, quantity, false)?;
        let start = Instant::now();
        let _permit = journal.record_intent(&intent)?;
        let elapsed = start.elapsed();
        journal.mark(&id, Outcome::Rejected)?;
        if index >= history + WARMUP {
            timings.push(elapsed);
        }
    }
    Ok(timings)
}

fn log(dir: &Path, samples: usize) -> Result<Vec<Duration>, Box<dyn std::error::Error>> {
    let binding = Binding::new(Market::Hyperliquid, "latency", "example-account")?;
    let mut log = IntentLog::create(&dir.join("intent.log"), &binding, (WARMUP + samples) as u64)?;
    let (price, quantity) = (Dec::parse("100.5")?, Dec::parse("0.01")?);
    let mut timings = Vec::with_capacity(samples);
    for index in 0..WARMUP + samples {
        let id = format!("latency-{index:08}");
        let intent = Intent::new(&id, "BTC", Side::Buy, price, quantity, false)?;
        let start = Instant::now();
        log.append(&intent)?;
        let elapsed = start.elapsed();
        if index >= WARMUP {
            timings.push(elapsed);
        }
    }
    Ok(timings)
}

fn logged(
    dir: &Path,
    samples: usize,
    history: usize,
) -> Result<Vec<Duration>, Box<dyn std::error::Error>> {
    let binding = Binding::new(Market::Hyperliquid, "latency", "example-account")?;
    let mut journal = Journal::open(&dir.join("logged.sqlite3"), &binding)?;
    let total = history + WARMUP + samples;
    let mut log = IntentLog::create(&dir.join("logged.log"), &binding, total as u64)?;
    let (price, quantity) = (Dec::parse("100.5")?, Dec::parse("0.01")?);
    let mut timings = Vec::with_capacity(samples);
    for index in 0..total {
        let id = format!("latency-{index:08}");
        let intent = Intent::new(&id, "BTC", Side::Buy, price, quantity, false)?;
        let start = Instant::now();
        let _permit = journal.record_logged_intent(&mut log, &intent)?;
        let elapsed = start.elapsed();
        journal.project(&mut log)?;
        journal.mark(&id, Outcome::Rejected)?;
        if index >= history + WARMUP {
            timings.push(elapsed);
        }
    }
    Ok(timings)
}

fn report(label: &str, timings: &mut [Duration]) {
    timings.sort_unstable();
    let at = |q: usize| {
        timings
            .get((timings.len() - 1) * q / 100)
            .map_or(0, Duration::as_micros)
    };
    println!(
        "{label}: n={} p50={}us p99={}us max={}us",
        timings.len(),
        at(50),
        at(99),
        at(100)
    );
}
