import random
from decimal import Context, Decimal
from fractions import Fraction
from itertools import pairwise

STEP_MS = 180_000
DAY_MS = 86_400_000
DIGITS = Context(prec=60)


def text(value: Fraction) -> str:
    return str(DIGITS.divide(Decimal(value.numerator), Decimal(value.denominator)))


def bars(seed: int, count: int, first_ms: int) -> list[tuple[int, Fraction, Fraction, Fraction, Fraction]]:
    rng = random.Random(seed)
    close = 60_000 * 100 + rng.randrange(100_000)
    rows = []
    for index in range(count):
        close += rng.randrange(-400, 401)
        if index % 97 == 50:
            close += rng.randrange(-5_000, 5_001)
        high = close + rng.randrange(300)
        low = close - rng.randrange(300)
        volume = rng.randrange(0, 900_000) if index % 5 else 0
        rows.append(
            (
                first_ms + index * STEP_MS,
                Fraction(high, 100),
                Fraction(low, 100),
                Fraction(close, 100),
                Fraction(volume, 1_000),
            )
        )
    return rows


def ema(closes: list[Fraction], period: int, mean_seed: bool) -> list[Fraction | None]:
    alpha = Fraction(2, period + 1)
    out: list[Fraction | None] = []
    for index in range(len(closes)):
        if index + 1 < period:
            out.append(None)
            continue
        if mean_seed:
            value = sum(closes[:period], Fraction(0)) / period
            tail = closes[period : index + 1]
        else:
            value = closes[0]
            tail = closes[1 : index + 1]
        for close in tail:
            value = alpha * close + (1 - alpha) * value
        out.append(value)
    return out


def vwap(rows: list[tuple[int, Fraction, Fraction, Fraction, Fraction]]) -> list[Fraction | None]:
    out: list[Fraction | None] = []
    for index, (ts, *_rest) in enumerate(rows):
        session = [row for row in rows[: index + 1] if row[0] // DAY_MS == ts // DAY_MS]
        volume = sum((row[4] for row in session), Fraction(0))
        turnover = sum(((row[1] + row[2] + row[3]) / 3 * row[4] for row in session), Fraction(0))
        out.append(turnover / volume if volume else None)
    return out


def wilder_series(inputs: list[Fraction], period: int) -> list[Fraction | None]:
    out: list[Fraction | None] = []
    for index in range(len(inputs)):
        if index + 1 < period:
            out.append(None)
            continue
        value = sum(inputs[:period], Fraction(0)) / period
        for item in inputs[period : index + 1]:
            value = (value * (period - 1) + item) / period
        out.append(value)
    return out


def rsi(closes: list[Fraction], period: int) -> list[Fraction | None]:
    changes = [later - earlier for earlier, later in pairwise(closes)]
    gains = wilder_series([max(change, Fraction(0)) for change in changes], period)
    losses = wilder_series([max(-change, Fraction(0)) for change in changes], period)
    out: list[Fraction | None] = [None]
    for gain, loss in zip(gains, losses, strict=True):
        if gain is None or loss is None:
            out.append(None)
        elif gain + loss == 0:
            out.append(Fraction(50))
        else:
            out.append(100 - 100 / (1 + gain / loss) if loss else Fraction(100))
    return out


def atr(rows: list[tuple[int, Fraction, Fraction, Fraction, Fraction]], period: int) -> list[Fraction | None]:
    ranges = [rows[0][1] - rows[0][2]]
    for (_, _, _, previous, _), (_, high, low, _, _) in pairwise(rows):
        ranges.append(max(high - low, abs(high - previous), abs(low - previous)))
    return wilder_series(ranges, period)


def zscore(closes: list[Fraction], window: int) -> list[str | None]:
    out: list[str | None] = []
    for index in range(len(closes)):
        if index + 1 < window:
            out.append(None)
            continue
        sample = closes[index + 1 - window : index + 1]
        mean = sum(sample, Fraction(0)) / window
        variance = sum(((value - mean) ** 2 for value in sample), Fraction(0)) / window
        root = DIGITS.sqrt(DIGITS.divide(Decimal(variance.numerator), Decimal(variance.denominator)))
        numerator = closes[index] - mean
        out.append(
            str(DIGITS.divide(DIGITS.divide(Decimal(numerator.numerator), Decimal(numerator.denominator)), root))
        )
    return out


def emit(name: str, rows: list[tuple[int, Fraction, Fraction, Fraction, Fraction]], series: list[str | None]) -> None:
    for (ts, high, low, close, volume), value in zip(rows, series, strict=True):
        print("\t".join([name, str(ts), text(high), text(low), text(close), text(volume), value or "not_ready"]))


def exact(series: list[Fraction | None]) -> list[str | None]:
    return [None if value is None else text(value) for value in series]


def main() -> None:
    rows = bars(1_000, 600, DAY_MS - 300 * STEP_MS)
    closes = [row[3] for row in rows]
    emit("ema_mean_3", rows, exact(ema(closes, 3, True)))
    emit("ema_first_9", rows, exact(ema(closes, 9, False)))
    emit("ema_mean_21", rows, exact(ema(closes, 21, True)))
    emit("vwap_day", rows, exact(vwap(rows)))
    emit("rsi_14", rows, exact(rsi(closes, 14)))
    emit("atr_14", rows, exact(atr(rows, 14)))
    emit("zscore_48", rows, zscore(closes, 48))


if __name__ == "__main__":
    main()
