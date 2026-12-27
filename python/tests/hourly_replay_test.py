import json
from dataclasses import dataclass
from decimal import Decimal, localcontext
from functools import partial
from typing import Any

import pytest
from glitch.engine import replay_hourly
from glitch.techniques import TECHNIQUES, Batch

HOUR = 3_600_000


@dataclass(frozen=True)
class Candle:
    end_ms: int
    high: Decimal
    low: Decimal
    close: Decimal


@dataclass(frozen=True)
class Funding:
    time_ms: int
    rate: Decimal


@pytest.mark.parametrize(
    ("technique", "close", "rate", "direction"),
    [
        ("breakout_24_12", "102", "0.01", 1),
        ("funding_carry_24", "100", "-0.01", 1),
    ],
)
def test_registered_technique_replays_at_next_open(technique: str, close: str, rate: str, direction: int) -> None:
    candles = [
        Candle(
            (i + 1) * HOUR, Decimal("102" if i == 24 else "101"), Decimal("99"), Decimal(close if i == 24 else "100")
        )
        for i in range(28)
    ]
    funding = [Funding(i * HOUR, Decimal(rate)) for i in range(28)]
    signals = list(TECHNIQUES[technique](Batch(candles, funding), None))
    bars = [(c.end_ms - HOUR, "100", str(c.high), str(c.low), str(c.close)) for c in candles]
    events = [(event.time_ms, str(event.rate)) for event in funding]
    replay = partial(
        replay_hourly,
        bars,
        events,
        signals,
        initial_cash="100",
        exposure="0.25",
        min_notional="10",
        size_decimals=2,
        fee_bps="10",
        slippage_bps="0",
    )
    result = json.loads(replay(credit_funding=True))
    assert result["engine_id"] == "hourly-paper-v1"
    assert result["live_eligible"] is False
    entry_hour = 25 if technique == "breakout_24_12" else 24
    assert [(f["time_ms"], f["direction"], f["reduce_only"]) for f in result["fills"]] == [
        (entry_hour * HOUR, direction, False),
        (27 * HOUR, -direction, True),
    ]
    assert [Decimal(f["quantity"]) for f in result["fills"]] == [Decimal("0.24")] * 2
    assert [Decimal(f["fee"]) for f in result["fills"]] == [Decimal("0.024")] * 2
    funding_paid = Decimal(rate) * Decimal(24) * (27 - entry_hour)
    assert Decimal(result["funding_paid"]) == funding_paid
    assert Decimal(result["equity"][-1]) == Decimal("99.952") - funding_paid

    stress = json.loads(replay(credit_funding=False))
    assert Decimal(stress["funding_paid"]) == max(Decimal(0), funding_paid)


def test_native_replay_rejects_bad_inputs() -> None:
    bars = [(0, "100", "101", "99", "100"), (HOUR, "100", "101", "99", "100")]

    def replay(signals: list[int], initial_cash: str) -> str:
        return replay_hourly(
            bars,
            [],
            signals,
            initial_cash=initial_cash,
            exposure="0.25",
            min_notional="10",
            size_decimals=2,
            fee_bps="10",
            slippage_bps="0",
            credit_funding=True,
        )

    with pytest.raises(ValueError, match="invalid hourly replay inputs"):
        replay([0, 2], "100")
    with pytest.raises(ValueError, match="invalid decimal"):
        replay([0, 0], "NaN")


@pytest.mark.parametrize(
    ("section", "field", "value", "message"),
    [
        ("volatility_target", "seed_variance", "0", r"^invalid hourly replay inputs$"),
        ("volatility_target", "lambda", "1", r"^InvalidFinancialValue$"),
        ("impact", "daily_volume", "0", r"^InvalidFinancialValue$"),
        ("impact", "extra", "1", r"^invalid paper models: unknown field `extra`"),
    ],
)
def test_hourly_models_reject_invalid_declarations(section: str, field: str, value: str, message: str) -> None:
    models = paper_models()
    models[section][field] = value
    with pytest.raises(ValueError, match=message):
        modeled_replay(models)


@pytest.mark.parametrize(
    ("limits", "message"),
    [
        ({}, r"^exit limits declare neither stop_loss_pct nor take_profit_pct$"),
        ({"stop_loss_pct": "0"}, r"^exit limit stop_loss_pct must be in \(0, 100\]$"),
        ({"take_profit_pct": "100.01"}, r"^exit limit take_profit_pct must be in \(0, 100\]$"),
        ({"stop_loss_pct": "x"}, r"^invalid decimal: InvalidSyntax$"),
        ({"trailing_pct": "1"}, r"^invalid paper models: unknown field `trailing_pct`"),
    ],
)
def test_hourly_exit_limits_reject_invalid_declarations(limits: dict[str, str], message: str) -> None:
    with pytest.raises(ValueError, match=message):
        modeled_replay({"exit_limits": limits})


def test_hourly_exit_limits_fill_inside_the_bar_under_a_new_engine_id() -> None:
    result = json.loads(modeled_replay({**paper_models(), "exit_limits": {"take_profit_pct": "5"}}))
    assert result["engine_id"] == "hourly-paper-v4"
    exits = [(fill["time_ms"], Decimal(fill["price"]), fill["exit"]) for fill in result["fills"] if fill["exit"]]
    assert exits == [(HOUR, Decimal(105), "take_profit")]
    assert "impact_cost" in result["fills"][0]
    assert result["stop_and_target_bars"] == result["statistics"]["stop_and_target_bars"] == 0


def paper_models() -> dict[str, dict[str, str]]:
    return {
        "volatility_target": {"target": "0.01", "seed_variance": "0.000001", "annual_excess_return": "0.1"},
        "impact": {"coefficient": "1", "daily_volatility": "0.1", "daily_volume": "10"},
    }


def modeled_replay(models: dict[str, dict[str, str]], entry_bar_close: str = "100") -> str:
    bars = [(i * HOUR, "100", "110", "99", entry_bar_close if i == 1 else "100") for i in range(5)]
    return replay_hourly(
        bars,
        [],
        [1, -1, -1, -1, 0],
        initial_cash="100",
        exposure="0.25",
        min_notional="1",
        size_decimals=2,
        fee_bps="0",
        slippage_bps="0",
        credit_funding=True,
        statistics=True,
        paper_models_json=json.dumps(models),
    )


def test_hourly_models_charge_entry_reversal_and_terminal_fills() -> None:
    result = json.loads(modeled_replay(paper_models()))
    assert result["engine_id"] == "hourly-paper-v2"
    assert [(fill["direction"], fill["reduce_only"]) for fill in result["fills"]] == [
        (1, False),
        (-1, True),
        (-1, False),
        (1, True),
    ]
    assert [Decimal(fill["quantity"]) for fill in result["fills"]] == [Decimal("0.1")] * 4
    assert [Decimal(fill["impact_cost"]) for fill in result["fills"]] == [Decimal(1)] * 4
    assert Decimal(result["equity"][-1]) == Decimal(96)
    assert list(map(Decimal, result["statistics"]["closed_pnl"])) == [Decimal(-2)] * 2


def test_hourly_sizing_uses_only_completed_closes() -> None:
    baseline = json.loads(modeled_replay(paper_models()))
    volatile = json.loads(modeled_replay(paper_models(), "110"))
    assert volatile["fills"][0] == baseline["fills"][0]
    assert len(volatile["fills"]) == 2
    assert volatile["skipped_entries"] == 1


def margin(mode: str = "cross", max_leverage: int = 40) -> dict[str, object]:
    return {"mode": mode, "tiers": [{"lower_bound": "0", "max_leverage": max_leverage}], "liquidation_fee_bps": "50"}


def leveraged_replay(
    exposure: str, shock: tuple[str, str, str, str], margin_json: str | None, fee_bps: str = "10"
) -> dict[str, Any]:
    calm = ("100", "101", "99", "100")
    bars = [(i * HOUR, *(shock if i == 2 else calm)) for i in range(4)]
    result: dict[str, Any] = json.loads(
        replay_hourly(
            bars,
            [],
            [1, 1, 1, 1],
            initial_cash="100",
            exposure=exposure,
            min_notional="10",
            size_decimals=2,
            fee_bps=fee_bps,
            slippage_bps="0",
            credit_funding=True,
            statistics=True,
            margin_json=margin_json,
        )
    )
    return result


def test_ten_x_long_is_liquidated_at_the_trigger_with_the_fee() -> None:
    result = leveraged_replay("10", ("100", "101", "90", "95"), json.dumps(margin()))
    assert result["engine_id"] == "hourly-paper-v3"
    assert result["live_eligible"] is False
    trigger = Decimal("91.230369610116445559483535")
    fills = result["fills"]
    assert [(f["time_ms"], f["direction"], f["reduce_only"], f["liquidation"]) for f in fills] == [
        (HOUR, 1, False, False),
        (2 * HOUR, -1, True, True),
    ]
    assert Decimal(fills[0]["quantity"]) == Decimal("9.99")
    assert Decimal(fills[1]["price"]) == trigger
    liquidation_fee = Decimal("9.99") * trigger * Decimal("0.005")
    assert Decimal(fills[1]["fee"]) == liquidation_fee.quantize(Decimal("1e-24"))
    ending = Decimal(100) - Decimal("0.999") + Decimal("9.99") * (trigger - 100) - liquidation_fee
    assert Decimal(result["equity"][-1]) == ending.quantize(Decimal("1e-24"))
    [liquidation] = result["liquidations"]
    assert (liquidation["time_ms"], liquidation["at_open"]) == (2 * HOUR, False)
    assert [Decimal(liquidation[key]) for key in ("trigger", "price", "gap_loss", "shortfall")] == [
        trigger,
        trigger,
        Decimal(0),
        Decimal(0),
    ]
    assert result["margin_rejections"] == 0
    assert result["statistics"]["trades"] == 1


def test_bar_opening_beyond_the_trigger_closes_at_the_open() -> None:
    result = leveraged_replay("10", ("91", "92", "90", "91"), json.dumps(margin()))
    [liquidation] = result["liquidations"]
    assert liquidation["at_open"] is True
    assert Decimal(liquidation["price"]) == Decimal(91)
    assert Decimal(liquidation["gap_loss"]) > 0
    assert Decimal(result["equity"][-1]) == Decimal("4.54555")
    with pytest.raises(ValueError, match="insolvent paper account"):
        leveraged_replay("10", ("85", "86", "84", "85"), json.dumps(margin()))


def test_leverage_above_the_venue_maximum_is_rejected_and_the_maximum_accepted() -> None:
    calm = ("100", "101", "99", "100")
    with pytest.raises(ValueError, match="exposure 40.01 exceeds the venue maximum leverage 40"):
        leveraged_replay("40.01", calm, json.dumps(margin()), fee_bps="0")
    accepted = leveraged_replay("40", calm, json.dumps(margin()), fee_bps="0")
    assert accepted["engine_id"] == "hourly-paper-v3"
    assert accepted["liquidations"] == []
    with pytest.raises(ValueError, match="invalid hourly replay inputs"):
        leveraged_replay("2", calm, None)


@pytest.mark.parametrize("mode", ["cross", "isolated"])
def test_one_x_leveraged_replay_matches_the_unleveraged_ledger(mode: str) -> None:
    shock = ("100", "103", "97", "101")
    baseline = leveraged_replay("1", shock, None)
    leveraged = leveraged_replay("1", shock, json.dumps(margin(mode)))
    assert baseline["engine_id"] == "hourly-paper-v1"
    assert leveraged.pop("engine_id") == "hourly-paper-v3"
    assert leveraged.pop("liquidations") == []
    assert leveraged.pop("margin_rejections") == 0
    for fill in leveraged["fills"]:
        assert fill.pop("liquidation") is False
    baseline.pop("engine_id")
    assert leveraged == baseline


@pytest.mark.parametrize(
    "declaration",
    [
        {**margin(), "extra": 1},
        {**margin(), "mode": "portfolio"},
        {**margin(), "tiers": []},
        {**margin(), "tiers": [{"lower_bound": "0", "max_leverage": 0}]},
        {**margin(), "tiers": [{"lower_bound": "0", "max_leverage": 10, "rate": "0.05"}]},
        {**margin(), "liquidation_fee_bps": "-1"},
        {"mode": "cross", "tiers": [{"lower_bound": "0", "max_leverage": 10}]},
    ],
)
def test_margin_declarations_reject_malformed_input(declaration: dict[str, object]) -> None:
    with pytest.raises(ValueError, match="invalid margin declaration"):
        leveraged_replay("1", ("100", "101", "99", "100"), json.dumps(declaration))


@pytest.mark.parametrize(
    ("declaration", "field"),
    [
        ({**margin(), "liquidation_fee_bps": "NaN"}, "liquidation_fee_bps"),
        ({**margin(), "tiers": [{"lower_bound": "x", "max_leverage": 10}]}, r"tiers\[0\]\.lower_bound"),
    ],
)
def test_bad_margin_decimals_name_the_field(declaration: dict[str, object], field: str) -> None:
    with pytest.raises(ValueError, match=rf"^invalid margin declaration: {field}: "):
        leveraged_replay("1", ("100", "101", "99", "100"), json.dumps(declaration))


def combined_replay(exposure: str, models: dict[str, Any], margin_json: str | None) -> dict[str, Any]:
    bars = [(i * HOUR, *(("100", "101", "90", "95") if i == 2 else ("100", "101", "99", "100"))) for i in range(4)]
    result: dict[str, Any] = json.loads(
        replay_hourly(
            bars,
            [],
            [1, 1, 1, 1],
            initial_cash="100",
            exposure=exposure,
            min_notional="10",
            size_decimals=2,
            fee_bps="10",
            slippage_bps="0",
            credit_funding=True,
            paper_models_json=json.dumps(models),
            margin_json=margin_json,
        )
    )
    return result


def test_ten_x_long_with_impact_is_liquidated_from_the_reduced_collateral() -> None:
    impact = {"impact": {"coefficient": "1", "daily_volatility": "0.1", "daily_volume": "9990000"}}
    result = combined_replay("10", impact, json.dumps(margin()))
    assert result["engine_id"] == "hourly-paper-v5"
    entry, exit = result["fills"]
    assert (entry["liquidation"], exit["liquidation"]) == (False, True)
    assert Decimal(entry["impact_cost"]) == Decimal("0.999")
    collateral = Decimal(100) - Decimal("0.999") - Decimal("0.999")
    raw = (Decimal("999") - collateral) / (Decimal("9.99") * (1 - Decimal(1) / 80))
    trigger = raw.quantize(Decimal("1e-24"), rounding="ROUND_CEILING")
    assert Decimal(exit["price"]) == trigger == Decimal(result["liquidations"][0]["trigger"])
    with localcontext(prec=60):
        pnl = (Decimal("9.99") * (trigger - 100)).quantize(Decimal("1e-24"))
        ending = collateral + pnl - Decimal(exit["fee"]) - Decimal(exit["impact_cost"])
    assert Decimal(result["equity"][-1]) == ending


def test_volatility_cap_follows_the_venue_maximum() -> None:
    sizing = {"volatility_target": {"target": "10", "seed_variance": "0.0001", "annual_excess_return": "14.016"}}
    leveraged = combined_replay("10", sizing, json.dumps(margin()))
    assert leveraged["engine_id"] == "hourly-paper-v5"
    assert Decimal(leveraged["fills"][0]["quantity"]) == Decimal("3.99")
    with pytest.raises(ValueError, match="exposure 40.01 exceeds the venue maximum leverage 40"):
        combined_replay("40.01", sizing, json.dumps(margin()))
    assert combined_replay("1", sizing, None)["engine_id"] == "hourly-paper-v2"
    with pytest.raises(ValueError, match="^invalid hourly replay inputs$"):
        combined_replay("1.5", sizing, None)


def test_one_x_margined_models_match_the_modeled_ledger() -> None:
    baseline = json.loads(modeled_replay(paper_models()))
    bars = [(i * HOUR, "100", "110", "99", "100") for i in range(5)]
    leveraged = json.loads(
        replay_hourly(
            bars,
            [],
            [1, -1, -1, -1, 0],
            initial_cash="100",
            exposure="0.25",
            min_notional="1",
            size_decimals=2,
            fee_bps="0",
            slippage_bps="0",
            credit_funding=True,
            statistics=True,
            paper_models_json=json.dumps(paper_models()),
            margin_json=json.dumps(margin()),
        )
    )
    assert (baseline.pop("engine_id"), leveraged.pop("engine_id")) == ("hourly-paper-v2", "hourly-paper-v5")
    assert leveraged.pop("liquidations") == []
    assert leveraged.pop("margin_rejections") == 0
    for fill in leveraged["fills"]:
        assert fill.pop("liquidation") is False
    assert leveraged == baseline


@pytest.mark.parametrize(
    "models",
    [
        {"exit_limits": {"stop_loss_pct": "2", "take_profit_pct": "3"}},
        {**paper_models(), "exit_limits": {"stop_loss_pct": "2"}},
    ],
)
def test_margin_cannot_be_combined_with_exit_limits(models: dict[str, object]) -> None:
    with pytest.raises(ValueError, match="exit limits cannot be combined with a margin declaration"):
        combined_replay("1", models, json.dumps(margin()))
