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


def test_real_suite_refuses_a_relative_spend_ledger_path(monkeypatch):
    """The paid Python rows never open a ledger under the working directory.

    Input: the real-suite `capped` helper with a model key and a relative
    `E2E_SPEND_DB`. Output: passes when it fails before the builder gets a
    ledger.
    """
    monkeypatch.setattr(sys, "dont_write_bytecode", True)
    monkeypatch.syspath_prepend(str(pathlib.Path(__file__).parent / "real"))
    for name in ("GITHUB_ACTIONS", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "RUNNER_TEMP"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("ANTHROPIC_API_KEY", "test-key")
    monkeypatch.setenv("E2E_SPEND_DB", "spend.db")
    monkeypatch.setenv("E2E_RUN_KEY", "1-1")
    import test_real_model

    ledgers = []

    class Builder:
        def spend_ledger(self, *args, **kwargs):
            ledgers.append(args)
            return self

    with pytest.raises(pytest.fail.Exception, match="E2E_SPEND_DB must be an absolute path, got spend.db"):
        test_real_model.capped(Builder())
    assert ledgers == []
