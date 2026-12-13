from __future__ import annotations

from array import array

from ._inputs import Batch


def targets(batch: Batch, params: None, /) -> array[int]:
    batch.validate_closes()
    candles = batch.candles
    signals = array("b")
    position = 0
    for index, candle in enumerate(candles):
        if index < 24:
            signals.append(0)
            continue
        entry_bars, exit_bars = candles[index - 24 : index], candles[index - 12 : index]
        if position > 0 and candle.close < min(bar.low for bar in exit_bars):
            position = 0
        elif position < 0 and candle.close > max(bar.high for bar in exit_bars):
            position = 0
        if position == 0:
            if candle.close > max(bar.high for bar in entry_bars):
                position = 1
            elif candle.close < min(bar.low for bar in entry_bars):
                position = -1
        signals.append(position)
    return signals
