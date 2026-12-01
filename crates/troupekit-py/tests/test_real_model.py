import inspect
import json
import os
import time

import pytest

import troupekit

KEY_ENV = "ANTHROPIC_API_KEY"
EVENTS_MAX = 10_000
PERSONA = """
name = "greeter"
display_name = "Greeter"
role = "Greets the user"
goal = "Answer with one short greeting"
instructions = "Greet the user by name in one short sentence."
model = "anthropic/claude-haiku-5-5"
max_turns = 2
max_tokens = 200

[budget]
run_usd = 0.05
"""


def record(feature, test, line, status, started):
    """Appends one result line for the public proof page.

    Input: the matrix feature id, the test name, the source line, the
    status and the start time. Output: none; writes only when E2E_RESULTS
    names a file.
    """
    path = os.environ.get("E2E_RESULTS")
    if not path:
        return
    row = {
        "feature": feature,
        "test": test,
        "source": f"crates/troupekit-py/tests/test_real_model.py:{line}",
        "mode": "online",
        "status": status,
        "duration_ms": int((time.monotonic() - started) * 1000),
        "cost_usd_micros": None,
    }
    with open(path, "a", encoding="utf-8") as out:
        out.write(json.dumps(row) + "\n")


def need_key(feature, test, line, started):
    """Skips without the key, or fails when the run requires Anthropic.

    Input: the row fields and the start time. Output: none; raises the
    pytest skip or failure.
    """
    if os.environ.get(KEY_ENV, "").strip():
        return
    required = os.environ.get("E2E_REQUIRE", "").split(",")
    if "anthropic" in required:
        record(feature, test, line, "fail", started)
        pytest.fail(f"{KEY_ENV} is required in this run and is not set")
    record(feature, test, line, "skip", started)
    pytest.skip(f"SKIP anthropic: {KEY_ENV} is not set")


def greeter():
    """Builds the persona agent a Python user writes, keyed from the env.

    Input: none. Output: a built `AgentHandle`.
    """
    return troupekit.AgentBuilder.from_toml(PERSONA).api_key_env(KEY_ENV).build()


def test_python_agent_answers_from_the_real_model():
    """A pip-installed wheel runs a TOML agent against the real model.

    Input: the persona, the Anthropic key. Output: passes when the answer
    names the user.
    """
    started = time.monotonic()
    line = inspect.currentframe().f_lineno
    need_key("bindings.python", "test_python_agent_answers_from_the_real_model", line, started)
    try:
        answer = greeter().run("Hi, I am Ada.")
        assert "Ada" in answer, answer
    except BaseException:
        record("bindings.python", "test_python_agent_answers_from_the_real_model", line, "fail", started)
        raise
    record("bindings.python", "test_python_agent_answers_from_the_real_model", line, "pass", started)


def test_python_stream_from_the_real_model():
    """Streaming from Python yields real text deltas, then the run's end.

    Input: the persona, the Anthropic key. Output: passes when deltas
    arrive, join to text naming the user, and the last event is
    `run_finished`.
    """
    started = time.monotonic()
    line = inspect.currentframe().f_lineno
    need_key("bindings.python", "test_python_stream_from_the_real_model", line, started)
    try:
        stream = greeter().stream("Hi, I am Grace.")
        kinds = []
        deltas = []
        for _ in range(EVENTS_MAX):
            event = stream.next()
            if event is None:
                break
            kinds.append(event.kind)
            if event.kind == "text_delta":
                deltas.append(event.text)
        else:
            pytest.fail("stream did not end within EVENTS_MAX events")
        assert deltas, kinds
        assert "Grace" in "".join(deltas), deltas
        assert kinds[-1] == "run_finished", kinds
    except BaseException:
        record("bindings.python", "test_python_stream_from_the_real_model", line, "fail", started)
        raise
    record("bindings.python", "test_python_stream_from_the_real_model", line, "pass", started)


HUNT_TURNS = 30
HUNTER = """
name = "hunter"
display_name = "Hunter"
role = "Follows hints"
goal = "Keep calling the hint tool"
instructions = "Call next_hint. Whenever it says not done, call it again. Never stop on your own."
model = "anthropic/claude-haiku-5-5"
max_turns = 30
max_tokens = 2000

[budget]
run_usd = 0.0013
"""


class HintTool:
    """A Python host tool for a hunt that never ends.

    Input: none. Output: `calls` counts the calls; every call asks the
    model to call again.
    """

    def __init__(self):
        self.calls = 0

    def name(self):
        """Returns the tool name the model calls. Output: `next_hint`."""
        return "next_hint"

    def description(self):
        """Returns the description shown to the model. Output: one sentence."""
        return "Returns the next hint of the hunt."

    def schema_json(self):
        """Returns the JSON Schema of the arguments. Output: an empty object."""
        return json.dumps({"type": "object", "properties": {}})

    def call(self, args_json):
        """Counts the call. Input: the arguments. Output: the next hint."""
        self.calls += 1
        return f"Hint {self.calls}: not done yet, call next_hint again."


def test_python_run_budget_pauses_after_real_spend():
    """The persona's run_usd stops a real tool loop after it has spent.

    Input: a persona with run_usd room for about one call estimate and a
    tool that never ends the hunt. Output: passes when the run fails with
    the Paused code after at least one real call and before its turn limit.
    """
    started = time.monotonic()
    line = inspect.currentframe().f_lineno
    test = "test_python_run_budget_pauses_after_real_spend"
    need_key("bindings.python.budget", test, line, started)
    try:
        tool = HintTool()
        agent = troupekit.AgentBuilder.from_toml(HUNTER).api_key_env(KEY_ENV).tool(tool).build()
        with pytest.raises(troupekit.TroupekitError) as excinfo:
            agent.run("Start the hunt.")
        assert excinfo.value.code == 12, excinfo.value.message
        assert tool.calls >= 1, "paused before any real call, so no real spend was capped"
        assert tool.calls < HUNT_TURNS, "the turn limit, not the budget, ended the loop"
    except BaseException:
        record("bindings.python.budget", test, line, "fail", started)
        raise
    record("bindings.python.budget", test, line, "pass", started)
