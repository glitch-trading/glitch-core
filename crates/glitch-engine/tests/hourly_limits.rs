use glitch_engine::hourly_paper::{
    Bar, Config, ENGINE_ID, Error, ExitLimits, LEVERAGED_ENGINE_ID, LIMITS_ENGINE_ID, LimitExit,
    MODELED_ENGINE_ID, PaperModels, Replay, simulate, simulate_with_models,
};
use glitch_num::{Dec, NumError};

const HOUR: u64 = 3_600_000;

fn bars(rows: &[(&str, &str, &str, &str)]) -> Result<Vec<Bar>, NumError> {
    rows.iter()
        .zip(0..)
        .map(|(&(open, high, low, close), index)| {
            Ok(Bar {
                start_ms: index * HOUR,
                open: Dec::parse(open)?,
                high: Dec::parse(high)?,
                low: Dec::parse(low)?,
                close: Dec::parse(close)?,
            })
        })
        .collect()
}

fn config() -> Result<Config, NumError> {
    Ok(Config {
        initial_cash: Dec::parse("1000")?,
        exposure: Dec::parse("0.5")?,
        min_notional: Dec::parse("10")?,
        size_decimals: 2,
        fee_bps: Dec::parse("5")?,
        slippage_bps: Dec::parse("0")?,
        credit_funding: true,
    })
}

fn limits(stop: Option<&str>, target: Option<&str>) -> Result<PaperModels, NumError> {
    Ok(PaperModels {
        exit_limits: Some(ExitLimits {
            stop_loss_pct: stop.map(Dec::parse).transpose()?,
            take_profit_pct: target.map(Dec::parse).transpose()?,
        }),
        ..PaperModels::default()
    })
}

fn run(
    rows: &[(&str, &str, &str, &str)],
    signals: &[i8],
    stop: Option<&str>,
    target: Option<&str>,
) -> Result<Replay, Error> {
    simulate_with_models(&bars(rows)?, &[], signals, config()?, limits(stop, target)?)
}

fn exits(replay: &Replay) -> Vec<(u64, i8, String, Option<LimitExit>)> {
    replay
        .fills
        .iter()
        .filter(|fill| fill.reduce_only)
        .map(|fill| {
            (
                fill.time_ms,
                fill.direction,
                fill.price
                    .to_canonical_string()
                    .trim_end_matches('0')
                    .trim_end_matches('.')
                    .to_owned(),
                fill.exit,
            )
        })
        .collect()
}

const FLAT: (&str, &str, &str, &str) = ("100", "100.5", "99.5", "100");

#[test]
fn wick_through_stop_exits_at_the_stop_inside_the_bar() -> Result<(), Error> {
    let rows = [
        FLAT,
        ("100", "100.5", "95", "99.5"),
        ("96", "97", "95", "96"),
        FLAT,
    ];
    let replay = run(&rows, &[1, 1, 1, 0], Some("2"), None)?;
    assert_eq!(replay.engine_id, LIMITS_ENGINE_ID);
    assert_eq!(
        exits(&replay),
        [(HOUR, -1, "98".to_owned(), Some(LimitExit::StopLoss))]
    );
    assert_eq!(replay.fills.len(), 2);
    assert_eq!(replay.stop_and_target_bars, 0);
    Ok(())
}

#[test]
fn bar_opening_beyond_the_stop_fills_at_the_open() -> Result<(), Error> {
    let rows = [
        FLAT,
        ("100", "101", "99", "99"),
        ("97", "98.5", "96", "98"),
        FLAT,
    ];
    let replay = run(&rows, &[1, 1, 1, 0], Some("2"), None)?;
    assert_eq!(
        exits(&replay),
        [(2 * HOUR, -1, "97".to_owned(), Some(LimitExit::StopLoss))]
    );
    let short = run(&rows, &[-1, -1, -1, 0], None, Some("2"))?;
    assert_eq!(
        exits(&short),
        [(2 * HOUR, 1, "97".to_owned(), Some(LimitExit::TakeProfit))]
    );
    Ok(())
}

#[test]
fn bar_touching_stop_and_target_takes_the_stop_and_counts_it() -> Result<(), Error> {
    let rows = [FLAT, ("100", "104", "97", "101"), FLAT, FLAT];
    let replay = run(&rows, &[1, 1, 1, 0], Some("2"), Some("3"))?;
    assert_eq!(
        exits(&replay),
        [(HOUR, -1, "98".to_owned(), Some(LimitExit::StopLoss))]
    );
    assert_eq!(replay.stop_and_target_bars, 1);
    Ok(())
}

#[test]
fn wick_through_target_exits_at_the_target_for_both_sides() -> Result<(), Error> {
    let rows = [FLAT, ("100", "104", "99", "100"), FLAT, FLAT];
    let long = run(&rows, &[1, 1, 1, 0], Some("2"), Some("3"))?;
    assert_eq!(
        exits(&long),
        [(HOUR, -1, "103".to_owned(), Some(LimitExit::TakeProfit))]
    );
    let short = run(&rows, &[-1, -1, -1, 0], Some("2.5"), None)?;
    assert_eq!(
        exits(&short),
        [(HOUR, 1, "102.5".to_owned(), Some(LimitExit::StopLoss))]
    );
    assert_eq!(long.stop_and_target_bars + short.stop_and_target_bars, 0);
    Ok(())
}

#[test]
fn stopped_direction_stays_flat_until_the_signal_changes() -> Result<(), Error> {
    let rows = [FLAT, ("100", "100.5", "95", "99"), FLAT, FLAT, FLAT, FLAT];
    let replay = run(&rows, &[1, 1, 0, 1, 1, 0], Some("2"), None)?;
    let entries: Vec<_> = replay
        .fills
        .iter()
        .filter(|fill| !fill.reduce_only)
        .map(|fill| (fill.time_ms, fill.direction))
        .collect();
    assert_eq!(entries, [(HOUR, 1), (4 * HOUR, 1)]);
    assert_eq!(
        exits(&replay).last(),
        Some(&(5 * HOUR, -1, "100".to_owned(), None))
    );
    Ok(())
}

#[test]
fn untouched_limits_match_the_close_to_open_ledger() -> Result<(), Error> {
    let rows = [FLAT, FLAT, FLAT, FLAT];
    let signals = [1, 1, -1, 0];
    let plain = simulate(&bars(&rows)?, &[], &signals, config()?)?;
    let limited = run(&rows, &signals, Some("5"), Some("5"))?;
    assert_eq!(plain.engine_id, ENGINE_ID);
    let text = |values: &[Dec]| {
        values
            .iter()
            .map(Dec::to_canonical_string)
            .collect::<Vec<_>>()
    };
    assert_eq!(text(&plain.equity), text(&limited.equity));
    assert_eq!(text(&plain.closed_pnl), text(&limited.closed_pnl));
    assert!(limited.fills.iter().all(|fill| fill.exit.is_none()));
    Ok(())
}

#[test]
fn accepts_limits_at_one_hundred_percent() -> Result<(), Error> {
    let rows = [FLAT, FLAT, FLAT];
    for (signals, stop, target) in [
        ([1, 1, 0], None, Some("100")),
        ([-1, -1, 0], Some("100"), None),
    ] {
        let replay = run(&rows, &signals, stop, target)?;
        assert!(replay.fills.iter().all(|fill| fill.exit.is_none()));
    }
    Ok(())
}

#[test]
fn rejects_missing_or_out_of_range_limits() -> Result<(), Error> {
    let rows = [FLAT, FLAT, FLAT];
    let stop_range = "exit limit stop_loss_pct must be in (0, 100]";
    let target_range = "exit limit take_profit_pct must be in (0, 100]";
    for (stop, target, message) in [
        (
            None,
            None,
            "exit limits declare neither stop_loss_pct nor take_profit_pct",
        ),
        (Some("0"), None, stop_range),
        (None, Some("-1"), target_range),
        (Some("100.01"), Some("5"), stop_range),
        (Some("5"), Some("0"), target_range),
    ] {
        let error = run(&rows, &[1, 1, 0], stop, target).err();
        assert!(matches!(error, Some(Error::ExitLimit(_))), "{error:?}");
        assert_eq!(
            error.map(|error| error.to_string()).as_deref(),
            Some(message)
        );
    }
    Ok(())
}

#[test]
fn limits_report_an_engine_id_no_other_ledger_uses() {
    let ids = [
        ENGINE_ID,
        MODELED_ENGINE_ID,
        LEVERAGED_ENGINE_ID,
        LIMITS_ENGINE_ID,
    ];
    let unique: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len());
    assert_eq!(LIMITS_ENGINE_ID, "hourly-paper-v4");
}
