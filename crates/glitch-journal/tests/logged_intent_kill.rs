#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test failures should identify their assertion"
)]

use glitch_journal::intent_log::IntentLog;
use glitch_journal::{
    Binding, Error, Intent, Journal, Market, Observation, Side, State, VenueStatus,
};
use glitch_num::Dec;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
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

fn sent(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("venue"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
#[ignore = "only run by kill_between_stages_recovers_without_resend in a child process"]
fn logged_child() {
    let dir = PathBuf::from(env::var_os("GLITCH_LOGGED_INTENT_DIR").expect("test dir"));
    let stage = env::var("GLITCH_LOGGED_INTENT_STAGE").expect("test stage");
    let mut journal = Journal::open(&dir.join("orders.db"), &binding()).expect("journal");
    let mut log = IntentLog::open(&dir.join("intent.log"), &binding()).expect("log");
    let intent = order();
    let permit = journal
        .record_logged_intent(&mut log, &intent)
        .expect("record");
    if stage == "send" {
        fs::write(
            dir.join("venue"),
            format!("{}\n", permit.intent().client_id()),
        )
        .expect("send");
    }
    fs::write(dir.join("ready"), []).expect("notify parent");
    loop {
        std::thread::park();
    }
}

fn kill_at(stage: &str) -> Result<(Journal, IntentLog, PathBuf), Box<dyn std::error::Error>> {
    let dir = tempdir()?.keep();
    drop(IntentLog::create(&dir.join("intent.log"), &binding(), 4)?);
    let mut child = Command::new(env::current_exe()?)
        .args(["--ignored", "--exact", "logged_child"])
        .env("GLITCH_LOGGED_INTENT_DIR", &dir)
        .env("GLITCH_LOGGED_INTENT_STAGE", stage)
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.join("ready").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let ready = dir.join("ready").exists();
    child.kill()?;
    let status = child.wait()?;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(9));
    }
    assert!(
        ready && !status.success(),
        "{stage}: child did not reach the kill point"
    );
    let journal = Journal::open(&dir.join("orders.db"), &binding())?;
    let log = IntentLog::open(&dir.join("intent.log"), &binding())?;
    Ok((journal, log, dir))
}

#[test]
fn kill_between_stages_recovers_without_resend() -> Result<(), Box<dyn std::error::Error>> {
    for (stage, venue_status) in [
        ("append", VenueStatus::Rejected),
        ("send", VenueStatus::Filled),
    ] {
        let (mut journal, mut log, dir) = kill_at(stage)?;
        let expected_sent: &[&str] = if stage == "send" { &["client-1"] } else { &[] };
        assert_eq!(sent(&dir), expected_sent, "{stage}");
        assert!(
            matches!(journal.state("client-1"), Err(Error::Missing)),
            "{stage}: SQLite projection happens only after the send"
        );
        let early = journal.record_logged_intent(&mut log, &order()).map(drop);
        assert!(matches!(early, Err(Error::Duplicate)), "{stage}");

        journal.project(&mut log)?;
        assert_eq!(journal.state("client-1")?, State::Pending, "{stage}");

        let mut lookups = Vec::new();
        journal.recover(
            |bound, id| {
                lookups.push(id.to_owned());
                Some(Observation::new(bound.clone(), order(), venue_status))
            },
            &(),
            |bound| Some((bound.clone(), ())),
        )?;
        assert_eq!(lookups, ["client-1"], "{stage}: resolved by client ID once");
        assert_eq!(
            journal.history("client-1")?,
            [State::Pending, State::Reconciled(venue_status)],
            "{stage}"
        );
        let resend = journal.record_logged_intent(&mut log, &order()).map(drop);
        assert!(matches!(resend, Err(Error::Duplicate)), "{stage}");
        assert_eq!(sent(&dir), expected_sent, "{stage}: never resent");
        fs::remove_dir_all(dir)?;
    }
    Ok(())
}
