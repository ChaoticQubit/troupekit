import pathlib
import sys

import pytest

import troupekit

sys.path.insert(0, str(pathlib.Path(__file__).parent))
import stub_server

SELECTOR = f"{stub_server.VENDOR_ID}/{stub_server.MODEL_ID}"
ANSWER = ["Hello", " from", " the stub"]
PAUSED = 12
INVALID_ARGUMENT = 16
RUNS_MAX = 1000
CAP_MICROS = 3200
MAX_TOKENS = 10


def priced_catalog(base_url):
    """Builds the stub catalog priced at one micro per token.

    Input: the stub base URL. Output: catalog TOML text where every token
    costs one millionth of a US dollar, so each stub reply is billed. The
    vendor carries a price source, so the price counts as verified.
    """
    return (
        stub_server.catalog_for(base_url)
        .replace("input_usd_micros_per_mtok = 0", "input_usd_micros_per_mtok = 1000000")
        .replace("output_usd_micros_per_mtok = 0", "output_usd_micros_per_mtok = 1000000")
        .replace('auth = "none"', 'auth = "none"\nprice_source = "https://example.com/prices"')
    )


def capped(base_url, db, key, cap=CAP_MICROS):
    """Builds an agent on the stub vendor capped in a shared ledger period.

    Input: the stub URL, the ledger file, the period key and the cap.
    Output: the built agent.
    """
    return (
        troupekit.AgentBuilder("spender")
        .instructions("Help the user.")
        .model(SELECTOR)
        .catalog_toml(priced_catalog(base_url))
        .max_tokens(MAX_TOKENS)
        .spend_ledger(str(db), key, cap)
        .build()
    )


@pytest.fixture
def stub():
    """Runs one stub vendor that answers ANSWER; stops it afterwards.

    Input: none. Output: (state, base_url).
    """
    server, state, base_url = stub_server.start(ANSWER)
    yield state, base_url
    server.shutdown()


def test_two_agents_share_one_period_cap(stub, tmp_path):
    """Two agents on one ledger file and key stop at the period cap.

    Input: two built agents over one SQLite file and one key. Output: passes
    when later runs pause on the budget and the recorded total is within the
    cap.
    """
    _, base_url = stub
    db = tmp_path / "spend.db"
    agents = [capped(base_url, db, "period-1"), capped(base_url, db, "period-1")]
    recorded = 0
    paused = None
    for turn in range(RUNS_MAX):
        try:
            recorded += agents[turn % 2].run_outcome("hi").usage.cost_usd_micros
        except troupekit.TroupekitError as error:
            paused = error
            break
    assert paused is not None, "the period cap never refused a run"
    assert paused.code == PAUSED
    assert 0 < recorded <= CAP_MICROS


def test_zero_cap_is_refused_at_build(stub, tmp_path):
    """A zero cap is an invalid argument, not a panic.

    Input: a builder with a zero cap. Output: `TroupekitError` at build.
    """
    _, base_url = stub
    with pytest.raises(troupekit.TroupekitError) as excinfo:
        capped(base_url, tmp_path / "spend.db", "period-1", cap=0)
    assert excinfo.value.code == INVALID_ARGUMENT
