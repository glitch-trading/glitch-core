from tools.compound_release_rehearsal import fixture_status


def test_a_successful_process_must_run_the_named_fixture() -> None:
    assert fixture_status(0, "test result: ok. 0 passed", "recovery") == "missing"
    assert fixture_status(0, "test other_recovery ... ok", "recovery") == "missing"
    assert fixture_status(0, "test recovery ... ignored", "recovery") == "missing"
    assert fixture_status(0, "test recovery ... ok", "recovery") == "passed"


def test_nonzero_process_status_blocks_fixture_evidence() -> None:
    assert fixture_status(101, "test recovery ... ok", "recovery") == "failed"
