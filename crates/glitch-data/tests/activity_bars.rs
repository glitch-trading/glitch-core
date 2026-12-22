use std::str::FromStr;

use bigdecimal::BigDecimal as Dec;
use glitch_data::tick::bars::{BarError, Event, Status, Threshold, Trade, build};

fn dec(raw: &str) -> Result<Dec, BarError> {
    Dec::from_str(raw).map_err(|_| BarError::InvalidTrade)
}

fn trade(ms: u64, price: &str, size: &str) -> Result<Event, BarError> {
    Ok(Event::Trade(Trade {
        source_ms: ms,
        received_ms: ms + 5,
        price: dec(price)?,
        size: dec(size)?,
    }))
}

fn stream() -> Result<Vec<Event>, BarError> {
    Ok(vec![
        trade(1000, "100", "1")?,
        trade(1100, "102", "2")?,
        trade(1200, "101", "1")?,
        trade(1300, "99", "10")?,
        trade(1400, "100", "1")?,
    ])
}

type Shape = (Status, u64, u64, u64);

fn shapes(threshold: &Threshold, events: &[Event], cutoff: u64) -> Result<Vec<Shape>, BarError> {
    Ok(build(threshold, events, cutoff)?
        .into_iter()
        .map(|bar| (bar.status, bar.min_source_ms, bar.max_source_ms, bar.trades))
        .collect())
}

#[test]
fn each_threshold_closes_on_the_expected_trade() -> Result<(), BarError> {
    let events = stream()?;
    let cases = [
        (
            Threshold::Tick { trades: 2 },
            vec![
                (Status::Complete, 1000, 1100, 2),
                (Status::Complete, 1200, 1300, 2),
                (Status::Open, 1400, 1400, 1),
            ],
        ),
        (
            Threshold::Volume { size: "3".into() },
            vec![
                (Status::Complete, 1000, 1100, 2),
                (Status::Complete, 1200, 1300, 2),
                (Status::Open, 1400, 1400, 1),
            ],
        ),
        (
            Threshold::Volume { size: "4".into() },
            vec![
                (Status::Complete, 1000, 1200, 3),
                (Status::Complete, 1300, 1300, 1),
                (Status::Open, 1400, 1400, 1),
            ],
        ),
        (
            Threshold::Notional {
                quote: "300".into(),
            },
            vec![
                (Status::Complete, 1000, 1100, 2),
                (Status::Complete, 1200, 1300, 2),
                (Status::Open, 1400, 1400, 1),
            ],
        ),
        (
            Threshold::Notional {
                quote: "304.5".into(),
            },
            vec![
                (Status::Complete, 1000, 1200, 3),
                (Status::Complete, 1300, 1300, 1),
                (Status::Open, 1400, 1400, 1),
            ],
        ),
    ];
    for (threshold, expected) in cases {
        assert_eq!(shapes(&threshold, &events, u64::MAX)?, expected);
    }
    Ok(())
}

#[test]
fn bar_values_are_exact() -> Result<(), BarError> {
    let bars = build(
        &Threshold::Volume { size: "4".into() },
        &stream()?,
        u64::MAX,
    )?;
    let first = bars.first().ok_or(BarError::InvalidTrade)?;
    assert_eq!(
        (&first.open, &first.high, &first.low, &first.close),
        (&dec("100")?, &dec("102")?, &dec("100")?, &dec("101")?)
    );
    assert_eq!(first.volume, dec("4")?);
    assert_eq!(first.notional, dec("405")?);
    assert_eq!(first.end_received_ms, 1205);
    let large = bars.get(1).ok_or(BarError::InvalidTrade)?;
    assert_eq!(
        (&large.volume, &large.notional),
        (&dec("10")?, &dec("990")?)
    );
    Ok(())
}

#[test]
fn a_gap_ends_the_open_bar_as_interrupted() -> Result<(), BarError> {
    let events = vec![
        trade(1000, "100", "1")?,
        trade(1100, "100", "1")?,
        Event::Gap { received_ms: 1150 },
        trade(1200, "100", "1")?,
        trade(1300, "100", "2")?,
        Event::Gap { received_ms: 1350 },
        Event::Gap { received_ms: 1360 },
    ];
    assert_eq!(
        shapes(&Threshold::Volume { size: "3".into() }, &events, u64::MAX)?,
        [
            (Status::Interrupted, 1000, 1100, 2),
            (Status::Complete, 1200, 1300, 2),
        ]
    );
    Ok(())
}

#[test]
fn trades_received_after_the_cutoff_never_close_a_bar() -> Result<(), BarError> {
    let events = stream()?;
    let threshold = Threshold::Tick { trades: 2 };
    assert_eq!(
        shapes(&threshold, &events, 1104)?,
        [(Status::Open, 1000, 1000, 1)]
    );
    assert_eq!(
        shapes(&threshold, &events, 1105)?,
        [(Status::Complete, 1000, 1100, 2)]
    );
    Ok(())
}

#[test]
fn out_of_source_order_trades_report_min_and_max_source_time() -> Result<(), BarError> {
    let late = |source_ms, received_ms| -> Result<Event, BarError> {
        Ok(Event::Trade(Trade {
            source_ms,
            received_ms,
            price: dec("100")?,
            size: dec("1")?,
        }))
    };
    let events = [late(1200, 1205)?, late(1000, 1210)?, late(1100, 1215)?];
    let bars = build(&Threshold::Tick { trades: 3 }, &events, u64::MAX)?;
    let [bar] = bars.as_slice() else {
        return Err(BarError::InvalidTrade);
    };
    assert_eq!(
        (
            bar.status,
            bar.min_source_ms,
            bar.max_source_ms,
            bar.end_received_ms
        ),
        (Status::Complete, 1000, 1200, 1215)
    );
    Ok(())
}

#[test]
fn rebuilding_the_same_archive_is_identical() -> Result<(), BarError> {
    let events = stream()?;
    let threshold: Threshold = serde_json::from_str(r#"{"kind":"notional","quote":"300"}"#)
        .map_err(|_| BarError::InvalidThreshold)?;
    assert_eq!(
        build(&threshold, &events, u64::MAX)?,
        build(&threshold, &events.clone(), u64::MAX)?
    );
    Ok(())
}

#[test]
fn rejects_invalid_thresholds_trades_and_order() -> Result<(), BarError> {
    let events = stream()?;
    for threshold in [
        Threshold::Tick { trades: 0 },
        Threshold::Volume { size: "0".into() },
        Threshold::Volume { size: "-1".into() },
        Threshold::Volume { size: "1e3".into() },
        Threshold::Notional {
            quote: String::new(),
        },
    ] {
        assert_eq!(
            build(&threshold, &events, u64::MAX),
            Err(BarError::InvalidThreshold)
        );
    }
    for raw in [
        r#"{"kind":"volume","size":"1","extra":true}"#,
        r#"{"kind":"dollar","quote":"1"}"#,
        r#"{"kind":"volume","size":1}"#,
    ] {
        assert!(serde_json::from_str::<Threshold>(raw).is_err(), "{raw}");
    }
    let threshold = Threshold::Tick { trades: 2 };
    for bad in [trade(1000, "0", "1")?, trade(1000, "1", "-1")?] {
        assert_eq!(
            build(&threshold, &[bad], u64::MAX),
            Err(BarError::InvalidTrade)
        );
    }
    let reversed = [trade(2000, "1", "1")?, trade(1000, "1", "1")?];
    assert_eq!(
        build(&threshold, &reversed, u64::MAX),
        Err(BarError::ReceiptOrder)
    );
    Ok(())
}
