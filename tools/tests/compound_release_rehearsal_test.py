from tools.compound_release_rehearsal import FIXTURES, fixture_status


def test_rehearsal_runs_each_disable_fixture_once() -> None:
    registered = [(fixture.crate, fixture.suite, fixture.test) for fixture in FIXTURES]
    for expected in (
        ("glitch-journal", "synthetic_execution", "admits_one_effect_and_denies_reuse_outside_the_reviewed_scope"),
        ("glitch-journal", "compound_recovery", "compound_legs_hold_partial_success_and_never_double_a_timed_out_leg"),
    ):
        assert registered.count(expected) == 1


def test_a_successful_process_must_run_the_named_fixture() -> None:
    assert fixture_status(0, "test result: ok. 0 passed", "recovery") == "missing"
    assert fixture_status(0, "test other_recovery ... ok", "recovery") == "missing"
    assert fixture_status(0, "test recovery ... ignored", "recovery") == "missing"
    assert fixture_status(0, "test recovery ... ok", "recovery") == "passed"


def test_nonzero_process_status_blocks_fixture_evidence() -> None:
    assert fixture_status(101, "test recovery ... ok", "recovery") == "failed"
