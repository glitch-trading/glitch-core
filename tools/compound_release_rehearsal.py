from __future__ import annotations

import hashlib
import json
import subprocess
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from time import perf_counter


@dataclass(frozen=True)
class Fixture:
    crate: str
    suite: str
    test: str
    scope: str
    operation: str
    failure: str
    owner: str


FIXTURES = (
    Fixture(
        "glitch-exec-hl",
        "reduce_ioc",
        "timeout_survives_restart_and_can_only_be_reconciled_by_client_id",
        "Hyperliquid / testnet binding / BTC perpetual",
        "reduce-only IOC and lookup",
        "unknown acknowledgement, lookup partition, retry and restart",
        "execution maintainer",
    ),
    Fixture(
        "glitch-exec-hl",
        "reduce_ioc",
        "rejects_bad_inputs_before_recording_or_dispatching",
        "Hyperliquid / testnet binding / BTC perpetual",
        "preflight",
        "stale snapshot, wrong binding or invalid exit",
        "execution maintainer",
    ),
    Fixture(
        "glitch-exec-hl",
        "baseline",
        "restart_and_strategy_switch_share_the_same_pin",
        "Hyperliquid / mainnet binding / perpetuals",
        "daily loss baseline",
        "restart and strategy change",
        "risk maintainer",
    ),
    Fixture(
        "glitch-exec-pm",
        "prepare",
        "reserves_limit_notional_and_conservative_fee_for_both_sides",
        "Polymarket / offline / BTC up-down",
        "prepare FOK and calculate reserve",
        "none; preparation only",
        "outcome adapter maintainer",
    ),
    Fixture(
        "glitch-exec-pm",
        "prepare",
        "rejects_stale_future_wrong_token_and_one_sided_books",
        "Polymarket / offline / BTC up-down",
        "prepare FOK",
        "stale quote, wrong token or incomplete book",
        "outcome adapter maintainer",
    ),
    Fixture(
        "glitch-journal",
        "compound_recovery",
        "separate_journals_preserve_partial_acknowledgement_and_dual_rejection",
        "two venue bindings / offline / BTC perpetual and up-down",
        "record, halt and inspect",
        "partial acknowledgement, dual rejection and restart",
        "journal maintainer",
    ),
    Fixture(
        "glitch-journal",
        "compound_recovery",
        "compound_legs_hold_partial_success_and_never_double_a_timed_out_leg",
        "two venue bindings / offline / BTC perpetual and up-down basket",
        "attempt legs, halt both bindings, restart and reconcile",
        "one leg filled with the other unknown, timeout retry, global disable and late cancellation",
        "journal maintainer",
    ),
    Fixture(
        "glitch-journal",
        "recovery",
        "kill_recovery",
        "journal / offline / perpetual intent",
        "persist and reopen",
        "interrupted writer and duplicate session on the same path",
        "journal maintainer",
    ),
    Fixture(
        "glitch-journal",
        "recovery",
        "restart_reconciles_before_snapshot_and_persists_mismatch",
        "journal / offline / perpetual intent",
        "reconcile and compare snapshot",
        "missing observation and state mismatch",
        "journal maintainer",
    ),
    Fixture(
        "glitch-journal",
        "compound_recovery",
        "stopped_journal_can_be_inventoried_from_a_read_only_copy",
        "journal / offline / perpetual intent",
        "inspect stopped journal copy and restart halted original",
        "read-only write rejection and unresolved acknowledgement at rollback",
        "journal maintainer",
    ),
    Fixture(
        "glitch-journal",
        "synthetic_execution",
        "admits_one_effect_and_denies_reuse_outside_the_reviewed_scope",
        "synthetic authorization / offline / one perpetual binding",
        "record exposure intent and inspect prior receipt",
        "shared journal disable, stale grant, restart and policy revision",
        "execution maintainer",
    ),
    Fixture(
        "glitch-risk",
        "paper_reservations",
        "releases_only_unused_funds_after_complete_terminal_accounting",
        "paper / offline / custody accounts",
        "hold and release basket reserves",
        "incomplete terminal accounting",
        "risk maintainer",
    ),
)

# keep: Mandatory gaps are explicit so running local fixtures cannot authorize execution.
GAPS = (
    (
        "Hyperliquid",
        "testnet",
        "BTC perpetual",
        "reduce-only IOC, cancel and reconcile",
        "authorized sandbox evidence missing; revoked credentials and real partition untested",
        "execution maintainer",
    ),
    (
        "Hyperliquid",
        "production",
        "native perpetuals",
        "open or increase exposure",
        "authorization and entry adapter qualification missing",
        "execution maintainer",
    ),
    (
        "Polymarket",
        "eligible sandbox",
        "BTC/ETH/SOL up-down",
        "submit, cancel and reconcile FOK",
        "independent transport and authorized sandbox evidence missing",
        "outcome adapter maintainer",
    ),
    (
        "Polymarket",
        "production",
        "BTC/ETH/SOL up-down",
        "submit and settle",
        "verified eligibility, execution and settlement evidence missing",
        "outcome adapter maintainer",
    ),
    (
        "combined",
        "offline integration",
        "perpetual and up-down",
        "dispatch and recover both legs",
        "no common executor; partial success, simultaneous rejection, stale balances and revoked credentials untested",
        "execution maintainer",
    ),
    (
        "combined",
        "offline integration",
        "perpetual and up-down",
        "disable, upgrade, restart and roll back",
        "global control, previous build, configuration upgrade, UI reset and venue obligation reconciliation untested",
        "operator",
    ),
    (
        "combined",
        "offline integration",
        "perpetual and up-down",
        "compare server and dashboard views",
        "timeline, aggregate cash, loss baselines, reservations, alert timing and escalation untested",
        "dashboard maintainer",
    ),
    (
        "combined",
        "offline integration",
        "perpetual and up-down",
        "review and sign off",
        "independent audit and approved operator runbook missing",
        "release owner",
    ),
)


def fixture_status(returncode: int, output: str, expected: str) -> str:
    if returncode:
        return "failed"
    if f"test {expected} ... ok" not in output.splitlines():
        return "missing"
    return "passed"


def run_fixture(root: Path, fixture: Fixture) -> dict[str, str | int]:
    started = perf_counter()
    try:
        result = subprocess.run(
            [
                "cargo",
                "test",
                "--locked",
                "--offline",
                "-p",
                fixture.crate,
                "--test",
                fixture.suite,
                "--color",
                "never",
                fixture.test,
                "--",
                "--exact",
                "--format",
                "pretty",
            ],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=600,
            check=False,
        )
        status = fixture_status(result.returncode, result.stdout, fixture.test)
    except (OSError, subprocess.TimeoutExpired):
        status = "failed"
    return {
        "scope": fixture.scope,
        "operation": fixture.operation,
        "failure_mode": fixture.failure,
        "evidence": "local fixture",
        "test": f"{fixture.crate}/{fixture.suite}/{fixture.test}",
        "status": status,
        "owner": fixture.owner,
        "test_duration_ms": int((perf_counter() - started) * 1000),
    }


def git(root: Path, *args: str) -> str:
    return subprocess.check_output(["git", *args], cwd=root, text=True).strip()


def main() -> int:
    root = Path(__file__).resolve().parents[1]
    revision = git(root, "rev-parse", "HEAD")
    if git(root, "status", "--porcelain"):
        raise SystemExit("Run from a clean checkout and write the report outside the checkout.")
    config = ["Cargo.lock", "rust-toolchain.toml", "tools/compound_release_rehearsal.py"]
    config.extend(sorted({f"crates/{row.crate}/tests/{row.suite}.rs" for row in FIXTURES}))
    digests = {name: hashlib.sha256((root / name).read_bytes()).hexdigest() for name in config}
    started = datetime.now(UTC)
    checks = [run_fixture(root, fixture) for fixture in FIXTURES]
    if git(root, "rev-parse", "HEAD") != revision or git(root, "status", "--porcelain"):
        raise SystemExit("Checkout changed during rehearsal. Discard this run.")
    gaps = [
        {
            "adapter": adapter,
            "network": network,
            "product": product,
            "operation": operation,
            "gap": reason,
            "evidence": "missing",
            "owner": owner,
        }
        for adapter, network, product, operation, reason, owner in GAPS
    ]
    failed = [check for check in checks if check["status"] != "passed"]
    report = {
        "revision": revision,
        "test_date_utc": started.isoformat(),
        "fixture_configuration_sha256": hashlib.sha256(json.dumps(digests, sort_keys=True).encode()).hexdigest(),
        "fixture_input_sha256": digests,
        "checks": checks,
        "blocking_checks": failed,
        "gaps": gaps,
        "decisions": {"Hyperliquid": "blocked", "Polymarket": "blocked", "combined": "blocked"},
        "offline_checks_passed": not failed,
    }
    print(json.dumps(report, indent=2))
    return int(bool(failed))


if __name__ == "__main__":
    raise SystemExit(main())
