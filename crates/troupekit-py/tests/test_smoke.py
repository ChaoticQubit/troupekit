import pathlib
import re
import sys

import pytest

import troupekit


def test_version_is_exported():
    """The Python package exports `version` from the native module.

    Input: the installed `troupekit` package. Output: passes when `version()`
    returns a non-empty semantic version string equal to the native module's.
    """
    value = troupekit.version()
    assert isinstance(value, str)
    assert re.fullmatch(r"\d+\.\d+\.\d+", value)
    assert value == troupekit._troupekit.version()


@pytest.mark.parametrize(
    ("path", "reason"),
    [
        ("spend.db", "E2E_SPEND_DB must be an absolute path, got spend.db"),
        (__file__ + " ", "E2E_SPEND_DB must not start or end with whitespace"),
        (__file__ + "\n", "E2E_SPEND_DB must not start or end with whitespace"),
        (" " + __file__, "E2E_SPEND_DB must not start or end with whitespace"),
    ],
)
def test_real_suite_refuses_an_ambiguous_spend_ledger_path(monkeypatch, path, reason):
    """The paid Python rows open only the file every other language opens.

    Input: the real-suite `capped` helper with a model key and a relative or
    padded `E2E_SPEND_DB`. Output: passes when it fails before the builder gets a
    ledger.
    """
    monkeypatch.setattr(sys, "dont_write_bytecode", True)
    monkeypatch.syspath_prepend(str(pathlib.Path(__file__).parent / "real"))
    for name in ("GITHUB_ACTIONS", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "RUNNER_TEMP"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("ANTHROPIC_API_KEY", "test-key")
    monkeypatch.setenv("E2E_SPEND_DB", path)
    monkeypatch.setenv("E2E_RUN_KEY", "1-1")
    import test_real_model

    ledgers = []

    class Builder:
        def spend_ledger(self, *args, **kwargs):
            ledgers.append(args)
            return self

    with pytest.raises(pytest.fail.Exception, match=reason):
        test_real_model.capped(Builder())
    assert ledgers == []


@pytest.mark.parametrize("run_key", ["1-1 ", "1-1\n", " 1-1"])
def test_real_suite_refuses_a_padded_run_key(monkeypatch, run_key):
    """A padded run key would open a second period with its own cap.

    Input: the real-suite `capped` helper with a model key and a padded
    `E2E_RUN_KEY`. Output: passes when it fails before the builder gets a
    ledger.
    """
    monkeypatch.setattr(sys, "dont_write_bytecode", True)
    monkeypatch.syspath_prepend(str(pathlib.Path(__file__).parent / "real"))
    for name in ("GITHUB_ACTIONS", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "RUNNER_TEMP"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("ANTHROPIC_API_KEY", "test-key")
    monkeypatch.setenv("E2E_SPEND_DB", __file__)
    monkeypatch.setenv("E2E_RUN_KEY", run_key)
    import test_real_model

    ledgers = []

    class Builder:
        def spend_ledger(self, *args, **kwargs):
            ledgers.append(args)
            return self

    with pytest.raises(pytest.fail.Exception, match="E2E_RUN_KEY must not start or end with whitespace"):
        test_real_model.capped(Builder())
    assert ledgers == []
