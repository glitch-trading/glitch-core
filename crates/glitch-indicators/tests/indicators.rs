#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_used,
    reason = "fixed indicator fixtures"
)]

use std::process::Command;

use glitch_indicators::{
    Atr, Ema, EmaSeed, IndicatorError, Result, RollingZScore, Rsi, SessionVwap,
};
use glitch_num::{Dec, py_context::PyContext};

const TOLERANCE: &str = "1E-18";
const DAY_MS: i64 = 86_400_000;

fn dec(value: &str) -> Dec {
    Dec::parse(value).unwrap()
}

enum Indicator {
    Ema(Ema),
    Vwap(SessionVwap),
    Rsi(Rsi),
    Atr(Atr),
    ZScore(RollingZScore),
}

impl Indicator {
    fn named(name: &str) -> Self {
        match name {
            "ema_mean_3" => Self::Ema(Ema::new(3, EmaSeed::Mean).unwrap()),
            "ema_first_9" => Self::Ema(Ema::new(9, EmaSeed::First).unwrap()),
            "ema_mean_21" => Self::Ema(Ema::new(21, EmaSeed::Mean).unwrap()),
            "vwap_day" => Self::Vwap(SessionVwap::new(DAY_MS).unwrap()),
            "rsi_14" => Self::Rsi(Rsi::new(14).unwrap()),
            "atr_14" => Self::Atr(Atr::new(14).unwrap()),
            "zscore_48" => Self::ZScore(RollingZScore::new(48).unwrap()),
            _ => panic!("unknown reference indicator {name}"),
        }
    }

    fn update(&mut self, ts: i64, [high, low, close, volume]: [Dec; 4]) -> Result<()> {
        match self {
            Self::Ema(inner) => inner.update(ts, close),
            Self::Vwap(inner) => inner.update(ts, high, low, close, volume),
            Self::Rsi(inner) => inner.update(ts, close),
            Self::Atr(inner) => inner.update(ts, high, low, close),
            Self::ZScore(inner) => inner.update(ts, close),
        }
    }

    fn read(&self) -> (bool, Result<Dec>) {
        match self {
            Self::Ema(inner) => (inner.ready(), inner.value()),
            Self::Vwap(inner) => (inner.ready(), inner.value()),
            Self::Rsi(inner) => (inner.ready(), inner.value()),
            Self::Atr(inner) => (inner.ready(), inner.value()),
            Self::ZScore(inner) => (inner.ready(), inner.value()),
        }
    }
}

#[test]
fn every_indicator_matches_the_exact_rational_reference_within_tolerance() {
    let output = Command::new("python3")
        .args([
            "-I",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/reference.py"),
        ])
        .output()
        .expect("start local CPython reference");
    assert!(output.status.success(), "{output:?}");
    let ctx = PyContext::default28();
    let tolerance = dec(TOLERANCE);
    let mut current: Option<(String, Indicator)> = None;
    let mut compared = 0;
    let mut not_ready = 0;
    for line in String::from_utf8(output.stdout).unwrap().lines() {
        let [name, ts, high, low, close, volume, expected] =
            line.split('\t').collect::<Vec<_>>()[..]
        else {
            panic!("malformed reference line: {line}");
        };
        if current.as_ref().is_none_or(|(active, _)| active != name) {
            current = Some((name.to_owned(), Indicator::named(name)));
        }
        let (_, indicator) = current.as_mut().unwrap();
        indicator
            .update(
                ts.parse().unwrap(),
                [dec(high), dec(low), dec(close), dec(volume)],
            )
            .unwrap();
        let (ready, value) = indicator.read();
        if expected == "not_ready" {
            assert!(!ready, "{name} at {ts} is ready early");
            assert_eq!(
                value.as_ref().err(),
                Some(&IndicatorError::NotReady),
                "{name} at {ts}"
            );
            not_ready += 1;
            continue;
        }
        assert!(ready, "{name} at {ts} is not ready");
        let difference = ctx.sub(&value.unwrap(), &dec(expected)).unwrap();
        let magnitude = if difference.compare(&dec("0")).is_lt() {
            ctx.sub(&dec("0"), &difference).unwrap()
        } else {
            difference
        };
        assert!(
            magnitude.compare(&tolerance).is_le(),
            "{name} at {ts}: differs from {expected} by {}",
            magnitude.to_canonical_string()
        );
        compared += 1;
    }
    assert_eq!(compared + not_ready, 7 * 600);
    assert!(compared > 4_000, "{compared}");
}

fn shown(result: Result<Dec>) -> Result<String> {
    result.map(|value| value.to_canonical_string())
}

#[test]
fn expanding_ema_is_ready_after_one_input_and_then_matches_the_mean_seed() {
    let mut expanding = Ema::new(3, EmaSeed::Expanding).unwrap();
    let mut mean = Ema::new(3, EmaSeed::Mean).unwrap();
    assert!(!expanding.ready());
    assert_eq!(shown(expanding.value()), Err(IndicatorError::NotReady));
    let expected = ["10", "11", "12", "13.0", "12.50"];
    for (ts, (input, want)) in (0..).zip(["10", "12", "14", "14", "12"].iter().zip(expected)) {
        expanding.update(ts, dec(input)).unwrap();
        mean.update(ts, dec(input)).unwrap();
        assert!(expanding.ready());
        assert_eq!(shown(expanding.value()), Ok(want.to_owned()));
        if ts >= 2 {
            assert_eq!(shown(mean.value()), Ok(want.to_owned()));
        } else {
            assert_eq!(shown(mean.value()), Err(IndicatorError::NotReady));
        }
    }
}

#[test]
fn reading_before_warmup_is_rejected() {
    let mut ema = Ema::new(3, EmaSeed::Mean).unwrap();
    let mut first = Ema::new(3, EmaSeed::First).unwrap();
    let mut rsi = Rsi::new(2).unwrap();
    let mut atr = Atr::new(2).unwrap();
    let mut zscore = RollingZScore::new(2).unwrap();
    let mut vwap = SessionVwap::new(DAY_MS).unwrap();
    assert!(!ema.ready());
    assert_eq!(shown(ema.value()), Err(IndicatorError::NotReady));
    for ts in 0..2 {
        ema.update(ts, dec("10")).unwrap();
        first.update(ts, dec("10")).unwrap();
        rsi.update(ts, dec("10")).unwrap();
        assert_eq!(shown(ema.value()), Err(IndicatorError::NotReady));
        assert_eq!(shown(first.value()), Err(IndicatorError::NotReady));
        assert_eq!(shown(rsi.value()), Err(IndicatorError::NotReady));
    }
    atr.update(0, dec("11"), dec("9"), dec("10")).unwrap();
    zscore.update(0, dec("10")).unwrap();
    assert_eq!(shown(atr.value()), Err(IndicatorError::NotReady));
    assert_eq!(shown(zscore.value()), Err(IndicatorError::NotReady));
    vwap.update(0, dec("11"), dec("9"), dec("10"), dec("0"))
        .unwrap();
    assert!(!vwap.ready());
    assert_eq!(shown(vwap.value()), Err(IndicatorError::NotReady));
    assert_eq!(vwap.compare(dec("10")), Err(IndicatorError::NotReady));

    ema.update(2, dec("13")).unwrap();
    assert_eq!(shown(ema.value()), Ok("11".to_owned()));
    rsi.update(2, dec("10")).unwrap();
    assert_eq!(
        shown(rsi.value()),
        Ok("50".to_owned()),
        "flat closes have no direction"
    );
    vwap.update(1, dec("12"), dec("9"), dec("12"), dec("2"))
        .unwrap();
    assert_eq!(shown(vwap.value()), Ok("11".to_owned()));
    vwap.update(DAY_MS, dec("12"), dec("9"), dec("12"), dec("0"))
        .unwrap();
    assert_eq!(
        shown(vwap.value()),
        Err(IndicatorError::NotReady),
        "a new session starts empty"
    );
}

#[test]
fn older_or_repeated_timestamps_are_rejected_without_changing_state() {
    let out_of_order = |ts_ms| IndicatorError::OutOfOrder { last_ms: 5, ts_ms };
    let mut ema = Ema::new(1, EmaSeed::First).unwrap();
    let mut vwap = SessionVwap::new(DAY_MS).unwrap();
    let mut rsi = Rsi::new(1).unwrap();
    let mut atr = Atr::new(1).unwrap();
    let mut zscore = RollingZScore::new(2).unwrap();
    ema.update(5, dec("10")).unwrap();
    vwap.update(5, dec("10"), dec("10"), dec("10"), dec("1"))
        .unwrap();
    rsi.update(4, dec("9")).unwrap();
    rsi.update(5, dec("10")).unwrap();
    atr.update(5, dec("11"), dec("9"), dec("10")).unwrap();
    zscore.update(4, dec("9")).unwrap();
    zscore.update(5, dec("10")).unwrap();
    for ts in [5, 4, i64::MIN] {
        assert_eq!(ema.update(ts, dec("99")), Err(out_of_order(ts)));
        assert_eq!(
            vwap.update(ts, dec("99"), dec("99"), dec("99"), dec("1")),
            Err(out_of_order(ts))
        );
        assert_eq!(rsi.update(ts, dec("0")), Err(out_of_order(ts)));
        assert_eq!(
            atr.update(ts, dec("99"), dec("0"), dec("1")),
            Err(out_of_order(ts))
        );
        assert_eq!(zscore.update(ts, dec("99")), Err(out_of_order(ts)));
    }
    assert_eq!(shown(ema.value()), Ok("10".to_owned()));
    assert_eq!(shown(vwap.value()), Ok("10".to_owned()));
    assert_eq!(shown(rsi.value()), Ok("100".to_owned()));
    assert_eq!(shown(atr.value()), Ok("2".to_owned()));
    assert_eq!(shown(zscore.value()), Ok("1".to_owned()));

    ema.reset().unwrap();
    assert_eq!(shown(ema.value()), Err(IndicatorError::NotReady));
    ema.update(0, dec("1")).unwrap();
    assert_eq!(
        shown(ema.value()),
        Ok("1".to_owned()),
        "reset clears the clock"
    );
}

#[test]
fn invalid_parameters_inputs_and_flat_windows_are_rejected() {
    let invalid = Err(IndicatorError::InvalidParameter);
    assert_eq!(Ema::new(0, EmaSeed::Mean).map(|_| ()), invalid);
    assert_eq!(Rsi::new(0).map(|_| ()), invalid);
    assert_eq!(Atr::new(0).map(|_| ()), invalid);
    assert_eq!(RollingZScore::new(1).map(|_| ()), invalid);
    assert!(RollingZScore::new(1_000_000).is_ok());
    assert_eq!(RollingZScore::new(1_000_001).map(|_| ()), invalid);
    assert_eq!(RollingZScore::new(usize::MAX).map(|_| ()), invalid);
    assert_eq!(SessionVwap::new(0).map(|_| ()), invalid);

    let mut vwap = SessionVwap::new(DAY_MS).unwrap();
    let mut atr = Atr::new(1).unwrap();
    let bad = Err(IndicatorError::InvalidInput);
    for (high, low, close) in [("10", "11", "10"), ("10", "9", "11"), ("10", "9", "8")] {
        assert_eq!(atr.update(0, dec(high), dec(low), dec(close)), bad);
        assert_eq!(
            vwap.update(0, dec(high), dec(low), dec(close), dec("1")),
            bad
        );
    }
    assert_eq!(
        vwap.update(0, dec("10"), dec("9"), dec("10"), dec("-1")),
        bad
    );
    assert_eq!(shown(atr.value()), Err(IndicatorError::NotReady));

    let mut zscore = RollingZScore::new(3).unwrap();
    for ts in 0..3 {
        zscore.update(ts, dec("7")).unwrap();
    }
    assert_eq!(shown(zscore.value()), Err(IndicatorError::ZeroDeviation));
}
