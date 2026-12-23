import asyncio
import inspect
import json
import os
import re
import signal
import subprocess
import sys
import time

import pytest

import troupekit

KEY_ENV = "ANTHROPIC_API_KEY"
EVENTS_MAX = 10_000
LEDGER_CAP_USD_MICROS = 5_000_000
E2E_JOB_TIMEOUT_MINUTES = 120
LEDGER_HOLD_MS = E2E_JOB_TIMEOUT_MINUTES * 60_000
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
        "source": f"crates/troupekit-py/tests/real/test_real_model.py:{line}",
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


def github_identity_error(path, run_key):
    """Says why the ledger identity is not the GitHub run's own.

    Input: the E2E_SPEND_DB path and E2E_RUN_KEY. Output: None outside
    GitHub Actions or when both equal the run's identity, else the reason.
    GITHUB_* and RUNNER_* cannot be overridden by a step; E2E_* can.
    """
    if not os.environ.get("GITHUB_ACTIONS"):
        return None
    run_id = os.environ.get("GITHUB_RUN_ID", "")
    attempt = os.environ.get("GITHUB_RUN_ATTEMPT", "")
    temp = os.environ.get("RUNNER_TEMP", "")
    if not run_id or not attempt or not temp:
        return "GITHUB_RUN_ID, GITHUB_RUN_ATTEMPT and RUNNER_TEMP must be set under GITHUB_ACTIONS"
    if run_key != f"{run_id}-{attempt}":
        return f"E2E_RUN_KEY must be {run_id}-{attempt} under GITHUB_ACTIONS"
    if path != os.path.join(temp, "e2e-spend.db"):
        return f"E2E_SPEND_DB must be {os.path.join(temp, 'e2e-spend.db')} under GITHUB_ACTIONS"
    return None


def capped(builder):
    """Records every call of the agent in the shared e2e spend ledger.

    Input: an agent builder. Output: the builder with the ledger attached
    at the 5 USD e2e cap. Fails, never skips, when a model key is set and
    E2E_SPEND_DB or E2E_RUN_KEY is missing, empty or, under GitHub
    Actions, not the run's own, E2E_SPEND_DB is relative or padded, or E2E_RUN_KEY is padded; without a key it returns the builder, as
    nothing can spend.
    """
    if not os.environ.get(KEY_ENV, "").strip():
        return builder
    path = os.environ.get("E2E_SPEND_DB", "")
    run_key = os.environ.get("E2E_RUN_KEY", "")
    if not path.strip() or not run_key.strip():
        pytest.fail("E2E_SPEND_DB and E2E_RUN_KEY are required with a model key: a paid run must record in the e2e ledger")
    if path != path.strip():
        pytest.fail(f"E2E_SPEND_DB must not start or end with whitespace, got {path!r}")
    if not os.path.isabs(path.strip()):
        pytest.fail(f"E2E_SPEND_DB must be an absolute path, got {path.strip()}")
    if run_key != run_key.strip():
        pytest.fail(f"E2E_RUN_KEY must not start or end with whitespace, got {run_key!r}")
    why = github_identity_error(path, run_key)
    if why:
        pytest.fail(why)
    return builder.spend_ledger(path.strip(), run_key.strip(), LEDGER_CAP_USD_MICROS, hold_ms=LEDGER_HOLD_MS)


def greeter():
    """Builds the persona agent a Python user writes, keyed from the env.

    Input: none. Output: a built `AgentHandle`.
    """
    return capped(troupekit.AgentBuilder.from_toml(PERSONA).api_key_env(KEY_ENV)).build()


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
        agent = capped(troupekit.AgentBuilder.from_toml(HUNTER).api_key_env(KEY_ENV)).tool(tool).build()
        with pytest.raises(troupekit.TroupekitError) as excinfo:
            agent.run("Start the hunt.")
        assert excinfo.value.code == 12, excinfo.value.message
        assert tool.calls >= 1, "paused before any real call, so no real spend was capped"
        assert tool.calls < HUNT_TURNS, "the turn limit, not the budget, ended the loop"
    except BaseException:
        record("bindings.python.budget", test, line, "fail", started)
        raise
    record("bindings.python.budget", test, line, "pass", started)


ROAMER = """
name = "roamer"
display_name = "Roamer"
role = "Follows hints"
goal = "Keep calling the hint tool"
instructions = "Call next_hint. Whenever it says not done, call it again. Never stop on your own."
model = "anthropic/claude-haiku-5-5"
max_turns = 8
max_tokens = 200

[budget]
run_usd = 0.05
"""
CANCEL_WAIT_S = 120
AFTER_CANCEL_S = 20


async def cancel_resume_after_first_call(database, tool):
    """Resumes a started run in a task and cancels the task once the run
    has called the tool, then waits for any run still going on its own.

    Input: the SQLite file that holds the run, since `start` and `resume`
    need storage, and the hint tool. Output: the tool's call count at the
    cancel.
    """
    from troupekit import aio

    agent = await (
        capped(aio.AgentBuilder.from_toml(ROAMER).api_key_env(KEY_ENV))
        .sqlite(str(database))
        .tool(tool)
        .build()
    )
    run_id = await agent.start("Start the hunt.")
    task = asyncio.create_task(agent.resume(run_id))
    deadline = time.monotonic() + CANCEL_WAIT_S
    while tool.calls < 1:
        assert not task.done(), f"the run ended before its first tool call: {task.result()!r}"
        assert time.monotonic() < deadline, "the run never called the tool"
        await asyncio.sleep(0.1)
    at_cancel = tool.calls
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    await asyncio.sleep(AFTER_CANCEL_S)
    return at_cancel


def test_python_cancelled_async_resume_stops_the_run(tmp_path):
    """Cancelling the task awaiting an async resume stops the run (#157).

    Input: a tool loop with room for 8 turns, resumed through
    `troupekit.aio` and cancelled after its first tool call. Output:
    passes when at most the step in flight at the cancel runs after it,
    so the run stops spending.
    """
    started = time.monotonic()
    line = inspect.currentframe().f_lineno
    test = "test_python_cancelled_async_resume_stops_the_run"
    need_key("bindings.python.cancel", test, line, started)
    try:
        tool = HintTool()
        at_cancel = asyncio.run(cancel_resume_after_first_call(tmp_path / "runs.db", tool))
        assert tool.calls <= at_cancel + 1, (
            f"the run went on after its task was cancelled: {at_cancel} tool calls at the "
            f"cancel, {tool.calls} after {AFTER_CANCEL_S} s (#157)"
        )
    except BaseException:
        record("bindings.python.cancel", test, line, "fail", started)
        raise
    record("bindings.python.cancel", test, line, "pass", started)


KEEPER = """
name = "keeper"
display_name = "Keeper"
role = "Reads the lockbox"
goal = "Report the lockbox code"
instructions = "Call lockbox once, then reply with the code it returns and nothing else."
model = "anthropic/claude-haiku-5-5"
max_turns = 4
max_tokens = 200

[budget]
run_usd = 0.05
"""
KILL_WAIT_S = 120


class LockboxTool:
    """Returns a fixed code. With `marker` set it writes the marker and
    then hangs, so the test kills the process inside the tool call.

    Input: the code and an optional marker path. Output: `calls` counts
    the calls.
    """

    def __init__(self, code, marker=None):
        self.code = code
        self.marker = marker
        self.calls = 0

    def name(self):
        """Returns the tool name. Output: `lockbox`."""
        return "lockbox"

    def description(self):
        """Returns the description shown to the model. Output: one sentence."""
        return "Opens the lockbox and returns its code."

    def schema_json(self):
        """Returns the JSON Schema of the arguments. Output: an empty object."""
        return json.dumps({"type": "object", "properties": {}})

    def call(self, args_json):
        """Counts the call, or marks and hangs. Input: the arguments.
        Output: the code.
        """
        self.calls += 1
        if self.marker:
            with open(self.marker, "w", encoding="utf-8") as out:
                out.write("inside")
            time.sleep(3600)
        return f"The code is {self.code}."


def keeper(database, tool):
    """Builds the keeper on the SQLite file. Input: the file and the tool.
    Output: a built `AgentHandle`.
    """
    return (
        capped(troupekit.AgentBuilder.from_toml(KEEPER).api_key_env(KEY_ENV))
        .sqlite(str(database))
        .lease_ms(1_000)
        .tool(tool)
        .build()
    )


def resume_after_lease(agent, run_id):
    """Resumes `run_id` once the killed worker's 1 s lease ends.

    Input: the agent and the run id. Output: the answer. A refusal must be
    `Config` naming the held lease; it waits the "about N s" left plus 2 s,
    at most 10 s, and tries again, within KILL_WAIT_S in all.
    """
    deadline = time.monotonic() + KILL_WAIT_S
    while True:
        try:
            return agent.resume(run_id)
        except troupekit.TroupekitError as error:
            held = error.code == 1 and "held by another worker" in error.message
            if not held or time.monotonic() >= deadline:
                raise
            found = re.search(r"about (\d+) s", error.message)
            seconds = int(found.group(1)) if found else 0
            time.sleep(min(seconds + 2, 10))


def keeper_worker(database, marker, id_file):
    """The process the test kills: starts the run, saves its id and
    resumes it until the tool hangs. Input: the paths. Output: none.
    """
    agent = keeper(database, LockboxTool("unused", marker))
    run_id = agent.start("Open the lockbox.")
    with open(id_file, "w", encoding="utf-8") as out:
        out.write(run_id)
    agent.resume(run_id)


def test_python_killed_run_resumes_in_a_new_process(tmp_path):
    """A run killed by SIGKILL inside a tool call resumes from its
    checkpoint in another process and finishes with the tool's answer.

    Input: a worker process killed inside `lockbox` after a real model
    call. Output: passes when this process resumes the run by id, runs
    the tool once and answers with its code.
    """
    started = time.monotonic()
    line = inspect.currentframe().f_lineno
    test = "test_python_killed_run_resumes_in_a_new_process"
    need_key("bindings.python.durable", test, line, started)
    try:
        database = tmp_path / "runs.db"
        marker = tmp_path / "marker"
        id_file = tmp_path / "run-id"
        worker = subprocess.Popen(
            [sys.executable, __file__, "keeper-worker", str(database), str(marker), str(id_file)]
        )
        deadline = time.monotonic() + KILL_WAIT_S
        while not marker.exists():
            assert worker.poll() is None, f"the worker ended before the tool call: {worker.returncode}"
            assert time.monotonic() < deadline, "the worker never reached the tool"
            time.sleep(0.1)
        worker.send_signal(signal.SIGKILL)
        worker.wait()
        code = f"K{os.getpid()}{int(time.time())}"
        tool = LockboxTool(code)
        run_id = id_file.read_text(encoding="utf-8").strip()
        answer = resume_after_lease(keeper(database, tool), run_id)
        assert tool.calls >= 1, "the resumed run never ran the tool"
        assert code in answer, f"the resumed run did not answer from the tool: {answer!r}"
    except BaseException:
        record("bindings.python.durable", test, line, "fail", started)
        raise
    record("bindings.python.durable", test, line, "pass", started)


def test_support_refuses_a_keyed_run_without_the_shared_ledger(monkeypatch):
    """A model key without the e2e ledger variables fails, never spends.

    Input: a dummy key and no E2E_SPEND_DB or E2E_RUN_KEY. Output: passes
    when `capped` fails the test before any call is made.
    """
    monkeypatch.setenv(KEY_ENV, "dummy")
    monkeypatch.delenv("GITHUB_ACTIONS", raising=False)
    for name in ("E2E_SPEND_DB", "E2E_RUN_KEY"):
        monkeypatch.delenv(name, raising=False)
    for db, run_key in (("", ""), ("/tmp/x.db", ""), ("", "run-1"), ("  ", "run-1")):
        monkeypatch.setenv("E2E_SPEND_DB", db)
        monkeypatch.setenv("E2E_RUN_KEY", run_key)
        assert outcome_of_capped() == "failed", (db, run_key)


def outcome_of_capped():
    """Runs `capped` on a fresh builder and names how it ended.

    Input: none. Output: "failed", "skipped" or "built"; both pytest
    outcomes are caught so a test can assert it is a failure.
    """
    try:
        capped(troupekit.AgentBuilder.from_toml(PERSONA))
    except pytest.fail.Exception:
        return "failed"
    except pytest.skip.Exception:
        return "skipped"
    return "built"


def test_support_pins_the_ledger_identity_under_github_actions(monkeypatch, tmp_path):
    """Under GitHub Actions the key and file must be the run's own.

    Input: a dummy key, GITHUB_* and RUNNER_TEMP, and E2E_* values.
    Output: passes when any other key or path fails and the run's own
    pair builds.
    """
    monkeypatch.setenv(KEY_ENV, "dummy")
    monkeypatch.setenv("GITHUB_ACTIONS", "true")
    monkeypatch.setenv("GITHUB_RUN_ID", "42")
    monkeypatch.setenv("GITHUB_RUN_ATTEMPT", "2")
    monkeypatch.setenv("RUNNER_TEMP", str(tmp_path))
    own = str(tmp_path / "e2e-spend.db")
    for db, run_key in ((own, "42-1"), (own, "other"), (str(tmp_path / "x.db"), "42-2"), ("/elsewhere/e2e-spend.db", "42-2")):
        monkeypatch.setenv("E2E_SPEND_DB", db)
        monkeypatch.setenv("E2E_RUN_KEY", run_key)
        assert outcome_of_capped() == "failed", (db, run_key)
    monkeypatch.setenv("E2E_SPEND_DB", own)
    monkeypatch.setenv("E2E_RUN_KEY", "42-2")
    assert outcome_of_capped() == "built"
    monkeypatch.delenv("RUNNER_TEMP")
    assert outcome_of_capped() == "failed"


def test_support_attaches_the_shared_ledger_cap(monkeypatch, tmp_path):
    """A keyed run with the e2e variables builds against the shared ledger.

    Input: a dummy key and a ledger file. Output: passes when the agent
    builds and the ledger file exists, so no call can spend outside it.
    """
    database = tmp_path / "spend.db"
    monkeypatch.setenv(KEY_ENV, "dummy")
    monkeypatch.delenv("GITHUB_ACTIONS", raising=False)
    monkeypatch.setenv("E2E_SPEND_DB", str(database))
    monkeypatch.setenv("E2E_RUN_KEY", "run-1")
    capped(troupekit.AgentBuilder.from_toml(PERSONA).api_key_env(KEY_ENV)).build()
    assert database.exists()


def test_support_leaves_a_keyless_run_alone(monkeypatch):
    """Without a model key nothing can spend, so no ledger is required.

    Input: no key and no ledger variables. Output: passes when `capped`
    returns the builder it was given.
    """
    monkeypatch.delenv(KEY_ENV, raising=False)
    monkeypatch.delenv("GITHUB_ACTIONS", raising=False)
    for name in ("E2E_SPEND_DB", "E2E_RUN_KEY"):
        monkeypatch.delenv(name, raising=False)
    builder = capped(troupekit.AgentBuilder.from_toml(PERSONA))
    assert capped(builder) is builder


if __name__ == "__main__" and len(sys.argv) == 5 and sys.argv[1] == "keeper-worker":
    keeper_worker(sys.argv[2], sys.argv[3], sys.argv[4])
