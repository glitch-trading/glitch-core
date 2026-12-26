# keep: mirrors crates/glitch-indicators op for op under PyContext::default28; sandbox_indicators_test.py checks parity.

from __future__ import annotations

from collections import deque
from decimal import ROUND_HALF_EVEN, Context, Decimal, DivisionByZero, InvalidOperation, Overflow
from typing import Literal

_ZERO = Decimal(0)
_MAX_DIGITS = 96
_I64 = 1 << 63
_MAX_WINDOW = 1_000_000


class IndicatorError(ValueError):
    pass


class _Arithmetic:
    __slots__ = ("_context",)

    def __init__(self) -> None:
        self._context = Context(
            prec=28,
            rounding=ROUND_HALF_EVEN,
            Emin=-999_999,
            Emax=999_999,
            clamp=0,
            traps=[InvalidOperation, DivisionByZero, Overflow],
        )

    def _apply(self, name: str, *operands: Decimal) -> Decimal:
        try:
            result: Decimal = getattr(self._context, name)(*operands)
        except DivisionByZero as error:
            raise IndicatorError("indicator arithmetic: DivisionByZero") from error
        except Overflow as error:
            raise IndicatorError("indicator arithmetic: Overflow") from error
        except InvalidOperation as error:
            raise IndicatorError("indicator arithmetic: InvalidOperation") from error
        return result

    def add(self, lhs: Decimal, rhs: Decimal) -> Decimal:
        return self._apply("add", lhs, rhs)

    def subtract(self, lhs: Decimal, rhs: Decimal) -> Decimal:
        return self._apply("subtract", lhs, rhs)

    def multiply(self, lhs: Decimal, rhs: Decimal) -> Decimal:
        return self._apply("multiply", lhs, rhs)

    def divide(self, lhs: Decimal, rhs: Decimal) -> Decimal:
        return self._apply("divide", lhs, rhs)

    def sqrt(self, value: Decimal) -> Decimal:
        return self._apply("sqrt", value)


_CTX = _Arithmetic()


def _parameter(value: int, minimum: int, maximum: int = _I64 - 1) -> int:
    if type(value) is not int or not minimum <= value <= maximum:
        raise IndicatorError("invalid indicator parameter")
    return value


class _Clock:
    __slots__ = ("_last",)

    def __init__(self) -> None:
        self._last: int | None = None

    def check(self, ts_ms: int, *values: Decimal) -> None:
        if type(ts_ms) is not int:
            raise IndicatorError("indicator timestamp must be integer milliseconds")
        if any(type(value) is not Decimal or not value.is_finite() for value in values):
            raise IndicatorError("indicator inputs must be finite Decimal values")
        if not -_I64 <= ts_ms < _I64:
            raise IndicatorError("indicator timestamp must be integer milliseconds")
        if any(len(value.as_tuple().digits) > _MAX_DIGITS for value in values):
            raise IndicatorError("invalid indicator input")
        if self._last is not None and ts_ms <= self._last:
            raise IndicatorError(f"indicator update at {ts_ms} is not after {self._last}")


def _not_ready() -> IndicatorError:
    return IndicatorError("indicator read before warmup")


def _wilder(previous: Decimal, value: Decimal, period: int) -> Decimal:
    weighted = _CTX.multiply(previous, Decimal(period - 1))
    return _CTX.divide(_CTX.add(weighted, value), Decimal(period))


class Ema:
    __slots__ = ("_alpha", "_clock", "_count", "_period", "_seed", "_sum", "_value")
    _period: int
    _seed: str
    _alpha: Decimal
    _count: int
    _sum: Decimal
    _value: Decimal | None
    _clock: _Clock

    def __init__(self, period: int, *, seed: Literal["mean", "first"]) -> None:
        if seed not in ("mean", "first"):
            raise IndicatorError("unknown indicator kind")
        self._period = _parameter(period, 1)
        self._seed = seed
        self._alpha = _CTX.divide(Decimal(2), Decimal(period + 1))
        self.reset()

    def update(self, ts_ms: int, close: Decimal) -> None:
        self._clock.check(ts_ms, close)
        count = self._count + 1
        total = self._sum
        if self._seed == "mean" and count <= self._period:
            total = _CTX.add(total, close)
            value = _CTX.divide(total, Decimal(count))
        else:
            previous = close if self._value is None else self._value
            value = _CTX.add(previous, _CTX.multiply(self._alpha, _CTX.subtract(close, previous)))
        self._count, self._sum, self._value = count, total, value
        self._clock._last = ts_ms

    @property
    def ready(self) -> bool:
        return self._count >= self._period

    def value(self) -> Decimal:
        if self._value is None or not self.ready:
            raise _not_ready()
        return self._value

    def reset(self) -> None:
        self._count = 0
        self._sum = _ZERO
        self._value = None
        self._clock = _Clock()


class Rsi:
    __slots__ = ("_changes", "_clock", "_gain", "_loss", "_period", "_previous")
    _period: int
    _previous: Decimal | None
    _changes: int
    _gain: Decimal
    _loss: Decimal
    _clock: _Clock

    def __init__(self, period: int) -> None:
        self._period = _parameter(period, 1)
        self.reset()

    def update(self, ts_ms: int, close: Decimal) -> None:
        self._clock.check(ts_ms, close)
        changes, gain, loss = self._changes, self._gain, self._loss
        if self._previous is not None:
            change = _CTX.subtract(close, self._previous)
            up, down = (change, _ZERO) if change > _ZERO else (_ZERO, _CTX.subtract(_ZERO, change))
            changes += 1
            if changes <= self._period:
                gain, loss = _CTX.add(gain, up), _CTX.add(loss, down)
                if changes == self._period:
                    gain = _CTX.divide(gain, Decimal(self._period))
                    loss = _CTX.divide(loss, Decimal(self._period))
            else:
                gain, loss = _wilder(gain, up, self._period), _wilder(loss, down, self._period)
        self._changes, self._gain, self._loss = changes, gain, loss
        self._previous = close
        self._clock._last = ts_ms

    @property
    def ready(self) -> bool:
        return self._changes >= self._period

    def value(self) -> Decimal:
        if not self.ready:
            raise _not_ready()
        total = _CTX.add(self._gain, self._loss)
        if total == _ZERO:
            return Decimal(50)
        return _CTX.divide(_CTX.multiply(Decimal(100), self._gain), total)

    def reset(self) -> None:
        self._previous = None
        self._changes = 0
        self._gain = self._loss = _ZERO
        self._clock = _Clock()


class Atr:
    __slots__ = ("_average", "_bars", "_clock", "_period", "_previous")
    _period: int
    _previous: Decimal | None
    _bars: int
    _average: Decimal
    _clock: _Clock

    def __init__(self, period: int) -> None:
        self._period = _parameter(period, 1)
        self.reset()

    def update(self, ts_ms: int, high: Decimal, low: Decimal, close: Decimal) -> None:
        self._clock.check(ts_ms, high, low, close)
        if low > close or close > high:
            raise IndicatorError("invalid indicator input")
        span = _CTX.subtract(high, low)
        if self._previous is not None:
            for gap in (_CTX.subtract(high, self._previous), _CTX.subtract(self._previous, low)):
                if gap > span:
                    span = gap
        bars = self._bars + 1
        if bars < self._period:
            average = _CTX.add(self._average, span)
        elif bars == self._period:
            average = _CTX.divide(_CTX.add(self._average, span), Decimal(self._period))
        else:
            average = _wilder(self._average, span, self._period)
        self._average, self._bars = average, bars
        self._previous = close
        self._clock._last = ts_ms

    @property
    def ready(self) -> bool:
        return self._bars >= self._period

    def value(self) -> Decimal:
        if not self.ready:
            raise _not_ready()
        return self._average

    def reset(self) -> None:
        self._previous = None
        self._bars = 0
        self._average = _ZERO
        self._clock = _Clock()


class SessionVwap:
    __slots__ = ("_clock", "_session", "_session_ms", "_turnover", "_volume")
    _session_ms: int
    _session: int | None
    _volume: Decimal
    _turnover: Decimal
    _clock: _Clock

    def __init__(self, session_ms: int) -> None:
        self._session_ms = _parameter(session_ms, 1)
        self.reset()

    def update(self, ts_ms: int, high: Decimal, low: Decimal, close: Decimal, volume: Decimal) -> None:
        self._clock.check(ts_ms, high, low, close, volume)
        if low > close or close > high or volume < _ZERO:
            raise IndicatorError("invalid indicator input")
        session = ts_ms // self._session_ms
        total, turnover = (self._volume, self._turnover) if session == self._session else (_ZERO, _ZERO)
        total = _CTX.add(total, volume)
        typical = _CTX.add(_CTX.add(high, low), close)
        self._turnover = _CTX.add(turnover, _CTX.multiply(typical, volume))
        self._volume = total
        self._session = session
        self._clock._last = ts_ms

    @property
    def ready(self) -> bool:
        return self._volume > _ZERO

    def value(self) -> Decimal:
        if not self.ready:
            raise _not_ready()
        return _CTX.divide(self._turnover, _CTX.multiply(Decimal(3), self._volume))

    def reset(self) -> None:
        self._session = None
        self._volume = self._turnover = _ZERO
        self._clock = _Clock()


class RollingZScore:
    __slots__ = ("_clock", "_values", "_window")
    _window: int
    _values: deque[Decimal]
    _clock: _Clock

    def __init__(self, window: int) -> None:
        self._window = _parameter(window, 2, _MAX_WINDOW)
        self.reset()

    def update(self, ts_ms: int, close: Decimal) -> None:
        self._clock.check(ts_ms, close)
        self._values.append(close)
        self._clock._last = ts_ms

    @property
    def ready(self) -> bool:
        return len(self._values) == self._window

    def value(self) -> Decimal:
        if not self.ready:
            raise _not_ready()
        count = Decimal(self._window)
        total = _ZERO
        for item in self._values:
            total = _CTX.add(total, item)
        mean = _CTX.divide(total, count)
        squares = _ZERO
        for item in self._values:
            deviation = _CTX.subtract(item, mean)
            squares = _CTX.add(squares, _CTX.multiply(deviation, deviation))
        deviation = _CTX.sqrt(_CTX.divide(squares, count))
        if deviation == _ZERO:
            raise IndicatorError("rolling window has zero deviation")
        return _CTX.divide(_CTX.subtract(self._values[-1], mean), deviation)

    def reset(self) -> None:
        self._values = deque(maxlen=self._window)
        self._clock = _Clock()
