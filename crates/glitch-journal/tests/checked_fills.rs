#![allow(clippy::unwrap_used, reason = "synthetic fixtures")]

use glitch_journal::{Binding, Error, Journal, Market};
use tempfile::tempdir;

fn entry(key: &str) -> (String, String) {
    (key.into(), format!("detail {key}"))
}

#[test]
fn checked_fills_are_bounded_persisted_and_refused_atomically() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("journal.db");
    let binding = Binding::new(Market::Hyperliquid, "testnet", "synthetic account").unwrap();
    {
        let mut journal = Journal::open(&path, &binding).unwrap();
        journal
            .confirm_fills(10, &[entry("a"), entry("b"), entry("c")], 2)
            .unwrap();
        journal.confirm_fills(20, &[entry("d")], 2).unwrap();
    }

    let mut journal = Journal::open(&path, &binding).unwrap();
    let assert_kept = |journal: &Journal| {
        for (key, kept) in [
            ("a", false),
            ("b", false),
            ("c", true),
            ("d", true),
            ("e", false),
        ] {
            let detail = journal.checked_fill(key).unwrap();
            assert_eq!(detail, kept.then(|| entry(key).1), "{key}");
        }
        assert_eq!(journal.fill_watermark().unwrap(), Some(20));
    };
    assert_kept(&journal);

    for (through_ms, checked) in [
        (30, vec![entry("e"), (" bad".into(), "detail".into())]),
        (30, vec![entry("e"), entry("e")]),
        (19, vec![entry("e")]),
        (-1, vec![entry("e")]),
    ] {
        assert!(journal.confirm_fills(through_ms, &checked, 2).is_err());
        assert_kept(&journal);
    }

    journal.halt("operator review").unwrap();
    assert!(matches!(
        journal.confirm_fills(30, &[entry("e")], 2),
        Err(Error::Halted)
    ));
    assert_kept(&journal);
}
