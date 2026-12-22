#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test failures should identify their assertion"
)]

use glitch_journal::intent_log::IntentLog;
use glitch_journal::{Binding, Error, Intent, Market, Side};
use glitch_num::Dec;
use std::path::PathBuf;
use std::process::Command;
use std::{env, fs};
use tempfile::tempdir;

fn binding() -> Binding {
    Binding::new(Market::Hyperliquid, "testnet", "dedicated account").expect("test binding")
}

fn order() -> Intent {
    Intent::new(
        "client-1",
        "BTC",
        Side::Buy,
        Dec::parse("100.01").expect("price"),
        Dec::parse("0.001").expect("quantity"),
        false,
    )
    .expect("test intent")
}

#[test]
#[ignore = "only run by kill_after_append_recovers_intent in a child process"]
fn append_child() {
    let path = PathBuf::from(env::var_os("GLITCH_INTENT_LOG_CRASH_PATH").expect("test path"));
    let mut log = IntentLog::open(&path, &binding()).expect("open");
    log.append(&order()).expect("append");
    fs::write(path.with_extension("ready"), []).expect("notify parent");
    loop {
        std::thread::park();
    }
}

#[test]
fn kill_after_append_recovers_intent() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let path = dir.path().join("intent.log");
    drop(IntentLog::create(&path, &binding(), 4)?);
    let mut child = Command::new(env::current_exe()?)
        .args(["--ignored", "--exact", "append_child"])
        .env("GLITCH_INTENT_LOG_CRASH_PATH", &path)
        .spawn()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !path.with_extension("ready").exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let ready = path.with_extension("ready").exists();
    let locked = matches!(IntentLog::open(&path, &binding()), Err(Error::Locked));
    child.kill()?;
    let status = child.wait()?;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(9));
    }
    assert!(ready && locked && !status.success());
    let mut log = IntentLog::open(&path, &binding())?;
    let ids: Vec<_> = log.intents().iter().map(Intent::client_id).collect();
    assert_eq!(ids, ["client-1"]);
    assert!(matches!(log.append(&order()), Err(Error::Duplicate)));
    Ok(())
}
