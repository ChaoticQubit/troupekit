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


def capped(base_url, db, key, cap=CAP_MICROS, **options):
    """Builds an agent on the stub vendor capped in a shared ledger period.

    Input: the stub URL, the ledger file, the period key, the cap and any
    other `spend_ledger` keyword. Output: the built agent.
    """
    return (
        troupekit.AgentBuilder("spender")
        .instructions("Help the user.")
        .model(SELECTOR)
        .catalog_toml(priced_catalog(base_url))
        .max_tokens(MAX_TOKENS)
        .spend_ledger(str(db), key, cap, **options)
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


def drain(agents):
    """Runs agents in turn until a run pauses.

    Input: the agents to alternate. Output: (recorded micros, the pause error).
    """
    recorded = 0
    for turn in range(RUNS_MAX):
        try:
            recorded += agents[turn % len(agents)].run_outcome("hi").usage.cost_usd_micros
        except troupekit.TroupekitError as error:
            return recorded, error
    raise AssertionError("the period cap never refused a run")


def test_two_agents_share_one_period_cap(stub, tmp_path):
    """Two agents on one ledger file and key share one period total.

    Input: a solo agent on one key, then two agents and a third on another key
    of the same SQLite file. Output: passes when the pair records no more than
    the solo agent, and the third agent pauses on its first run.
    """
    _, base_url = stub
    db = tmp_path / "spend.db"
    solo, solo_pause = drain([capped(base_url, db, "solo")])
    assert solo_pause.code == PAUSED
    assert 0 < solo <= CAP_MICROS
    recorded, paused = drain([capped(base_url, db, "period-1"), capped(base_url, db, "period-1")])
    assert paused.code == PAUSED
    assert 0 < recorded <= solo
    third = capped(base_url, db, "period-1")
    with pytest.raises(troupekit.TroupekitError) as again:
        third.run_outcome("hi")
    assert again.value.code == PAUSED



def test_zero_cap_is_refused_at_build(stub, tmp_path):
    """A zero cap is an invalid argument, not a panic.

    Input: a builder with a zero cap. Output: `TroupekitError` at build.
    """
    _, base_url = stub
    with pytest.raises(troupekit.TroupekitError) as excinfo:
        capped(base_url, tmp_path / "spend.db", "period-1", cap=0)
    assert excinfo.value.code == INVALID_ARGUMENT


def test_hold_ms_keyword_is_accepted_and_zero_is_refused(stub, tmp_path):
    """`hold_ms` is optional; a positive value builds and zero is refused.

    Input: builders with `hold_ms` of two hours and of zero. Output: the first
    builds and runs, the second raises `TroupekitError` at build.
    """
    _, base_url = stub
    db = tmp_path / "spend.db"
    agent = capped(base_url, db, "period-hold", hold_ms=7_200_000)
    assert agent.run_outcome("hi").usage.cost_usd_micros > 0
    with pytest.raises(troupekit.TroupekitError) as excinfo:
        capped(base_url, db, "period-hold", hold_ms=0)
    assert excinfo.value.code == INVALID_ARGUMENT
