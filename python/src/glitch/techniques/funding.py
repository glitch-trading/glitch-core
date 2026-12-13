from __future__ import annotations

from array import array
from collections import deque
from decimal import Decimal

from ._inputs import Batch, FundingEvent


def targets(batch: Batch, params: None, /) -> array[int]:
    batch.validate_closes()
    hour_ms = 3_600_000
    funding = batch.funding
    if any(not event.rate.is_finite() for event in funding):
        raise ValueError("funding rates must be finite")
    if any(
        right.time_ms // hour_ms != left.time_ms // hour_ms + 1
        for left, right in zip(funding, funding[1:], strict=False)
    ):
        raise ValueError("funding must contain one chronologically ordered event per consecutive hour")
    signals = array("b")
    observed: deque[FundingEvent] = deque(maxlen=24)
    cursor = 0
    for candle in batch.candles:
        while cursor < len(funding) and funding[cursor].time_ms < candle.end_ms:
            observed.append(funding[cursor])
            cursor += 1
        if len(observed) < 24 or observed[-1].time_ms // hour_ms != (candle.end_ms - 1) // hour_ms:
            signals.append(0)
            continue
        average = sum((event.rate for event in observed), Decimal(0)) / 24
        signals.append(-1 if average > Decimal("0.00001") else 1 if average < Decimal("-0.00001") else 0)
    return signals
