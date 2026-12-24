from __future__ import annotations

import ast
import builtins
import ctypes
import errno
import fcntl
import hashlib
import json
import math
import os
import resource
import sys
from array import array
from collections import deque
from collections.abc import Iterator, Mapping, Sequence
from dataclasses import dataclass
from decimal import Decimal
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from glitch.sandbox._events import Event
    from glitch.techniques._inputs import Batch

SCMP_ACT_ERRNO = 0x00050000
SCMP_ACT_ALLOW = 0x7FFF0000
SCMP_CMP_EQ = 4
LANDLOCK_CREATE_RULESET_VERSION = 1
LANDLOCK_RULE_PATH_BENEATH = 1
LANDLOCK_ACCESS_FS_READ_FILE = 1 << 2
LANDLOCK_ACCESS_FS_READ_DIR = 1 << 3
LANDLOCK_ABI3_ACCESS_FS_ALL = (1 << 15) - 1


@dataclass(frozen=True, slots=True)
class Candle:
    start_ms: int
    end_ms: int
    open: Decimal
    high: Decimal
    low: Decimal
    close: Decimal


@dataclass(frozen=True, slots=True)
class Funding:
    time_ms: int
    rate: Decimal


class _ArgCompare(ctypes.Structure):
    _fields_ = [
        ("arg", ctypes.c_uint),
        ("op", ctypes.c_uint),
        ("datum_a", ctypes.c_uint64),
        ("datum_b", ctypes.c_uint64),
    ]


class _PathBeneath(ctypes.Structure):
    _pack_ = 1
    _fields_ = [("allowed_access", ctypes.c_uint64), ("parent_fd", ctypes.c_int32)]


def _restrict_filesystem(seccomp: ctypes.CDLL) -> None:
    libc = ctypes.CDLL(None, use_errno=True)
    libc.syscall.restype = ctypes.c_long

    def syscall(name: bytes) -> int:
        number = int(seccomp.seccomp_syscall_resolve_name(name))
        if number < 0:
            raise RuntimeError(f"Could not resolve {name.decode()}")
        return number

    create = syscall(b"landlock_create_ruleset")
    add_rule = syscall(b"landlock_add_rule")
    restrict_self = syscall(b"landlock_restrict_self")
    if libc.syscall(create, None, 0, LANDLOCK_CREATE_RULESET_VERSION) < 3:
        raise RuntimeError("Strategy worker requires Landlock ABI 3 or later")

    read_access = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR
    handled = ctypes.c_uint64(LANDLOCK_ABI3_ACCESS_FS_ALL)
    ruleset = libc.syscall(create, ctypes.byref(handled), ctypes.sizeof(handled), 0)
    if ruleset < 0:
        raise OSError(ctypes.get_errno(), "Could not create the strategy filesystem ruleset")
    try:
        paths = {Path(path).resolve(strict=True) for path in ("/app", "/usr/local/lib", "/lib", "/usr/lib")}
        for path in sorted(paths):
            directory = os.open(path, os.O_PATH | os.O_DIRECTORY | os.O_NOFOLLOW)
            try:
                rule = _PathBeneath(read_access, directory)
                if libc.syscall(add_rule, ruleset, LANDLOCK_RULE_PATH_BENEATH, ctypes.byref(rule), 0) != 0:
                    raise OSError(ctypes.get_errno(), "Could not authorize the strategy runtime files")
            finally:
                os.close(directory)
        if libc.syscall(restrict_self, ruleset, 0) != 0:
            raise OSError(ctypes.get_errno(), "Could not enforce the strategy filesystem ruleset")
    finally:
        os.close(ruleset)


def _allowed_syscalls(machine: str) -> list[bytes]:
    common = b"""
        read write readv writev close lseek pread64 pwrite64
        fstat newfstatat statx getdents64 openat faccessat faccessat2
        readlinkat getcwd chdir fchdir
        dup dup3
        mmap munmap mprotect mremap madvise brk
        clock_gettime clock_getres clock_nanosleep nanosleep gettimeofday
        futex rt_sigaction rt_sigprocmask rt_sigreturn sigaltstack restart_syscall
        getrandom getpid gettid getppid getuid geteuid getgid getegid uname
        exit exit_group
    """.split()
    if machine == "x86_64":
        return common + b"stat lstat access readlink dup2".split()
    if machine == "aarch64":
        return common
    raise RuntimeError(f"Unsupported sandbox architecture: {machine}")


def _restrict() -> None:
    for kind, limit in (
        (resource.RLIMIT_CPU, 2),
        (resource.RLIMIT_AS, 128 * 1024 * 1024),
        (resource.RLIMIT_NPROC, 1),
        (resource.RLIMIT_FSIZE, 1024 * 1024),
        (resource.RLIMIT_CORE, 0),
        (resource.RLIMIT_NOFILE, 64),
    ):
        resource.setrlimit(kind, (limit, limit))

    seccomp = ctypes.CDLL("libseccomp.so.2")
    seccomp.seccomp_init.argtypes = [ctypes.c_uint32]
    seccomp.seccomp_init.restype = ctypes.c_void_p
    seccomp.seccomp_rule_add.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int, ctypes.c_uint]
    seccomp.seccomp_rule_add_array.argtypes = [
        ctypes.c_void_p,
        ctypes.c_uint32,
        ctypes.c_int,
        ctypes.c_uint,
        ctypes.POINTER(_ArgCompare),
    ]
    seccomp.seccomp_rule_add_array.restype = ctypes.c_int
    seccomp.seccomp_syscall_resolve_name.argtypes = [ctypes.c_char_p]
    seccomp.seccomp_syscall_resolve_name.restype = ctypes.c_int
    _restrict_filesystem(seccomp)
    seccomp.seccomp_load.argtypes = [ctypes.c_void_p]
    seccomp.seccomp_release.argtypes = [ctypes.c_void_p]
    seccomp.seccomp_release.restype = None
    context = seccomp.seccomp_init(SCMP_ACT_ERRNO | errno.EPERM)
    if not context:
        raise RuntimeError("Could not initialize sandbox syscall filter")
    try:
        allow = SCMP_ACT_ALLOW
        for name in _allowed_syscalls(os.uname().machine):
            number = int(seccomp.seccomp_syscall_resolve_name(name))
            if number < 0 or seccomp.seccomp_rule_add(context, allow, number, 0):
                raise RuntimeError(f"Could not configure sandbox syscall filter for {name.decode()}")
        # Descriptor queries are enough for the worker. Mutating commands can
        # register async signals for the parent via the shared pipe.
        number = seccomp.seccomp_syscall_resolve_name(b"fcntl")
        if number < 0:
            raise RuntimeError("Could not resolve fcntl for the sandbox syscall filter")
        for command in (fcntl.F_GETFD, fcntl.F_GETFL):
            condition = _ArgCompare(1, SCMP_CMP_EQ, command, 0)
            if seccomp.seccomp_rule_add_array(context, allow, number, 1, ctypes.byref(condition)):
                raise RuntimeError("Could not configure sandbox fcntl restrictions")
        if seccomp.seccomp_load(context):
            raise RuntimeError("Could not load sandbox syscall filter")
    finally:
        seccomp.seccomp_release(context)


_SAFE_BUILTINS = {
    name: vars(builtins)[name]
    for name in (
        "__build_class__ abs all any bool dict enumerate filter float int isinstance iter len list map max min next "
        "object range reversed round set sorted str sum tuple zip ArithmeticError AssertionError Exception IndexError "
        "KeyError TypeError ValueError ZeroDivisionError"
    ).split()
}
_MATH = "ceil floor sqrt exp log log10 isfinite isclose fabs fsum pi e".split()
_SYNTAX = (
    ast.Module,
    ast.FunctionDef,
    ast.ClassDef,
    ast.Return,
    ast.Assign,
    ast.AugAssign,
    ast.AnnAssign,
    ast.For,
    ast.While,
    ast.If,
    ast.Match,
    ast.Raise,
    ast.Try,
    ast.Assert,
    ast.Expr,
    ast.Pass,
    ast.Break,
    ast.Continue,
    ast.BoolOp,
    ast.NamedExpr,
    ast.BinOp,
    ast.UnaryOp,
    ast.Lambda,
    ast.IfExp,
    ast.Dict,
    ast.Set,
    ast.ListComp,
    ast.SetComp,
    ast.DictComp,
    ast.GeneratorExp,
    ast.Compare,
    ast.Call,
    ast.FormattedValue,
    ast.JoinedStr,
    ast.Constant,
    ast.Attribute,
    ast.Subscript,
    ast.Starred,
    ast.Name,
    ast.List,
    ast.Tuple,
    ast.Slice,
    ast.expr_context,
    ast.boolop,
    ast.operator,
    ast.unaryop,
    ast.cmpop,
    ast.comprehension,
    ast.ExceptHandler,
    ast.arguments,
    ast.arg,
    ast.keyword,
    ast.match_case,
    ast.MatchValue,
    ast.MatchSingleton,
    ast.MatchSequence,
    ast.MatchMapping,
    ast.MatchStar,
    ast.MatchAs,
    ast.MatchOr,
)
_MEMBERS = set(_MATH) | set(
    "time_ns kind detail price size bid ask order_id "
    "asset venue candles funding validate_closes start_ms end_ms time_ms rate open high low close "
    "append appendleft extend extendleft pop popleft clear copy count index reverse sort add discard remove "
    "get items keys values update setdefault is_finite is_nan sqrt quantize to_integral_value ready value reset".split()
)


class _View(Sequence[Any]):
    __slots__ = ("_items",)

    def __init__(self, items: list[Any]) -> None:
        self._items = items

    def __getitem__(self, index: Any) -> Any:
        return self._items[index]

    def __len__(self) -> int:
        return len(self._items)

    def __iter__(self) -> Iterator[Any]:
        return iter(self._items)


def _binder(node: ast.AST) -> str | None:
    if isinstance(node, (ast.MatchAs, ast.MatchStar, ast.ExceptHandler, ast.FunctionDef, ast.ClassDef)):
        return node.name
    if isinstance(node, ast.MatchMapping):
        return node.rest
    if isinstance(node, (ast.arg, ast.keyword)):
        return node.arg
    return None


def _strategy_tree(source: str, *, compound: bool = False) -> ast.Module:
    if not isinstance(source, str) or len(source) > 65536:
        raise ValueError("Expected strategy source up to 65536 characters")
    from glitch.sandbox._events import reject_legacy_format

    tree = ast.parse(source, "<strategy>")
    reject_legacy_format(tree)
    members = _MEMBERS | {"reduce", "close_leg", "rebalance"} if compound else _MEMBERS
    methods = {
        method.name
        for cls in ast.walk(tree)
        if isinstance(cls, ast.ClassDef)
        for method in cls.body
        if isinstance(method, ast.FunctionDef) and method.name not in members
    }
    allowed = members | methods
    for node in ast.walk(tree):
        problem = ""
        if isinstance(node, (ast.Import, ast.ImportFrom)):
            problem = "Imports are disabled. Use the supplied strategy context."
        elif not isinstance(node, _SYNTAX):
            problem = f"{type(node).__name__} is outside the strategy context."
        elif (binder := _binder(node)) is not None and binder.startswith("__"):
            problem = "Names starting with two underscores are reserved."
        elif isinstance(node, ast.Name) and (
            node.id.startswith("__")
            or (node.id in vars(builtins) and node.id not in _SAFE_BUILTINS and node.id != "type")
        ):
            problem = "Use only supplied helpers and local variables."
        elif isinstance(node, ast.Attribute) and (
            node.attr.startswith("_") or node.attr not in allowed or not isinstance(node.ctx, ast.Load)
        ):
            problem = "Use public strategy methods and supplied data fields."
        elif isinstance(node, (ast.ClassDef, ast.FunctionDef)) and (
            node.name.startswith("__") or node.decorator_list or node.type_params
        ):
            problem = "Use plain classes and functions."
        elif isinstance(node, ast.ClassDef) and (node.bases or node.keywords):
            problem = "Class inheritance and metaclasses are disabled."
        if problem:
            raise ValueError(f"Strategy line {getattr(node, 'lineno', 1)}. {problem}")
    for node in ast.walk(tree):
        if isinstance(node, ast.ClassDef):
            for method in node.body:
                if isinstance(method, ast.FunctionDef) and method.name in methods:
                    method.name = "_strategy_" + method.name
        elif isinstance(node, ast.Attribute) and node.attr in methods:
            node.attr = "_strategy_" + node.attr
    return tree


def _value_type(value: object) -> type[object]:
    if type(value) not in (bool, int, float, str, list, dict, Decimal, type(None)):
        raise ValueError("Expected a parameter value or price")
    return type(value)


def _signals(source: str, batch: Batch, params: object, events: list[Event] | None = None) -> array[int]:
    from glitch.sandbox._events import MS, Event, declarations
    from glitch.sandbox._indicators import Atr, Ema, RollingZScore, Rsi, SessionVwap
    from glitch.techniques._inputs import Batch, FundingEvent

    tree = _strategy_tree(source)
    schedule, limits = declarations(tree)
    code = compile(tree, "<strategy>", "exec")
    hourly = events is None
    if events is None:
        schedule.check_hourly()
        batch.validate_closes()
        events = [
            Event(bar.end_ms * MS, "candle", "1h", bar.close, opening=bar.open, peak=bar.high, trough=bar.low)
            for bar in batch.candles
            if isinstance(bar, Candle)
        ]
        if len(events) != len(batch.candles):
            raise ValueError("Expected hourly candles")
    history: list[Event] = []
    known: list[FundingEvent] = []
    visible = Batch(_View(history), _View(known), batch.asset, batch.venue)
    state: dict[str, object] = {}
    position = 0
    result = array("b")
    scope: dict[str, object] = {
        "__name__": "authored_strategy",
        "__builtins__": _SAFE_BUILTINS.copy(),
        "array": array,
        "Decimal": Decimal,
        "deque": deque,
        "math": SimpleNamespace(**{name: vars(math)[name] for name in _MATH}),
        "type": _value_type,
        "Batch": Batch,
        "Candle": Candle,
        "Funding": Funding,
        "FundingEvent": FundingEvent,
        "Mapping": Mapping,
        "Ema": Ema,
        "SessionVwap": SessionVwap,
        "Rsi": Rsi,
        "Atr": Atr,
        "RollingZScore": RollingZScore,
        "batch": visible,
        "params": params,
    }
    previous = -1
    last_tick = -1
    for event in events:
        if event.time_ns < previous:
            raise ValueError("Expected chronological events")
        observed = event
        if hourly and schedule.kind != "candle":
            matched = schedule.due(event.time_ns)
            event = Event(event.time_ns, "clock", "", event.price)
        else:
            matched = schedule.matches(event)
        if matched and schedule.kind in ("cron", "interval"):
            matched = event.time_ns != last_tick
            last_tick = event.time_ns
        previous = event.time_ns
        if hourly or matched:
            position = limits.touch(observed, position)
        if not matched:
            result.append(position if hourly else 2)
            continue
        while len(known) < len(batch.funding) and batch.funding[len(known)].time_ms * MS < event.time_ns:
            known.append(batch.funding[len(known)])
        i = len(history)
        history.append(event)
        if i < schedule.warmup:
            result.append(0 if hourly else 2)
            continue
        local = scope.copy()
        local.update(
            event=event,
            candle=event,
            history=visible.candles,
            candles=visible.candles,
            i=i,
            state=state,
            position=position,
            long=False,
            short=False,
        )
        exec(code, local)
        target = local.get("target")
        if type(target) is not int or target not in (-1, 0, 1):
            raise ValueError("Set target to -1, 0 or 1 on every trigger")
        position = limits.apply(observed, position, target)
        result.append(position)
    return result


def _compound(job: object) -> bytes:
    if __name__ == "__main__" and not TYPE_CHECKING:
        from runner._protocol import (
            COMPOUND_HEADER,
            COMPOUND_TAG,
            COMPOUND_VERSION,
            MAX_ACTIONS,
            MAX_DECISION_BYTES,
            compound_job,
        )
    else:
        from glitch.sandbox._protocol import (
            COMPOUND_HEADER,
            COMPOUND_TAG,
            COMPOUND_VERSION,
            MAX_ACTIONS,
            MAX_DECISION_BYTES,
            compound_job,
        )

    source, snapshot, decision, params = compound_job(job)
    actions: list[dict[str, object]] = []

    def key(value: str) -> str:
        if (
            type(value) is not str
            or not 1 <= len(value) <= 128
            or not all(char.isascii() and (char.isalnum() or char in "_-.:/") for char in value)
        ):
            raise ValueError("Expected an ASCII group or leg key")
        return value

    def bps(value: int, minimum: int) -> int:
        if type(value) is not int or not minimum <= value <= 10_000:
            raise ValueError("Expected integer basis points in range")
        return value

    def position(name: str) -> object:
        group_key = key(name)

        def emit(kind: str, **fields: object) -> None:
            if len(actions) >= MAX_ACTIONS:
                raise ValueError("Too many compound actions")
            actions.append({"group_key": group_key, "action": {"kind": kind, **fields}})

        def rebalance(targets: dict[str, int]) -> None:
            if type(targets) is not dict or not 1 <= len(targets) <= 8:
                raise ValueError("Expected 1 to 8 leg targets")
            rows = [{"leg_key": key(leg), "allocation_bps": bps(size, 0)} for leg, size in targets.items()]
            rows.sort(key=lambda row: str(row["leg_key"]))
            emit("rebalance", targets=rows)

        return SimpleNamespace(
            open=lambda: emit("open"),
            close=lambda: emit("close_group"),
            close_leg=lambda leg: emit("close_leg", leg_key=key(leg)),
            reduce=lambda leg, fraction_bps: emit("reduce", leg_key=key(leg), fraction_bps=bps(fraction_bps, 1)),
            rebalance=rebalance,
        )

    scope: dict[str, object] = {
        "__name__": "authored_strategy",
        "__builtins__": _SAFE_BUILTINS.copy(),
        "params": params,
        "position": position,
    }
    exec(compile(_strategy_tree(source, compound=True), "<strategy>", "exec"), scope)
    if "target" in scope:
        raise ValueError("Scalar targets are disabled in compound decisions")
    output = json.dumps(
        {
            "version": COMPOUND_VERSION,
            "source_sha256": hashlib.sha256(source.encode()).hexdigest(),
            "snapshot_id": snapshot,
            "decision_id": decision,
            "actions": actions,
        },
        separators=(",", ":"),
        sort_keys=True,
    ).encode()
    if len(output) > MAX_DECISION_BYTES:
        raise ValueError("Compound decision exceeds its byte limit")
    return COMPOUND_HEADER.pack(COMPOUND_TAG, len(output)) + output


def _main() -> None:
    _restrict()
    os.environ.clear()
    sys.path.insert(0, "/app")
    from glitch.sandbox._events import read_event
    from glitch.techniques._inputs import Batch

    if TYPE_CHECKING:
        from glitch.sandbox._protocol import market_identity, read_job
    else:
        from runner._protocol import market_identity, read_job

    job = read_job(sys.stdin.buffer.read())
    if isinstance(job, dict):
        sys.stdout.buffer.write(_compound(job))
        return
    if not isinstance(job, list):
        raise ValueError("Expected a legacy job array")
    source, bars, funding, params, *extra = job
    asset, venue = market_identity(extra)
    stream = None
    if bars and isinstance(bars[0], dict):
        if funding:
            raise ValueError("Funding is only available for hourly archives")
        stream = [read_event(row) for row in bars]
        bars = []
    candles = tuple(
        Candle(start, start + 3_600_000, Decimal(open_), Decimal(high), Decimal(low), Decimal(close))
        for start, open_, high, low, close in bars
    )
    events = tuple(Funding(time_ms, Decimal(rate)) for time_ms, rate in funding)
    result = _signals(source, Batch(candles, events, asset, venue), params, stream)
    sys.stdout.buffer.write(b"S" + result.tobytes())


if __name__ == "__main__":
    if __file__ != "/app/worker.py" or not sys.flags.isolated or not sys.flags.no_site:
        raise SystemExit("The strategy worker must be launched by the sandbox runner")
    _main()
