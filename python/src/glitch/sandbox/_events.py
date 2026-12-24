from __future__ import annotations

import ast
import re
from collections.abc import Iterator
from dataclasses import dataclass
from datetime import UTC, datetime
from decimal import Context, Decimal, Inexact, localcontext

MS = 1_000_000
MINUTE = 60_000 * MS
HOUR = 60 * MINUTE
FRAMES = {"1s": 1000, "1m": 60000, "5m": 300000, "15m": 900000, "1h": 3600000, "4h": 14400000, "1d": 86400000}
ORDERS = {"accepted", "partial", "filled", "cancelled", "rejected"}
_EXACT = Context(prec=400, traps=[Inexact])
OPTIONS = {"order": ORDERS | {"any"}, "trade": {"any", "buy", "sell"}, "quote": {"any"}, "candle": set(FRAMES)}


def _field(text: str, low: int, high: int) -> set[int]:
    values: set[int] = set()
    for item in text.split(","):
        match = re.fullmatch(r"(\*|[0-9]{1,2})(?:-([0-9]{1,2}))?(?:/([0-9]{1,2}))?", item)
        if not match:
            raise ValueError("Invalid UTC cron field")
        first, last, stride = match.groups()
        start = low if first == "*" else int(first)
        end = high if first == "*" or stride and not last else int(last or first)
        step = int(stride or 1)
        if first == "*" and last or not low <= start <= end <= high or not 1 <= step <= high - low + 1:
            raise ValueError("Invalid UTC cron range or step")
        values.update(range(start, end + 1, step))
    return values


@dataclass(frozen=True, slots=True)
class Trigger:
    kind: str
    value: str
    warmup: int
    fields: tuple[set[int], ...] = ()
    period: int = 0

    def due(self, time_ns: int) -> bool:
        if self.period:
            return time_ns % self.period == 0
        if self.kind != "cron":
            raise ValueError("Expected a clock trigger")
        if time_ns % MINUTE:
            return False
        date = datetime.fromtimestamp(time_ns // 1_000_000_000, UTC)
        minute, hour, days, months, weekdays = self.fields
        day = date.day in days
        weekday = date.isoweekday() % 7 in weekdays
        calendar = day and weekday if len(days) == 31 or len(weekdays) == 7 else day or weekday
        return calendar and date.month in months and date.hour in hour and date.minute in minute

    def matches(self, event: Event) -> bool:
        if self.kind in ("cron", "interval"):
            return event.kind == "clock" and self.due(event.time_ns)
        return event.kind == self.kind and self.value in ("any", event.detail)

    def check_hourly(self) -> None:
        if self.kind == "candle" and self.value == "1h":
            return
        if (self.kind == "cron" and self.fields[0] == {0}) or (self.period and self.period % HOUR == 0):
            return
        raise ValueError("This trigger requires an event stream. Hourly archives only support hourly boundaries.")


def trigger(kind: str, value: str, warmup: int = 0) -> Trigger:
    if (
        not isinstance(kind, str)
        or type(warmup) is not int
        or not 0 <= warmup <= 10000
        or not isinstance(value, str)
        or len(value) > 128
    ):
        raise ValueError("Expected a trigger setting and 0 to 10000 prior events")
    if kind == "cron":
        parts = value.split()
        if len(parts) != 5:
            raise ValueError("Expected five UTC cron fields")
        limits = [(0, 59), (0, 23), (1, 31), (1, 12), (0, 6)]
        return Trigger(kind, value, warmup, tuple(_field(s, *bounds) for s, bounds in zip(parts, limits, strict=True)))
    if kind == "interval" and re.fullmatch("[1-9][0-9]{0,7}", value) and int(value) <= 86400000:
        return Trigger(kind, value, warmup, period=int(value) * MS)
    if kind in OPTIONS and value in OPTIONS[kind]:
        return Trigger(kind, value, warmup)
    raise ValueError("Expected candle, cron, interval, order, trade or quote and a valid setting")


def clock_ticks(schedule: Trigger, start_ns: int, end_ns: int) -> Iterator[int]:
    if schedule.kind not in ("interval", "cron") or not 0 <= start_ns < end_ns <= 2**63 - 1:
        raise ValueError("Expected a timer schedule and increasing nanosecond bounds")
    step = schedule.period or MINUTE
    for time_ns in range(start_ns + (-start_ns % step), end_ns, step):
        if schedule.due(time_ns):
            yield time_ns


@dataclass(frozen=True, slots=True)
class Event:
    time_ns: int
    kind: str
    detail: str
    price: Decimal
    size: Decimal | None = None
    bid: Decimal | None = None
    ask: Decimal | None = None
    order_id: str | None = None
    opening: Decimal | None = None
    peak: Decimal | None = None
    trough: Decimal | None = None

    @property
    def open(self) -> Decimal:
        return self.opening if self.opening is not None else self.price

    @property
    def high(self) -> Decimal:
        return self.peak if self.peak is not None else self.price

    @property
    def low(self) -> Decimal:
        return self.trough if self.trough is not None else self.price

    @property
    def close(self) -> Decimal:
        return self.price

    @property
    def end_ms(self) -> int:
        return self.time_ns // MS

    @property
    def start_ms(self) -> int:
        return self.end_ms - FRAMES[self.detail] if self.kind == "candle" else self.end_ms


def _price(value: object) -> Decimal:
    if not isinstance(value, str) or not re.fullmatch(r"[0-9]{1,36}(?:\.[0-9]{1,36})?", value) or Decimal(value) <= 0:
        raise ValueError("Expected a positive decimal string")
    return Decimal(value)


def read_event(row: object) -> Event:
    if not isinstance(row, dict) or len(row) > 7:
        raise ValueError("Expected a market event")
    time_ns, kind = row.get("time_ns"), row.get("kind")
    if type(time_ns) is not int or not 0 <= time_ns <= 2**63 - 1 or not isinstance(kind, str):
        raise ValueError("Expected a timestamp in nanoseconds and an event kind")
    fields = row.keys() - {"kind", "time_ns"}
    if kind == "quote" and fields == {"bid", "ask"}:
        bid, ask = _price(row["bid"]), _price(row["ask"])
        if ask < bid:
            raise ValueError("Expected ask at or above bid")
        return Event(time_ns, kind, "", (bid + ask) / 2, bid=bid, ask=ask)
    price = _price(row.get("price"))
    if kind == "clock" and fields == {"price"}:
        return Event(time_ns, kind, "", price)
    if kind == "trade" and fields == {"price", "side", "size"} and row["side"] in ("buy", "sell"):
        return Event(time_ns, kind, row["side"], price, _price(row["size"]))
    if kind == "order" and fields == {"price", "status", "order_id"}:
        order_id = row["order_id"]
        if (
            isinstance(row["status"], str)
            and row["status"] in ORDERS
            and isinstance(order_id, str)
            and 1 <= len(order_id) <= 80
            and order_id.isprintable()
        ):
            return Event(time_ns, kind, row["status"], price, order_id=order_id)
    if kind == "candle" and fields == {"price", "frame", "open", "high", "low"}:
        frame = row["frame"]
        opening, high, low = _price(row["open"]), _price(row["high"]), _price(row["low"])
        if isinstance(frame, str) and frame in FRAMES and low <= min(opening, price) <= max(opening, price) <= high:
            return Event(time_ns, kind, frame, price, opening=opening, peak=high, trough=low)
    raise ValueError("Expected exact fields for candle, clock, order, trade or quote")


@dataclass(slots=True)
class Limits:
    stop_loss: Decimal | None = None
    take_profit: Decimal | None = None
    max_hold: int | None = None
    blocked: int = 0
    entry: Decimal | None = None
    started: int = 0

    def touch(self, event: Event, position: int) -> int:
        if not position or self.stop_loss is None and self.take_profit is None:
            return position
        if self.entry is None:
            self.entry = event.open
        adverse, favorable = (event.low, event.high) if position > 0 else (event.high, event.low)
        with localcontext(_EXACT):
            hit = any(
                limit is not None and side * (price * 100 - self.entry * (100 - side * limit)) <= 0
                for limit, price, side in (
                    (self.stop_loss, adverse, position),
                    (self.take_profit, favorable, -position),
                )
            )
        if not hit:
            return position
        self.blocked = position
        self.entry = None
        return 0

    def apply(self, event: Event, position: int, target: int) -> int:
        if self.stop_loss is None and self.take_profit is None and self.max_hold is None:
            return target
        if target != self.blocked:
            self.blocked = 0
        if position and self.max_hold is not None and event.time_ns - self.started >= self.max_hold * HOUR:
            self.blocked = position
            target = 0
        if target == self.blocked:
            target = 0
        if target != position:
            self.started = event.time_ns
            self.entry = None if event.kind == "candle" else event.price
        return target

    def exit_levels(self) -> dict[str, str]:
        levels = {"stop_loss_pct": self.stop_loss, "take_profit_pct": self.take_profit}
        return {key: format(value, "f") for key, value in levels.items() if value is not None}


def _call(node: ast.AST, name: str) -> bool:
    return isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and node.func.id == name


LEGACY_FORMAT = (
    "Class-based strategies with a signal method are no longer supported. "
    "Rewrite the strategy to start with trigger(...) and assign target to -1, 0 or 1 on every trigger."
)


def _trigger_call(tree: ast.Module) -> ast.expr | None:
    first = tree.body[0] if tree.body else None
    return first.value if isinstance(first, ast.Expr) and _call(first.value, "trigger") else None


def reject_legacy_format(tree: ast.Module) -> None:
    if _trigger_call(tree) is None and any(
        isinstance(node, ast.ClassDef)
        and any(isinstance(method, ast.FunctionDef) and method.name == "signal" for method in node.body)
        for node in tree.body
    ):
        raise ValueError(LEGACY_FORMAT)


def declarations(tree: ast.Module) -> tuple[Trigger, Limits]:
    call = _trigger_call(tree)
    if call is None:
        raise ValueError("Start the strategy with one trigger")
    assert isinstance(call, ast.Call)
    if call.keywords or len(call.args) not in (2, 3) or not all(isinstance(arg, ast.Constant) for arg in call.args):
        raise ValueError("Expected literal trigger settings")
    args = [arg.value for arg in call.args if isinstance(arg, ast.Constant)]
    warmup = args[2] if len(args) == 3 else 0
    if not isinstance(args[0], str) or not isinstance(args[1], str) or type(warmup) is not int:
        raise ValueError("Expected trigger name")
    schedule = trigger(args[0], args[1], warmup)
    tree.body.pop(0)
    limits = Limits()
    while tree.body and isinstance(tree.body[0], ast.Expr) and _call(tree.body[0].value, "risk"):
        rule = tree.body[0].value
        assert isinstance(rule, ast.Call)
        if rule.keywords or len(rule.args) != 2 or not all(isinstance(arg, ast.Constant) for arg in rule.args):
            raise ValueError("Expected risk name and limit")
        key, value = [arg.value for arg in rule.args if isinstance(arg, ast.Constant)]
        if key == "max_hold" and limits.max_hold is None and type(value) is int and 1 <= value <= 10000:
            limits.max_hold = value
        elif (
            isinstance(key, str)
            and key in ("stop_loss", "take_profit")
            and getattr(limits, key) is None
            and isinstance(value, (int, float))
            and not isinstance(value, bool)
            and 0.01 <= value <= 100
            and round(value, 2) == value
        ):
            setattr(limits, key, Decimal(str(value)))
        else:
            raise ValueError("Invalid or duplicate risk limit")
        tree.body.pop(0)
    if any(_call(node, "trigger") or _call(node, "risk") for node in ast.walk(tree)):
        raise ValueError("Use one trigger followed by optional risk limits")
    return schedule, limits
