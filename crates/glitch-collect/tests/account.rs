#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use glitch_collect::account::{AccountReader, PublicInfo, ReadError};
use glitch_num::Dec;
use glitch_risk::account::{Binding, ClockEvidence, ClockSample, DailyBaseline, Network, Venue};
use glitch_risk::leverage::{
    AcceptedLeverage, InstrumentMargin, LeverageError, LeverageGate, LeverageLimits,
    LeverageSetting, LiquidationCheck, MarginMode, reconcile_liquidation,
};
use serde_json::{Value, json};
use std::collections::VecDeque;

const ADDRESS: &str = "0x00000000000000000000000000000000000000ab";
const TIME: i64 = 86_400_000;

fn state(equity: &str, notional: &str) -> Value {
    let summary = json!({"accountValue":equity,"totalMarginUsed":"0","totalNtlPos":notional,"totalRawUsd":equity});
    json!({"assetPositions":[],"crossMaintenanceMarginUsed":"0","crossMarginSummary":summary,
           "marginSummary":summary,"time":TIME,"withdrawable":"90"})
}

fn order() -> Value {
    json!({"coin":"BTC","isPositionTpsl":false,"isTrigger":false,"limitPx":"30","oid":7,
        "orderType":"Limit","origSz":"4","reduceOnly":false,"side":"B","sz":"2",
        "timestamp":TIME,"triggerCondition":"N/A","triggerPx":"0"})
}

struct Replay(VecDeque<(Value, Value)>);

impl PublicInfo for Replay {
    fn post(&mut self, network: Network, payload: &Value) -> Result<Value, ReadError> {
        assert_eq!(network, Network::Mainnet);
        let (expected, response) = self.0.pop_front().unwrap();
        assert_eq!(payload, &expected);
        Ok(response)
    }
}

fn replay(first: Value, last: Value, orders: Value, repeated: Value) -> Replay {
    let mode = json!({"type":"userAbstraction","user":ADDRESS});
    let account = json!({"type":"clearinghouseState","user":ADDRESS,"dex":""});
    let open = json!({"type":"frontendOpenOrders","user":ADDRESS,"dex":""});
    Replay(VecDeque::from([
        (mode.clone(), json!("default")),
        (account.clone(), first),
        (open.clone(), orders),
        (json!({"type":"allMids","dex":""}), json!({"BTC":"31"})),
        (open, repeated),
        (account, last),
        (mode, json!("default")),
    ]))
}

fn binding() -> Binding {
    Binding::new(Network::Mainnet, ADDRESS).unwrap()
}

fn clock(wall_offset: i64, mono: u64) -> ClockSample {
    ClockSample {
        unix_micros: TIME * 1000 + wall_offset,
        monotonic_micros: mono,
    }
}

#[test]
fn transcript_attests_equity_and_keeps_exchange_id_out_of_reconciliation() {
    let orders = json!([order()]);
    let mut transport = replay(state("100", "0"), state("105", "0"), orders.clone(), orders);
    let mut clocks = VecDeque::from([clock(0, 0), clock(0, 0)]);
    let snapshot = AccountReader::new(&mut transport, || clocks.pop_front().unwrap())
        .snapshot(binding(), Venue::Default, |stamp| {
            Ok(DailyBaseline {
                binding: binding(),
                venue: Venue::Default,
                utc_day: 1,
                transfers_through_ms: stamp,
                opening_equity: Dec::parse("90").unwrap(),
                net_transfers: Dec::parse("12").unwrap(),
            })
        })
        .unwrap();
    assert!(transport.0.is_empty());
    assert_eq!(snapshot.daily_pnl.unwrap().to_canonical_string(), "3");
    assert_eq!(snapshot.equity.to_canonical_string(), "105");
    assert_eq!(snapshot.withdrawable.to_canonical_string(), "90");
    assert_eq!(snapshot.marks["BTC"].to_canonical_string(), "31");
    assert_eq!(
        snapshot.orders[0].identity.exposure_id(),
        "0x00000000000000000000000000000007"
    );
    assert_eq!(snapshot.orders[0].identity.client_id(), None);
}

#[test]
fn rejects_incomplete_position_list_and_changed_orders() {
    for (first, later_orders, reason) in [
        (
            state("100", "1"),
            json!([]),
            "Account position total does not match the complete position list",
        ),
        (
            state("100", "0"),
            json!([order()]),
            "Account exposure changed during snapshot; retry read-only acquisition",
        ),
    ] {
        let mut transport = replay(first, state("100", "0"), json!([]), later_orders);
        let error = AccountReader::new(&mut transport, || clock(0, 0))
            .native_equity(binding())
            .unwrap_err();
        assert_eq!(error.to_string(), reason);
    }
}

#[test]
fn clock_limits_are_inclusive_at_integer_microsecond_boundaries() {
    let evidence = ClockEvidence {
        exchange_ms: TIME,
        received: clock(2_000_000, 10),
    };
    assert!(evidence.check(clock(7_500_000, 5_000_010), 5).is_ok());
    assert!(evidence.check(clock(7_500_001, 5_000_010), 5).is_err());
    assert!(evidence.check(clock(7_500_000, 5_000_011), 5).is_err());
    let skewed = ClockEvidence {
        received: clock(2_000_001, 10),
        ..evidence
    };
    assert!(skewed.check(skewed.received, 5).is_err());
}

#[test]
fn rejects_stale_transfer_attestation_and_unsupported_order() {
    let attestation = DailyBaseline {
        binding: binding(),
        venue: Venue::Default,
        utc_day: 1,
        transfers_through_ms: TIME - 1,
        opening_equity: Dec::parse("90").unwrap(),
        net_transfers: Dec::parse("-12").unwrap(),
    };
    assert_eq!(
        attestation
            .pnl(Dec::parse("105").unwrap(), TIME, &binding(), Venue::Default)
            .unwrap_err()
            .to_string(),
        "Net transfers must cover exactly the exchange snapshot timestamp",
    );

    let mut conditional = order();
    conditional["isTrigger"] = json!(true);
    let mut transport = replay(
        state("100", "0"),
        state("100", "0"),
        json!([conditional]),
        json!([]),
    );
    assert_eq!(
        AccountReader::new(&mut transport, || clock(0, 0))
            .native_equity(binding())
            .unwrap_err()
            .to_string(),
        "Unsupported conditional or non-limit open order",
    );
}

#[test]
fn values_a_short_at_the_higher_of_position_mark_and_midpoint() {
    let mut account = state("100", "100");
    account["assetPositions"] = json!([{
        "type":"oneWay", "position":{
            "coin":"BTC", "szi":"-3", "positionValue":"100", "entryPx":"30",
            "liquidationPx":null, "marginUsed":"10", "returnOnEquity":"0",
            "unrealizedPnl":"0", "cumFunding":{"allTime":"0","sinceChange":"0","sinceOpen":"0"},
            "leverage":{"type":"cross","value":10}, "maxLeverage":20
        }
    }]);
    let mut transport = replay(account.clone(), account, json!([]), json!([]));
    let snapshot = AccountReader::new(&mut transport, || clock(0, 0))
        .snapshot(binding(), Venue::Default, |stamp| {
            Ok(DailyBaseline {
                binding: binding(),
                venue: Venue::Default,
                utc_day: 1,
                transfers_through_ms: stamp,
                opening_equity: Dec::parse("90").unwrap(),
                net_transfers: Dec::parse("-12").unwrap(),
            })
        })
        .unwrap();
    assert_eq!(snapshot.daily_pnl.unwrap().to_canonical_string(), "22");
    assert_eq!(snapshot.positions["BTC"].to_canonical_string(), "-3");
    assert_eq!(
        snapshot.marks["BTC"].to_canonical_string(),
        "33.33333333333333333333333333"
    );
    let margin = &snapshot.margins["BTC"];
    assert_eq!(
        margin.setting,
        LeverageSetting {
            mode: MarginMode::Cross,
            leverage: 10
        }
    );
    assert_eq!(margin.max_leverage, 20);
    assert!(margin.liquidation_price.is_none());
}

fn isolated_long(leverage: u64) -> Value {
    let mut account = state("100", "100");
    account["assetPositions"] = json!([{
        "type":"oneWay", "position":{
            "coin":"ETH", "szi":"2", "positionValue":"100", "entryPx":"50",
            "liquidationPx":"45.5", "marginUsed":"5", "returnOnEquity":"0",
            "unrealizedPnl":"0", "cumFunding":{"allTime":"0","sinceChange":"0","sinceOpen":"0"},
            "leverage":{"type":"isolated","value":leverage,"rawUsd":"-95"}, "maxLeverage":25
        }
    }]);
    account
}

fn replay_eth(first: Value, last: Value) -> Replay {
    let mut transport = replay(first, last, json!([]), json!([]));
    transport.0[3].1 = json!({"ETH":"50"});
    transport
}

#[test]
fn snapshot_carries_isolated_leverage_and_liquidation_price() {
    let mut transport = replay_eth(isolated_long(20), isolated_long(20));
    let snapshot = AccountReader::new(&mut transport, || clock(0, 0))
        .snapshot_without_baseline(binding(), Venue::Default)
        .unwrap();
    let margin = &snapshot.margins["ETH"];
    assert_eq!(
        margin.setting,
        LeverageSetting {
            mode: MarginMode::Isolated,
            leverage: 20
        }
    );
    assert_eq!(margin.max_leverage, 25);
    assert_eq!(
        margin.liquidation_price.unwrap().to_canonical_string(),
        "45.5"
    );
}

fn cross_short(liquidation: &str) -> Value {
    let mut account = state("100", "100");
    account["crossMaintenanceMarginUsed"] = json!("2.5");
    account["crossMarginSummary"]["accountValue"] = json!("80");
    account["assetPositions"] = json!([{
        "type":"oneWay", "position":{
            "coin":"BTC", "szi":"-3", "positionValue":"100", "entryPx":"30",
            "liquidationPx":liquidation, "marginUsed":"10", "returnOnEquity":"0",
            "unrealizedPnl":"0", "cumFunding":{"allTime":"0","sinceChange":"0","sinceOpen":"0"},
            "leverage":{"type":"cross","value":10}, "maxLeverage":20
        }
    }]);
    account
}

#[test]
fn decoded_cross_position_reconciles_with_the_venue_liquidation_price() {
    // keep: Mark 100 / 3; liquidation = mark + (80 - 2.5) / 3 / 1.025 = 58.5366.
    for (liquidation, within) in [("58.537", true), ("60", false)] {
        let account = cross_short(liquidation);
        let mut transport = replay(account.clone(), account, json!([]), json!([]));
        let snapshot = AccountReader::new(&mut transport, || clock(0, 0))
            .snapshot_without_baseline(binding(), Venue::Default)
            .unwrap();
        assert_eq!(snapshot.cross.account_value.to_canonical_string(), "80");
        assert_eq!(snapshot.cross.maintenance_used.to_canonical_string(), "2.5");
        assert_eq!(
            snapshot.margins["BTC"].position_value.to_canonical_string(),
            "100"
        );
        let checks = reconcile_liquidation(&snapshot, &Dec::parse("0.0001").unwrap()).unwrap();
        assert_eq!(
            checks["BTC"] == LiquidationCheck::Within,
            within,
            "{checks:?}"
        );
    }
}

#[test]
fn leverage_change_during_acquisition_rejects_the_snapshot() {
    let mut transport = replay_eth(isolated_long(20), isolated_long(10));
    assert_eq!(
        AccountReader::new(&mut transport, || clock(0, 0))
            .snapshot_without_baseline(binding(), Venue::Default)
            .unwrap_err()
            .to_string(),
        "Account exposure changed during snapshot; retry read-only acquisition",
    );
}

#[test]
fn leverage_beyond_u32_is_malformed() {
    let mut transport = replay_eth(isolated_long(1 << 32), isolated_long(1 << 32));
    assert_eq!(
        AccountReader::new(&mut transport, || clock(0, 0))
            .snapshot_without_baseline(binding(), Venue::Default)
            .unwrap_err()
            .to_string(),
        "Malformed leverage",
    );
}

#[test]
fn rejects_real_client_id_replacing_a_synthetic_exposure_id() {
    let original = order();
    let mut replacement = original.clone();
    replacement["cloid"] = json!("0x00000000000000000000000000000007");
    let mut transport = replay(
        state("100", "0"),
        state("100", "0"),
        json!([original]),
        json!([replacement]),
    );
    assert_eq!(
        AccountReader::new(&mut transport, || clock(0, 0))
            .native_equity(binding())
            .unwrap_err()
            .to_string(),
        "Account exposure changed during snapshot; retry read-only acquisition",
    );
}

#[test]
fn acquisition_checks_duration_at_the_boundary() {
    for elapsed in [5_000_000, 5_000_001] {
        let mut last = state("100", "0");
        last["time"] = json!(TIME + 5_000);
        let mut transport = replay(state("100", "0"), last, json!([]), json!([]));
        let mut clocks = VecDeque::from([clock(0, 0), clock(5_000_000, elapsed)]);
        let result = AccountReader::new(&mut transport, || clocks.pop_front().unwrap())
            .native_equity(binding());
        if elapsed == 5_000_000 {
            assert!(result.is_ok());
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                "Account request exceeded 5 seconds or local clock jumped"
            );
        }
    }
}

#[test]
fn unsupported_abstraction_stops_before_requesting_exposure() {
    let request = json!({"type":"userAbstraction","user":ADDRESS});
    for mode in ["unifiedAccount", "portfolioMargin", "dexAbstraction"] {
        let mut transport = Replay(VecDeque::from([(request.clone(), json!(mode))]));
        let result = AccountReader::new(&mut transport, || clock(0, 0)).native_equity(binding());
        assert_eq!(
            result.unwrap_err().to_string(),
            "Only segregated accounts are supported; abstraction must be disabled/default"
        );
        assert!(transport.0.is_empty());
    }
}

fn active(coin: &str, leverage: Value) -> Value {
    json!({"user":ADDRESS,"coin":coin,"leverage":leverage,"markPx":"50",
           "maxTradeSzs":["10","10"],"availableToTrade":["500","500"]})
}

fn replay_leverage(first: Value, response: Value, last: Value, coin: &str, dex: &str) -> Replay {
    let account = json!({"type":"clearinghouseState","user":ADDRESS,"dex":dex});
    Replay(VecDeque::from([
        (account.clone(), first),
        (
            json!({"type":"activeAssetData","user":ADDRESS,"coin":coin}),
            response,
        ),
        (account, last),
    ]))
}

fn read_leverage(
    transport: &mut Replay,
    venue: Venue,
    coin: &str,
) -> Result<LeverageSetting, String> {
    AccountReader::new(transport, || clock(0, 0))
        .user_leverage(&binding(), venue, coin)
        .map(|reading| reading.setting)
        .map_err(|error| error.to_string())
}

fn cross(leverage: u32) -> LeverageSetting {
    LeverageSetting {
        mode: MarginMode::Cross,
        leverage,
    }
}

#[test]
fn user_leverage_verifies_a_flat_instrument_for_entry() {
    let mut later = state("100", "0");
    later["time"] = json!(TIME + 3);
    let mut transport = replay_leverage(
        state("100", "0"),
        active("ETH", json!({"type":"cross","value":20})),
        later,
        "ETH",
        "",
    );
    let reading = AccountReader::new(&mut transport, || clock(0, 0))
        .user_leverage(&binding(), Venue::Default, "ETH")
        .unwrap();
    assert!(transport.0.is_empty());
    assert_eq!(reading.instrument, "ETH");
    assert_eq!(reading.setting, cross(20));
    // keep: The earlier bracket is the latest time the per-coin read is known to follow.
    assert_eq!(reading.clock.exchange_ms, TIME);

    let margin = InstrumentMargin::new("ETH", 25, Dec::parse("0.01").unwrap()).unwrap();
    let limits = LeverageLimits::new(None, Dec::parse("1").unwrap(), Dec::parse("0").unwrap());
    let target: AcceptedLeverage = limits.unwrap().accept_target(cross(20), &margin).unwrap();
    let mut gate = LeverageGate::default();
    let requested_ms = u64::try_from(TIME - 1).unwrap();
    gate.request(target, requested_ms).unwrap();
    assert_eq!(
        gate.admit_entry("ETH"),
        Err(LeverageError::Unverified("ETH".into()))
    );
    gate.observe_reading(&reading).unwrap();
    assert_eq!(gate.admit_entry("ETH"), Ok(cross(20)));
}

#[test]
fn user_leverage_reads_a_prefixed_isolated_coin() {
    let flat = state("100", "0");
    let mut transport = replay_leverage(
        flat.clone(),
        active(
            "xyz:TSLA",
            json!({"type":"isolated","value":10,"rawUsd":"0.0"}),
        ),
        flat,
        "xyz:TSLA",
        "xyz",
    );
    assert_eq!(
        read_leverage(&mut transport, Venue::Xyz, "xyz:TSLA"),
        Ok(LeverageSetting {
            mode: MarginMode::Isolated,
            leverage: 10
        })
    );
}

#[test]
fn user_leverage_rejects_another_account_coin_or_unknown_field() {
    let other_user = {
        let mut row = active("ETH", json!({"type":"cross","value":20}));
        row["user"] = json!("0x00000000000000000000000000000000000000cd");
        row
    };
    let mut extra = active("ETH", json!({"type":"cross","value":20}));
    extra["spare"] = json!(1);
    let mut one_sided = active("ETH", json!({"type":"cross","value":20}));
    one_sided["maxTradeSzs"] = json!(["10"]);
    let with = |field: &str, value: Value| {
        let mut row = active("ETH", json!({"type":"cross","value":20}));
        row[field] = value;
        row
    };
    let cases = [
        (
            other_user,
            "User leverage response names another account or coin",
        ),
        (
            active("BTC", json!({"type":"cross","value":20})),
            "User leverage response names another account or coin",
        ),
        (
            extra,
            "Malformed account fields; required: availableToTrade coin leverage markPx maxTradeSzs user; optional: ",
        ),
        (one_sided, "maxTradeSzs must hold a buy and a sell amount"),
        (with("markPx", json!("abc")), "markPx must be finite"),
        (
            with("markPx", json!("0")),
            "markPx must be finite, bounded and positive where required",
        ),
        (
            with("availableToTrade", json!(["500", "-1"])),
            "availableToTrade must be nonnegative",
        ),
        (
            with("maxTradeSzs", json!(["-0.1", "10"])),
            "maxTradeSzs must be nonnegative",
        ),
        (
            active("ETH", json!({"type":"cross","value":0})),
            "Malformed leverage",
        ),
    ];
    for (response, message) in cases {
        let flat = state("100", "0");
        let mut transport = replay_leverage(flat.clone(), response, flat, "ETH", "");
        assert_eq!(
            read_leverage(&mut transport, Venue::Default, "ETH"),
            Err(message.to_owned())
        );
    }
}

#[test]
fn user_leverage_rejects_a_disagreeing_position_row() {
    let mut transport = replay_leverage(
        isolated_long(20),
        active("ETH", json!({"type":"isolated","value":10,"rawUsd":"-95"})),
        isolated_long(20),
        "ETH",
        "",
    );
    assert_eq!(
        read_leverage(&mut transport, Venue::Default, "ETH"),
        Err("Position leverage disagrees with user leverage".to_owned())
    );
}

#[test]
fn user_leverage_rejects_a_disagreeing_prefixed_position_row() {
    let mut position = isolated_long(20);
    position["assetPositions"][0]["position"]["coin"] = json!("xyz:TSLA");
    let mut transport = replay_leverage(
        position.clone(),
        active(
            "xyz:TSLA",
            json!({"type":"isolated","value":10,"rawUsd":"-95"}),
        ),
        position,
        "xyz:TSLA",
        "xyz",
    );
    assert_eq!(
        read_leverage(&mut transport, Venue::Xyz, "xyz:TSLA"),
        Err("Position leverage disagrees with user leverage".to_owned())
    );
}

#[test]
fn user_leverage_rejects_exchange_time_skewed_from_either_local_sample() {
    // keep: Each case passes one clock check and fails the other, so each guard is pinned alone.
    let cases = [
        (
            [clock(-2_000_001, 0), clock(998_999, 2_999_000)],
            "Initial exchange timestamp stale or reversed",
        ),
        (
            [clock(0, 0), clock(2_000_001, 2_000_001)],
            "Exchange clock differs by more than 2 seconds",
        ),
    ];
    for (samples, message) in cases {
        let flat = state("100", "0");
        let mut transport = replay_leverage(
            flat.clone(),
            active("ETH", json!({"type":"cross","value":20})),
            flat,
            "ETH",
            "",
        );
        let mut clocks = VecDeque::from(samples);
        let result = AccountReader::new(&mut transport, || clocks.pop_front().unwrap())
            .user_leverage(&binding(), Venue::Default, "ETH");
        assert_eq!(result.unwrap_err().to_string(), message);
    }
}

#[test]
fn user_leverage_rejects_reversed_bracket_and_slow_reads() {
    let mut earlier = state("100", "0");
    earlier["time"] = json!(TIME - 1);
    let mut transport = replay_leverage(
        state("100", "0"),
        active("ETH", json!({"type":"cross","value":20})),
        earlier,
        "ETH",
        "",
    );
    assert_eq!(
        read_leverage(&mut transport, Venue::Default, "ETH"),
        Err("Initial exchange timestamp stale or reversed".to_owned())
    );

    let flat = state("100", "0");
    let mut transport = replay_leverage(
        flat.clone(),
        active("ETH", json!({"type":"cross","value":20})),
        flat,
        "ETH",
        "",
    );
    let mut clocks = VecDeque::from([clock(0, 0), clock(5_000_001, 5_000_001)]);
    let result = AccountReader::new(&mut transport, || clocks.pop_front().unwrap()).user_leverage(
        &binding(),
        Venue::Default,
        "ETH",
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "Leverage request exceeded 5 seconds or local clock jumped"
    );
}

#[test]
fn user_leverage_rejects_an_invalid_coin_before_any_request() {
    for (venue, coin) in [
        (Venue::Default, "ETH/USD"),
        (Venue::Xyz, "TSLA"),
        (Venue::Default, ""),
    ] {
        let mut transport = Replay(VecDeque::new());
        assert!(read_leverage(&mut transport, venue, coin).is_err());
    }
}
