#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test failures should identify their assertion"
)]

use glitch_journal::intent_log::{IntentLog, MAX_CAPACITY, RECORD_BYTES};
use glitch_journal::{Binding, Error, Intent, Market, Side};
use glitch_num::Dec;
use std::fs;
use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use tempfile::tempdir;

fn binding() -> Binding {
    Binding::new(Market::Hyperliquid, "testnet", "dedicated account").expect("test binding")
}

fn order(id: &str, side: Side, reduce_only: bool) -> Intent {
    Intent::new(
        id,
        "BTC",
        side,
        Dec::parse("100.01").expect("price"),
        Dec::parse("0.001").expect("quantity"),
        reduce_only,
    )
    .expect("test intent")
}

fn ids(log: &IntentLog) -> Vec<&str> {
    log.intents().iter().map(Intent::client_id).collect()
}

fn overwrite(path: &Path, offset: u64, bytes: &[u8]) {
    let mut file = OpenOptions::new().write(true).open(path).expect("open");
    file.seek(SeekFrom::Start(offset)).expect("seek");
    file.write_all(bytes).expect("write");
}

fn slot(index: u64) -> u64 {
    (index + 1) * RECORD_BYTES as u64
}

#[test]
fn reopen_recovers_intents_in_order() -> Result<(), Error> {
    let dir = tempdir()?;
    let path = dir.path().join("intent.log");
    let mut log = IntentLog::create(&path, &binding(), 4)?;
    log.append(&order("client-1", Side::Buy, false))?;
    log.append(&order("client-2", Side::Sell, true))?;
    drop(log);
    assert_eq!(fs::metadata(&path)?.len(), 5 * RECORD_BYTES as u64);
    let log = IntentLog::open(&path, &binding())?;
    assert_eq!(ids(&log), ["client-1", "client-2"]);
    let second = &log.intents()[1];
    assert_eq!(
        (second.side(), second.reduce_only(), second.instrument()),
        (Side::Sell, true, "BTC")
    );
    assert!(second.price().compare(&Dec::parse("100.01")?).is_eq());
    assert!(second.quantity().compare(&Dec::parse("0.001")?).is_eq());
    Ok(())
}

#[test]
fn duplicate_client_id_is_refused_before_and_after_restart() -> Result<(), Error> {
    let dir = tempdir()?;
    let path = dir.path().join("intent.log");
    let mut log = IntentLog::create(&path, &binding(), 4)?;
    log.append(&order("client-1", Side::Buy, false))?;
    assert!(matches!(
        log.append(&order("client-1", Side::Sell, false)),
        Err(Error::Duplicate)
    ));
    drop(log);
    let mut log = IntentLog::open(&path, &binding())?;
    assert!(matches!(
        log.append(&order("client-1", Side::Buy, false)),
        Err(Error::Duplicate)
    ));
    assert_eq!(ids(&log), ["client-1"]);
    drop(log);
    assert_eq!(ids(&IntentLog::open(&path, &binding())?), ["client-1"]);
    Ok(())
}

#[test]
fn torn_final_record_is_refused_not_replayed() -> Result<(), Error> {
    let dir = tempdir()?;
    let path = dir.path().join("intent.log");
    let mut log = IntentLog::create(&path, &binding(), 4)?;
    log.append(&order("client-1", Side::Buy, false))?;
    log.append(&order("client-2", Side::Buy, false))?;
    drop(log);
    let full = fs::read(&path)?;
    let record = &full[slot(1) as usize..slot(2) as usize];
    for written in 1..RECORD_BYTES {
        let mut torn = full.clone();
        torn[slot(1) as usize + written..slot(2) as usize].fill(0);
        fs::write(&path, &torn)?;
        assert!(
            matches!(IntentLog::open(&path, &binding()), Err(Error::TornRecord)),
            "prefix of {written} bytes was accepted"
        );
    }
    for byte in 0..RECORD_BYTES {
        let mut flipped = record.to_vec();
        flipped[byte] ^= 0x01;
        fs::write(&path, &full)?;
        overwrite(&path, slot(1), &flipped);
        assert!(
            matches!(IntentLog::open(&path, &binding()), Err(Error::TornRecord)),
            "flip at byte {byte} was accepted"
        );
    }
    fs::write(&path, &full)?;
    assert_eq!(
        ids(&IntentLog::open(&path, &binding())?),
        ["client-1", "client-2"]
    );
    Ok(())
}

#[test]
fn structural_damage_is_refused() -> Result<(), Error> {
    let dir = tempdir()?;
    let path = dir.path().join("intent.log");
    let mut log = IntentLog::create(&path, &binding(), 4)?;
    log.append(&order("client-1", Side::Buy, false))?;
    drop(log);
    let full = fs::read(&path)?;
    let record = full[slot(0) as usize..slot(1) as usize].to_vec();

    overwrite(&path, slot(2), &record);
    assert!(matches!(
        IntentLog::open(&path, &binding()),
        Err(Error::Format)
    ));
    fs::write(&path, &full)?;
    overwrite(&path, slot(1), &record);
    assert!(matches!(
        IntentLog::open(&path, &binding()),
        Err(Error::Format)
    ));

    fs::write(&path, &full[..full.len() - 1])?;
    assert!(matches!(
        IntentLog::open(&path, &binding()),
        Err(Error::Format)
    ));
    fs::write(&path, &full[..full.len() - RECORD_BYTES])?;
    assert!(matches!(
        IntentLog::open(&path, &binding()),
        Err(Error::Format)
    ));
    let mut header = full.clone();
    header[10] ^= 0x01;
    fs::write(&path, &header)?;
    assert!(matches!(
        IntentLog::open(&path, &binding()),
        Err(Error::Format)
    ));
    fs::write(&path, &full)?;
    let other = Binding::new(Market::Hyperliquid, "testnet", "other account")?;
    assert!(matches!(
        IntentLog::open(&path, &other),
        Err(Error::Binding)
    ));
    Ok(())
}

#[test]
fn full_oversized_existing_and_locked_logs_are_refused() -> Result<(), Error> {
    let dir = tempdir()?;
    let path = dir.path().join("intent.log");
    assert!(matches!(
        IntentLog::create(&path, &binding(), 0),
        Err(Error::InvalidInput)
    ));
    assert!(matches!(
        IntentLog::create(&path, &binding(), MAX_CAPACITY + 1),
        Err(Error::InvalidInput)
    ));
    assert!(!path.exists());
    let mut log = IntentLog::create(&path, &binding(), 1)?;
    assert!(matches!(
        IntentLog::create(&path, &binding(), 1),
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert!(matches!(
        IntentLog::open(&path, &binding()),
        Err(Error::Locked)
    ));
    let long = "x".repeat(240);
    assert!(matches!(
        log.append(&order(&long, Side::Buy, false)),
        Err(Error::InvalidInput)
    ));
    log.append(&order("client-1", Side::Buy, false))?;
    assert!(matches!(
        log.append(&order("client-2", Side::Buy, false)),
        Err(Error::LogFull)
    ));
    drop(log);
    assert_eq!(ids(&IntentLog::open(&path, &binding())?), ["client-1"]);
    Ok(())
}

#[test]
fn zeroing_a_torn_final_slot_rolls_forward() -> Result<(), Error> {
    let dir = tempdir()?;
    let path = dir.path().join("intent.log");
    let mut log = IntentLog::create(&path, &binding(), 4)?;
    log.append(&order("client-1", Side::Buy, false))?;
    log.append(&order("client-2", Side::Buy, false))?;
    drop(log);
    overwrite(&path, slot(2) - 4, &[0; 4]);
    assert!(matches!(
        IntentLog::open(&path, &binding()),
        Err(Error::TornRecord)
    ));
    overwrite(&path, slot(1), &[0; RECORD_BYTES]);
    let mut log = IntentLog::open(&path, &binding())?;
    assert_eq!(ids(&log), ["client-1"]);
    assert!(matches!(
        log.append(&order("client-1", Side::Buy, false)),
        Err(Error::Duplicate)
    ));
    log.append(&order("client-3", Side::Buy, false))?;
    assert_eq!(ids(&log), ["client-1", "client-3"]);
    Ok(())
}
