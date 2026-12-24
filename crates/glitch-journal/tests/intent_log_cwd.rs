#![cfg(unix)]
#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test failures should identify their assertion"
)]

use glitch_journal::intent_log::IntentLog;
use glitch_journal::{Binding, Error, Market};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::{env, io};
use tempfile::tempdir;

const DIR: &str = "GLITCH_INTENT_LOG_CWD";
const EXPECT: &str = "GLITCH_INTENT_LOG_CWD_EXPECT";

fn binding() -> Binding {
    Binding::new(Market::Hyperliquid, "testnet", "dedicated account").expect("test binding")
}

#[test]
#[ignore = "only run by bare_filename_syncs_the_working_directory in a child process"]
fn bare_filename_child() {
    env::set_current_dir(env::var_os(DIR).expect("test directory")).expect("enter directory");
    let created = IntentLog::create(Path::new("intent.log"), &binding(), 4);
    match env::var(EXPECT).expect("expected outcome").as_str() {
        "created" => drop(created.expect("create in the working directory")),
        "denied" => match created {
            Err(Error::Io(error)) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied),
            Err(other) => panic!("expected a directory sync error, got {other}"),
            Ok(_) => panic!("create skipped the working-directory sync"),
        },
        other => panic!("unknown expectation {other}"),
    }
}

fn run_child(dir: &Path, expect: &str) -> io::Result<bool> {
    let status = Command::new(env::current_exe()?)
        .args(["--ignored", "--exact", "bare_filename_child"])
        .env(DIR, dir)
        .env(EXPECT, expect)
        .status()?;
    Ok(status.success())
}

#[test]
fn bare_filename_syncs_the_working_directory() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    assert!(run_child(dir.path(), "created")?);
    drop(IntentLog::open(&dir.path().join("intent.log"), &binding())?);

    let blind = dir.path().join("blind");
    fs::create_dir(&blind)?;
    fs::set_permissions(&blind, fs::Permissions::from_mode(0o300))?;
    assert!(
        fs::read_dir(&blind).is_err(),
        "run as a user without permission overrides: the directory stayed readable"
    );
    let refused = run_child(&blind, "denied");
    fs::set_permissions(&blind, fs::Permissions::from_mode(0o700))?;
    assert!(refused?);
    assert!(blind.join("intent.log").exists());
    Ok(())
}
