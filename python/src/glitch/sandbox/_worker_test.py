from __future__ import annotations

import ctypes
import hashlib
import json
import os
import sys

import pytest

from glitch.sandbox._worker import _allowed_syscalls, _compound


@pytest.fixture
def seccomp() -> ctypes.CDLL:
    if sys.platform != "linux":
        pytest.skip("The strategy worker requires Linux")
    try:
        return ctypes.CDLL("libseccomp.so.2")
    except OSError as error:
        pytest.skip(f"The strategy worker requires libseccomp: {error}")


@pytest.mark.parametrize("machine", [None, "x86_64", "aarch64"], ids=["native", "x86_64", "aarch64"])
def test_worker_filter_names_resolve_for_architecture(seccomp: ctypes.CDLL, machine: str | None) -> None:
    seccomp.seccomp_arch_resolve_name.argtypes = [ctypes.c_char_p]
    seccomp.seccomp_arch_resolve_name.restype = ctypes.c_uint32
    seccomp.seccomp_syscall_resolve_name_arch.argtypes = [ctypes.c_uint32, ctypes.c_char_p]
    seccomp.seccomp_syscall_resolve_name_arch.restype = ctypes.c_int
    arch = 0
    if machine is not None:
        arch = seccomp.seccomp_arch_resolve_name(machine.encode())
        assert arch != 0

    names = [*_allowed_syscalls(machine if machine is not None else os.uname().machine), b"fcntl"]
    assert [name for name in names if seccomp.seccomp_syscall_resolve_name_arch(arch, name) < 0] == []


def test_worker_filter_rejects_unsupported_architecture() -> None:
    with pytest.raises(RuntimeError):
        _allowed_syscalls("unknown")


def _job(source: str, params: object = None) -> dict[str, object]:
    return {"version": 2, "source": source, "snapshot_id": "a" * 64, "decision_id": "b" * 64, "params": params}


def test_compound_worker_emits_bound_actions() -> None:
    source = """
if params is None:
    position("basket").open()
    position("independent").open()
else:
    position("basket").rebalance(params)
"""
    opened = _compound(_job(source))
    updated = _compound(_job(source, {"spot": 4000, "hedge": 2500, "yes": 0, "other": 2000}))
    assert opened == _compound(_job(source))
    assert updated == _compound(_job(source, {"other": 2000, "yes": 0, "hedge": 2500, "spot": 4000}))
    assert opened[:1] == updated[:1] == b"C"
    assert int.from_bytes(opened[1:5], "big") == len(opened[5:])
    assert json.loads(opened[5:]) == {
        "version": 2,
        "source_sha256": hashlib.sha256(source.encode()).hexdigest(),
        "snapshot_id": "a" * 64,
        "decision_id": "b" * 64,
        "actions": [
            {"group_key": "basket", "action": {"kind": "open"}},
            {"group_key": "independent", "action": {"kind": "open"}},
        ],
    }
    assert json.loads(updated[5:])["actions"] == [
        {
            "group_key": "basket",
            "action": {
                "kind": "rebalance",
                "targets": [
                    {"leg_key": "hedge", "allocation_bps": 2500},
                    {"leg_key": "other", "allocation_bps": 2000},
                    {"leg_key": "spot", "allocation_bps": 4000},
                    {"leg_key": "yes", "allocation_bps": 0},
                ],
            },
        }
    ]


@pytest.mark.parametrize(
    ("source", "message"),
    [
        ('position("basket").open()\ntarget = 1', "Scalar targets"),
        ('position("basket").reduce("hedge", 0.1)', "integer basis points"),
        ('for i in range(65): position("basket").open()', "Too many compound actions"),
        ("import socket", "Imports are disabled"),
    ],
)
def test_compound_worker_rejects_invalid_decisions(source: str, message: str) -> None:
    with pytest.raises(ValueError, match=message):
        _compound(_job(source))


def test_compound_worker_empty_decision_is_noop() -> None:
    assert json.loads(_compound(_job("pass"))[5:])["actions"] == []
