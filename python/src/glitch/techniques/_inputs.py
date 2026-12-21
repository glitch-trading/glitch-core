from collections.abc import Sequence
from dataclasses import dataclass
from decimal import Decimal
from typing import Protocol

HOUR_MS = 3_600_000


class Bar(Protocol):
    @property
    def high(self) -> Decimal: ...

    @property
    def low(self) -> Decimal: ...

    @property
    def close(self) -> Decimal: ...

    @property
    def end_ms(self) -> int: ...


class FundingEvent(Protocol):
    @property
    def time_ms(self) -> int: ...

    @property
    def rate(self) -> Decimal: ...


def consecutive_hours(events: Sequence[FundingEvent]) -> bool:
    return all(
        right.time_ms // HOUR_MS == left.time_ms // HOUR_MS + 1 for left, right in zip(events, events[1:], strict=False)
    )


@dataclass(frozen=True, slots=True)
class Batch:
    candles: Sequence[Bar]
    funding: Sequence[FundingEvent]
    asset: str | None = None
    venue: str | None = None

    def validate_closes(self) -> None:
        if any(not bar.close.is_finite() or bar.close <= 0 for bar in self.candles):
            raise ValueError("candle closes must be finite and positive")
