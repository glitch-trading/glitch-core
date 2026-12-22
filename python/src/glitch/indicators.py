from __future__ import annotations

from decimal import Decimal
from typing import Literal

from glitch import _native

IndicatorError = _native.IndicatorError


def _inputs(ts_ms: int, values: tuple[Decimal, ...]) -> list[str]:
    if type(ts_ms) is not int:
        raise IndicatorError("indicator timestamp must be integer milliseconds")
    if any(type(value) is not Decimal or not value.is_finite() for value in values):
        raise IndicatorError("indicator inputs must be finite Decimal values")
    return [str(value) for value in values]


class _Streaming:
    __slots__ = ("_native",)

    def __init__(self, kind: str, parameter: int) -> None:
        if type(parameter) is not int:
            raise IndicatorError("invalid indicator parameter")
        self._native = _native.Indicator(kind, parameter)

    @property
    def ready(self) -> bool:
        return self._native.ready()

    def value(self) -> Decimal:
        return Decimal(self._native.value())

    def reset(self) -> None:
        self._native.reset()


class _Closes(_Streaming):
    __slots__ = ()

    def update(self, ts_ms: int, close: Decimal) -> None:
        self._native.update(ts_ms, _inputs(ts_ms, (close,)))


class Ema(_Closes):
    __slots__ = ()

    def __init__(self, period: int, *, seed: Literal["mean", "first"]) -> None:
        super().__init__(f"ema_{seed}", period)


class Rsi(_Closes):
    __slots__ = ()

    def __init__(self, period: int) -> None:
        super().__init__("rsi", period)


class RollingZScore(_Closes):
    __slots__ = ()

    def __init__(self, window: int) -> None:
        super().__init__("zscore", window)


class Atr(_Streaming):
    __slots__ = ()

    def __init__(self, period: int) -> None:
        super().__init__("atr", period)

    def update(self, ts_ms: int, high: Decimal, low: Decimal, close: Decimal) -> None:
        self._native.update(ts_ms, _inputs(ts_ms, (high, low, close)))


class SessionVwap(_Streaming):
    __slots__ = ()

    def __init__(self, session_ms: int) -> None:
        super().__init__("session_vwap", session_ms)

    def update(self, ts_ms: int, high: Decimal, low: Decimal, close: Decimal, volume: Decimal) -> None:
        self._native.update(ts_ms, _inputs(ts_ms, (high, low, close, volume)))
