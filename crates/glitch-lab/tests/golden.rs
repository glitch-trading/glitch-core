#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../golden");

fn golden_check(root: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_glitch-lab"))
        .args(["golden", "check"])
        .arg(root)
        .output()
        .unwrap()
}

#[test]
fn lab_invariants_golden_check_replays_the_committed_hourly_fixture() {
    let output = golden_check(Path::new(ROOT));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("hourly-paper-v1"));
    assert!(stdout.contains(glitch_engine::contract::CANDLE_PERP_V1));
    assert!(stdout.contains("btc-hourly-leveraged-modeled-v1 hourly-paper-v5"));
}

#[test]
fn lab_invariants_golden_check_rejects_an_edited_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let source = Path::new(ROOT);
    fs::copy(
        source.join("MANIFEST.json"),
        dir.path().join("MANIFEST.json"),
    )
    .unwrap();
    let module = dir.path().join("hourly-replay");
    fs::create_dir(&module).unwrap();
    for entry in fs::read_dir(source.join("hourly-replay")).unwrap() {
        let entry = entry.unwrap();
        let mut bytes = fs::read(entry.path()).unwrap();
        bytes.push(b'\n');
        fs::write(module.join(entry.file_name()), bytes).unwrap();
    }
    let output = golden_check(dir.path());
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("snapshot digest mismatch"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
