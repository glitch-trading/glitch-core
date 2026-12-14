from __future__ import annotations

import hashlib
import json
from collections import deque
from dataclasses import asdict, dataclass, field, replace
from decimal import Decimal
from typing import Literal

from glitch.sandbox._events import HOUR, Event

Kind = Literal["candle", "quote", "funding"]
Missing = Literal["missing", "gap", "warmup", "stale", "skew", "retention"]
MAX_GROUPS = 16
MAX_STREAMS = 32
MAX_INPUTS = 8
STREAM_CAPACITY = 1024
MAX_TIMESTAMP = 2**63 - 1


@dataclass(frozen=True, slots=True)
class Stream:
    instrument: str
    kind: Kind

    def __post_init__(self) -> None:
        if not _valid_id(self.instrument) or self.kind not in ("candle", "quote", "funding"):
            raise ValueError("Expected an instrument reference and candle, quote or funding")


@dataclass(frozen=True, slots=True)
class Input:
    name: str
    stream: Stream
    window_ns: int
    warmup: int
    freshness_ns: int
    required: bool = True

    def __post_init__(self) -> None:
        if (
            not _valid_id(self.name)
            or not _bounded_int(self.window_ns, MAX_TIMESTAMP, minimum=1)
            or not _bounded_int(self.warmup, STREAM_CAPACITY, minimum=1)
            or not _bounded_int(self.freshness_ns, self.window_ns)
            or type(self.required) is not bool
        ):
            raise ValueError("Expected a named input with a bounded window, warmup and freshness")


@dataclass(frozen=True, slots=True)
class Group:
    name: str
    trigger: str
    inputs: tuple[Input, ...]
    max_skew_ns: int

    def __post_init__(self) -> None:
        if (
            not _valid_id(self.name)
            or type(self.inputs) is not tuple
            or not 1 <= len(self.inputs) <= MAX_INPUTS
            or not _bounded_int(self.max_skew_ns, MAX_TIMESTAMP)
        ):
            raise ValueError("Expected a named group with bounded inputs and skew")
        by_name = {item.name: item for item in self.inputs}
        trigger = by_name.get(self.trigger)
        if (
            len(by_name) != len(self.inputs)
            or trigger is None
            or not trigger.required
            or trigger.stream.kind != "candle"
        ):
            raise ValueError("Expected distinct input names and a required hourly candle trigger")


@dataclass(frozen=True, slots=True)
class SettledFunding:
    time_ns: int
    rate: Decimal
    kind = "funding"

    def __post_init__(self) -> None:
        if not isinstance(self.rate, Decimal) or not self.rate.is_finite():
            raise ValueError("Expected a finite decimal funding rate")
        exponent = self.rate.as_tuple().exponent
        if not isinstance(exponent, int) or exponent < -36 or self.rate.adjusted() > 35:
            raise ValueError("Expected a funding rate with at most 36 digits on either side of the decimal")


@dataclass(frozen=True, slots=True)
class Observation:
    event: Event | SettledFunding
    received_ns: int
    sequence: int

    def __post_init__(self) -> None:
        if (
            not _bounded_int(self.received_ns, MAX_TIMESTAMP)
            or not _bounded_int(self.event.time_ns, self.received_ns)
            or not _bounded_int(self.sequence, MAX_TIMESTAMP)
        ):
            raise ValueError("Expected valid source and receipt times and a nonnegative sequence")


@dataclass(frozen=True, slots=True)
class InputWindow:
    name: str
    stream: Stream
    observations: tuple[Observation, ...] = ()
    missing: Missing | None = None


@dataclass(frozen=True, slots=True)
class Snapshot:
    snapshot_id: str
    cutoff_ns: int
    hour_ns: int
    inputs: tuple[InputWindow, ...]


@dataclass(frozen=True, slots=True)
class Evaluation:
    snapshot: Snapshot
    decision_id: str | None = None
    reason: Literal["duplicate_trigger", "trigger_missing", "required_input"] | None = None


@dataclass(slots=True)
class _Buffer:
    observations: deque[Observation] = field(default_factory=deque)
    gap_ns: int | None = None
    evicted_ns: int | None = None

    def window(self, spec: Input, hour: int, cutoff: int, *, trigger: bool) -> InputWindow:
        start = cutoff - spec.window_ns
        synchronized_candle = spec.stream.kind == "candle" and not trigger
        # keep: Match the hourly worker's strict close boundary for settled funding.
        end = hour if spec.stream.kind == "funding" else cutoff + 1
        if synchronized_candle:
            end = hour + 1
        latest = next((row for row in reversed(self.observations) if row.event.time_ns < end), None)
        if self.evicted_ns is not None and self.evicted_ns >= start:
            missing: Missing = "retention"
        elif latest is None:
            missing = "gap" if not self.observations and self.gap_ns is not None else "missing"
        elif cutoff - latest.event.time_ns > spec.freshness_ns:
            missing = "stale"
        elif synchronized_candle and latest.event.time_ns != hour:
            missing = "gap"
        else:
            rows = tuple(row for row in self.observations if start <= row.event.time_ns < end)
            if len(rows) >= spec.warmup:
                return InputWindow(spec.name, spec.stream, rows)
            missing = "warmup"
        return InputWindow(spec.name, spec.stream, missing=missing)


def _valid_id(value: str) -> bool:
    return isinstance(value, str) and 1 <= len(value) <= 128 and value.isascii() and value.isprintable()


def _bounded_int(value: int, maximum: int, *, minimum: int = 0) -> bool:
    return type(value) is int and minimum <= value <= maximum


def _digest(domain: str, *parts: object) -> str:
    payload = json.dumps((domain, *parts), sort_keys=True, separators=(",", ":"), default=str)
    return hashlib.sha256(payload.encode()).hexdigest()


class Synchronizer:
    def __init__(self, groups: tuple[Group, ...]) -> None:
        if not 1 <= len(groups) <= MAX_GROUPS:
            raise ValueError("Expected 1 to 16 strategy groups")
        self._groups = {group.name: group for group in groups}
        streams = {item.stream for group in groups for item in group.inputs}
        if len(self._groups) != len(groups) or len(streams) > MAX_STREAMS:
            raise ValueError("Expected distinct groups and at most 32 streams")
        self._buffers = {stream: _Buffer() for stream in streams}
        self._last: dict[str, Snapshot] = {}
        self._receipt_ns = 0

    def _advance(self, received_ns: int) -> None:
        if not _bounded_int(received_ns, MAX_TIMESTAMP, minimum=self._receipt_ns):
            raise ValueError("Expected receipt times and cutoffs in nondecreasing order")
        self._receipt_ns = received_ns

    def _buffer(self, stream: Stream) -> _Buffer:
        if stream not in self._buffers:
            raise ValueError("Expected a declared stream")
        return self._buffers[stream]

    def observe(self, stream: Stream, observation: Observation, *, snapshot: bool = False) -> bool:
        buffer = self._buffer(stream)
        event = observation.event
        if (
            event.kind != stream.kind
            or (stream.kind == "funding" and not isinstance(event, SettledFunding))
            or (
                event.kind == "candle"
                and (
                    not isinstance(event, Event) or event.detail != "1h" or event.time_ns < HOUR or event.time_ns % HOUR
                )
            )
        ):
            raise ValueError(
                "Expected a completed hourly candle, a quote or settled funding matching its declared stream"
            )
        self._advance(observation.received_ns)
        if buffer.gap_ns is not None:
            if event.time_ns < buffer.gap_ns or (not buffer.observations and not snapshot):
                return False
        if buffer.observations:
            watermark = buffer.observations[-1]
            if observation.sequence <= watermark.sequence or event.time_ns < watermark.event.time_ns:
                return False
            if stream.kind != "quote" and event.time_ns == watermark.event.time_ns:
                return False
            if stream.kind == "candle" and event.time_ns - watermark.event.time_ns > HOUR:
                buffer = _Buffer()
                self._buffers[stream] = buffer
        if len(buffer.observations) == STREAM_CAPACITY:
            buffer.evicted_ns = buffer.observations.popleft().event.time_ns
        buffer.observations.append(observation)
        return True

    def gap(self, stream: Stream, received_ns: int) -> None:
        self._buffer(stream)
        self._advance(received_ns)
        self._buffers[stream] = _Buffer(gap_ns=received_ns)

    def evaluate(self, group_name: str, hour_ns: int, cutoff_ns: int) -> Evaluation:
        if group_name not in self._groups:
            raise ValueError("Expected a declared strategy group")
        if not _bounded_int(hour_ns, cutoff_ns, minimum=HOUR) or hour_ns % HOUR:
            raise ValueError("Expected an hourly boundary at or before the decision cutoff")
        previous = self._last.get(group_name)
        if previous is not None and hour_ns < previous.hour_ns:
            raise ValueError("Expected hourly triggers in chronological order")
        self._advance(cutoff_ns)
        if previous is not None and hour_ns == previous.hour_ns:
            return Evaluation(previous, reason="duplicate_trigger")

        group = self._groups[group_name]
        windows = tuple(
            self._buffers[spec.stream].window(spec, hour_ns, cutoff_ns, trigger=spec.name == group.trigger)
            for spec in group.inputs
        )
        latest = max(
            (
                window.observations[-1].event.time_ns
                for spec, window in zip(group.inputs, windows, strict=True)
                if spec.required and window.observations
            ),
            default=None,
        )
        if latest is not None:
            windows = tuple(
                replace(window, observations=(), missing="skew")
                if window.observations and abs(latest - window.observations[-1].event.time_ns) > group.max_skew_ns
                else window
                for window in windows
            )
        snapshot_id = _digest("snapshot-v1", asdict(group), hour_ns, cutoff_ns, [asdict(window) for window in windows])
        snapshot = Snapshot(snapshot_id, cutoff_ns, hour_ns, windows)
        self._last[group_name] = snapshot

        for spec, window in zip(group.inputs, windows, strict=True):
            if spec.required and window.missing is not None:
                return Evaluation(snapshot, reason="required_input")
            if spec.name == group.trigger and window.observations[-1].event.time_ns != hour_ns:
                return Evaluation(snapshot, reason="trigger_missing")
        return Evaluation(snapshot, decision_id=_digest("decision-v1", group.name, snapshot_id))
