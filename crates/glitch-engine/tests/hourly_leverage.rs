use glitch_engine::hourly_paper::{
    Bar, Config, ENGINE_ID, Error, ExitLimits, Funding, ImpactModel, LEVERAGED_ENGINE_ID,
    LEVERAGED_MODELED_ENGINE_ID, MODELED_ENGINE_ID, MarginMode, MarginSpec, MarginTier,
    PaperModels, VolatilitySizing, VolatilityTarget, simulate, simulate_leveraged,
    simulate_leveraged_with_models, simulate_with_models,
};
use glitch_num::{Dec, NumError};

const HOUR: u64 = 3_600_000;

fn dec(text: &str) -> Result<Dec, NumError> {
    Dec::parse(text)
}

fn bar(index: u64, open: &str, high: &str, low: &str, close: &str) -> Result<Bar, NumError> {
    Ok(Bar {
        start_ms: index * HOUR,
        open: dec(open)?,
        high: dec(high)?,
        low: dec(low)?,
        close: dec(close)?,
    })
}

fn bars(shock: [&str; 4]) -> Result<Vec<Bar>, NumError> {
    let [open, high, low, close] = shock;
    Ok(vec![
        bar(0, "100", "101", "99", "100")?,
        bar(1, "100", "101", "99", "100")?,
        bar(2, open, high, low, close)?,
        bar(3, "100", "101", "99", "100")?,
    ])
}

fn config(exposure: &str, fee_bps: &str) -> Result<Config, NumError> {
    Ok(Config {
        initial_cash: dec("100")?,
        exposure: dec(exposure)?,
        min_notional: dec("10")?,
        size_decimals: 2,
        fee_bps: dec(fee_bps)?,
        slippage_bps: dec("0")?,
        credit_funding: true,
    })
}

fn margin(mode: MarginMode, tiers: &[(&str, u32)]) -> Result<MarginSpec, Error> {
    let tiers = tiers
        .iter()
        .map(|(lower_bound, max_leverage)| {
            Ok(MarginTier {
                lower_bound: dec(lower_bound)?,
                max_leverage: *max_leverage,
            })
        })
        .collect::<Result<Vec<_>, NumError>>()?;
    MarginSpec::hyperliquid(mode, &tiers, dec("50")?)
}

fn assert_eq_dec(actual: &Dec, expected: &str) -> Result<(), NumError> {
    assert!(
        actual.compare(&dec(expected)?).is_eq(),
        "{} != {expected}",
        actual.to_canonical_string()
    );
    Ok(())
}

const CROSS_TRIGGER: &str = "91.230369610116445559483535";

#[test]
fn ten_x_long_liquidates_at_the_trigger_with_the_fee() -> Result<(), Error> {
    let spec = margin(MarginMode::Cross, &[("0", 40)])?;
    let replay = simulate_leveraged(
        &bars(["100", "101", "90", "95"])?,
        &[],
        &[1; 4],
        config("10", "10")?,
        &spec,
    )?;
    assert_eq!(replay.engine_id, LEVERAGED_ENGINE_ID);
    let [entry, exit] = replay.fills.as_slice() else {
        return Err(Error::InvalidInput);
    };
    assert!(!entry.liquidation && exit.liquidation && exit.reduce_only);
    assert_eq!(
        (entry.time_ms, exit.time_ms, exit.direction),
        (HOUR, 2 * HOUR, -1)
    );
    assert_eq_dec(&entry.quantity, "9.99")?;
    assert_eq_dec(&entry.fee, "0.999")?;
    assert_eq_dec(&exit.price, CROSS_TRIGGER)?;
    assert_eq_dec(&exit.fee, "4.556956962025316455696203")?;
    let [liquidation] = replay.liquidations.as_slice() else {
        return Err(Error::InvalidInput);
    };
    assert!(!liquidation.at_open);
    assert_eq_dec(&liquidation.trigger, CROSS_TRIGGER)?;
    assert_eq_dec(&liquidation.shortfall, "0")?;
    let ending = "6.835435443037974683544312";
    for equity in replay.equity.iter().skip(3) {
        assert_eq_dec(equity, ending)?;
    }
    let [closed] = replay.closed_pnl.as_slice() else {
        return Err(Error::InvalidInput);
    };
    assert_eq_dec(closed, "-93.164564556962025316455688")?;
    Ok(())
}

#[test]
fn bar_opening_beyond_the_trigger_closes_at_the_open() -> Result<(), Error> {
    let spec = margin(MarginMode::Cross, &[("0", 40)])?;
    let replay = simulate_leveraged(
        &bars(["91", "92", "90", "91"])?,
        &[],
        &[1; 4],
        config("10", "10")?,
        &spec,
    )?;
    let [liquidation] = replay.liquidations.as_slice() else {
        return Err(Error::InvalidInput);
    };
    assert!(liquidation.at_open);
    assert_eq!(liquidation.time_ms, 2 * HOUR);
    assert_eq_dec(&liquidation.trigger, CROSS_TRIGGER)?;
    assert_eq_dec(&liquidation.price, "91")?;
    assert_eq_dec(&liquidation.gap_loss, "2.301392405063291139240515")?;
    assert_eq_dec(&liquidation.shortfall, "0")?;
    assert_eq_dec(replay.equity.get(3).ok_or(Error::InvalidInput)?, "4.54555")?;

    assert!(matches!(
        simulate_leveraged(
            &bars(["85", "86", "84", "85"])?,
            &[],
            &[1; 4],
            config("10", "10")?,
            &spec,
        ),
        Err(Error::Insolvent)
    ));
    Ok(())
}

#[test]
fn isolated_margin_backs_only_the_position() -> Result<(), Error> {
    let spec = margin(MarginMode::Isolated, &[("0", 40)])?;
    let replay = simulate_leveraged(
        &bars(["100", "101", "90", "95"])?,
        &[],
        &[1; 4],
        config("10", "10")?,
        &spec,
    )?;
    let [liquidation] = replay.liquidations.as_slice() else {
        return Err(Error::InvalidInput);
    };
    assert_eq_dec(&liquidation.trigger, "91.139240506329113924050633")?;
    Ok(())
}

#[test]
fn tiered_maintenance_and_initial_margin() -> Result<(), Error> {
    let spec = margin(MarginMode::Cross, &[("0", 10), ("500", 5)])?;
    let replay = simulate_leveraged(
        &bars(["100", "120", "99", "110"])?,
        &[],
        &[-1; 4],
        config("4.9", "0")?,
        &spec,
    )?;
    let [liquidation] = replay.liquidations.as_slice() else {
        return Err(Error::InvalidInput);
    };
    assert_eq_dec(&liquidation.price, "114.100185528756957328385899")?;
    assert_eq_dec(
        replay.equity.last().ok_or(Error::InvalidInput)?,
        "28.11363636363636363636364",
    )?;

    let rejected = simulate_leveraged(
        &bars(["100", "101", "99", "100"])?,
        &[],
        &[1; 4],
        config("10", "0")?,
        &spec,
    )?;
    assert_eq!(rejected.margin_rejections, 1);
    assert!(rejected.fills.is_empty());
    Ok(())
}

#[test]
fn leverage_is_bounded_by_the_venue_maximum() -> Result<(), Error> {
    let spec = margin(MarginMode::Cross, &[("0", 40)])?;
    let calm = bars(["100", "101", "99", "100"])?;
    let error = simulate_leveraged(&calm, &[], &[1; 4], config("40.01", "0")?, &spec)
        .err()
        .ok_or(Error::InvalidInput)?;
    assert!(matches!(error, Error::Leverage { max: 40, .. }));
    assert_eq!(
        error.to_string(),
        "exposure 40.01 exceeds the venue maximum leverage 40"
    );
    let replay = simulate_leveraged(&calm, &[], &[1; 4], config("40", "0")?, &spec)?;
    assert_eq!(replay.fills.len(), 2);
    assert!(replay.liquidations.is_empty());
    assert!(matches!(
        simulate(&calm, &[], &[1; 4], config("1.01", "0")?),
        Err(Error::InvalidInput)
    ));
    Ok(())
}

#[test]
fn malformed_margin_tables_are_rejected() -> Result<(), Error> {
    let cases: [&[(&str, u32)]; 5] = [
        &[],
        &[("1", 40)],
        &[("0", 0)],
        &[("0", 40), ("0", 20)],
        &[("0", 20), ("100", 40)],
    ];
    for tiers in cases {
        assert!(matches!(
            margin(MarginMode::Cross, tiers),
            Err(Error::InvalidInput)
        ));
    }
    Ok(())
}

#[test]
fn liquidation_fee_outside_zero_to_ten_thousand_bps_is_rejected() -> Result<(), Error> {
    let tiers = [MarginTier {
        lower_bound: dec("0")?,
        max_leverage: 40,
    }];
    for fee in ["-1", "10000"] {
        assert!(matches!(
            MarginSpec::hyperliquid(MarginMode::Cross, &tiers, dec(fee)?),
            Err(Error::InvalidInput)
        ));
    }
    for fee in ["0", "9999"] {
        MarginSpec::hyperliquid(MarginMode::Cross, &tiers, dec(fee)?)?;
    }
    Ok(())
}

#[test]
fn max_leverage_is_the_first_tier_limit() -> Result<(), Error> {
    let spec = margin(MarginMode::Isolated, &[("0", 40), ("1000000", 20)])?;
    assert_eq!(spec.max_leverage(), 40);
    Ok(())
}

#[test]
fn one_x_replay_matches_the_previous_engine() -> Result<(), Error> {
    let spec = margin(MarginMode::Cross, &[("0", 40)])?;
    let bars = bars(["100", "103", "97", "101"])?;
    let funding = [Funding {
        time_ms: 2 * HOUR,
        rate: dec("0.0001")?,
    }];
    for signals in [[1; 4], [-1; 4]] {
        let old = simulate(&bars, &funding, &signals, config("1", "4.5")?)?;
        let new = simulate_leveraged(&bars, &funding, &signals, config("1", "4.5")?, &spec)?;
        assert_eq!(
            (old.engine_id, new.engine_id),
            (ENGINE_ID, LEVERAGED_ENGINE_ID)
        );
        assert_eq!(format!("{:?}", old.fills), format!("{:?}", new.fills));
        assert_eq!(format!("{:?}", old.equity), format!("{:?}", new.equity));
        assert_eq!(
            format!("{:?}", old.closed_pnl),
            format!("{:?}", new.closed_pnl)
        );
        assert!(old.funding_paid.compare(&new.funding_paid).is_eq());
        assert!(new.liquidations.is_empty());
    }
    Ok(())
}

fn impact(daily_volume: &str) -> Result<PaperModels, NumError> {
    Ok(PaperModels {
        volatility_target: None,
        impact: Some(ImpactModel::new(
            dec("1")?,
            dec("0.1")?,
            dec(daily_volume)?,
        )?),
        exit_limits: None,
    })
}

#[test]
fn ten_x_long_with_impact_liquidates_at_the_trigger_from_the_reduced_collateral()
-> Result<(), Error> {
    let spec = margin(MarginMode::Cross, &[("0", 40)])?;
    let replay = simulate_leveraged_with_models(
        &bars(["100", "101", "90", "95"])?,
        &[],
        &[1; 4],
        config("10", "10")?,
        impact("9990000")?,
        &spec,
    )?;
    assert_eq!(replay.engine_id, LEVERAGED_MODELED_ENGINE_ID);
    let [entry, exit] = replay.fills.as_slice() else {
        return Err(Error::InvalidInput);
    };
    assert!(exit.liquidation && exit.reduce_only);
    assert_eq_dec(&entry.quantity, "9.99")?;
    assert_eq_dec(&entry.impact_cost, "0.999")?;
    let trigger = "91.331635432901255686065813";
    assert_eq_dec(&exit.price, trigger)?;
    assert_eq_dec(&exit.fee, "4.562015189873417721518987")?;
    assert_eq_dec(&exit.impact_cost, "0.871961560342312237732556")?;
    let [liquidation] = replay.liquidations.as_slice() else {
        return Err(Error::InvalidInput);
    };
    assert_eq_dec(&liquidation.trigger, trigger)?;
    assert_eq_dec(&liquidation.shortfall, "0")?;
    let [closed] = replay.closed_pnl.as_slice() else {
        return Err(Error::InvalidInput);
    };
    assert_eq_dec(closed, "-94.028938775532185655454071")?;
    assert_eq_dec(
        replay.equity.last().ok_or(Error::InvalidInput)?,
        "5.971061224467814344545929",
    )?;
    Ok(())
}

#[test]
fn volatility_target_sizes_above_one_x_up_to_the_declared_exposure() -> Result<(), Error> {
    let spec = margin(MarginMode::Cross, &[("0", 40)])?;
    let models = PaperModels {
        volatility_target: Some(VolatilitySizing {
            target: VolatilityTarget::leveraged(dec("10")?, dec("20")?, dec("40")?, None)?,
            seed_variance: dec("0.0001")?,
            annual_excess_return: dec("14.016")?,
        }),
        impact: None,
        exit_limits: None,
    };
    let calm = bars(["100", "101", "99", "100"])?;
    let replay =
        simulate_leveraged_with_models(&calm, &[], &[1; 4], config("10", "10")?, models, &spec)?;
    assert_eq!(replay.engine_id, LEVERAGED_MODELED_ENGINE_ID);
    let entry = replay.fills.first().ok_or(Error::InvalidInput)?;
    assert_eq_dec(&entry.quantity, "3.99")?;
    assert!(replay.liquidations.is_empty());
    Ok(())
}

#[test]
fn modeled_leverage_above_the_venue_maximum_is_rejected() -> Result<(), Error> {
    let spec = margin(MarginMode::Cross, &[("0", 40)])?;
    let calm = bars(["100", "101", "99", "100"])?;
    let error = simulate_leveraged_with_models(
        &calm,
        &[],
        &[1; 4],
        config("40.01", "0")?,
        impact("9990000")?,
        &spec,
    )
    .err()
    .ok_or(Error::InvalidInput)?;
    assert_eq!(
        error.to_string(),
        "exposure 40.01 exceeds the venue maximum leverage 40"
    );
    let replay = simulate_leveraged_with_models(
        &calm,
        &[],
        &[1; 4],
        config("40", "0")?,
        impact("9990000000")?,
        &spec,
    )?;
    assert_eq!(replay.engine_id, LEVERAGED_MODELED_ENGINE_ID);
    Ok(())
}

#[test]
fn one_x_modeled_replay_matches_the_modeled_engine() -> Result<(), Error> {
    let bars = bars(["100", "103", "97", "101"])?;
    let funding = [Funding {
        time_ms: 2 * HOUR,
        rate: dec("0.0001")?,
    }];
    let models = || -> Result<PaperModels, NumError> {
        Ok(PaperModels {
            volatility_target: Some(VolatilitySizing {
                target: VolatilityTarget::new(dec("0.5")?, dec("1")?, None)?,
                seed_variance: dec("0.00001")?,
                annual_excess_return: dec("0.5")?,
            }),
            impact: impact("100000")?.impact,
            exit_limits: None,
        })
    };
    for mode in [MarginMode::Cross, MarginMode::Isolated] {
        let spec = margin(mode, &[("0", 40)])?;
        for signals in [[1; 4], [-1; 4]] {
            let old =
                simulate_with_models(&bars, &funding, &signals, config("1", "4.5")?, models()?)?;
            let new = simulate_leveraged_with_models(
                &bars,
                &funding,
                &signals,
                config("1", "4.5")?,
                models()?,
                &spec,
            )?;
            assert_eq!(
                (old.engine_id, new.engine_id),
                (MODELED_ENGINE_ID, LEVERAGED_MODELED_ENGINE_ID)
            );
            assert!(!old.fills.is_empty());
            assert_eq!(format!("{:?}", old.fills), format!("{:?}", new.fills));
            assert_eq!(format!("{:?}", old.equity), format!("{:?}", new.equity));
            assert_eq!(
                format!("{:?}", old.closed_pnl),
                format!("{:?}", new.closed_pnl)
            );
            assert!(old.funding_paid.compare(&new.funding_paid).is_eq());
            assert!(new.liquidations.is_empty());
        }
    }
    Ok(())
}

#[test]
fn margin_with_exit_limits_is_rejected() -> Result<(), Error> {
    let spec = margin(MarginMode::Cross, &[("0", 40)])?;
    let models = PaperModels {
        exit_limits: Some(ExitLimits {
            stop_loss_pct: Some(dec("2")?),
            take_profit_pct: None,
        }),
        ..impact("9990000")?
    };
    let result = simulate_leveraged_with_models(
        &bars(["100", "101", "99", "100"])?,
        &[],
        &[1; 4],
        config("1", "0")?,
        models,
        &spec,
    );
    assert!(matches!(result, Err(Error::InvalidInput)));
    Ok(())
}
